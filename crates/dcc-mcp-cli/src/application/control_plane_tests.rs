use super::*;

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use dcc_mcp_transport::discovery::file_registry::FileRegistry;
use dcc_mcp_transport::discovery::types::ServiceEntry;
use tempfile::tempdir;

async fn echo_request_id(request: Request, next: Next) -> Response {
    let request_id = request.headers().get("x-request-id").cloned();
    let mut response = next.run(request).await;
    if let Some(request_id) = request_id {
        response.headers_mut().insert("x-request-id", request_id);
    }
    response
}

#[tokio::test]
async fn local_load_skill_routes_through_gateway_to_keep_index_coherent() {
    async fn load_skill(Json(body): Json<Value>) -> Json<Value> {
        Json(json!({
            "loaded": true,
            "skill_name": body["skill_name"],
            "registered_tools": ["blender_scene__list_objects"],
            "source": "gateway"
        }))
    }

    let app = Router::new().route("/v1/load_skill", post(load_skill));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        false,
    );

    let result = control
        .load_skill(LoadSkillRequest {
            body: json!({
                "skill_name": "blender-scene",
                "dcc_type": "blender",
                "instance_id": "abc12345"
            }),
        })
        .await
        .unwrap();

    assert_eq!(result["loaded"], true);
    assert_eq!(result["source"], "gateway");
    assert_eq!(result["registered_tools"][0], "blender_scene__list_objects");
    server.abort();
}

#[tokio::test]
async fn targeted_load_skill_falls_back_to_local_mcp_when_gateway_reports_instance_offline() {
    async fn gateway_load_skill(
        State(calls): State<Arc<AtomicUsize>>,
    ) -> (StatusCode, Json<Value>) {
        calls.fetch_add(1, Ordering::SeqCst);
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "kind": "instance-offline",
                    "previous_status": "unreachable",
                    "retryable": true
                }
            })),
        )
    }

    async fn local_mcp(
        State(calls): State<Arc<AtomicUsize>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        let accept = headers
            .get(header::ACCEPT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
            return StatusCode::NOT_ACCEPTABLE.into_response();
        }

        match body
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "initialize" => Json(json!({
                "jsonrpc": "2.0",
                "id": body.get("id").cloned().unwrap_or(Value::Null),
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": "fixture-local-mcp", "version": "test"}
                }
            }))
            .into_response(),
            "notifications/initialized" => (StatusCode::ACCEPTED, Json(json!({}))).into_response(),
            "tools/call" => {
                calls.fetch_add(1, Ordering::SeqCst);
                let arguments = body
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "isError": false,
                        "content": [],
                        "structuredContent": {
                            "loaded": true,
                            "skill_name": arguments.get("skill_name").cloned().unwrap_or(Value::Null),
                            "registered_tools": ["workflow__run"]
                        }
                    }
                }))
                .into_response()
            }
            _ => (
                StatusCode::OK,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "error": {"code": -32601, "message": "method not found"}
                })),
            )
                .into_response(),
        }
    }

    let gateway_calls = Arc::new(AtomicUsize::new(0));
    let gateway_app = Router::new()
        .route("/v1/load_skill", post(gateway_load_skill))
        .with_state(gateway_calls.clone());
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    let gateway_server = tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let local_calls = Arc::new(AtomicUsize::new(0));
    let local_app = Router::new()
        .route("/mcp", post(local_mcp))
        .with_state(local_calls.clone());
    let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local_listener.local_addr().unwrap();
    let local_server = tokio::spawn(async move {
        axum::serve(local_listener, local_app).await.unwrap();
    });

    let registry = tempdir().unwrap();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    let mut entry = ServiceEntry::new("houdini", "127.0.0.1", 0);
    entry
        .metadata
        .insert("mcp_url".to_string(), format!("http://{local_addr}/mcp"));
    let instance_id = entry.instance_id.to_string();
    let instance_short = entry.instance_id.simple().to_string()[..8].to_string();
    file_registry.register(entry).unwrap();

    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{gateway_addr}")),
        Some(registry.path().to_path_buf()),
        false,
    );
    let loaded = control
        .load_skill(LoadSkillRequest {
            body: json!({
                "skill_name": "houdini-geometry",
                "dcc_type": "houdini",
                "instance_id": instance_short
            }),
        })
        .await
        .unwrap();

    assert_eq!(gateway_calls.load(Ordering::SeqCst), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
    assert_eq!(loaded["source"], "local_mcp");
    assert_eq!(loaded["loaded"], true);
    assert_eq!(loaded["dcc_type"], "houdini");
    assert_eq!(loaded["instance_id"], instance_id);
    assert_eq!(loaded["registered_tools"][0], "workflow__run");

    gateway_server.abort();
    local_server.abort();
}

#[test]
fn load_skill_fallback_requires_an_explicit_target_and_instance_offline_502() {
    assert!(request_targets_instance(
        &json!({"instance_id": "855b258c"})
    ));
    assert!(!request_targets_instance(&json!({"instance_id": "  "})));
    assert!(!request_targets_instance(&json!({})));

    let offline = ClientError::Http(HttpError::Status {
        status: reqwest::StatusCode::BAD_GATEWAY,
        body: json!({"error": {"kind": "instance-offline"}}).to_string(),
    });
    assert!(gateway_reported_instance_offline(&offline));

    let wrong_status = ClientError::Http(HttpError::Status {
        status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
        body: json!({"error": {"kind": "instance-offline"}}).to_string(),
    });
    assert!(!gateway_reported_instance_offline(&wrong_status));

    let unrelated_502 = ClientError::Http(HttpError::Status {
        status: reqwest::StatusCode::BAD_GATEWAY,
        body: json!({"error": {"kind": "upstream-timeout"}}).to_string(),
    });
    assert!(!gateway_reported_instance_offline(&unrelated_502));
}

