//! Task-scoped attribution metadata for single and batched gateway calls.

use anyhow::Context;
use serde_json::{Value, json};

pub(crate) fn attach_agent_session_id(
    meta: Option<Value>,
    session_id: Option<&str>,
) -> anyhow::Result<Option<Value>> {
    let explicit_session = session_id;
    let session_id = explicit_session.or_else(|| {
        meta.as_ref()?
            .pointer("/agent_context/session_id")?
            .as_str()
    });
    let Some(session_id) = session_id else {
        return Ok(meta);
    };
    let session_id = session_id.trim().to_owned();
    if session_id.is_empty() {
        anyhow::bail!("--agent-session-id must not be empty");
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
    if explicit_session.is_some()
        && let Some(existing) = agent_context.get("session_id")
    {
        let existing = existing
            .as_str()
            .context("call metadata agent_context.session_id must be a string")?;
        if existing != session_id {
            anyhow::bail!("--agent-session-id conflicts with --meta-json agent_context.session_id");
        }
    }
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
