//! One ordered v2 producer connection. Concurrent operations on the same
//! actor share a local start/end pair. Independent producer connections
//! retain their own ownership at the companion daemon.
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use agent_buddy_client::BuddyClient;
use agent_buddy_protocol::{BuddyEvent, BuddyRole, BuddyStatus, OravPhase, TargetRef};
use dcc_mcp_transport::discovery::types::ServiceEntry;
use serde_json::Value;

use super::{DEFAULT_CLI_SESSION_ID, ack_timeout, build_target, emit};
use crate::application::{instance_launch, local_control, local_instance};

#[derive(Default)]
pub(crate) struct DispatchTarget(Option<TargetRef>);

impl DispatchTarget {
    pub(crate) fn app(app: Option<&str>) -> Self {
        Self(build_target(app, None))
    }

    pub(crate) fn instance(entry: &ServiceEntry) -> Self {
        let pid = entry
            .host_pid
            .or_else(|| {
                (!local_instance::is_sidecar(entry))
                    .then_some(entry.pid)
                    .flatten()
            })
            .filter(|pid| *pid != 0);
        let hwnd = instance_launch::WINDOW_HANDLE_METADATA_KEYS
            .iter()
            .find_map(|key| {
                let raw = instance_launch::entry_metadata(entry, &[*key]);
                let number = match raw {
                    Some(s) => match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                        Some(hex) => u64::from_str_radix(hex, 16).ok(),
                        None => s.parse().ok(),
                    },
                    None => entry.extras.get(*key).and_then(Value::as_u64),
                };
                number.filter(|v| *v != 0)
            });
        Self(Some(TargetRef {
            app: Some(entry.dcc_type.clone()),
            pid,
            hwnd: pid.and(hwnd),
            ..Default::default()
        }))
    }

    /// Only an exact, unique dispatch-ready loopback endpoint can identify a
    /// desktop instance for a generic MCP call. A remote handle has no local meaning.
    pub(crate) fn endpoint(
        dir: &Path,
        endpoint: &str,
        tool: &str,
        meta: Option<&Value>,
    ) -> Option<Self> {
        let url = reqwest::Url::parse(endpoint).ok()?;
        let host = url.host_str()?.trim_matches(['[', ']']);
        if !(host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()))
        {
            return None;
        }
        let (entries, _) = local_instance::live_dcc_entries(dir).ok()?;
        let mut matches = entries.iter().filter(|entry| {
            local_instance::direct_control_ready(entry)
                && reqwest::Url::parse(&local_instance::mcp_url(entry))
                    .ok()
                    .as_ref()
                    == Some(&url)
        });
        let Some(entry) = matches.next() else {
            // A gateway-visible slug binds a local instance only when that
            // row itself advertises this exact local gateway.
            let parsed = local_control::parse_local_tool_slug(tool);
            return Self::gateway(
                dir,
                parsed.dcc_type.as_deref(),
                parsed.instance_hint.as_deref()?,
                Some(endpoint),
                meta,
            );
        };
        (matches.next().is_none()
            && local_control::enforce_active_instance_lease(entry, meta).is_ok())
        .then(|| Self::instance(entry))
    }
    pub(crate) fn gateway(
        dir: &Path,
        dcc: Option<&str>,
        id: &str,
        endpoint: Option<&str>,
        meta: Option<&Value>,
    ) -> Option<Self> {
        let entry = local_instance::select_one_routable_entry(dir, dcc, Some(id)).ok()?;
        local_control::enforce_active_instance_lease(&entry, meta).ok()?;
        if let Some(endpoint) = endpoint {
            let candidate = reqwest::Url::parse(endpoint).ok()?;
            let registered = reqwest::Url::parse(entry.metadata.get("gateway_health_url")?).ok()?;
            let host = candidate.host_str()?.trim_matches(['[', ']']);
            if !(host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback()))
                || !matches!(candidate.path(), "/" | "/mcp")
                || candidate.origin() != registered.origin()
            {
                return None;
            }
        }
        Some(Self::instance(&entry))
    }
}

#[derive(Default)]
struct ActorLease {
    calls: usize,
    acknowledged: bool,
}

struct Connection {
    client: BuddyClient,
    active: Mutex<HashMap<String, ActorLease>>,
}

impl Connection {
    fn shared(client: &BuddyClient) -> Option<Arc<Self>> {
        // In the pinned SDK clones share the endpoint Arc<str>, whereas two
        // connections to the same pipe own different allocations. Keep a
        // client clone in every live entry so its key cannot be recycled.
        static CONNECTIONS: LazyLock<Mutex<HashMap<usize, Weak<Connection>>>> =
            LazyLock::new(Mutex::default);
        let key = client.endpoint()?.as_ptr() as usize;
        let mut slots = CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(connection) = slots.get(&key).and_then(Weak::upgrade) {
            return Some(connection);
        }
        slots.retain(|_, slot| slot.strong_count() != 0);
        let connection = Arc::new(Self {
            client: client.clone(),
            active: Mutex::default(),
        });
        slots.insert(key, Arc::downgrade(&connection));
        Some(connection)
    }
}