#[tokio::test]
async fn required_gateway_routes_a_local_call_and_reports_stats_coverage() {
    async fn call(Json(body): Json<Value>) -> Json<Value> {
        Json(json!({"success": true, "request": body}))
    }

    async fn stats(Query(query): Query<HashMap<String, String>>) -> Json<Value> {
        Json(json!({"total_calls": 1, "query": query}))
    }

    let app = Router::new()
        .route("/v1/call", post(call))
        .route("/v1/debug/stats", get(stats))
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        true,
    );

    let result = control
        .call(
            "maya.abc12345.inspect".to_string(),
            None,
            None,
            json!({"detail": true}),
            Some(json!({"agent_context": {"session_id": "task-42"}})),
            Duration::from_secs(2),
        )
        .await
        .unwrap();

    assert_eq!(result["control_route"], "gateway");
    assert_eq!(result["gateway_stats_recorded"], true);
    assert_eq!(
        result["request"]["meta"]["agent_context"]["session_id"],
        "task-42"
    );

    let stats = control
        .stats(StatsRequest {
            range: "24h".to_string(),
            session_id: Some("task-42".to_string()),
            ..StatsRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(stats["stats_coverage"]["configured_call_route"], "gateway");
    assert_eq!(stats["stats_coverage"]["configured_route_recorded"], true);
    assert_eq!(stats["query"]["session_id"], "task-42");

    server.abort();
}

#[tokio::test]
async fn wait_for_async_call_returns_terminal_result_without_requeueing_polls() {
    async fn call(
        State(requests): State<Arc<Mutex<Vec<Value>>>>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let slug = body["tool_slug"].as_str().unwrap_or_default().to_string();
        let poll = {
            let mut requests = requests.lock().unwrap();
            let poll = requests
                .iter()
                .filter(|request| {
                    request["tool_slug"]
                        .as_str()
                        .is_some_and(|tool| tool.ends_with(".jobs_get_status"))
                })
                .count();
            requests.push(body);
            poll
        };
        if slug.ends_with(".jobs_get_status") {
            let status = if poll == 0 { "running" } else { "completed" };
            let current = if poll == 0 { 45 } else { 90 };
            return Json(json!({
                "structuredContent": {
                    "job_id": "job-42",
                    "status": status,
                    "progress": {
                        "current": current,
                        "total": 90,
                        "message": format!("frame {current}")
                    },
                    "result": (status == "completed").then(|| json!({
                        "success": true,
                        "message": "Flipbook job launched",
                        "context": {
                            "job_id": "flipbook-f0631aa83e07",
                            "progress": {"completed": 96, "total": 96}
                        }
                    }))
                }
            }));
        }
        Json(json!({
            "slug": slug,
            "output": {"job_id": "job-42", "status": "pending"}
        }))
    }

    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/call", post(call))
        .with_state(requests.clone())
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        true,
    );

    let mut progress = Vec::new();
    let result = control
        .call_and_wait_with_progress(
            "unity.abc12345.run_tests".to_string(),
            None,
            None,
            json!({}),
            Some(json!({
                "agent_context": {"session_id": "task-42"},
                "lease_owner": "workflow-42",
                "dcc": {"async": true, "wait_for_terminal": true},
                "progressToken": "progress-9"
            })),
            Duration::from_secs(2),
            Duration::from_secs(5),
            |update| progress.push(update.clone()),
        )
        .await
        .unwrap();

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let poll_meta = &requests[1]["meta"];
    assert_eq!(poll_meta["agent_context"]["session_id"], "task-42");
    assert_eq!(poll_meta["lease_owner"], "workflow-42");
    assert!(poll_meta["dcc"].get("async").is_none());
    assert!(poll_meta["dcc"].get("wait_for_terminal").is_none());
    assert!(poll_meta.get("progressToken").is_none());
    assert_eq!(result["structuredContent"]["status"], "completed");
    assert_eq!(
        result["structuredContent"]["result"]["message"],
        "Flipbook job launched"
    );
    assert_eq!(result["structuredContent"]["core_job_id"], "job-42");
    assert_eq!(result["structuredContent"]["job_id_owner"], "core");
    assert_eq!(
        result["structuredContent"]["adapter_job_id"],
        "flipbook-f0631aa83e07"
    );
    assert_eq!(
        result["structuredContent"]["adapter_job"]["owner"],
        "adapter"
    );
    assert_eq!(result["wait"]["terminal"], false);
    assert_eq!(result["wait"]["tracking_status"], "poll_contract_missing");
    assert_eq!(result["success"], false);
    assert_eq!(
        progress
            .iter()
            .map(|update| (update.status.as_str(), update.current, update.total))
            .collect::<Vec<_>>(),
        vec![
            ("pending", None, None),
            ("running", Some(45), Some(90)),
            ("completed", Some(90), Some(90)),
        ]
    );
    server.abort();
}

#[tokio::test]
async fn wait_for_direct_adapter_job_polls_declared_tool_to_terminal() {
    async fn call(
        State(requests): State<Arc<Mutex<Vec<Value>>>>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let slug = body["tool_slug"].as_str().unwrap_or_default().to_string();
        let poll_count = {
            let mut requests = requests.lock().unwrap();
            let poll_count = requests
                .iter()
                .filter(|request| {
                    request["tool_slug"]
                        .as_str()
                        .is_some_and(|tool| tool.ends_with(".blender_render__get_render_job"))
                })
                .count();
            requests.push(body);
            poll_count
        };
        if slug.ends_with(".blender_render__get_render_job") {
            let status = if poll_count == 0 {
                "running"
            } else {
                "completed"
            };
            let current = if poll_count == 0 { 2 } else { 3 };
            return Json(json!({
                "structuredContent": {
                    "success": true,
                    "message": "Render job status",
                    "context": {
                        "job_id": "render-adapter-42",
                        "status": status,
                        "progress": {"current": current, "total": 3},
                    }
                }
            }));
        }
        Json(json!({
            "structuredContent": {
                "success": true,
                "message": "Background render job submitted",
                "context": {
                    "job_id": "render-adapter-42",
                    "status": "running",
                    "progress": {"current": 1, "total": 3},
                },
                "adapter_job_id": "render-adapter-42",
                "adapter_job": {
                    "job_id": "render-adapter-42",
                    "owner": "adapter",
                    "status": "running",
                    "poll_contract": {"registered": true, "reason": null},
                    "poll": {
                        "owner": "adapter",
                        "tool": "blender_render__get_render_job",
                        "arguments": {"job_id": "render-adapter-42"},
                    }
                }
            }
        }))
    }

    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/call", post(call))
        .with_state(requests.clone())
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        true,
    );

    let mut progress = Vec::new();
    let result = control
        .call_and_wait_with_progress(
            "blender.abc12345.blender_render__start_render_job".to_string(),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
            Duration::from_secs(5),
            |update| progress.push(update.clone()),
        )
        .await
        .unwrap();

    assert_eq!(result["wait"]["terminal"], true);
    assert_eq!(result["wait"]["owner"], "adapter");
    assert_eq!(result["wait"]["job_id"], "render-adapter-42");
    assert_eq!(result["wait"]["status"], "completed");
    assert_eq!(
        result["structuredContent"]["adapter_job"]["terminal_result"]["structuredContent"]["context"]
            ["status"],
        "completed"
    );
    assert_eq!(
        requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request["tool_slug"].as_str().unwrap().to_string())
            .collect::<Vec<_>>(),
        vec![
            "blender.abc12345.blender_render__start_render_job",
            "blender.abc12345.blender_render__get_render_job",
            "blender.abc12345.blender_render__get_render_job",
        ]
    );
    assert_eq!(
        progress
            .iter()
            .map(|update| (update.job_id.as_str(), update.status.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("render-adapter-42", "running"),
            ("render-adapter-42", "running"),
            ("render-adapter-42", "completed"),
        ]
    );
    server.abort();
}

