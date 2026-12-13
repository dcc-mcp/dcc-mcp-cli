//! Task-scoped attribution metadata for single and batched gateway calls.

use anyhow::Context;
use serde_json::{Value, json};

pub(crate) fn attach_agent_session_id(
    meta: Option<Value>,
    session_id: Option<&str>,
) -> anyhow::Result<Option<Value>> {
    let explicit_session = session_id;
    let existing = meta
        .as_ref()
        .and_then(|m| m.pointer("/agent_context/session_id"))
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_str()
                .context("call metadata agent_context.session_id must be a string")
        })
        .transpose()?;
    let session_id = explicit_session.or(existing);
    let Some(session_id) = session_id else {
        return Ok(meta);
    };
    let session_id = session_id.trim().to_owned();
    if session_id.is_empty() {
        anyhow::bail!("--agent-session-id must not be empty");
    }
    if explicit_session.is_some() && existing.is_some_and(|v| v.trim() != session_id) {
        anyhow::bail!("--agent-session-id conflicts with --meta-json agent_context.session_id");
    }
    let mut meta = meta.unwrap_or_else(|| json!({}));
    let object = meta
        .as_object_mut()
        .context("call metadata must be a JSON object")?;
    let agent_context = object
        .entry("agent_context".to_string())
        .or_insert_with(|| json!({}));
    let agent_context = agent_context
        .as_object_mut()
        .context("call metadata agent_context must be a JSON object")?;
    agent_context.insert("session_id".to_string(), json!(session_id));
    for (field, key) in [
        ("parent_session_id", "DCC_MCP_AGENT_PARENT_SESSION_ID"),
        ("role", "DCC_MCP_AGENT_ROLE"),
        ("label", "DCC_MCP_AGENT_LABEL"),
    ] {
        if !agent_context.contains_key(field)
            && let Ok(value) = std::env::var(key)
        {
            agent_context.insert(field.into(), json!(value));
        }
    }
    for field in ["session_id", "parent_session_id", "label"] {
        if let Some(value) = agent_context.get_mut(field).filter(|v| !v.is_null()) {
            let text = value
                .as_str()
                .context("agent context field must be a string")?
                .trim();
            anyhow::ensure!(
                !text.is_empty() && text.len() <= 128 && !text.chars().any(char::is_control),
                "invalid agent_context.{field}"
            );
            *value = json!(text);
        }
    }
    anyhow::ensure!(
        agent_context.get("parent_session_id") != agent_context.get("session_id"),
        "agent context cannot parent itself"
    );
    if let Some(role) = agent_context.get("role").filter(|v| !v.is_null()) {
        serde_json::from_value::<agent_buddy_protocol::BuddyRole>(role.clone())
            .context("invalid agent_context.role")?;
    }
    Ok(Some(meta))
}

/// Return the first step's complete metadata only when its normalized actor
/// identity matches every step. Per-call trace and reasoning fields may vary.
pub(crate) fn batch_actor_meta(body: &Value) -> Option<&Value> {
    fn identity(ctx: &Value) -> Option<(&str, Option<&str>, &str, &str)> {
        let text = |key| {
            ctx.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let session = text("session_id")?;
        Some((
            session,
            text("parent_session_id"),
            text("role").unwrap_or("lead"),
            text("label").unwrap_or(session),
        ))
    }
    let calls = body.get("calls")?.as_array()?;
    let first = calls.first()?.get("meta")?;
    let actor = identity(first.get("agent_context")?)?;
    calls
        .iter()
        .all(|c| c.pointer("/meta/agent_context").and_then(identity) == Some(actor))
        .then_some(first)
}

pub(crate) fn attach_batch_agent_session_id(
    request: &mut Value,
    session_id: Option<&str>,
) -> anyhow::Result<()> {
    let calls = request
        .get_mut("calls")
        .and_then(Value::as_array_mut)
        .context("batch request must contain a calls array")?;
    for call in calls {
        let object = call
            .as_object_mut()
            .context("each batch call must be a JSON object")?;
        let meta = object.remove("meta").filter(|value| !value.is_null());
        if let Some(meta) = attach_agent_session_id(meta, session_id)? {
            object.insert("meta".to_string(), meta);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_metadata_id_errors_before_dispatch() {
        assert!(
            attach_agent_session_id(Some(json!({"agent_context":{"session_id":42}})), None)
                .is_err()
        );
        for meta in [json!({}), json!({"agent_context":{"session_id":null}})] {
            assert_eq!(
                attach_agent_session_id(Some(meta.clone()), None).unwrap(),
                Some(meta)
            );
        }
    }

    #[test]
    fn batch_compares_actor_fields_only() {
        let mut batch = json!({"calls":[
            {"meta":{"agent_context":{"session_id":"s","reasoning_summary":"first"}}},
            {"meta":{"agent_context":{"session_id":"s", "role":"lead","label":"s","trace":"second"}}}
        ]});
        assert_eq!(batch_actor_meta(&batch), batch.pointer("/calls/0/meta"));
        batch["calls"][1]["meta"]["agent_context"]["role"] = json!("model");
        assert_eq!(batch_actor_meta(&batch), None);
    }

    #[test]
    fn agent_session_id_merges_with_lease_metadata_and_rejects_conflicts() {
        let meta =
            attach_agent_session_id(Some(json!({"lease_owner": "workflow-42"})), Some("task-42"))
                .unwrap()
                .unwrap();
        assert_eq!(meta["lease_owner"], "workflow-42");
        assert_eq!(meta["agent_context"]["session_id"], "task-42");

        let error = attach_agent_session_id(
            Some(json!({"agent_context": {"session_id": "other-task"}})),
            Some("task-42"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("conflicts"));

        let error = attach_agent_session_id(None, Some("   ")).unwrap_err();
        assert!(error.to_string().contains("must not be empty"));
    }

    #[test]
    fn agent_session_id_is_injected_into_every_batch_call() {
        let mut request = json!({
            "calls": [
                {"tool_slug": "maya.a.first", "arguments": {}},
                {"tool_slug": "maya.a.null-meta", "arguments": {}, "meta": null},
                {
                    "tool_slug": "maya.a.second",
                    "arguments": {},
                    "meta": {"lease_owner": "workflow-42"}
                }
            ]
        });

        attach_batch_agent_session_id(&mut request, Some("task-42")).unwrap();

        assert_eq!(
            request["calls"][0]["meta"]["agent_context"]["session_id"],
            "task-42"
        );
        assert_eq!(
            request["calls"][1]["meta"]["agent_context"]["session_id"],
            "task-42"
        );
        assert_eq!(request["calls"][2]["meta"]["lease_owner"], "workflow-42");
        assert_eq!(
            request["calls"][2]["meta"]["agent_context"]["session_id"],
            "task-42"
        );
    }
}