struct Recovery {
    connection: Option<Arc<Connection>>,
    endpoint: Option<String>,
    retry_at: Instant,
}

pub(crate) struct CallProducer {
    client: BuddyClient,
    recovery: Mutex<Recovery>,
}

impl CallProducer {
    pub(crate) fn new(client: BuddyClient) -> Self {
        let recovery = Recovery {
            endpoint: client
                .endpoint()
                .filter(|s| !s.contains("://"))
                .map(str::to_owned),
            connection: Connection::shared(&client),
            retry_at: Instant::now(),
        };
        Self {
            client,
            recovery: Mutex::new(recovery),
        }
    }

    fn connection(&self) -> Option<Arc<Connection>> {
        self.connection_with(|endpoint| BuddyClient::try_connect_to(endpoint))
    }

    fn connection_with(
        &self,
        connect: impl FnOnce(&str) -> BuddyClient,
    ) -> Option<Arc<Connection>> {
        let mut state = self.recovery.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = &state.connection
            && c.client.is_connected()
        {
            return Some(Arc::clone(c));
        }
        if let Some(c) = Connection::shared(&self.client) {
            state.endpoint = self
                .client
                .endpoint()
                .filter(|s| !s.contains("://"))
                .map(str::to_owned);
            state.connection = Some(Arc::clone(&c));
            return Some(c);
        }
        // Reattach only to a previously connected native endpoint. Using
        // try_connect_to avoids detached wake-up events and guardian startup.
        let now = Instant::now();
        if now < state.retry_at {
            return None;
        }
        let endpoint = state.endpoint.as_deref()?;
        let replacement = connect(endpoint);
        state.retry_at = now + Duration::from_secs(1);
        state.connection = Connection::shared(&replacement);
        state.connection.clone()
    }

    pub(crate) fn client(&self) -> BuddyClient {
        self.connection()
            .map_or_else(|| self.client.clone(), |c| c.client.clone())
    }

    pub(crate) fn attributed(&self, meta: Option<&Value>) -> bool {
        meta.and_then(|v| v.pointer("/agent_context/session_id"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            && self.connection().is_some()
    }

    pub(crate) async fn observe(
        &self,
        meta: Option<&Value>,
        tool: &str,
        target: DispatchTarget,
        request: impl Future<Output = anyhow::Result<Value>>,
    ) -> anyhow::Result<Value> {
        let Some(connection) = self.connection() else {
            return request.await;
        };
        #[cfg(windows)]
        let target = {
            let mut target = target;
            if let Some(binding) = target.0.as_mut()
                && let Some(pid) = binding.pid
            {
                binding.hwnd = match binding.hwnd {
                    Some(hwnd) => super::window::owned_by(hwnd, pid).then_some(hwnd),
                    None => super::window::registered_process_root(pid).await,
                };
            }
            target
        };
        let call = connection.begin(meta, tool, target);
        tokio::pin!(request);
        let result = tokio::select! {
            biased;
            value = &mut request => value,
            _ = tokio::time::sleep(Duration::from_millis(350)) => {
                call.status(BuddyStatus::Busy, Some("Waiting for application"));
                call.orav(OravPhase::Verify, None, Some(tool));
                request.await
            }
        };
        let ok = result
            .as_ref()
            .is_ok_and(local_control::call_result_succeeded);
        let detail = result.as_ref().err().map(ToString::to_string);
        call.finish(ok, detail.as_deref());
        result
    }

    #[cfg(test)]
    pub(super) fn begin<'a>(
        &self,
        meta: Option<&Value>,
        tool: &'a str,
        target: DispatchTarget,
    ) -> ActiveCall<'a> {
        self.connection()
            .expect("connected fixture")
            .begin(meta, tool, target)
    }
}