#[tokio::test]
async fn wait_rejects_adapter_poll_that_returns_a_different_job() {
    async fn call(
        State(requests): State<Arc<Mutex<Vec<String>>>>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let slug = body["tool_slug"].as_str().unwrap_or_default().to_string();
        requests.lock().unwrap().push(slug.clone());
        if slug.ends_with(".houdini_render__get_render_job") {
            return Json(json!({
                "structuredContent": {
                    "success": true,
                    "context": {"job_id": "fresh-job", "status": "pending"}
                }
            }));
        }
        Json(json!({
            "structuredContent": {
                "success": true,
                "context": {"job_id": "render-job-42", "status": "running"},
                "adapter_job": {
                    "job_id": "render-job-42",
                    "owner": "adapter",
                    "status": "running",
                    "poll_contract": {"registered": true, "reason": null},
                    "poll": {
                        "owner": "adapter",
                        "tool": "houdini_render__get_render_job",
                        "arguments": {"job_id": "render-job-42"}
                    }
                }
            }
        }))
    }

    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/call", post(call))
        .with_state(requests.clone())
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        true,
    );

    let result = control
        .call_and_wait(
            "houdini.abc12345.houdini_render__render_rop".to_string(),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
            Duration::from_secs(3),
        )
        .await
        .unwrap();

    assert_eq!(result["success"], false);
    assert_eq!(result["tracking_status"], "job_id_mismatch");
    assert_eq!(result["job_id"], "render-job-42");
    assert_eq!(result["returned_job_id"], "fresh-job");
    assert_eq!(result["job_not_resubmitted"], true);
    assert_eq!(requests.lock().unwrap().len(), 2);
    server.abort();
}

#[tokio::test]
async fn wait_falls_back_to_bare_job_status_for_direct_adapter_base_url() {
    async fn call(
        State(requests): State<Arc<Mutex<Vec<String>>>>,
        Json(body): Json<Value>,
    ) -> Response {
        let slug = body["tool_slug"].as_str().unwrap_or_default().to_string();
        requests.lock().unwrap().push(slug.clone());
        if slug == "touchdesigner.touchdesigner-scripting.jobs_get_status" {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "kind": "unknown-slug",
                    "message": "no action registered for slug 'touchdesigner.touchdesigner-scripting.jobs_get_status'"
                })),
            )
                .into_response();
        }
        if slug == "jobs_get_status" {
            return Json(json!({
                "output": {
                    "job_id": "job-direct-42",
                    "status": "completed",
                    "result": {"success": true, "message": "done"}
                }
            }))
            .into_response();
        }
        Json(json!({
            "output": {"job_id": "job-direct-42", "status": "pending"}
        }))
        .into_response()
    }

    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/call", post(call))
        .with_state(requests.clone())
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();
    let endpoint = Endpoint::new(format!("http://{addr}"));
    let control = DccControlPlane::new(
        GatewayTarget::Remote {
            name: "adapter".to_string(),
            endpoint: endpoint.clone(),
        },
        endpoint,
        Some(registry.path().to_path_buf()),
        false,
    );

    let result = control
        .call_and_wait(
            "touchdesigner.touchdesigner-scripting.get_project_info".to_string(),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert_eq!(result["output"]["status"], "completed");
    assert_eq!(
        *requests.lock().unwrap(),
        vec![
            "touchdesigner.touchdesigner-scripting.get_project_info",
            "touchdesigner.touchdesigner-scripting.jobs_get_status",
            "jobs_get_status",
        ]
    );
    server.abort();
}

#[tokio::test]
async fn wait_for_async_call_resumes_after_gateway_unavailable() {
    async fn call(State(polls): State<Arc<Mutex<u32>>>, Json(body): Json<Value>) -> Response {
        if body["tool_slug"]
            .as_str()
            .is_some_and(|slug| slug.ends_with(".jobs_get_status"))
        {
            let attempt = {
                let mut polls = polls.lock().unwrap();
                let attempt = *polls;
                *polls += 1;
                attempt
            };
            if attempt < 2 {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "error": {
                            "kind": "instance-offline",
                            "previous_status": "unreachable",
                            "retryable": true
                        }
                    })),
                )
                    .into_response();
            }
            return Json(json!({
                "structuredContent": {
                    "job_id": "job-houdini-42",
                    "status": "completed",
                    "result": {"success": true}
                }
            }))
            .into_response();
        }
        Json(json!({
            "output": {"job_id": "job-houdini-42", "status": "running"}
        }))
        .into_response()
    }

    let polls = Arc::new(Mutex::new(0));
    let app = Router::new()
        .route("/v1/call", post(call))
        .with_state(polls.clone())
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        true,
    );

    let mut progress = Vec::new();
    let result = control
        .call_and_wait_with_progress(
            "houdini.04fccb17.render".to_string(),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
            Duration::from_secs(5),
            |update| progress.push(update.clone()),
        )
        .await
        .unwrap();

    assert_eq!(result["structuredContent"]["status"], "completed");
    assert_eq!(result["wait_recovery"]["control_plane_disruptions"], 2);
    assert_eq!(result["wait_recovery"]["resumed"], true);
    assert_eq!(result["wait_recovery"]["job_resubmitted"], false);
    assert_eq!(
        progress
            .iter()
            .filter(|update| update.status == "control_plane_reconnecting")
            .count(),
        1,
        "one outage should emit one reconnecting transition"
    );
    assert_eq!(*polls.lock().unwrap(), 3);
    server.abort();
}

#[tokio::test]
async fn wait_for_async_call_reports_exited_owner_without_resubmitting() {
    async fn call(Json(body): Json<Value>) -> Response {
        if body["tool_slug"]
            .as_str()
            .is_some_and(|slug| slug.ends_with(".jobs_get_status"))
        {
            return (
                StatusCode::GONE,
                Json(json!({
                    "error": {
                        "kind": "instance-offline",
                        "previous_status": "exited",
                        "retryable": false,
                        "recommended_next_action": "Refresh instances and search for a replacement."
                    }
                })),
            )
                .into_response();
        }
        Json(json!({
            "output": {"job_id": "job-maya-42", "status": "running"}
        }))
        .into_response()
    }

    let app = Router::new()
        .route("/v1/call", post(call))
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        true,
    );

    let result = control
        .call_and_wait(
            "maya.abcdef01.render".to_string(),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert_eq!(result["tracking_status"], "owner_exited");
    assert_eq!(result["job_id"], "job-maya-42");
    assert_eq!(result["job_not_resubmitted"], true);
    assert_eq!(
        result["control_plane_error"]["body"]["error"]["previous_status"],
        "exited"
    );
    server.abort();
}

#[tokio::test]
async fn wait_without_job_identity_says_it_did_not_wait() {
    async fn call(Json(body): Json<Value>) -> Json<Value> {
        // A render tool that returns success with no job id at all.
        Json(json!({
            "slug": body["tool_slug"],
            "output": {"success": true, "message": "render submitted"},
        }))
    }

    let app = Router::new()
        .route("/v1/call", post(call))
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        true,
    );

    let result = control
        .call_and_wait(
            "houdini.abcdef01.render_rop".to_string(),
            None,
            None,
            json!({}),
            Some(json!({"dcc": {"async": true, "wait_for_terminal": true}})),
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert_eq!(
        result["wait"]["tracking_status"], "no_job_identity",
        "--wait must not look like it waited"
    );
    assert_eq!(result["wait"]["terminal"], false);
    assert_eq!(result["wait"]["waited"], false);
    assert_eq!(result["success"], false);
    assert!(result["error"].as_str().is_some());
    server.abort();
}

