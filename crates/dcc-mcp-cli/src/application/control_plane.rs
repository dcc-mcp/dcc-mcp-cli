//! Local/remote DCC control routing for `dcc-mcp-cli`.
//!
//! The CLI has one user-facing workflow: list/search/describe/load/call a DCC
//! instance. The built-in `local` profile uses the shared FileRegistry and the
//! instance's advertised MCP endpoint; remote profiles use gateway REST.

mod job_wait;

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use dcc_mcp_models::FeedbackReport;

use crate::application::client::{ClientError, DccMcpClient, TransportMode};
use crate::application::gateway_profile::GatewayTarget;
use crate::application::instance_selection::{
    InstanceSelectionError, instance_field, select_instances,
};
use crate::application::local_instance::LocalInstanceSelectionError;
use crate::application::{buddy, local_control, local_registry};
use crate::domain::rest::{
    CallRequest, DescribeRequest, DirectCallRequest, Endpoint, FeedbackQueryRequest,
    LoadSkillRequest, ReloadSkillsRequest, SearchRequest, StatsRequest, StopInstanceRequest,
    WaitReadyRequest,
};
use crate::infra::http::{HttpError, HttpGateway};

pub(crate) use job_wait::JobWaitProgress;
use job_wait::*;

const RELOAD_SKILLS_TOOL: &str = "dcc_admin__reload_skills";

#[derive(Clone, Default)]
struct BuddyHandle(Option<std::sync::Arc<buddy::CallProducer>>);

impl std::fmt::Debug for BuddyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("BuddyHandle")
            .field(&self.as_client().is_connected())
            .finish()
    }
}