impl Connection {
    fn begin<'a>(
        self: Arc<Self>,
        meta: Option<&Value>,
        tool: &'a str,
        target: DispatchTarget,
    ) -> ActiveCall<'a> {
        let context = meta.and_then(|v| v.get("agent_context"));
        let field = |key| {
            context
                .and_then(|v| v.get(key))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let session = field("session_id");
        let mut target = target.0.unwrap_or_default();
        target.label = Some(tool.into());
        let dcc_type = target.app.clone();
        // A registered PID lets the daemon preserve a same-process HWND or clear
        // a stale binding when this actor changes processes. Label-only targets
        // convey no binding and must not replace a verified CUA target.
        let target = (session.is_none() || target.pid.is_some()).then_some(target);
        let call = ActiveCall {
            connection: Arc::clone(&self),
            session: session.unwrap_or(DEFAULT_CLI_SESSION_ID).into(),
            tool,
            target,
            attributed: session.is_some(),
            finished: false,
        };
        if call.attributed {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let lease = active.entry(call.session.clone()).or_default();
            if !lease.acknowledged {
                let role: BuddyRole = context
                    .and_then(|v| v.get("role"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                lease.acknowledged = call.emit(BuddyEvent::SessionStart {
                    session: call.session.clone(),
                    role,
                    parent: field("parent_session_id")
                        .filter(|p| Some(*p) != session)
                        .map(str::to_owned),
                    label: field("label").unwrap_or(&call.session).into(),
                    dcc_type,
                    target: call.target.clone(),
                });
            }
            lease.calls += 1;
        }
        call.status(BuddyStatus::Busy, Some(tool));
        call.orav(OravPhase::Act, None, Some(tool));
        call
    }
}

pub(super) struct ActiveCall<'a> {
    connection: Arc<Connection>,
    session: String,
    tool: &'a str,
    target: Option<TargetRef>,
    attributed: bool,
    finished: bool,
}

impl ActiveCall<'_> {
    fn emit(&self, event: BuddyEvent) -> bool {
        if self.attributed {
            let timeout = ack_timeout(&event);
            self.connection.client.emit_owned_sync(event, timeout)
        } else {
            emit(&self.connection.client, event);
            true
        }
    }

    fn status(&self, status: BuddyStatus, detail: Option<&str>) {
        self.emit(BuddyEvent::Status {
            session: self.session.clone(),
            status,
            detail: detail.map(str::to_owned),
            progress: None,
            target: self.target.clone(),
        });
    }
    fn orav(&self, phase: OravPhase, ok: Option<bool>, detail: Option<&str>) {
        self.emit(BuddyEvent::Orav {
            session: self.session.clone(),
            phase,
            ok,
            detail: detail.map(str::to_owned),
            target: self.target.clone(),
        });
    }
    pub(super) fn finish(mut self, ok: bool, detail: Option<&str>) {
        self.complete(ok, detail);
    }
    fn complete(&mut self, ok: bool, detail: Option<&str>) {
        self.finished = true;
        let detail = detail.or(Some(self.tool));
        self.orav(OravPhase::Verify, Some(ok), detail);
        let terminal = if ok {
            BuddyStatus::Done
        } else {
            BuddyStatus::Failed
        };
        if self.attributed {
            let mut active = self
                .connection
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let lease = active.get_mut(&self.session).expect("active dispatch");
            lease.calls -= 1;
            if lease.calls == 0 {
                active.remove(&self.session);
                self.status(terminal, detail);
                self.emit(BuddyEvent::SessionEnd {
                    session: self.session.clone(),
                });
            }
        } else {
            self.status(terminal, detail);
        }
    }
}

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.complete(false, Some("Call interrupted; result not verified"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::buddy::test_support::{
        decode_events, recording_client, recording_client_with_fault,
    };

    #[tokio::test]
    async fn lost_owned_ack_reattaches_next_dispatch_without_replaying_work() {
        let (broken, _) =
            recording_client_with_fault(Arc::default(), true, Some(3), "fixture-native-endpoint");
        let producer = CallProducer::new(broken);
        let (fresh, frames) = recording_client();
        let meta = serde_json::json!({"agent_context":{"session_id":"worker"}});
        let mut executions = 0;
        producer
            .observe(Some(&meta), "one", DispatchTarget::default(), async {
                executions += 1;
                Ok(serde_json::json!({"ok":true}))
            })
            .await
            .unwrap();
        assert!(!producer.client.is_connected());
        let replacement = producer
            .connection_with(|endpoint| {
                assert_eq!(endpoint, "fixture-native-endpoint");
                fresh
            })
            .expect("replacement connection");
        assert!(replacement.client.is_connected());
        producer
            .observe(Some(&meta), "two", DispatchTarget::default(), async {
                executions += 1;
                Ok(serde_json::json!({"ok":true}))
            })
            .await
            .unwrap();
        assert_eq!(executions, 2);
        let delivered = decode_events(&frames, 0);
        assert!(matches!(
            delivered.first(),
            Some(BuddyEvent::SessionStart { .. })
        ));
        assert!(matches!(
            delivered.last(),
            Some(BuddyEvent::SessionEnd { .. })
        ));
        let auxiliary = producer.client();
        super::super::emit_search_begin(&auxiliary, Some("maya"), Some("fixture"));
        super::super::emit_gateway_healthy(&auxiliary, "127.0.0.1", 12345, true);
        let delivered = decode_events(&frames, 0);
        assert!(delivered.iter().any(|e| matches!(
            e,
            BuddyEvent::Status {
                status: BuddyStatus::Search,
                ..
            }
        )));
        assert!(matches!(
            delivered.last(),
            Some(BuddyEvent::Status {
                status: BuddyStatus::Idle,
                ..
            })
        ));
    }
}