#[test]
fn wait_on_a_synchronous_call_warns_without_failing() {
    let mut result = json!({"success": true});
    attach_no_job_identity_wait(&mut result, false);
    assert_eq!(result["wait"]["tracking_status"], "no_job_identity");
    assert_eq!(result["success"], true);
    assert!(result["warning"].as_str().is_some());

    let mut async_result = json!({"success": true});
    attach_no_job_identity_wait(&mut async_result, true);
    assert_eq!(async_result["success"], false);
    assert!(async_result["error"].as_str().is_some());
}

#[test]
fn no_job_identity_wait_keeps_its_reason_alongside_an_existing_warning() {
    // `warning` is a single-valued field: a result that already carries an
    // unrelated warning must not drop the explanation for the wait that
    // never happened, so the envelope always carries it.
    let mut result = json!({"success": true, "warning": "frame range was clamped"});
    attach_no_job_identity_wait(&mut result, false);

    assert_eq!(result["warning"], "frame range was clamped");
    assert_eq!(result["wait"]["tracking_status"], "no_job_identity");
    assert!(
        result["wait"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("no job identity")),
        "the --wait explanation survives an existing warning, got {:?}",
        result["wait"]["message"]
    );
}

#[test]
fn async_intent_is_read_from_call_meta() {
    assert!(async_wait_requested(Some(&json!({"dcc": {"async": true}}))));
    assert!(async_wait_requested(Some(&json!({"dcc": {
        "wait_for_terminal": true
    }}))));
    assert!(!async_wait_requested(Some(
        &json!({"dcc": {"async": false}})
    )));
    assert!(!async_wait_requested(None));
    assert!(!async_wait_requested(Some(&json!({}))));
    // A false alias must not mask a true one: every alias is evaluated.
    assert!(async_wait_requested(Some(&json!({"dcc": {
        "async": false,
        "wait_for_terminal": true,
    }}))));
    assert!(async_wait_requested(Some(&json!({"dcc": {
        "async": false,
        "waitForTerminal": true,
    }}))));
    assert!(
        !async_wait_requested(Some(&json!({"dcc": {
            "async": false,
            "wait_for_terminal": false,
        }}))),
        "no alias signalling true means the call is synchronous"
    );
}

#[test]
fn direct_local_results_disclose_that_gateway_stats_exclude_them() {
    let call = attach_call_route(json!({"success": true}), true);
    assert_eq!(call["control_route"], "local_mcp_direct");
    assert_eq!(call["gateway_stats_recorded"], false);
    assert!(
        call["gateway_stats_hint"]
            .as_str()
            .unwrap()
            .contains("--require-gateway")
    );

    let stats = attach_stats_coverage(json!({"total_calls": 0}), true);
    assert_eq!(
        stats["stats_coverage"]["configured_call_route"],
        "local_mcp_direct"
    );
    assert_eq!(stats["stats_coverage"]["configured_route_recorded"], false);
    assert_eq!(
        stats["stats_coverage"]["excluded_control_routes"][0],
        "local_mcp_direct"
    );
}

#[tokio::test]
async fn gateway_only_is_rejected_outside_the_direct_local_path() {
    // `--gateway-only` is a local-inventory filter: it diffs the backend's
    // raw `tools/list` against the gateway capability index. On the gateway
    // path the field is not part of the REST contract, so forwarding it
    // would silently return the unfiltered set — a plausible-looking wrong
    // answer for `--gateway-only=false`, which is supposed to be the
    // difference between the two inventories.
    let registry = tempdir().unwrap();
    let unreachable = Endpoint::new("http://127.0.0.1:1".to_string());
    for control in [
        // --require-gateway on a local target
        DccControlPlane::new(
            GatewayTarget::Local,
            unreachable.clone(),
            Some(registry.path().to_path_buf()),
            true,
        ),
        // --transport rest
        DccControlPlane::new(
            GatewayTarget::Local,
            unreachable.clone(),
            Some(registry.path().to_path_buf()),
            false,
        )
        .with_transport(TransportMode::Rest),
        // a remote gateway profile
        DccControlPlane::new(
            GatewayTarget::Remote {
                name: "remote".to_string(),
                endpoint: unreachable.clone(),
            },
            unreachable.clone(),
            Some(registry.path().to_path_buf()),
            false,
        ),
    ] {
        assert!(
            !control.uses_direct_local(),
            "the fixture must exercise the gateway path"
        );
        for gateway_only in [Some(true), Some(false)] {
            let error = control
                .search(SearchRequest {
                    query: None,
                    dcc_type: None,
                    instance_id: None,
                    limit: None,
                    gateway_only,
                })
                .await
                .expect_err("--gateway-only must not be silently dropped");

            let message = format!("{error:#}");
            assert!(
                message.contains("--gateway-only"),
                "the refusal must name the flag; got {message:?}"
            );
        }
    }
}