impl BuddyHandle {
    #[inline(always)]
    fn as_client(&self) -> agent_buddy_client::BuddyClient {
        self.producer().client()
    }
    fn producer(&self) -> &buddy::CallProducer {
        match &self.0 {
            Some(producer) => producer,
            None => buddy::global_producer(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DccControlPlane {
    target: GatewayTarget,
    endpoint: Endpoint,
    registry_dir: Option<PathBuf>,
    require_gateway: bool,
    auto_gateway_enabled: bool,
    transport: TransportMode,
    buddy: BuddyHandle,
}

impl DccControlPlane {
    /// Use an explicit registry, or resolve the default only when local state is needed.
    #[must_use]
    pub fn new(
        target: GatewayTarget,
        endpoint: Endpoint,
        registry_dir: Option<PathBuf>,
        require_gateway: bool,
    ) -> Self {
        Self {
            target,
            endpoint,
            registry_dir,
            require_gateway,
            auto_gateway_enabled: true,
            transport: TransportMode::Auto,
            buddy: BuddyHandle::default(),
        }
    }

    #[must_use]
    pub fn with_auto_gateway_enabled(mut self, enabled: bool) -> Self {
        self.auto_gateway_enabled = enabled;
        self
    }

    #[must_use]
    pub fn with_transport(mut self, transport: TransportMode) -> Self {
        self.transport = transport;
        self
    }

    #[must_use]
    pub fn with_buddy_client(mut self, buddy: agent_buddy_client::BuddyClient) -> Self {
        self.buddy = BuddyHandle(Some(std::sync::Arc::new(buddy::CallProducer::new(buddy))));
        self
    }

    fn registry_dir(&self) -> anyhow::Result<PathBuf> {
        self.registry_dir
            .clone()
            .map(Ok)
            .unwrap_or_else(crate::application::gateway_ensure::default_registry_dir)
    }

    fn uses_direct_local(&self) -> bool {
        self.target.is_local() && !self.require_gateway && self.transport != TransportMode::Rest
    }

    fn call_prefers_gateway(&self) -> bool {
        !self.uses_direct_local()
            || (self.auto_gateway_enabled && self.transport != TransportMode::Mcp)
    }

    pub async fn list_instances(&self) -> anyhow::Result<Value> {
        if self.uses_direct_local() {
            local_registry::list_local_instances(self.registry_dir()?)
        } else {
            self.gateway_client()
                .list_instances()
                .await
                .map_err(Into::into)
        }
    }

    pub async fn stats(&self, request: StatsRequest) -> anyhow::Result<Value> {
        let value = DccMcpClient::new(self.endpoint.clone())
            .stats(request)
            .await
            .map_err(anyhow::Error::from)?;
        Ok(attach_stats_coverage(value, !self.call_prefers_gateway()))
    }

    /// File feedback through the gateway even when the instance inventory is empty.
    pub async fn feedback(&self, report: FeedbackReport) -> anyhow::Result<Value> {
        self.gateway_client()
            .feedback(report)
            .await
            .map_err(Into::into)
    }

    /// Query persisted feedback through the gateway-owned admin API.
    pub async fn feedback_entries(&self, request: FeedbackQueryRequest) -> anyhow::Result<Value> {
        self.gateway_client()
            .feedback_entries(request)
            .await
            .map_err(Into::into)
    }

    /// Fetch the stable public-safe issue report for one correlated request.
    pub async fn issue_report(&self, request_id: &str) -> anyhow::Result<Value> {
        self.gateway_client()
            .issue_report(request_id)
            .await
            .map_err(Into::into)
    }

    pub async fn search(&self, request: SearchRequest) -> anyhow::Result<Value> {
        let uses_direct_local = self.uses_direct_local();
        if !uses_direct_local && request.gateway_only.is_some() {
            // `--gateway-only` compares the local `tools/list` inventory
            // against the gateway capability index, and the gateway side
            // of that comparison is exactly what this call would have to
            // query. Filtering the gateway's own rows by it can only
            // return the full set, which is a plausible-looking wrong
            // answer for `--gateway-only=false`. Refuse instead.
            anyhow::bail!(
                "--gateway-only is a local-inventory filter and needs the direct local path; \
                 drop --gateway / --require-gateway / --transport rest to compare against the gateway"
            );
        }

        let buddy_client = &self.buddy.as_client();
        let buddy_dcc_type = buddy_client
            .is_connected()
            .then(|| request.dcc_type.clone())
            .flatten();
        buddy::emit_search_begin(
            buddy_client,
            buddy_dcc_type.as_deref(),
            request.query.as_deref(),
        );

        let result = if uses_direct_local {
            match self.registry_dir() {
                Ok(registry_dir) => {
                    match local_control::search_local_inner(registry_dir, request.clone()).await {
                        Ok(value) => Ok(value),
                        Err(local_err)
                            if self.auto_gateway_enabled
                                && request.gateway_only.is_none()
                                && local_control::is_direct_discovery_unsupported(&local_err) =>
                        {
                            match self.gateway_client().search(request).await {
                                Ok(value) => Ok(value),
                                // Retain the gateway failure as context: the
                                // dispatch-only hint alone hides that the
                                // gateway retry already failed (e.g. 404
                                // instance-not-found).
                                Err(gateway_err) => Err(local_err.context(format!(
                                    "gateway fallback also failed: {gateway_err}"
                                ))),
                            }
                        }
                        Err(local_err) => Err(local_err),
                    }
                }
                Err(err) => Err(err),
            }
        } else {
            self.gateway_client()
                .search(request)
                .await
                .map_err(anyhow::Error::from)
        };

        if buddy_client.is_connected() {
            match &result {
                Ok(_) => {
                    buddy::emit_search_end(buddy_client, buddy_dcc_type.as_deref(), true, None);
                }
                Err(err) => {
                    buddy::emit_search_end(
                        buddy_client,
                        buddy_dcc_type.as_deref(),
                        false,
                        Some(&err.to_string()),
                    );
                }
            }
        }
        result
    }

    pub async fn describe(&self, tool_slug: String) -> anyhow::Result<Value> {
        if self.uses_direct_local() {
            match local_control::describe_local(self.registry_dir()?, tool_slug.clone()).await {
                Ok(value) => Ok(value),
                Err(local_err)
                    if self.auto_gateway_enabled
                        && local_control::is_direct_discovery_unsupported(&local_err) =>
                {
                    match self
                        .gateway_client()
                        .describe(DescribeRequest { tool_slug })
                        .await
                    {
                        Ok(value) => Ok(value),
                        // Preserve the gateway's status and message so the
                        // user sees why the recovery attempt failed instead
                        // of only the dispatch-only local error.
                        Err(gateway_err) => Err(local_err
                            .context(format!("gateway fallback also failed: {gateway_err}"))),
                    }
                }
                Err(local_err) => Err(local_err),
            }
        } else {
            match self
                .gateway_client()
                .describe(DescribeRequest {
                    tool_slug: tool_slug.clone(),
                })
                .await
            {
                Ok(value) => Ok(value),
                Err(ClientError::Http(HttpError::Status { status, ref body }))
                    if local_control::is_describe_slug_http_error(status, body) =>
                {
                    anyhow::bail!(
                        "describe failed for slug '{tool_slug}' (HTTP {status}) — {}",
                        local_control::describe_slug_guidance(&tool_slug),
                    )
                }
                Err(err) => Err(err.into()),
            }
        }
    }

    pub async fn load_skill(&self, request: LoadSkillRequest) -> anyhow::Result<Value> {
        if self.uses_direct_local() && self.auto_gateway_enabled {
            let fallback_body = request.body.clone();
            match self.gateway_client().load_skill(request).await {
                Ok(value) => Ok(value),
                Err(ClientError::Http(HttpError::Request(error))) if error.is_connect() => {
                    local_control::load_skill_local(self.registry_dir()?, fallback_body).await
                }
                Err(error)
                    if request_targets_instance(&fallback_body)
                        && gateway_reported_instance_offline(&error) =>
                {
                    local_control::load_skill_local(self.registry_dir()?, fallback_body).await
                }
                Err(error) => Err(error.into()),
            }
        } else if self.uses_direct_local() {
            local_control::load_skill_local(self.registry_dir()?, request.body).await
        } else {
            self.gateway_client()
                .load_skill(request)
                .await
                .map_err(Into::into)
        }
    }

    pub async fn call(
        &self,
        tool_slug: String,
        dcc_type: Option<String>,
        instance_id: Option<String>,
        arguments: Value,
        meta: Option<Value>,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let buddy_client = self.buddy.producer();
        if !self.uses_direct_local() {
            let (gateway_tool, gateway_dcc, gateway_instance) =
                resolve_explicit_gateway_target(tool_slug, dcc_type, instance_id);
            let value = self
                .call_via_gateway(
                    gateway_tool,
                    gateway_dcc,
                    gateway_instance,
                    arguments,
                    meta,
                    timeout,
                    buddy_client,
                )
                .await?;
            return Ok(attach_call_route(value, false));
        }

        if self.auto_gateway_enabled && self.transport != TransportMode::Mcp {
            let (gateway_tool, gateway_dcc, gateway_instance) = self.resolve_gateway_call_target(
                tool_slug.clone(),
                dcc_type.clone(),
                instance_id.clone(),
            )?;
            match self
                .call_via_gateway(
                    gateway_tool,
                    gateway_dcc,
                    gateway_instance,
                    arguments.clone(),
                    meta.clone(),
                    timeout,
                    buddy_client,
                )
                .await
            {
                Ok(value) => return Ok(attach_call_route(value, false)),
                Err(error) if should_fallback_to_direct_local(&error) => {
                    match local_control::call_local_with_buddy(
                        self.registry_dir()?,
                        tool_slug,
                        dcc_type,
                        instance_id,
                        arguments,
                        meta,
                        timeout,
                        buddy_client,
                    )
                    .await
                    {
                        Ok(value) => return Ok(attach_call_route(value, true)),
                        Err(local_error) => {
                            return Err(error.context(format!("{local_error:#}")));
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }

        let value = local_control::call_local_with_buddy(
            self.registry_dir()?,
            tool_slug,
            dcc_type,
            instance_id,
            arguments,
            meta,
            timeout,
            buddy_client,
        )
        .await?;
        Ok(attach_call_route(value, true))
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_via_gateway(
        &self,
        tool_slug: String,
        dcc_type: Option<String>,
        instance_id: Option<String>,
        arguments: Value,
        meta: Option<Value>,
        timeout: Duration,
        producer: &buddy::CallProducer,
    ) -> anyhow::Result<Value> {
        if self.transport == TransportMode::Mcp && (dcc_type.is_some() || instance_id.is_some()) {
            anyhow::bail!(
                "--transport mcp requires a gateway tool slug; direct backend calls need REST routing"
            );
        }
        let parsed = local_control::parse_local_tool_slug(&tool_slug);
        let target = self.gateway_feedback_target(
            dcc_type.as_deref().or(parsed.dcc_type.as_deref()),
            instance_id.as_deref().or(parsed.instance_hint.as_deref()),
            meta.as_ref(),
        );
        let target = target.unwrap_or_else(|| buddy::DispatchTarget::app(dcc_type.as_deref()));
        let label = tool_slug.clone();
        let feedback_meta = meta.clone();
        let client =
            DccMcpClient::with_gateway(self.endpoint.clone(), HttpGateway::with_timeout(timeout))
                .with_transport(self.transport);
        let request = async {
            match (dcc_type, instance_id) {
                (Some(dcc_type), Some(instance_id)) => client
                    .direct_call(DirectCallRequest {
                        dcc_type,
                        instance_id,
                        backend_tool: tool_slug,
                        arguments,
                        meta,
                    })
                    .await
                    .map_err(anyhow::Error::from),
                (None, None) => client
                    .call(CallRequest {
                        tool_slug,
                        arguments,
                        meta,
                    })
                    .await
                    .map_err(anyhow::Error::from),
                _ => Err(anyhow::anyhow!(
                    "call requires both --dcc-type and --instance-id for direct backend-tool calls"
                )),
            }
        };
        producer
            .observe(feedback_meta.as_ref(), &label, target, request)
            .await
    }

    fn gateway_feedback_target(
        &self,
        dcc: Option<&str>,
        instance: Option<&str>,
        meta: Option<&Value>,
    ) -> Option<buddy::DispatchTarget> {
        if !self.buddy.producer().attributed(meta) {
            return None;
        }
        let instance = instance?;
        let endpoint = (!self.target.is_local()).then_some(self.endpoint.base_url.as_str());
        buddy::DispatchTarget::gateway(&self.registry_dir().ok()?, dcc, instance, endpoint, meta)
    }

    fn resolve_gateway_call_target(
        &self,
        tool_slug: String,
        dcc_type: Option<String>,
        instance_id: Option<String>,
    ) -> anyhow::Result<(String, Option<String>, Option<String>)> {
        let (gateway_tool, resolved_dcc, resolved_instance) =
            resolve_explicit_gateway_target(tool_slug, dcc_type, instance_id);
        if resolved_dcc.is_some() == resolved_instance.is_some() {
            return Ok((gateway_tool, resolved_dcc, resolved_instance));
        }
        let Ok(registry_dir) = self.registry_dir() else {
            return Ok((gateway_tool, resolved_dcc, resolved_instance));
        };
        match crate::application::local_instance::select_one_routable_entry(
            &registry_dir,
            resolved_dcc.as_deref(),
            resolved_instance.as_deref(),
        ) {
            Ok(entry) => Ok((
                gateway_tool,
                Some(entry.dcc_type),
                Some(entry.instance_id.to_string()),
            )),
            Err(err) => {
                if err
                    .downcast_ref::<LocalInstanceSelectionError>()
                    .is_some_and(|sel| matches!(sel, LocalInstanceSelectionError::Ambiguous(_)))
                    || err
                        .downcast_ref::<InstanceSelectionError>()
                        .is_some_and(|sel| matches!(sel, InstanceSelectionError::Ambiguous { .. }))
                {
                    Err(err)
                } else {
                    Ok((gateway_tool, resolved_dcc, resolved_instance))
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn call_and_wait(
        &self,
        tool_slug: String,
        dcc_type: Option<String>,
        instance_id: Option<String>,
        arguments: Value,
        meta: Option<Value>,
        request_timeout: Duration,
        wait_timeout: Duration,
    ) -> anyhow::Result<Value> {
        self.call_and_wait_with_progress(
            tool_slug,
            dcc_type,
            instance_id,
            arguments,
            meta,
            request_timeout,
            wait_timeout,
            |_| {},
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn call_and_wait_with_progress<F>(
        &self,
        tool_slug: String,
        dcc_type: Option<String>,
        instance_id: Option<String>,
        arguments: Value,
        meta: Option<Value>,
        request_timeout: Duration,
        wait_timeout: Duration,
        on_progress: F,
    ) -> anyhow::Result<Value>
    where
        F: FnMut(&JobWaitProgress),
    {
        let mut used_direct_local = false;
        let mut result = self
            .call_and_wait_with_progress_inner(
                tool_slug,
                dcc_type,
                instance_id,
                arguments,
                meta,
                request_timeout,
                wait_timeout,
                &mut used_direct_local,
                on_progress,
            )
            .await?;
        if used_direct_local {
            result = attach_call_route(result, true);
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_and_wait_with_progress_inner<F>(
        &self,
        tool_slug: String,
        dcc_type: Option<String>,
        instance_id: Option<String>,
        arguments: Value,
        meta: Option<Value>,
        request_timeout: Duration,
        wait_timeout: Duration,
        used_direct_local: &mut bool,
        mut on_progress: F,
    ) -> anyhow::Result<Value>
    where
        F: FnMut(&JobWaitProgress),
    {
        let poll_meta = job_poll_meta(meta.clone());
        let wait_declared_async = async_wait_requested(meta.as_ref());
        let mut result = self
            .call(
                tool_slug.clone(),
                dcc_type.clone(),
                instance_id.clone(),
                arguments,
                meta,
                request_timeout,
            )
            .await?;
        if result_used_direct_local(&result) {
            *used_direct_local = true;
        }
        let started = tokio::time::Instant::now();
        let mut control_plane_disruptions = 0_u64;
        let mut last_poll_error: Option<String> = None;

        if adapter_wait_target(&result, 0).is_none() {
            let Some(initial) = job_wait_progress(&result, 0) else {
                // #2262: `--wait` must never look like it waited when the
                // launch result carries no job identity at all.
                attach_no_job_identity_wait(&mut result, wait_declared_async);
                return Ok(result);
            };
            on_progress(&initial);
            let job_id = initial.job_id.clone();
            let mut status = initial.status.clone();
            let mut last_progress = initial;
            let mut status_tool =
                job_status_tool(&tool_slug, dcc_type.as_deref(), instance_id.as_deref())?;

            while !is_terminal_job_status(&status) {
                if started.elapsed() >= wait_timeout {
                    return Ok(job_wait_timeout_result(
                        "core",
                        &job_id,
                        &status,
                        wait_timeout,
                        last_poll_error.as_deref(),
                        control_plane_disruptions,
                        result,
                    ));
                }
                tokio::time::sleep(JOB_POLL_INTERVAL).await;
                let poll_result = self
                    .call(
                        status_tool.clone(),
                        dcc_type.clone(),
                        instance_id.clone(),
                        json!({"job_id": job_id, "include_result": true}),
                        poll_meta.clone(),
                        request_timeout,
                    )
                    .await;
                let poll_result = match poll_result {
                    Err(error)
                        if status_tool != "jobs_get_status"
                            && job_status_tool_is_unknown(&error) =>
                    {
                        match self
                            .call(
                                "jobs_get_status".to_string(),
                                None,
                                None,
                                json!({"job_id": job_id, "include_result": true}),
                                poll_meta.clone(),
                                request_timeout,
                            )
                            .await
                        {
                            Ok(value) => {
                                status_tool = "jobs_get_status".to_string();
                                Ok(value)
                            }
                            Err(fallback_error) => Err(fallback_error),
                        }
                    }
                    other => other,
                };
                match poll_result {
                    Ok(value) => {
                        if result_used_direct_local(&value) {
                            *used_direct_local = true;
                        }
                        result = value;
                        last_poll_error = None;
                    }
                    Err(error)
                        if self.call_prefers_gateway() && job_poll_error_is_retryable(&error) =>
                    {
                        control_plane_disruptions = control_plane_disruptions.saturating_add(1);
                        let outage_started = last_poll_error.is_none();
                        last_poll_error = Some(error.to_string());
                        if outage_started {
                            emit_reconnecting_progress(&mut on_progress, &last_progress, &status);
                        }
                        continue;
                    }
                    Err(error) if job_poll_owner_exited(&error) => {
                        return Ok(job_owner_exited_result(
                            "core", &job_id, &status, &error, result,
                        ));
                    }
                    Err(error) => return Err(error),
                }
                let Some(update) = job_wait_progress(&result, 0) else {
                    anyhow::bail!("jobs_get_status returned no job envelope for {job_id}");
                };
                if update.job_id != job_id {
                    return Ok(job_id_mismatch_result(
                        "core",
                        &job_id,
                        &update.job_id,
                        result,
                    ));
                }
                status = update.status.clone();
                on_progress(&update);
                last_progress = update;
            }
            annotate_wait_result_job_identity(&mut result, &job_id, &status_tool);
            if adapter_wait_target(&result, 0).is_none() {
                attach_wait_summary(&mut result, "core", &job_id, &status, true, None);
                attach_wait_recovery(&mut result, &job_id, control_plane_disruptions);
                return Ok(result);
            }
        }

        let mut adapter = adapter_wait_target(&result, 0)
            .expect("adapter target was checked before entering adapter wait");
        if is_terminal_job_status(&adapter.status) {
            on_progress(&adapter.progress());
            attach_adapter_terminal_result(&mut result, &adapter, None, 0);
            attach_wait_summary(
                &mut result,
                "adapter",
                &adapter.job_id,
                &adapter.status,
                true,
                None,
            );
            attach_wait_recovery(&mut result, &adapter.job_id, control_plane_disruptions);
            return Ok(result);
        }
        let Some(poll_tool) = adapter.poll_tool.clone() else {
            attach_wait_summary(
                &mut result,
                "adapter",
                &adapter.job_id,
                &adapter.status,
                false,
                Some(
                    adapter
                        .poll_contract_error
                        .as_deref()
                        .unwrap_or("poll_contract_missing"),
                ),
            );
            return Ok(result);
        };
        on_progress(&adapter.progress());
        let poll_arguments = adapter
            .poll_arguments
            .clone()
            .expect("validated adapter poll tool has arguments");
        let routed_poll_tool = adapter_job_status_tool(
            &tool_slug,
            dcc_type.as_deref(),
            instance_id.as_deref(),
            &poll_tool,
        )?;
        let mut last_progress = adapter.progress();
        let mut terminal_poll_result = None;

        while !is_terminal_job_status(&adapter.status) {
            if started.elapsed() >= wait_timeout {
                return Ok(job_wait_timeout_result(
                    "adapter",
                    &adapter.job_id,
                    &adapter.status,
                    wait_timeout,
                    last_poll_error.as_deref(),
                    control_plane_disruptions,
                    result,
                ));
            }
            tokio::time::sleep(JOB_POLL_INTERVAL).await;
            let poll_result = self
                .call(
                    routed_poll_tool.clone(),
                    dcc_type.clone(),
                    instance_id.clone(),
                    poll_arguments.clone(),
                    poll_meta.clone(),
                    request_timeout,
                )
                .await;
            let poll_result = match poll_result {
                Ok(value) => {
                    if result_used_direct_local(&value) {
                        *used_direct_local = true;
                    }
                    last_poll_error = None;
                    value
                }
                Err(error)
                    if self.call_prefers_gateway() && job_poll_error_is_retryable(&error) =>
                {
                    control_plane_disruptions = control_plane_disruptions.saturating_add(1);
                    let outage_started = last_poll_error.is_none();
                    last_poll_error = Some(error.to_string());
                    if outage_started {
                        emit_reconnecting_progress(
                            &mut on_progress,
                            &last_progress,
                            &adapter.status,
                        );
                    }
                    continue;
                }
                Err(error) if job_poll_owner_exited(&error) => {
                    return Ok(job_owner_exited_result(
                        "adapter",
                        &adapter.job_id,
                        &adapter.status,
                        &error,
                        result,
                    ));
                }
                Err(error) => return Err(error),
            };
            let Some(update) = adapter_job_progress(&poll_result, 0) else {
                return Ok(invalid_job_poll_result(
                    "adapter",
                    &adapter.job_id,
                    "adapter status tool returned no canonical job envelope",
                    poll_result,
                    result,
                ));
            };
            if update.job_id != adapter.job_id {
                return Ok(job_id_mismatch_result(
                    "adapter",
                    &adapter.job_id,
                    &update.job_id,
                    poll_result,
                ));
            }
            adapter.status = update.status.clone();
            adapter.current = update.current;
            adapter.total = update.total;
            adapter.message.clone_from(&update.message);
            on_progress(&update);
            last_progress = update;
            terminal_poll_result = Some(poll_result);
        }

        attach_adapter_terminal_result(&mut result, &adapter, terminal_poll_result.as_ref(), 0);
        attach_wait_summary(
            &mut result,
            "adapter",
            &adapter.job_id,
            &adapter.status,
            true,
            None,
        );
        attach_wait_recovery(&mut result, &adapter.job_id, control_plane_disruptions);
        Ok(result)
    }

    pub async fn call_batch(&self, body: Value, timeout: Duration) -> anyhow::Result<Value> {
        if self.transport == TransportMode::Mcp {
            anyhow::bail!("--transport mcp does not support REST-only batch calls yet");
        }
        // A batch can contain unrelated actors. Attribute the envelope only
        // when all steps carry the same identity.
        let meta = super::call_attribution::batch_actor_meta(&body).cloned();
        let target = body
            .get("calls")
            .and_then(Value::as_array)
            .and_then(|calls| {
                let first = calls.first()?;
                let (dcc, rest) = first.get("tool_slug")?.as_str()?.split_once('.')?;
                let (id, _) = rest.split_once('.')?;
                let prefix = format!("{dcc}.{id}.");
                if calls.iter().all(|step| {
                    step.get("tool_slug")
                        .and_then(Value::as_str)
                        .is_some_and(|slug| slug.starts_with(&prefix))
                        && step.pointer("/meta/lease_owner") == first.pointer("/meta/lease_owner")
                }) {
                    self.gateway_feedback_target(Some(dcc), Some(id), meta.as_ref())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        // Local mode owns and auto-starts the machine gateway, so batches use
        // its REST endpoint even though single calls can take the direct MCP path.
        let client =
            DccMcpClient::with_gateway(self.endpoint.clone(), HttpGateway::with_timeout(timeout))
                .with_transport(self.transport);
        let value = self
            .buddy
            .producer()
            .observe(meta.as_ref(), "call_batch", target, async {
                Ok(client.call_batch(body).await?)
            })
            .await?;
        Ok(attach_call_route(value, false))
    }

    pub async fn wait_ready(&self, request: WaitReadyRequest) -> anyhow::Result<Value> {
        if self.uses_direct_local() {
            local_control::wait_ready_local(self.registry_dir()?, request).await
        } else {
            self.gateway_client()
                .wait_ready(request)
                .await
                .map_err(Into::into)
        }
    }

    pub async fn reload_skills(&self, request: ReloadSkillsRequest) -> anyhow::Result<Value> {
        if self.uses_direct_local() {
            local_control::reload_skills_local(self.registry_dir()?, request).await
        } else {
            self.reload_skills_remote(request).await
        }
    }

    pub async fn stop_instance(&self, request: StopInstanceRequest) -> anyhow::Result<Value> {
        if self.uses_direct_local() {
            local_control::stop_instance_local(self.registry_dir()?, request).await
        } else {
            self.gateway_client()
                .stop_instance(request)
                .await
                .map_err(Into::into)
        }
    }

    async fn reload_skills_remote(&self, request: ReloadSkillsRequest) -> anyhow::Result<Value> {
        let client = self.gateway_client();
        let inventory = client.list_instances().await?;
        let targets = select_remote_instances(
            &inventory,
            request.dcc_type.as_deref(),
            request.instance_id.as_deref(),
        )?;
        let mut results = Vec::new();

        for instance in targets {
            let dcc_type = instance_field(&instance, "dcc_type")
                .or_else(|| instance_field(&instance, "dcc"))
                .ok_or_else(|| anyhow::anyhow!("gateway instance row is missing dcc_type"))?
                .to_string();
            let instance_id = instance_field(&instance, "instance_id")
                .ok_or_else(|| anyhow::anyhow!("gateway instance row is missing instance_id"))?
                .to_string();
            let result = client
                .direct_call(DirectCallRequest {
                    dcc_type: dcc_type.clone(),
                    instance_id: instance_id.clone(),
                    backend_tool: RELOAD_SKILLS_TOOL.to_string(),
                    arguments: json!({}),
                    meta: None,
                })
                .await?;
            results.push(json!({
                "dcc_type": dcc_type,
                "instance_id": instance_id,
                "instance_short": instance.get("instance_short").cloned().unwrap_or(Value::Null),
                "backend_tool": RELOAD_SKILLS_TOOL,
                "result": result,
                "source": "gateway",
            }));
        }

        let reloaded = results.iter().all(local_control::reload_result_succeeded);

        Ok(json!({
            "ok": reloaded,
            "reloaded": reloaded,
            "count": results.len(),
            "results": results,
            "source": "gateway",
        }))
    }

    fn gateway_client(&self) -> DccMcpClient {
        DccMcpClient::new(self.endpoint.clone())
    }
}

fn request_targets_instance(body: &Value) -> bool {
    body.get("instance_id")
        .and_then(Value::as_str)
        .is_some_and(|instance_id| !instance_id.trim().is_empty())
}

fn resolve_explicit_gateway_target(
    tool_slug: String,
    dcc_type: Option<String>,
    instance_id: Option<String>,
) -> (String, Option<String>, Option<String>) {
    if dcc_type.is_none() && instance_id.is_none() {
        return (tool_slug, None, None);
    }
    let parsed = local_control::parse_local_tool_slug(&tool_slug);
    (
        parsed.backend_tool,
        dcc_type.or(parsed.dcc_type),
        instance_id.or(parsed.instance_hint),
    )
}

fn result_used_direct_local(value: &Value) -> bool {
    value.get("control_route").and_then(Value::as_str) == Some("local_mcp_direct")
        || value.get("gateway_stats_recorded").and_then(Value::as_bool) == Some(false)
}

fn gateway_error_kind(error: &ClientError) -> Option<(reqwest::StatusCode, String)> {
    let ClientError::Http(HttpError::Status { status, body }) = error else {
        return None;
    };
    let value = serde_json::from_str::<Value>(body).ok()?;
    let kind = value
        .get("kind")
        .or_else(|| value.pointer("/error/kind"))
        .and_then(Value::as_str)?
        .to_string();
    Some((*status, kind))
}

fn gateway_reported_instance_offline(error: &ClientError) -> bool {
    matches!(
        gateway_error_kind(error),
        Some((reqwest::StatusCode::BAD_GATEWAY, ref kind)) if kind == "instance-offline"
    )
}

fn should_fallback_to_direct_local(error: &anyhow::Error) -> bool {
    let Some(client_error) = error.downcast_ref::<ClientError>() else {
        return false;
    };
    match client_error {
        ClientError::Http(HttpError::Request(req_err)) => req_err.is_connect(),
        ClientError::Http(HttpError::Status { .. }) => {
            matches!(
                gateway_error_kind(client_error),
                Some((reqwest::StatusCode::NOT_FOUND, ref kind))
                    if matches!(
                        kind.as_str(),
                        "unknown-slug" | "instance-not-found" | "instance-offline"
                    )
            ) || matches!(
                gateway_error_kind(client_error),
                Some((
                    reqwest::StatusCode::SERVICE_UNAVAILABLE
                        | reqwest::StatusCode::GONE
                        | reqwest::StatusCode::BAD_GATEWAY,
                    ref kind,
                )) if kind == "instance-offline"
            )
        }
        ClientError::Http(
            HttpError::MissingRequestId { .. } | HttpError::RequestIdMismatch { .. },
        )
        | ClientError::Protocol(_) => false,
    }
}

fn attach_call_route(mut value: Value, direct_local: bool) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "control_route".to_string(),
            json!(if direct_local {
                "local_mcp_direct"
            } else {
                "gateway"
            }),
        );
        object.insert("gateway_stats_recorded".to_string(), json!(!direct_local));
        if direct_local {
            object.insert(
                "gateway_stats_hint".to_string(),
                json!(
                    "Call used direct local MCP (local_mcp_direct) and was not recorded in gateway stats. Omit --no-auto-gateway or pass --require-gateway and _meta.agent_context.session_id for attributable gateway stats."
                ),
            );
        }
    }
    value
}

fn attach_stats_coverage(mut value: Value, direct_local: bool) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "stats_coverage".to_string(),
            json!({
                "source": "gateway_admin_sqlite",
                "configured_call_route": if direct_local { "local_mcp_direct" } else { "gateway" },
                "configured_route_recorded": !direct_local,
                "excluded_control_routes": ["local_mcp_direct"],
                "session_id_meta_path": "_meta.agent_context.session_id",
                "hint": if direct_local {
                    "Calls configured for direct local MCP (local_mcp_direct) are excluded from gateway stats. Omit --no-auto-gateway or pass --require-gateway --agent-session-id <id> when gateway stats are required evidence."
                } else {
                    "Gateway-routed calls are recorded in stats. Pass --agent-session-id <id> for task attribution, or --require-gateway to fail closed without direct MCP fallback."
                },
            }),
        );
    }
    value
}

fn select_remote_instances(
    inventory: &Value,
    dcc_type: Option<&str>,
    instance_hint: Option<&str>,
) -> anyhow::Result<Vec<Value>> {
    let matches = select_instances(inventory, dcc_type, instance_hint)?;
    if matches.is_empty() {
        anyhow::bail!("no remote DCC instance matched the request");
    }
    if instance_hint
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
        && matches.len() > 1
    {
        return Err(InstanceSelectionError::Ambiguous {
            candidates: matches,
        }
        .into());
    }
    Ok(matches)
}

#[cfg(test)]
#[path = "control_plane_tests.rs"]
mod control_plane_tests;
