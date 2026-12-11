//! One ordered v2 producer connection. Concurrent operations on the same
//! actor share a local start/end pair. Independent producer connections
//! retain their own ownership at the companion daemon.
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use agent_buddy_client::BuddyClient;
use agent_buddy_protocol::{BuddyEvent, BuddyRole, BuddyStatus, OravPhase, TargetRef};
use dcc_mcp_transport::discovery::types::ServiceEntry;
use serde_json::Value;

use super::{DEFAULT_CLI_SESSION_ID, build_target, emit};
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

pub(crate) struct CallProducer {
    client: BuddyClient,
    active: Mutex<HashMap<String, usize>>,
}

impl CallProducer {
    pub(crate) fn new(client: BuddyClient) -> Self {
        Self {
            client,
            active: Mutex::default(),
        }
    }

    pub(crate) fn client(&self) -> &BuddyClient {
        &self.client
    }

    pub(crate) fn attributed(&self, meta: Option<&Value>) -> bool {
        self.client.is_connected()
            && meta
                .and_then(|v| v.pointer("/agent_context/session_id"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
    }

    pub(crate) async fn observe(
        &self,
        meta: Option<&Value>,
        tool: &str,
        target: DispatchTarget,
        request: impl Future<Output = anyhow::Result<Value>>,
    ) -> anyhow::Result<Value> {
        if !self.client.is_connected() {
            return request.await;
        }
        #[cfg(windows)]
        let target = {
            let mut target = target;
            if let Some(binding) = target.0.as_mut()
                && binding.hwnd.is_none()
                && let Some(pid) = binding.pid
            {
                binding.hwnd = super::window::registered_process_root(pid).await;
            }
            target
        };
        let call = self.begin(meta, tool, target);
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

    pub(super) fn begin<'a>(
        &'a self,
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
            producer: self,
            session: session.unwrap_or(DEFAULT_CLI_SESSION_ID).into(),
            tool,
            target,
            attributed: session.is_some(),
            finished: false,
        };
        if call.attributed {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let count = active.entry(call.session.clone()).or_default();
            if *count == 0 {
                let role: BuddyRole = context
                    .and_then(|v| v.get("role"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                emit(
                    &self.client,
                    BuddyEvent::SessionStart {
                        session: call.session.clone(),
                        role,
                        parent: field("parent_session_id")
                            .filter(|p| Some(*p) != session)
                            .map(str::to_owned),
                        label: field("label").unwrap_or(&call.session).into(),
                        dcc_type,
                        target: call.target.clone(),
                    },
                );
            }
            *count += 1;
        }
        call.status(BuddyStatus::Busy, Some(tool));
        call.orav(OravPhase::Act, None, Some(tool));
        call
    }
}

pub(super) struct ActiveCall<'a> {
    producer: &'a CallProducer,
    session: String,
    tool: &'a str,
    target: Option<TargetRef>,
    attributed: bool,
    finished: bool,
}

impl ActiveCall<'_> {
    fn status(&self, status: BuddyStatus, detail: Option<&str>) {
        emit(
            &self.producer.client,
            BuddyEvent::Status {
                session: self.session.clone(),
                status,
                detail: detail.map(str::to_owned),
                progress: None,
                target: self.target.clone(),
            },
        );
    }
    fn orav(&self, phase: OravPhase, ok: Option<bool>, detail: Option<&str>) {
        emit(
            &self.producer.client,
            BuddyEvent::Orav {
                session: self.session.clone(),
                phase,
                ok,
                detail: detail.map(str::to_owned),
                target: self.target.clone(),
            },
        );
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
                .producer
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let count = active.get_mut(&self.session).expect("active dispatch");
            *count -= 1;
            if *count == 0 {
                active.remove(&self.session);
                self.status(terminal, detail);
                emit(
                    &self.producer.client,
                    BuddyEvent::SessionEnd {
                        session: self.session.clone(),
                    },
                );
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