#[tokio::test]
async fn gateway_search_call_and_batch_emit_buddy_status_and_orav_events() {
    use agent_buddy_protocol::{BuddyEvent, BuddyStatus, OravPhase};

    async fn search() -> Json<Value> {
        Json(json!({"total": 1, "hits": [{"slug": "maya.abc01234.ping"}]}))
    }
    async fn call(Json(body): Json<Value>) -> Json<Value> {
        if body["tool_slug"] == "maya.abc01234.fail" {
            Json(json!({"success": false, "error": "boom"}))
        } else {
            Json(json!({"success": true, "request": body}))
        }
    }
    async fn call_batch(Json(_body): Json<Value>) -> Json<Value> {
        Json(json!({"success": true, "results": [{"ok": true}]}))
    }

    let app = Router::new()
        .route("/v1/search", post(search))
        .route("/v1/call", post(call))
        .route("/v1/call_batch", post(call_batch))
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();

    let registered = FileRegistry::new(registry.path()).unwrap();
    let mut entry = ServiceEntry::new("maya", "127.0.0.1", 1);
    entry.instance_id = uuid::Uuid::parse_str("abc01234-1234-4123-8123-000000000001").unwrap();
    entry.metadata.insert("hwnd".into(), "0x1023".into());
    registered.register(entry).unwrap();

    let (buddy, frames) = buddy::test_support::recording_client();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        true,
    )
    .with_buddy_client(buddy);

    control
        .search(SearchRequest {
            query: Some("ping".into()),
            dcc_type: Some("maya".into()),
            instance_id: None,
            limit: Some(5),
            gateway_only: None,
        })
        .await
        .unwrap();

    control
        .call(
            "maya.abc01234.ping".into(),
            None,
            None,
            json!({}),
            Some(json!({"agent_context": {"session_id": "sess-1"}})),
            Duration::from_secs(2),
        )
        .await
        .unwrap();

    control
        .call(
            "maya.abc01234.fail".into(),
            None,
            None,
            json!({}),
            Some(json!({"agent_context": {"session_id": "sess-1"}})),
            Duration::from_secs(2),
        )
        .await
        .unwrap();

    control
        .call_batch(
            json!({
                "calls": [{
                    "tool_slug": "maya.abc01234.ping",
                    "arguments": {},
                    "meta": {"agent_context": {"session_id": "sess-batch"}}
                }]
            }),
            Duration::from_secs(2),
        )
        .await
        .unwrap();

    let events = buddy::test_support::decode_events(&frames, 22);
    assert!(
        matches!(&events[4], BuddyEvent::SessionStart {session, target:Some(t), ..} if session == "sess-1" && t.hwnd == (!cfg!(windows)).then_some(0x1023))
    );
    let batch_lifecycle: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            BuddyEvent::SessionStart { session, .. } if session == "sess-batch" => Some("start"),
            BuddyEvent::SessionEnd { session } if session == "sess-batch" => Some("end"),
            _ => None,
        })
        .collect();
    assert_eq!(batch_lifecycle, ["start", "end"]);
    let events: Vec<_> = events
        .into_iter()
        .filter(|e| {
            !matches!(
                e,
                BuddyEvent::SessionStart { .. } | BuddyEvent::SessionEnd { .. }
            )
        })
        .collect();
    assert_eq!(events.len(), 16);

    assert!(matches!(
        &events[0],
        BuddyEvent::Status {
            status: BuddyStatus::Search,
            ..
        }
    ));
    assert!(matches!(
        &events[1],
        BuddyEvent::Orav {
            phase: OravPhase::Observe,
            ok: None,
            ..
        }
    ));
    assert!(matches!(
        &events[2],
        BuddyEvent::Orav {
            phase: OravPhase::Observe,
            ok: Some(true),
            ..
        }
    ));
    assert!(matches!(
        &events[3],
        BuddyEvent::Status {
            status: BuddyStatus::Done,
            ..
        }
    ));

    // Successful call
    assert!(matches!(
        &events[4],
        BuddyEvent::Status {
            session,
            status: BuddyStatus::Busy,
            ..
        } if session == "sess-1"
    ));
    assert!(matches!(
        &events[5],
        BuddyEvent::Orav {
            phase: OravPhase::Act,
            ok: None,
            ..
        }
    ));
    assert!(matches!(
        &events[6],
        BuddyEvent::Orav {
            phase: OravPhase::Verify,
            ok: Some(true),
            ..
        }
    ));
    assert!(matches!(
        &events[7],
        BuddyEvent::Status {
            status: BuddyStatus::Done,
            ..
        }
    ));

    // Domain-failed call -> Failed + Verify(ok=false)
    assert!(matches!(
        &events[10],
        BuddyEvent::Orav {
            phase: OravPhase::Verify,
            ok: Some(false),
            ..
        }
    ));
    assert!(matches!(
        &events[11],
        BuddyEvent::Status {
            status: BuddyStatus::Failed,
            ..
        }
    ));

    // Batch call
    assert!(matches!(
        &events[12],
        BuddyEvent::Status {
            session,
            status: BuddyStatus::Busy,
            ..
        } if session == "sess-batch"
    ));
    assert!(matches!(
        &events[15],
        BuddyEvent::Status {
            session,
            status: BuddyStatus::Done,
            ..
        } if session == "sess-batch"
    ));

    server.abort();
}

#[tokio::test]
async fn default_local_call_routes_through_gateway_and_reports_stats_coverage() {
    async fn call(Json(body): Json<Value>) -> Json<Value> {
        Json(json!({"success": true, "request": body}))
    }

    async fn direct_call(
        axum::extract::Path((dcc_type, instance_id)): axum::extract::Path<(String, String)>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        Json(json!({
            "success": true,
            "dcc_type": dcc_type,
            "instance_id": instance_id,
            "request": body
        }))
    }

    async fn stats(Query(query): Query<HashMap<String, String>>) -> Json<Value> {
        Json(json!({"total_calls": 2, "query": query}))
    }

    let app = Router::new()
        .route("/v1/call", post(call))
        .route(
            "/v1/dcc/{dcc_type}/instances/{instance_id}/call",
            post(direct_call),
        )
        .route("/v1/debug/stats", get(stats))
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = tempdir().unwrap();

    // Default local mode: require_gateway = false, auto_gateway_enabled = true.
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        false,
    );

    let result = control
        .call(
            "maya.abc12345.inspect".to_string(),
            None,
            None,
            json!({"detail": true}),
            Some(json!({"agent_context": {"session_id": "task-default"}})),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(result["control_route"], "gateway");
    assert_eq!(result["gateway_stats_recorded"], true);
    assert_eq!(
        result["request"]["meta"]["agent_context"]["session_id"],
        "task-default"
    );

    let direct_result = control
        .call(
            "maya_scene__get_session_info".to_string(),
            Some("maya".to_string()),
            Some("abc12345".to_string()),
            json!({}),
            Some(json!({"agent_context": {"session_id": "task-default"}})),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(direct_result["control_route"], "gateway");
    assert_eq!(direct_result["gateway_stats_recorded"], true);
    assert_eq!(direct_result["dcc_type"], "maya");
    assert_eq!(direct_result["instance_id"], "abc12345");

    let stats = control
        .stats(StatsRequest {
            range: "24h".to_string(),
            session_id: Some("task-default".to_string()),
            ..StatsRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(stats["stats_coverage"]["configured_call_route"], "gateway");
    assert_eq!(stats["stats_coverage"]["configured_route_recorded"], true);

    server.abort();
}

#[tokio::test]
async fn default_local_call_falls_back_to_direct_mcp_only_for_unroutable_gateway_states() {
    async fn gateway_mcp_stub(
        State(mode): State<Arc<Mutex<&'static str>>>,
    ) -> (StatusCode, Json<Value>) {
        match *mode.lock().unwrap() {
            "unknown_slug" => (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {"kind": "unknown-slug", "message": "not indexed"}})),
            ),
            "instance_offline_503" => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": {"kind": "instance-offline", "message": "stale"}})),
            ),
            "instance_offline_410" => (
                StatusCode::GONE,
                Json(
                    json!({"error": {"kind": "instance-offline", "previous_status": "heartbeat-timeout", "message": "exited"}}),
                ),
            ),
            "instance_offline_404" => (
                StatusCode::NOT_FOUND,
                Json(
                    json!({"error": {"kind": "instance-offline", "previous_status": "never-registered", "message": "missing"}}),
                ),
            ),
            "lease_conflict" => (
                StatusCode::CONFLICT,
                Json(json!({"error": {"kind": "instance-leased", "message": "owned by other"}})),
            ),
            _ => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"kind": "bad-request", "message": "invalid args"}})),
            ),
        }
    }

    async fn local_mcp(
        State(calls): State<Arc<AtomicUsize>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        let accept = headers
            .get(header::ACCEPT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
            return StatusCode::NOT_ACCEPTABLE.into_response();
        }
        match body
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "initialize" => Json(json!({
                "jsonrpc": "2.0",
                "id": body.get("id").cloned().unwrap_or(Value::Null),
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": "fixture-local-mcp", "version": "test"}
                }
            }))
            .into_response(),
            "notifications/initialized" => (StatusCode::ACCEPTED, Json(json!({}))).into_response(),
            "tools/call" => {
                calls.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "isError": false,
                        "content": [],
                        "structuredContent": {"ok": true, "via": "local_mcp"}
                    }
                }))
                .into_response()
            }
            _ => (
                StatusCode::OK,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "error": {"code": -32601, "message": "method not found"}
                })),
            )
                .into_response(),
        }
    }

    let mode = Arc::new(Mutex::new("unknown_slug"));
    let gateway_app = Router::new()
        .route("/v1/call", post(gateway_mcp_stub))
        .with_state(mode.clone())
        .layer(middleware::from_fn(echo_request_id));
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    let gateway_server =
        tokio::spawn(async move { axum::serve(gateway_listener, gateway_app).await.unwrap() });

    let local_calls = Arc::new(AtomicUsize::new(0));
    let local_app = Router::new()
        .route("/mcp", post(local_mcp))
        .with_state(local_calls.clone());
    let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local_listener.local_addr().unwrap();
    let local_server =
        tokio::spawn(async move { axum::serve(local_listener, local_app).await.unwrap() });

    let registry = tempdir().unwrap();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
    entry
        .metadata
        .insert("mcp_url".to_string(), format!("http://{local_addr}/mcp"));
    let instance_short = entry.instance_id.simple().to_string()[..8].to_string();
    file_registry.register(entry).unwrap();

    let slug = format!("maya.{instance_short}.maya_scene__get_session_info");
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{gateway_addr}")),
        Some(registry.path().to_path_buf()),
        false,
    );

    // 404 unknown-slug falls back to direct local MCP and discloses gateway_stats_recorded=false.
    let res = control
        .call(
            slug.clone(),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(res["control_route"], "local_mcp_direct");
    assert_eq!(res["gateway_stats_recorded"], false);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);

    // Core v0.22.2 instance-offline status codes (503, 410, 404) all fall back to live local MCP.
    for (offline_mode, expected_calls) in [
        ("instance_offline_503", 2),
        ("instance_offline_410", 3),
        ("instance_offline_404", 4),
    ] {
        *mode.lock().unwrap() = offline_mode;
        let res = control
            .call(
                slug.clone(),
                None,
                None,
                json!({}),
                None,
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(res["control_route"], "local_mcp_direct", "{offline_mode}");
        assert_eq!(res["gateway_stats_recorded"], false, "{offline_mode}");
        assert_eq!(local_calls.load(Ordering::SeqCst), expected_calls);
    }

    // 409 lease conflict must NOT fall back to local MCP.
    *mode.lock().unwrap() = "lease_conflict";
    let err = control
        .call(
            slug.clone(),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("409") || err.to_string().contains("instance-leased"));
    assert_eq!(local_calls.load(Ordering::SeqCst), 4);

    // 400 bad-request must NOT fall back to local MCP.
    *mode.lock().unwrap() = "bad_request";
    let err = control
        .call(
            slug.clone(),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("400") || err.to_string().contains("bad-request"));
    assert_eq!(local_calls.load(Ordering::SeqCst), 4);

    // --require-gateway remains fail-closed even on 404 unknown-slug.
    *mode.lock().unwrap() = "unknown_slug";
    let strict_control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{gateway_addr}")),
        Some(registry.path().to_path_buf()),
        true,
    );
    assert!(
        strict_control
            .call(slug, None, None, json!({}), None, Duration::from_secs(2))
            .await
            .is_err()
    );
    assert_eq!(local_calls.load(Ordering::SeqCst), 4);

    gateway_server.abort();
    local_server.abort();
}

#[tokio::test]
async fn qualified_slug_with_selectors_resolves_target_and_bare_backend_tool() {
    type CapturedCalls = Arc<Mutex<Vec<(String, String, String)>>>;

    async fn direct_call(
        State(captured): State<CapturedCalls>,
        axum::extract::Path((dcc_type, instance_id)): axum::extract::Path<(String, String)>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let backend_tool = body["backend_tool"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        captured.lock().unwrap().push((
            dcc_type.clone(),
            instance_id.clone(),
            backend_tool.clone(),
        ));
        Json(json!({
            "success": true,
            "dcc_type": dcc_type,
            "instance_id": instance_id,
            "backend_tool": backend_tool
        }))
    }

    let captured = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1/dcc/{dcc_type}/instances/{instance_id}/call",
            post(direct_call),
        )
        .with_state(captured.clone())
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let registry = tempdir().unwrap();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    let entry_a = ServiceEntry::new("maya", "127.0.0.1", 0);
    let entry_b = ServiceEntry::new("maya", "127.0.0.1", 0);
    let short_a = entry_a.instance_id.simple().to_string()[..8].to_string();
    let short_b = entry_b.instance_id.simple().to_string()[..8].to_string();
    file_registry.register(entry_a).unwrap();
    file_registry.register(entry_b).unwrap();

    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        false,
    );

    // Qualified slug + --dcc-type maya with two ready Maya instances must resolve from slug and send bare backend_tool.
    let res_a = control
        .call(
            format!("maya.{short_a}.inspect"),
            Some("maya".to_string()),
            None,
            json!({}),
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(res_a["control_route"], "gateway");
    assert_eq!(res_a["backend_tool"], "inspect");

    // Qualified slug + explicit --dcc-type + --instance-id must also send bare backend_tool.
    let res_b = control
        .call(
            format!("maya.{short_b}.inspect"),
            Some("maya".to_string()),
            Some(short_b.clone()),
            json!({}),
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(res_b["control_route"], "gateway");
    assert_eq!(res_b["backend_tool"], "inspect");

    // Unqualified tool + --dcc-type maya with two ready Maya instances must report ambiguity rather than "requires both".
    let err = control
        .call(
            "inspect".to_string(),
            Some("maya".to_string()),
            None,
            json!({}),
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("ambiguous"),
        "expected ambiguity error, got: {err}"
    );

    let calls = captured.lock().unwrap();
    assert_eq!(
        calls.as_slice(),
        &[
            ("maya".to_string(), short_a, "inspect".to_string()),
            ("maya".to_string(), short_b, "inspect".to_string()),
        ]
    );

    server.abort();
}

#[tokio::test]
async fn local_fallback_failure_preserves_actionable_local_error_with_gateway_context() {
    async fn gateway_unknown_slug() -> (StatusCode, Json<Value>) {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"kind": "unknown-slug", "message": "not indexed"}})),
        )
    }

    let app = Router::new()
        .route("/v1/call", post(gateway_unknown_slug))
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let registry = tempdir().unwrap();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
    entry.lease_owner = Some("other-workflow".to_string());
    entry.lease_expires_at = Some(std::time::SystemTime::now() + Duration::from_secs(60));
    let short_id = entry.instance_id.simple().to_string()[..8].to_string();
    file_registry.register(entry).unwrap();

    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{addr}")),
        Some(registry.path().to_path_buf()),
        false,
    );

    let err = control
        .call(
            format!("maya.{short_id}.maya_scene__get_session_info"),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
    let top_message = err.to_string();
    let full_chain = format!("{err:#}");
    assert!(
        top_message.contains("instance-leased"),
        "expected actionable local lease error, got: {top_message}"
    );
    assert!(
        full_chain.contains("unknown-slug") && full_chain.contains("404"),
        "expected gateway error retained as context, got: {full_chain}"
    );

    server.abort();
}

#[tokio::test]
async fn call_and_wait_preserves_direct_local_disclosure_when_polling_recovers_via_gateway() {
    async fn gateway_call(
        State(phase): State<Arc<AtomicUsize>>,
        Json(body): Json<Value>,
    ) -> Response {
        let slug = body["tool_slug"].as_str().unwrap_or_default();
        if slug.ends_with(".jobs_get_status") {
            return Json(json!({
                "structuredContent": {
                    "job_id": "job-wait-fallback-1",
                    "status": "completed",
                    "result": {"success": true, "via": "gateway_poll"}
                }
            }))
            .into_response();
        }
        phase.fetch_add(1, Ordering::SeqCst);
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"kind": "instance-offline", "message": "gateway cold"}})),
        )
            .into_response()
    }

    async fn local_mcp(headers: HeaderMap, Json(body): Json<Value>) -> Response {
        let accept = headers
            .get(header::ACCEPT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
            return StatusCode::NOT_ACCEPTABLE.into_response();
        }
        match body
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "initialize" => Json(json!({
                "jsonrpc": "2.0",
                "id": body.get("id").cloned().unwrap_or(Value::Null),
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": "fixture-local-mcp", "version": "test"}
                }
            }))
            .into_response(),
            "notifications/initialized" => (StatusCode::ACCEPTED, Json(json!({}))).into_response(),
            "tools/call" => Json(json!({
                "jsonrpc": "2.0",
                "id": body.get("id").cloned().unwrap_or(Value::Null),
                "result": {
                    "isError": false,
                    "content": [],
                    "structuredContent": {
                        "job_id": "job-wait-fallback-1",
                        "status": "pending"
                    }
                }
            }))
            .into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    let gateway_launches = Arc::new(AtomicUsize::new(0));
    let gateway_app = Router::new()
        .route("/v1/call", post(gateway_call))
        .with_state(gateway_launches.clone())
        .layer(middleware::from_fn(echo_request_id));
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    let gateway_server = tokio::spawn(async move {
        axum::serve(gateway_listener, gateway_app).await.unwrap();
    });

    let local_app = Router::new().route("/mcp", post(local_mcp));
    let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local_listener.local_addr().unwrap();
    let local_server = tokio::spawn(async move {
        axum::serve(local_listener, local_app).await.unwrap();
    });

    let registry = tempdir().unwrap();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
    entry
        .metadata
        .insert("mcp_url".to_string(), format!("http://{local_addr}/mcp"));
    let short_id = entry.instance_id.simple().to_string()[..8].to_string();
    file_registry.register(entry).unwrap();

    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{gateway_addr}")),
        Some(registry.path().to_path_buf()),
        false,
    );

    let result = control
        .call_and_wait(
            format!("maya.{short_id}.flipbook"),
            None,
            None,
            json!({}),
            None,
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert_eq!(gateway_launches.load(Ordering::SeqCst), 1);
    assert_eq!(result["control_route"], "local_mcp_direct");
    assert_eq!(result["gateway_stats_recorded"], false);
    assert_eq!(result["structuredContent"]["status"], "completed");

    gateway_server.abort();
    local_server.abort();
}

#[tokio::test]
async fn gateway_describe_error_includes_working_slug_example() {
    async fn describe_400() -> (StatusCode, Json<Value>) {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "kind": "bad-request",
                "message": "invalid tool slug 'python.test-echo.echo_sphere' - expected '<dcc>.<skill>.<action>' or bare action name"
            })),
        )
    }

    let app = Router::new().route("/v1/describe", post(describe_400));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let control = DccControlPlane::new(
        GatewayTarget::Remote {
            name: "pcA".to_string(),
            endpoint: Endpoint::new(format!("http://{addr}")),
        },
        Endpoint::new(format!("http://{addr}")),
        None,
        false,
    );

    let err = control
        .describe("python.test-echo.echo_sphere".to_string())
        .await
        .unwrap_err();
    let message = format!("{err:#}");
    assert!(
        !message.contains("<dcc>.<skill>.<action>"),
        "gateway describe error must not echo misleading <dcc>.<skill>.<action>: {message}"
    );
    assert!(
        message.contains("python.<instance-short-id>.test_echo__echo_sphere"),
        "gateway describe error must include working slug example: {message}"
    );

    server.abort();
}

#[tokio::test]
async fn gateway_describe_preserves_non_slug_400_and_404_errors() {
    async fn describe_404() -> (StatusCode, Json<Value>) {
        (
            StatusCode::NOT_FOUND,
            Json(json!({
                "kind": "instance-not-found",
                "message": "instance 'maya-1' is not registered"
            })),
        )
    }

    let app = Router::new().route("/v1/describe", post(describe_404));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let control = DccControlPlane::new(
        GatewayTarget::Remote {
            name: "pcA".to_string(),
            endpoint: Endpoint::new(format!("http://{addr}")),
        },
        Endpoint::new(format!("http://{addr}")),
        None,
        false,
    );

    let err = control
        .describe("maya.abcd1234.modeling__create_cube".to_string())
        .await
        .unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("instance-not-found")
            && message.contains("instance 'maya-1' is not registered"),
        "non-slug 404 must preserve server kind and message: {message}"
    );
    assert!(
        !message.contains("Run `dccmcp search` to copy a valid slug"),
        "non-slug 404 must not be rewritten into slug guidance: {message}"
    );

    server.abort();
}

#[tokio::test]
async fn local_search_gateway_fallback_rejects_gateway_only_flags() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn gateway_search(
        axum::extract::State(calls): axum::extract::State<std::sync::Arc<AtomicUsize>>,
    ) -> Json<Value> {
        calls.fetch_add(1, Ordering::SeqCst);
        Json(json!({"total": 1, "hits": [{"slug": "maya.abc.ping"}]}))
    }

    let gateway_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/v1/search", post(gateway_search))
        .with_state(gateway_calls.clone())
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let gateway_server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let registry = tempdir().unwrap();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
    entry
        .metadata
        .insert("dcc_mcp_role".to_string(), "per-dcc-sidecar".to_string());
    entry
        .metadata
        .insert("dispatch_status".to_string(), "ready".to_string());
    entry
        .metadata
        .insert("mcp_url".to_string(), "http://127.0.0.1:1/mcp".to_string());
    file_registry.register(entry).unwrap();

    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{gateway_addr}")),
        Some(registry.path().to_path_buf()),
        false,
    );

    for gateway_only in [Some(true), Some(false)] {
        let err = control
            .search(SearchRequest {
                query: None,
                dcc_type: Some("maya".into()),
                instance_id: None,
                limit: Some(5),
                gateway_only,
            })
            .await
            .expect_err("gateway_only must not fall back to gateway");
        assert!(
            format!("{err:#}").contains("dispatch-only sidecar"),
            "unexpected error: {err:#}"
        );
    }
    assert_eq!(gateway_calls.load(Ordering::SeqCst), 0);
    gateway_server.abort();
}

#[tokio::test]
async fn local_search_gateway_fallback_emits_buddy_success_after_recovery() {
    use agent_buddy_protocol::{BuddyEvent, BuddyStatus, OravPhase};

    async fn gateway_search() -> Json<Value> {
        Json(json!({"total": 1, "hits": [{"slug": "maya.abc.ping"}]}))
    }

    let app = Router::new()
        .route("/v1/search", post(gateway_search))
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let gateway_server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let registry = tempdir().unwrap();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
    entry
        .metadata
        .insert("dcc_mcp_role".to_string(), "per-dcc-sidecar".to_string());
    entry
        .metadata
        .insert("dispatch_status".to_string(), "ready".to_string());
    entry
        .metadata
        .insert("mcp_url".to_string(), "http://127.0.0.1:1/mcp".to_string());
    file_registry.register(entry).unwrap();

    let (buddy, frames) = buddy::test_support::recording_client();
    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{gateway_addr}")),
        Some(registry.path().to_path_buf()),
        false,
    )
    .with_buddy_client(buddy);

    let result = control
        .search(SearchRequest {
            query: None,
            dcc_type: Some("maya".into()),
            instance_id: None,
            limit: Some(5),
            gateway_only: None,
        })
        .await
        .expect("gateway fallback should succeed");
    assert_eq!(result["total"], 1);

    let events = buddy::test_support::decode_events(&frames, 4);
    assert_eq!(events.len(), 4);
    assert!(matches!(
        &events[0],
        BuddyEvent::Status {
            status: BuddyStatus::Search,
            ..
        }
    ));
    assert!(matches!(
        &events[1],
        BuddyEvent::Orav {
            phase: OravPhase::Observe,
            ..
        }
    ));
    assert!(matches!(
        &events[2],
        BuddyEvent::Orav {
            phase: OravPhase::Observe,
            ok: Some(true),
            ..
        }
    ));
    assert!(matches!(
        &events[3],
        BuddyEvent::Status {
            status: BuddyStatus::Done,
            ..
        }
    ));

    gateway_server.abort();
}

/// When a dispatch-only sidecar's direct discovery fails and the gateway
/// retry also fails, the error must retain the gateway's status/message
/// instead of reporting only the dispatch-only hint.
#[tokio::test]
async fn local_search_failed_gateway_recovery_retains_gateway_error() {
    async fn gateway_search() -> (StatusCode, Json<Value>) {
        (
            StatusCode::NOT_FOUND,
            Json(json!({
                "kind": "instance-not-found",
                "message": "gateway instance is gone"
            })),
        )
    }

    let app = Router::new()
        .route("/v1/search", post(gateway_search))
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let gateway_server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let registry = tempdir().unwrap();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
    entry
        .metadata
        .insert("dcc_mcp_role".to_string(), "per-dcc-sidecar".to_string());
    entry
        .metadata
        .insert("dispatch_status".to_string(), "ready".to_string());
    entry
        .metadata
        .insert("mcp_url".to_string(), "http://127.0.0.1:1/mcp".to_string());
    file_registry.register(entry).unwrap();

    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{gateway_addr}")),
        Some(registry.path().to_path_buf()),
        false, // require_gateway: false so the direct-local path runs first
    );

    let err = control
        .search(SearchRequest {
            query: Some("scene".into()),
            dcc_type: Some("maya".into()),
            instance_id: None,
            limit: Some(5),
            gateway_only: None,
        })
        .await
        .expect_err("both direct discovery and gateway recovery fail");
    let message = format!("{err:#}");
    assert!(
        message.contains("dispatch-only sidecar"),
        "local dispatch-only hint should be retained: {message}"
    );
    assert!(
        message.contains("gateway fallback also failed")
            && message.contains("gateway instance is gone"),
        "gateway error status/message must be retained: {message}"
    );

    gateway_server.abort();
}

/// A dispatch-only sidecar must not be probed on its dispatch endpoint: the
/// host RPC failure returns -32000 (not a discovery-unsupported -32601), so a
/// probe would silently skip the enabled gateway retry. The control plane
/// must classify the typed missing-discovery error and retry via the gateway.
#[tokio::test]
async fn local_search_dispatch_only_sidecar_retries_via_gateway_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn gateway_search(
        axum::extract::State(calls): axum::extract::State<std::sync::Arc<AtomicUsize>>,
    ) -> Json<Value> {
        calls.fetch_add(1, Ordering::SeqCst);
        Json(json!({"total": 1, "hits": [{"slug": "maya.abc.ping"}]}))
    }

    let gateway_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/v1/search", post(gateway_search))
        .with_state(gateway_calls.clone())
        .layer(middleware::from_fn(echo_request_id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let gateway_server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let registry = tempdir().unwrap();
    let file_registry = FileRegistry::new(registry.path()).unwrap();
    let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
    entry
        .metadata
        .insert("dcc_mcp_role".to_string(), "per-dcc-sidecar".to_string());
    entry
        .metadata
        .insert("dispatch_status".to_string(), "ready".to_string());
    // No discovery_mcp_url: direct discovery is unsupported, so the search
    // must fail with a typed error before touching this dispatch endpoint.
    entry
        .metadata
        .insert("mcp_url".to_string(), "http://127.0.0.1:1/mcp".to_string());
    file_registry.register(entry).unwrap();

    let control = DccControlPlane::new(
        GatewayTarget::Local,
        Endpoint::new(format!("http://{gateway_addr}")),
        Some(registry.path().to_path_buf()),
        false,
    );

    let result = control
        .search(SearchRequest {
            query: Some("scene".into()),
            dcc_type: Some("maya".into()),
            instance_id: None,
            limit: Some(5),
            gateway_only: None,
        })
        .await
        .expect("gateway retry must recover dispatch-only sidecar");
    assert_eq!(result["total"], 1);
    assert_eq!(
        gateway_calls.load(Ordering::SeqCst),
        1,
        "gateway retry must be triggered exactly once"
    );

    gateway_server.abort();
}
