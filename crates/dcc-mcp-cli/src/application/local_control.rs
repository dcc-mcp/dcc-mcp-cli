//! Local FileRegistry + direct MCP control path for `dccmcp`.
//!
//! Remote profiles use the gateway REST surface. The built-in `local` profile
//! resolves live instances from the shared FileRegistry, then talks to the
//! selected DCC instance's MCP HTTP endpoint directly.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use dcc_mcp_client::McpHttpClient;
use dcc_mcp_jsonrpc::{CallToolResult, ToolContent};
use dcc_mcp_transport::discovery::types::ServiceEntry;
use serde_json::{Value, json};

use agent_buddy_client::BuddyClient;

use crate::application::{buddy, local_instance};
use crate::domain::rest::{
    Endpoint, ReloadSkillsRequest, SearchRequest, StopInstanceRequest, WaitReadyRequest,
};
use crate::infra::http::{HttpError, HttpGateway};

const DEFAULT_REQUIRED_READINESS_FIELDS: &[&str] =
    &["process", "dcc", "skill_catalog", "dispatcher"];

#[derive(Debug, thiserror::Error)]
enum LocalDiscoveryError {
    #[error(
        "local {dcc_type} instance {instance_short} is a dispatch-only sidecar without discovery_mcp_url; {operation} requires the gateway (pass --require-gateway or set DCC_MCP_CLI_REQUIRE_GATEWAY=true)"
    )]
    MissingDiscoveryEndpoint {
        dcc_type: String,
        instance_short: String,
        operation: String,
    },
    #[error(
        "local {dcc_type} instance {instance_short} does not support direct discovery ({detail})"
    )]
    MethodNotFound {
        dcc_type: String,
        instance_short: String,
        detail: String,
    },
    #[error("searching local {dcc_type} instance {instance_short} failed: {detail}")]
    ToolCallError {
        dcc_type: String,
        instance_short: String,
        detail: String,
    },
}

pub(crate) fn is_direct_discovery_unsupported(err: &anyhow::Error) -> bool {
    if err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<LocalDiscoveryError>(),
            Some(
                LocalDiscoveryError::MissingDiscoveryEndpoint { .. }
                    | LocalDiscoveryError::MethodNotFound { .. }
            )
        )
    }) {
        return true;
    }
    err.chain().any(|cause| {
        cause
            .downcast_ref::<dcc_mcp_client::McpClientError>()
            .is_some_and(|mcp_err| match mcp_err {
                dcc_mcp_client::McpClientError::JsonRpc { code: -32601, .. } => true,
                // A sidecar dispatch endpoint forwards `tools/call` to its
                // host. Core reports host unavailability as -32000 with a
                // `data.kind` (host-died, transport-error, timeout,
                // cancelled, backend-error), not -32601. That is still a
                // discovery-unavailable signal: the gateway fallback must
                // run instead of surfacing a raw host-RPC error. Restrict
                // this to Core's host-RPC envelope so unrelated -32000
                // application errors are not silently retried.
                dcc_mcp_client::McpClientError::JsonRpc {
                    code: -32000,
                    data: Some(data),
                    ..
                } => data
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| {
                        matches!(
                            kind,
                            "host-died"
                                | "transport-error"
                                | "timeout"
                                | "cancelled"
                                | "backend-error"
                        )
                    }),
                _ => false,
            })
    })
}

pub async fn search_local(registry_dir: PathBuf, request: SearchRequest) -> anyhow::Result<Value> {
    search_local_with_buddy(registry_dir, request, &buddy::global_client()).await
}

pub(crate) async fn search_local_with_buddy(
    registry_dir: PathBuf,
    request: SearchRequest,
    buddy: &BuddyClient,
) -> anyhow::Result<Value> {
    let buddy_connected = buddy.is_connected();
    let buddy_dcc_type = buddy_connected.then(|| request.dcc_type.clone()).flatten();
    if buddy_connected {
        buddy::emit_search_begin(buddy, buddy_dcc_type.as_deref(), request.query.as_deref());
    }
    let result = search_local_inner(registry_dir, request).await;
    if buddy_connected {
        match &result {
            Ok(_) => buddy::emit_search_end(buddy, buddy_dcc_type.as_deref(), true, None),
            Err(err) => buddy::emit_search_end(
                buddy,
                buddy_dcc_type.as_deref(),
                false,
                Some(&err.to_string()),
            ),
        }
    }
    result
}

pub(crate) async fn search_local_inner(
    registry_dir: PathBuf,
    request: SearchRequest,
) -> anyhow::Result<Value> {
    let entries = local_instance::select_routable_entries(
        &registry_dir,
        request.dcc_type.as_deref(),
        request.instance_id.as_deref(),
    )?;
    let mut hits = Vec::new();
    let limit = request.limit.unwrap_or(25).clamp(1, 100);
    let query = request
        .query
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let mut catalog_scan_truncated = false;
    for entry in &entries {
        let payload = if let Some(query) = query.as_deref() {
            search_entry_with_query(entry, query, limit).await?
        } else {
            let discovery_url = require_discovery_mcp_url(entry, "listing tools")?;
            let tools = list_mcp_tools(&discovery_url).await.with_context(|| {
                format!(
                    "listing local {} instance {} tools",
                    entry.dcc_type,
                    local_instance::instance_short(entry)
                )
            })?;
            json!({ "tools": tools })
        };
        catalog_scan_truncated |= payload
            .get("catalog_scan_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        extend_tool_hits(&mut hits, entry, &payload);
        extend_skill_hits(&mut hits, entry, &payload);
        if hits.len() >= limit {
            hits.truncate(limit);
            break;
        }
    }

    Ok(json!({
        "total": hits.len(),
        "hits": hits,
        "source": "local_mcp",
        "registry_dir": registry_dir,
        "query": request.query,
        // A bounded catalog scan stopped with unread pages: results may be
        // incomplete. Callers must not treat an empty hit list as complete.
        "truncated": catalog_scan_truncated,
    }))
}

/// Core truncates `search_tools` candidates to the requested page before
/// returning. Query the full supported page so DCC compatibility can be
/// applied client-side before the CLI's own (possibly smaller) limit.
const CANDIDATE_QUERY_LIMIT: usize = 100;

/// A failed tool call can flag `isError` on the MCP envelope or inside the
/// JSON text payload. Both must be recognized so an error never merges as a
/// successful (empty) candidate page.
fn tool_result_is_error(result: &Value) -> bool {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    call_result_payload(result).and_then(|payload| payload.get("isError").and_then(Value::as_bool))
        == Some(true)
}

/// Convert a skill summary (`search_skills` or `list_skills` hit) into the
/// `skill_candidate` wire shape used by `search_tools`, so every discovery
/// surface can be unioned by skill name. The two surfaces use different field
/// names for the description and tool count; accept both.
fn skill_search_hit_to_candidate(skill: &Value) -> Value {
    let name = skill
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let description = skill
        .get("description")
        .or_else(|| skill.get("summary"))
        .cloned()
        .unwrap_or(Value::Null);
    let tool_count = skill
        .get("tools")
        .or_else(|| skill.get("tool_count"))
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "kind": "skill_candidate",
        "skill_name": name,
        "description": description,
        "dcc": skill.get("dcc").cloned().unwrap_or(Value::Null),
        "tags": skill.get("tags").cloned().unwrap_or_else(|| json!([])),
        "tool_count": tool_count,
        "loaded": skill.get("loaded").cloned().unwrap_or(Value::Bool(false)),
        "matching_tools": [],
        "requires_load_skill": true,
        "load_hint": {"tool": "load_skill", "arguments": {"skill_name": name}},
    })
}

/// Whether a skill summary is relevant to the query. Used only for the
/// uncapped `list_skills` recall net, which returns the whole catalog without
/// ranking, so relevance must be applied locally before unioning candidates.
fn skill_summary_matches_query(skill: &Value, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return false;
    }
    let q_norm = q.replace(['-', '_'], " ");
    let words: Vec<&str> = q_norm
        .split_whitespace()
        .filter(|word| word.len() >= 2)
        .collect();
    let name = skill
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let description = skill
        .get("description")
        .or_else(|| skill.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let hint = skill
        .get("search_hint")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let tags = skill
        .get("tags")
        .and_then(Value::as_array)
        .map(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let haystack = format!("{name} {description} {hint} {tags}").to_ascii_lowercase();
    let haystack_norm = haystack.replace(['-', '_'], " ");
    if words.len() >= 2 {
        words
            .iter()
            .all(|word| haystack.contains(word) || haystack_norm.contains(word))
    } else {
        haystack.contains(&q) || haystack_norm.contains(q_norm.trim())
    }
}

/// Gather unloaded skill candidates from every shard that can be compatible
/// with the selected DCC.
///
/// `search_tools(dcc)` scans only the exact-DCC shard, so `any` and empty-DCC
/// skills are invisible there. Core normalizes `dcc=""` back to an unscoped
/// search, so a separate empty-shard query is useless — its result is just the
/// same name-sorted page that has already capped at `CANDIDATE_QUERY_LIMIT`.
/// `search_skills` instead ranks by relevance and takes no DCC shard, so an
/// empty-DCC skill ranked past the cap of the unscoped `search_tools` page is
/// still recovered. Union every source by skill name before the local budget.
///
/// Called only on the success path: a scoped lookup failure is fatal there,
/// but must not block `tools/list` recovery when the primary call failed.
async fn merge_candidates_for_dcc(
    target_url: &str,
    query: &str,
    dcc_type: &str,
    budget: usize,
    payload: &mut Value,
) -> anyhow::Result<bool> {
    // Whether the bounded `list_skills` recall scan stopped with pages left.
    let mut catalog_scan_truncated = false;
    // `any` covers universally compatible skills; empty DCC is handled by the
    // relevance-ranked `search_skills` call below.
    for dcc in [dcc_type, "any"] {
        let result = mcp_call_tool(
            target_url,
            "search_tools",
            json!({ "query": query, "dcc": dcc, "limit": CANDIDATE_QUERY_LIMIT }),
            None,
        )
        .await
        .with_context(|| format!("searching {dcc:?} skill candidates"))?;
        if tool_result_is_error(&result) {
            anyhow::bail!(
                "searching {dcc:?} skill candidates failed: {}",
                call_result_payload(&result).unwrap_or(result)
            );
        }
        let candidates = call_result_payload(&result).unwrap_or(result);
        merge_skill_candidates(payload, &candidates);
    }

    // Relevance-ranked skill search has no DCC shard assumption, so it
    // surfaces empty-DCC skills that the name-sorted tool pages cap out.
    // This is a best-effort recall supplement: an older or minimal server may
    // not expose `search_skills`, and the primary `search_tools` page still
    // supplies the authoritative results. Never fail the whole search here.
    if let Ok(result) = mcp_call_tool(
        target_url,
        "search_skills",
        json!({ "query": query, "limit": CANDIDATE_QUERY_LIMIT }),
        None,
    )
    .await
        && !tool_result_is_error(&result)
    {
        let skill_payload = call_result_payload(&result).unwrap_or(result);
        if let Some(unloaded) = skill_payload.get("skills").and_then(Value::as_array) {
            let converted: Vec<Value> = unloaded
                .iter()
                .filter(|skill| skill.get("loaded").and_then(Value::as_bool) != Some(true))
                .map(skill_search_hit_to_candidate)
                .collect();
            merge_skill_candidates(payload, &json!({ "skill_candidates": converted }));
        }
    }

    // Both `search_skills` and unscoped `search_tools` cap at 100 results
    // before the CLI can apply DCC compatibility. If a compatible skill is
    // ranked past both caps, neither page surfaces it. `list_skills` returns
    // the catalog in name order (no relevance ranking), so use it as a
    // last-resort recall net with local relevance filtering. Pinned Core caps
    // each page at 50 and returns `next_offset`; follow it until exhausted or
    // a bounded number of pages has been scanned. Request the fields the local
    // relevance filter reads explicitly: the compact default omits `tags`
    // and `search_hint` and clips `summary`. Best-effort like `search_skills`:
    // a server that does not expose it keeps the results gathered so far.
    const LIST_SKILLS_PAGE_LIMIT: u64 = 50;
    const LIST_SKILLS_MAX_PAGES: usize = 20;
    let list_fields = json!([
        "name",
        "dcc",
        "loaded",
        "description",
        "tags",
        "search_hint",
        "tool_count"
    ]);
    let mut offset: u64 = 0;
    let mut pages_read = 0usize;
    while pages_read < LIST_SKILLS_MAX_PAGES {
        let result = match mcp_call_tool(
            target_url,
            "list_skills",
            json!({
                "limit": LIST_SKILLS_PAGE_LIMIT,
                "offset": offset,
                "fields": list_fields,
            }),
            None,
        )
        .await
        {
            Ok(result) if !tool_result_is_error(&result) => result,
            // `offset > 0` means a known next page was requested and failed:
            // the scan is incomplete, not empty. The first call stays
            // best-effort so servers without `list_skills` are unaffected.
            _ => {
                if pages_read > 0 {
                    catalog_scan_truncated = true;
                }
                break;
            }
        };
        pages_read += 1;
        let skill_payload = call_result_payload(&result).unwrap_or(result);
        if let Some(skills) = skill_payload.get("skills").and_then(Value::as_array) {
            let converted: Vec<Value> = skills
                .iter()
                .filter(|skill| skill.get("loaded").and_then(Value::as_bool) != Some(true))
                .filter(|skill| skill_summary_matches_query(skill, query))
                .map(skill_search_hit_to_candidate)
                .collect();
            merge_skill_candidates(payload, &json!({ "skill_candidates": converted }));
        }
        // Later `list_skills` pages only append candidates. Once the
        // compatible, query-matching prefix already fills every slot the
        // caller can return, further sequential pages cannot change the
        // result, so stop the bounded scan early. `converted` holds only
        // query-matching rows; `dcc_compatible` applies the shard filter.
        let compatible_prefix = payload
            .get("skill_candidates")
            .and_then(Value::as_array)
            .map_or(0, |skills| {
                skills
                    .iter()
                    .filter(|skill| dcc_compatible(skill, dcc_type))
                    .count()
            });
        if compatible_prefix >= budget {
            break;
        }
        match skill_payload.get("next_offset").and_then(Value::as_u64) {
            Some(next) if next > offset => {
                offset = next;
                if pages_read == LIST_SKILLS_MAX_PAGES {
                    // The catalog still has rows we did not scan; surface
                    // this instead of silently returning an empty result.
                    catalog_scan_truncated = true;
                }
            }
            _ => break,
        }
    }
    Ok(catalog_scan_truncated)
}

const CORE_META_TOOLS: &[&str] = &[
    "list_roots",
    "list_skills",
    "get_skill_info",
    "load_skill",
    "unload_skill",
    "search_skills",
    "search_tools",
    "activate_tool_group",
    "deactivate_tool_group",
    "list_tool_groups",
    "register_tool",
    "deregister_tool",
    "list_dynamic_tools",
];

async fn search_entry_with_query(
    entry: &ServiceEntry,
    query: &str,
    limit: usize,
) -> anyhow::Result<Value> {
    // A dispatch-only sidecar without a discovery URL cannot serve discovery
    // calls: its dispatch endpoint forwards `tools/call` to the host and may
    // return -32000 on host RPC failure, which is not a discovery-unsupported
    // signal. Return the typed error up front so the control plane can retry
    // via the gateway; probing the dispatch endpoint would silently skip it.
    if local_instance::is_sidecar(entry) && local_instance::discovery_mcp_url(entry).is_none() {
        return Err(require_discovery_mcp_url(entry, "searching tools").unwrap_err());
    }
    let target_url =
        local_instance::discovery_mcp_url(entry).unwrap_or_else(|| local_instance::mcp_url(entry));
    // Loaded tools must keep Core's full matching semantics (name, description,
    // category, tags, schema properties and loaded-skill hints). Core applies
    // its `dcc` filter to `list_actions(dcc)`, which drops loaded untyped
    // (`""`) and cross-DCC tools, so this call deliberately omits `dcc`.
    // Request a full page: Core caps results before returning, and a small
    // caller limit can otherwise hide compatible generic skills behind
    // earlier, incompatible candidates.
    let search_call = mcp_call_tool(
        &target_url,
        "search_tools",
        json!({ "query": query, "limit": CANDIDATE_QUERY_LIMIT }),
        None,
    )
    .await;

    match search_call {
        Ok(search_result) => {
            // `isError` can sit on the MCP envelope or inside the JSON text
            // payload; both mark a failed tool call. On failure we skip the
            // scoped candidate lookup (it cannot be merged) and let the
            // existing `tools/list` recovery run.
            let is_error = tool_result_is_error(&search_result);
            let mut payload = call_result_payload(&search_result).unwrap_or(search_result);
            // A full, usable Core page needs no candidate lookups: shard errors
            // must not discard hits the caller can already use. Keep the
            // candidate lookup (and its error handling) only when the page has
            // room to fill.
            let core_page_full = !is_error
                && payload
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| tools.len() >= limit);
            // A candidate lookup failure is only fatal when it could have
            // filled a remaining slot. If the loaded inventory already fills
            // the page, return those hits instead of surfacing an error the
            // caller would not have noticed.
            let mut candidate_error: Option<anyhow::Error> = None;
            if !is_error && !core_page_full {
                // Core sorts candidates by name and truncates to the requested
                // page before returning. Querying the exact-DCC shard alone
                // misses `any`/empty-DCC skills, and the unscoped page can be
                // fully consumed by other DCCs before a compatible generic
                // skill appears. Query each relevant shard separately, then
                // union by skill name before applying DCC compatibility.
                let remaining = limit.saturating_sub(
                    payload
                        .get("tools")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len),
                );
                match merge_candidates_for_dcc(
                    &target_url,
                    query,
                    &entry.dcc_type,
                    remaining,
                    &mut payload,
                )
                .await
                {
                    Ok(catalog_truncated) => {
                        if catalog_truncated && let Some(obj) = payload.as_object_mut() {
                            obj.insert("catalog_scan_truncated".to_string(), json!(true));
                        }
                    }
                    Err(err) => candidate_error = Some(err),
                }
            }
            if let Some(discovery_url) = local_instance::discovery_mcp_url(entry)
                && let Ok(tools) = list_mcp_tools(&discovery_url).await
            {
                let matched = filter_mcp_tools_by_query(tools, query, limit);
                // Distinct loaded matches fill the page even if a candidate
                // shard failed: no compatible candidate could add a slot.
                if matched.len() >= limit {
                    let mut fallback = json!({ "tools": matched });
                    finalize_search_payload(&mut fallback, limit, &entry.dcc_type);
                    return Ok(fallback);
                }
                if !is_error {
                    merge_tool_hits_into_payload(&mut payload, matched, limit);
                    finalize_search_payload(&mut payload, limit, &entry.dcc_type);
                    return Ok(payload);
                }
                if !matched.is_empty() {
                    let mut fallback = json!({ "tools": matched });
                    finalize_search_payload(&mut fallback, limit, &entry.dcc_type);
                    return Ok(fallback);
                }
            }
            if !is_error && candidate_error.is_none() {
                finalize_search_payload(&mut payload, limit, &entry.dcc_type);
                return Ok(payload);
            }
            if let Some(err) = candidate_error {
                return Err(err);
            }
            if local_instance::is_sidecar(entry)
                && local_instance::discovery_mcp_url(entry).is_none()
            {
                return Err(require_discovery_mcp_url(entry, "searching tools").unwrap_err());
            }
            Err(LocalDiscoveryError::ToolCallError {
                dcc_type: entry.dcc_type.clone(),
                instance_short: local_instance::instance_short(entry),
                detail: payload.to_string(),
            }
            .into())
        }
        Err(err) => {
            if is_method_not_found_mcp_error(&err) {
                if let Some(discovery_url) = local_instance::discovery_mcp_url(entry) {
                    let tools = list_mcp_tools(&discovery_url).await.with_context(|| {
                        format!(
                            "listing local {} instance {} tools",
                            entry.dcc_type,
                            local_instance::instance_short(entry)
                        )
                    })?;
                    let matched = filter_mcp_tools_by_query(tools, query, limit);
                    return Ok(json!({ "tools": matched }));
                }
                if local_instance::is_sidecar(entry) {
                    return Err(require_discovery_mcp_url(entry, "searching tools").unwrap_err());
                }
                return Err(LocalDiscoveryError::MethodNotFound {
                    dcc_type: entry.dcc_type.clone(),
                    instance_short: local_instance::instance_short(entry),
                    detail: err.to_string(),
                }
                .into());
            }
            Err(err).with_context(|| {
                format!(
                    "searching local {} instance {}",
                    entry.dcc_type,
                    local_instance::instance_short(entry)
                )
            })
        }
    }
}

/// Normalize a tool name for comparison (case/separator insensitive).
fn normalized_name(tool: &Value) -> String {
    tool.get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_")
}

/// Published (unnormalized) bare action name of a registered tool. Used when
/// checking whether a bare `tools/list` row is an alias of a registered
/// action: `custom__paint-layer` and `custom__paint_layer` are distinct
/// registered actions, so their bare names must be compared in the exact
/// published spelling rather than after separator normalization.
fn registered_bare_name_raw(tool: &Value) -> Option<String> {
    let skill = tool_skill_binding(tool)?;
    let full = tool
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let prefix = format!("{}__", skill.to_ascii_lowercase().replace('-', "_"));
    if !full.to_ascii_lowercase().starts_with(&prefix) {
        return None;
    }
    Some(full[prefix.len()..].to_string())
}

/// Skill binding of a tool, read from the hit itself. Core's `tools/list`
/// does not attach `skill_name`, so an absent binding must be treated as a
/// distinct standalone action, not as an alias of a skill-bound tool.
fn tool_skill_binding(tool: &Value) -> Option<String> {
    let skill = tool
        .get("skill_name")
        .and_then(Value::as_str)
        .or_else(|| {
            tool.pointer("/_meta/dcc/skill_name")
                .and_then(Value::as_str)
        })
        .or_else(|| tool.pointer("/_meta/skill_name").and_then(Value::as_str))
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_");
    (!skill.is_empty()).then_some(skill)
}

/// Whether two merged tool rows describe the same registered action.
///
/// Core's `tools/list` may emit a skill action under a bare name, while
/// `search_tools` reports its registered `<skill>__<action>` name. Collapse
/// only when the bare row explicitly declares the owning skill and that
/// binding matches the registered action's. An unbound bare name is kept as
/// a separate row and ranked last when the page budget is tight, so it can
/// fill a leftover slot without displacing a genuinely distinct action.
/// Exact wire names and explicit, matching bindings are the only safe
/// identity signals.
fn same_registered_action(left: &Value, right: &Value) -> bool {
    // Exact dispatch names are authoritative. Compare originals, not
    // normalized forms: `paint-layer` and `paint_layer` are distinct tools.
    let left_raw = left
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let right_raw = right
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if left_raw.is_empty() || right_raw.is_empty() {
        return false;
    }
    if left_raw == right_raw {
        return true;
    }
    let left_name = normalized_name(left);
    let right_name = normalized_name(right);
    if left_name == right_name {
        // Same normalized but different wire names: a separator variant, not
        // a skill alias. Keep both so each gets its own dispatch slug.
        return false;
    }
    let (bare, owner, bare_side) = if !left_name.contains("__") {
        (&left_name, right, left)
    } else if !right_name.contains("__") {
        (&right_name, left, right)
    } else {
        return false;
    };
    if bare.is_empty() {
        return false;
    }
    // The registered side must actually own the bare name, AND the bare side
    // must explicitly declare that same skill. Core's `tools/list` does not
    // attach `skill_name` to bare aliases, so a missing binding cannot be
    // inferred as ownership — doing so swallows a standalone `paint_layer`
    // that is a distinct action from a registered `custom__paint_layer`.
    let (Some(owner_binding), Some(bare_binding)) =
        (tool_skill_binding(owner), tool_skill_binding(bare_side))
    else {
        return false;
    };
    if bare_binding != owner_binding {
        return false;
    }
    // Compare the bare row's published spelling with the registered action's
    // published suffix. Normalizing both here would conflate `paint-layer`
    // and `paint_layer`, which are distinct registered actions.
    let bare_raw = bare_side
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    registered_bare_name_raw(owner).as_deref() == Some(bare_raw)
}

/// Whether an inventory-only row is an unbound bare alias of a registered
/// Core hit. Core's `tools/list` publishes skill actions under bare names
/// without a skill binding; if a Core hit is registered as `<skill>__<action>`
/// with an explicit binding and its published suffix equals this bare row's
/// name, the row is a redundant spelling of an already-claimed action. Drop
/// it so it never consumes a slot that belongs to a candidate or another tool.
fn is_unbound_alias_of_core(tool: &Value, core_tools: &[Value]) -> bool {
    if tool_skill_binding(tool).is_some() || normalized_name(tool).contains("__") {
        return false;
    }
    let bare_raw = tool
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if bare_raw.is_empty() {
        return false;
    }
    core_tools
        .iter()
        .any(|core| registered_bare_name_raw(core).as_deref() == Some(bare_raw))
}

/// Merge `tools/list` hits into the `search_tools` payload.
///
/// Core's registered matches are authoritative and claim the page budget
/// first; distinct inventory-only rows fill the remaining slots. Unbound
/// alias rows of an already-claimed Core action are dropped before the shared
/// budget, so they cannot displace a skill candidate or a distinct match.
fn merge_tool_hits_into_payload(payload: &mut Value, matched_from_list: Vec<Value>, limit: usize) {
    let Some(obj) = payload.as_object_mut() else {
        *payload = json!({ "tools": matched_from_list });
        return;
    };
    let core_tools = obj
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut merged = core_tools.clone();
    for tool in matched_from_list {
        if normalized_name(&tool).is_empty() {
            continue;
        }
        if merged
            .iter()
            .any(|existing| same_registered_action(existing, &tool))
        {
            continue;
        }
        merged.push(tool);
    }
    // Three tiers under a tight limit: authoritative Core hits first, then
    // distinct inventory matches, then unbound bare aliases of a Core hit
    // already claimed. A redundant alias ranks last so it can only fill a
    // leftover slot, never displacing a distinct action or a skill candidate.
    let core_names: Vec<Option<&str>> = core_tools
        .iter()
        .map(|c| c.get("name").and_then(Value::as_str))
        .collect();
    let tier = |tool: &Value| -> u8 {
        if core_names
            .iter()
            .any(|n| *n == tool.get("name").and_then(Value::as_str))
        {
            0
        } else if is_unbound_alias_of_core(tool, &core_tools) {
            2
        } else {
            1
        }
    };
    merged.sort_by(|left, right| {
        let (lt, rt) = (tier(left), tier(right));
        if lt == 0 && rt == 0 {
            let l = core_names
                .iter()
                .position(|n| *n == left.get("name").and_then(Value::as_str))
                .unwrap_or(usize::MAX);
            let r = core_names
                .iter()
                .position(|n| *n == right.get("name").and_then(Value::as_str))
                .unwrap_or(usize::MAX);
            return l.cmp(&r);
        }
        lt.cmp(&rt).then_with(|| {
            left.get("name")
                .and_then(Value::as_str)
                .cmp(&right.get("name").and_then(Value::as_str))
        })
    });
    merged.truncate(limit);
    obj.insert("tools".to_string(), Value::Array(merged));
}

/// Union unloaded skill candidates from the full (unscoped) and DCC-scoped
/// `search_tools` calls, keyed by skill name. Core's DCC-scoped query reads
/// only the exact-DCC shard and silently drops `any`/empty-DCC skills, so
/// replacing the full result set loses those compatible candidates.
fn merge_skill_candidates(payload: &mut Value, other: &Value) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let mut merged = obj
        .get("skill_candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seen: std::collections::HashSet<String> = merged
        .iter()
        .filter_map(|skill| {
            skill
                .get("skill_name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    for skill in other
        .get("skill_candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = skill.get("skill_name").and_then(Value::as_str) else {
            continue;
        };
        if seen.insert(name.to_string()) {
            merged.push(skill.clone());
        }
    }
    obj.insert("skill_candidates".to_string(), Value::Array(merged));
}

/// Keep only unloaded skill candidates compatible with the selected DCC.
/// Empty DCC and `any` are universal; a concrete DCC must match exactly.
fn dcc_compatible(skill: &Value, dcc_type: &str) -> bool {
    let skill_dcc = skill
        .get("dcc")
        .or_else(|| skill.get("dcc_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    skill_dcc.is_empty()
        || skill_dcc.eq_ignore_ascii_case("any")
        || skill_dcc.eq_ignore_ascii_case(dcc_type)
}

/// Re-apply the shared page budget after merging separate result sources.
///
/// Core lets `tools` claim the full budget before `skill_candidates` fill the
/// remainder. DCC compatibility is applied here — before truncation — so a
/// compatible candidate from a later page is not lost to an incompatible one.
fn finalize_search_payload(payload: &mut Value, limit: usize, dcc_type: &str) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let mut tools = obj
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut candidates = obj
        .get("skill_candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // DCC compatibility is applied before the shared budget, so a compatible
    // candidate from a later page is not lost to an incompatible one.
    candidates.retain(|skill| dcc_compatible(skill, dcc_type));

    // A bare alias of an already-claimed Core action is a redundant spelling,
    // not a distinct tool. Aliases rank last, so drop them from the tail while
    // compatible candidates still need a slot under the shared budget. Only
    // skill-bound registered actions can own an alias; an unbound standalone
    // bare action is distinct and must be preserved.
    let core_actions: Vec<Value> = tools
        .iter()
        .filter(|tool| tool_skill_binding(tool).is_some() && normalized_name(tool).contains("__"))
        .cloned()
        .collect();
    while !candidates.is_empty() && tools.len() + candidates.len() > limit {
        let Some(pos) = tools
            .iter()
            .rposition(|tool| is_unbound_alias_of_core(tool, &core_actions))
        else {
            break;
        };
        tools.remove(pos);
    }
    tools.truncate(limit);
    candidates.truncate(limit.saturating_sub(tools.len()));

    let returned = tools.len() + candidates.len();
    obj.insert("tools".to_string(), Value::Array(tools));
    if obj.contains_key("skill_candidates") {
        obj.insert("skill_candidates".to_string(), Value::Array(candidates));
    }
    obj.insert("total".to_string(), json!(returned));
    obj.insert("returned".to_string(), json!(returned));
}

fn is_method_not_found_mcp_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<dcc_mcp_client::McpClientError>()
            .is_some_and(|mcp_err| {
                matches!(
                    mcp_err,
                    dcc_mcp_client::McpClientError::JsonRpc { code: -32601, .. }
                )
            })
    })
}

fn filter_mcp_tools_by_query(tools: Vec<Value>, query: &str, limit: usize) -> Vec<Value> {
    let q_lower = query.trim().to_ascii_lowercase();
    if q_lower.is_empty() {
        return Vec::new();
    }
    let q_norm = q_lower.replace(['-', '_'], " ");
    let words: Vec<&str> = q_norm
        .split_whitespace()
        .filter(|word| word.len() >= 2)
        .collect();

    let mut matched: Vec<Value> = tools
        .into_iter()
        .filter(|tool| {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                return false;
            };
            if CORE_META_TOOLS.contains(&name)
                || name.starts_with("__skill__")
                || name.starts_with("__group__")
            {
                return false;
            }
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let skill_name = tool
                .pointer("/_meta/dcc/skill_name")
                .or_else(|| tool.pointer("/_meta/skill_name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let prop_names = tool
                .pointer("/inputSchema/properties")
                .and_then(Value::as_object)
                .map(|props| props.keys().cloned().collect::<Vec<_>>().join(" "))
                .unwrap_or_default();
            let haystack_raw =
                format!("{name} {description} {skill_name} {prop_names}").to_ascii_lowercase();
            let haystack_norm = haystack_raw.replace(['-', '_'], " ");
            if words.len() >= 2 {
                words
                    .iter()
                    .all(|word| haystack_raw.contains(word) || haystack_norm.contains(word))
            } else {
                haystack_raw.contains(&q_lower) || haystack_norm.contains(q_norm.trim())
            }
        })
        .collect();

    matched.sort_by(|left, right| {
        left.get("name")
            .and_then(Value::as_str)
            .cmp(&right.get("name").and_then(Value::as_str))
    });
    matched.truncate(limit);
    matched
}

pub(crate) fn describe_slug_guidance(tool_slug: &str) -> String {
    let hyphen_hint = if tool_slug.contains('-') {
        " (note: '-' in skill names becomes '_', e.g. 'test-echo' -> 'test_echo')"
    } else {
        " (hyphens '-' in skill names become '_')"
    };
    format!(
        "expected '<dcc>.<instance-short-id>.<skill>__<action>', \
         for example 'python.<instance-short-id>.test_echo__echo_sphere'{hyphen_hint}. \
         Run `dccmcp search` to copy a valid slug."
    )
}

pub(crate) fn is_describe_slug_http_error(status: reqwest::StatusCode, body: &str) -> bool {
    matches!(
        status,
        reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::NOT_FOUND
    ) && (body.contains("invalid tool slug")
        || body.contains("unknown-slug")
        || body.contains("<dcc>.<skill>.<action>")
        || body.contains("<dcc>.<instance-id-prefix>.<tool>"))
}

pub async fn describe_local(registry_dir: PathBuf, tool_slug: String) -> anyhow::Result<Value> {
    let route = resolve_tool_route(&registry_dir, &tool_slug, None, None).with_context(|| {
        format!(
            "invalid or unmatched describe slug '{tool_slug}': {}",
            describe_slug_guidance(&tool_slug)
        )
    })?;
    let mcp_url = require_discovery_mcp_url(&route.entry, "describing tools")?;
    let tools = list_mcp_tools(&mcp_url).await?;
    let gateway = HttpGateway::default();
    let tool = if let Some(tool) = tools.into_iter().find(|tool| {
        tool.get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name == route.backend_tool)
    }) {
        tool
    } else {
        let endpoint = Endpoint::from_mcp_url(mcp_url);
        let described = match gateway
            .post_json(
                &endpoint.path("/v1/describe"),
                &json!({"tool_slug": route.backend_tool, "include_schema": true}),
            )
            .await
        {
            Ok(described) => described,
            Err(HttpError::Status { status, ref body })
                if is_describe_slug_http_error(status, body) =>
            {
                anyhow::bail!(
                    "tool '{}' (from slug '{}') was not found on {} instance {} — {}",
                    route.backend_tool,
                    tool_slug,
                    route.entry.dcc_type,
                    local_instance::instance_short(&route.entry),
                    describe_slug_guidance(&tool_slug),
                );
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "tool '{}' was not found in tools/list and the local describe fallback failed",
                        route.backend_tool
                    )
                });
            }
        };
        json!({
            "name": route.backend_tool,
            "description": described.get("description").cloned().unwrap_or(Value::Null),
            "inputSchema": described.get("input_schema").cloned().unwrap_or_else(|| json!({"type": "object"})),
            "annotations": described.get("annotations").cloned().unwrap_or_else(|| json!({})),
            "_meta": described.get("metadata").cloned().unwrap_or(Value::Null),
        })
    };

    Ok(json!({
        "record": route.record(),
        "tool": tool,
        "instance": local_instance::instance_summary(&route.entry),
        "source": "local_mcp",
    }))
}

pub async fn load_skill_local(registry_dir: PathBuf, body: Value) -> anyhow::Result<Value> {
    let (dcc_type, instance_id, backend_body) = split_load_skill_request(body)?;
    let entry = local_instance::select_one_routable_entry(
        &registry_dir,
        dcc_type.as_deref(),
        instance_id.as_deref(),
    )?;
    let target_url = local_instance::discovery_mcp_url(&entry)
        .unwrap_or_else(|| local_instance::mcp_url(&entry));
    let result = mcp_call_tool(&target_url, "load_skill", backend_body, None)
        .await
        .with_context(|| {
            format!(
                "loading skill on local {} instance {}",
                entry.dcc_type,
                local_instance::instance_short(&entry)
            )
        })?;
    let mut payload = call_result_payload(&result).unwrap_or(result);
    attach_local_context(&mut payload, &entry, None, "local_mcp");
    Ok(payload)
}

fn split_load_skill_request(
    body: Value,
) -> anyhow::Result<(Option<String>, Option<String>, Value)> {
    let Value::Object(mut object) = body else {
        anyhow::bail!("load-skill local request body must be a JSON object");
    };

    let dcc_type = object
        .get("dcc_type")
        .or_else(|| object.get("dcc"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let instance_id = object
        .get("instance_id")
        .and_then(Value::as_str)
        .map(str::to_string);

    object.remove("dcc_type");
    object.remove("dcc");
    object.remove("instance_id");

    Ok((dcc_type, instance_id, Value::Object(object)))
}

pub async fn call_local(
    registry_dir: PathBuf,
    tool_slug: String,
    dcc_type: Option<String>,
    instance_id: Option<String>,
    arguments: Value,
    meta: Option<Value>,
    timeout: Duration,
) -> anyhow::Result<Value> {
    call_local_with_buddy(
        registry_dir,
        tool_slug,
        dcc_type,
        instance_id,
        arguments,
        meta,
        timeout,
        buddy::global_producer(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_local_with_buddy(
    registry_dir: PathBuf,
    tool_slug: String,
    dcc_type: Option<String>,
    instance_id: Option<String>,
    arguments: Value,
    meta: Option<Value>,
    timeout: Duration,
    producer: &buddy::CallProducer,
) -> anyhow::Result<Value> {
    let route = resolve_tool_route(
        &registry_dir,
        &tool_slug,
        dcc_type.as_deref(),
        instance_id.as_deref(),
    )
    .and_then(|route| {
        enforce_active_instance_lease(&route.entry, meta.as_ref())?;
        Ok(route)
    });
    let target = if producer.attributed(meta.as_ref()) {
        route
            .as_ref()
            .ok()
            .map(|route| buddy::DispatchTarget::instance(&route.entry))
            .unwrap_or_else(|| buddy::DispatchTarget::app(dcc_type.as_deref()))
    } else {
        buddy::DispatchTarget::app(dcc_type.as_deref())
    };
    producer
        .observe(meta.as_ref(), &tool_slug, target, async {
            let route = route?;
            let endpoint = local_instance::mcp_url(&route.entry);
            let mut client = McpHttpClient::with_timeout(&endpoint, timeout)?;
            client.initialize().await?;
            // Window discovery, Buddy acknowledgements and MCP initialization
            // can all yield. Recheck the exact UUID on its negotiated endpoint.
            current_tool_entry(&registry_dir, &route.entry, &endpoint, meta.as_ref())?;
            let result = call_initialized_tool(
                &mut client,
                &route.backend_tool,
                arguments.clone(),
                meta.clone(),
            )
            .await
            .with_context(|| format!("calling local tool {}", route.tool_slug))?;

            Ok(json!({
                "success": !result.get("isError").and_then(Value::as_bool).unwrap_or(false),
                "tool_slug": route.tool_slug,
                "backend_tool": route.backend_tool,
                "dcc_type": route.entry.dcc_type,
                "instance_id": route.entry.instance_id.to_string(),
                "instance_short": local_instance::instance_short(&route.entry),
                "arguments": arguments,
                "result": result,
                "source": "local_mcp",
            }))
        })
        .await
}

fn current_tool_entry(
    registry: &Path,
    selected: &ServiceEntry,
    endpoint: &str,
    meta: Option<&Value>,
) -> anyhow::Result<()> {
    let current = local_instance::select_one_routable_entry(
        registry,
        Some(&selected.dcc_type),
        Some(&selected.instance_id.to_string()),
    )?;
    anyhow::ensure!(
        local_instance::mcp_url(&current) == endpoint
            && current.pid == selected.pid
            && current.host_pid == selected.host_pid,
        "selected instance changed during call setup"
    );
    enforce_active_instance_lease(&current, meta)
}

pub(crate) fn enforce_active_instance_lease(
    entry: &ServiceEntry,
    meta: Option<&Value>,
) -> anyhow::Result<()> {
    let request_owner = meta
        .and_then(|value| value.get("lease_owner"))
        .and_then(Value::as_str);
    entry
        .check_lease_owner(request_owner, SystemTime::now())
        .map_err(|error| {
            anyhow::anyhow!(
                "{}: {error} for instance {}",
                error.kind(),
                entry.instance_id
            )
        })
}

pub async fn wait_ready_local(
    registry_dir: PathBuf,
    request: WaitReadyRequest,
) -> anyhow::Result<Value> {
    let required = normalize_required_fields(request.required);
    let entry = local_instance::select_one_entry(
        &registry_dir,
        request.dcc_type.as_deref(),
        request.instance_id.as_deref(),
    )?;
    let gateway = HttpGateway::with_timeout(request.interval.max(Duration::from_secs(1)));
    let readyz_url = local_instance::readyz_url(&entry);
    let started = tokio::time::Instant::now();
    let mut attempts = 0_u64;
    let mut last = json!({
        "ready": false,
        "required": required,
        "instance": local_instance::instance_summary(&entry),
        "readiness": null,
        "missing": DEFAULT_REQUIRED_READINESS_FIELDS,
        "source": "local_mcp",
    });

    loop {
        attempts += 1;
        match gateway.get_json(&readyz_url).await {
            Ok(value) => {
                let readiness = normalize_readiness_report(&value).unwrap_or(value);
                let missing = missing_required_fields(Some(&readiness), &required);
                let ready = missing.is_empty();
                last = json!({
                    "ready": ready,
                    "required": required,
                    "attempts": attempts,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "instance": local_instance::instance_summary(&entry),
                    "readiness": readiness,
                    "readiness_source": "direct",
                    "missing": missing,
                    "source": "local_mcp",
                });
                if ready {
                    return Ok(last);
                }
            }
            Err(err) => {
                last = json!({
                    "ready": false,
                    "required": required,
                    "attempts": attempts,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "instance": local_instance::instance_summary(&entry),
                    "readiness": null,
                    "missing": required,
                    "error": err.to_string(),
                    "source": "local_mcp",
                });
            }
        }

        if started.elapsed() >= request.timeout {
            return Ok(last);
        }
        tokio::time::sleep(request.interval.max(Duration::from_secs(1))).await;
    }
}

pub async fn reload_skills_local(
    registry_dir: PathBuf,
    request: ReloadSkillsRequest,
) -> anyhow::Result<Value> {
    let entries = local_instance::select_routable_entries(
        &registry_dir,
        request.dcc_type.as_deref(),
        request.instance_id.as_deref(),
    )?;
    if entries.is_empty() {
        anyhow::bail!("no live local DCC instance matched the request");
    }

    let mut results = Vec::new();
    for entry in entries {
        let result = mcp_call_tool(
            &local_instance::mcp_url(&entry),
            "dcc_admin__reload_skills",
            json!({}),
            None,
        )
        .await
        .with_context(|| {
            format!(
                "reloading skills on local {} instance {}",
                entry.dcc_type,
                local_instance::instance_short(&entry)
            )
        })?;
        let mut payload = call_result_payload(&result).unwrap_or(result);
        attach_local_context(
            &mut payload,
            &entry,
            Some("dcc_admin__reload_skills"),
            "local_mcp",
        );
        results.push(payload);
    }

    let reloaded = results.iter().all(reload_result_succeeded);

    Ok(json!({
        "ok": reloaded,
        "reloaded": reloaded,
        "count": results.len(),
        "results": results,
        "source": "local_mcp",
        "registry_dir": registry_dir,
    }))
}

pub(crate) fn reload_result_succeeded(value: &Value) -> bool {
    call_result_succeeded(value)
        && value
            .get("reloaded")
            .and_then(Value::as_bool)
            .unwrap_or(true)
}

pub(crate) fn call_result_succeeded(value: &Value) -> bool {
    call_result_succeeded_inner(value, 0)
}

fn call_result_succeeded_inner(value: &Value, depth: u8) -> bool {
    if depth > 4 {
        return true;
    }
    if value.get("success").and_then(Value::as_bool) == Some(false)
        || value.get("ok").and_then(Value::as_bool) == Some(false)
        || value.get("isError").and_then(Value::as_bool) == Some(true)
        || value.get("error").is_some_and(|error| !error.is_null())
    {
        return false;
    }
    [
        "result",
        "output",
        "structuredContent",
        "structured_content",
        "results",
    ]
    .iter()
    .filter_map(|key| value.get(*key))
    .all(|nested| call_result_succeeded_inner(nested, depth + 1))
        && match value {
            Value::Array(items) => items
                .iter()
                .all(|item| call_result_succeeded_inner(item, depth + 1)),
            Value::Object(_) => value
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .filter_map(|text| serde_json::from_str::<Value>(text).ok())
                .all(|payload| call_result_succeeded_inner(&payload, depth + 1)),
            _ => true,
        }
}

pub async fn stop_instance_local(
    registry_dir: PathBuf,
    request: StopInstanceRequest,
) -> anyhow::Result<Value> {
    let entry = local_instance::select_one_entry(
        &registry_dir,
        Some(&request.dcc_type),
        Some(&request.instance_id),
    )?;
    guard_metadata(
        &entry,
        "owner",
        request.expected_owner.as_deref(),
        &[
            "owner",
            "test_owner",
            "dcc_mcp_owner",
            "dcc_mcp_test_owner",
            "dcc_mcp.owner",
        ],
    )?;
    guard_metadata(
        &entry,
        "session",
        request.expected_session.as_deref(),
        &[
            "session",
            "test_session",
            "dcc_mcp_session",
            "dcc_mcp_test_session",
            "dcc_mcp.session",
        ],
    )?;

    let Some(stop_url) = metadata_value(
        &entry,
        &[
            "safe_stop_url",
            "dcc_mcp_safe_stop_url",
            "dcc_mcp.safe_stop_url",
            "stop_url",
        ],
    ) else {
        anyhow::bail!("instance does not advertise safe_stop_url metadata; refusing to stop it");
    };
    let method = metadata_value(
        &entry,
        &[
            "safe_stop_method",
            "dcc_mcp_safe_stop_method",
            "dcc_mcp.safe_stop_method",
        ],
    )
    .unwrap_or("POST");
    if !method.eq_ignore_ascii_case("POST") {
        anyhow::bail!("unsupported safe_stop_method '{method}'; only POST is supported");
    }

    let gateway = HttpGateway::default();
    let response = gateway
        .post_json(
            stop_url,
            &json!({
                "instance_id": entry.instance_id.to_string(),
                "dcc_type": entry.dcc_type,
                "owner": metadata_value(&entry, &["owner", "test_owner", "dcc_mcp_owner", "dcc_mcp_test_owner", "dcc_mcp.owner"]),
                "session": metadata_value(&entry, &["session", "test_session", "dcc_mcp_session", "dcc_mcp_test_session", "dcc_mcp.session"]),
            }),
        )
        .await
        .with_context(|| format!("posting safe-stop request to {stop_url}"))?;

    Ok(json!({
        "ok": true,
        "stopping": true,
        "instance_id": entry.instance_id.to_string(),
        "dcc_type": entry.dcc_type,
        "safe_stop_url": stop_url,
        "response": response,
        "source": "local_mcp",
    }))
}

#[derive(Debug)]
struct ToolRoute {
    entry: ServiceEntry,
    backend_tool: String,
    tool_slug: String,
}

impl ToolRoute {
    fn record(&self) -> Value {
        json!({
            "tool_slug": self.tool_slug,
            "backend_tool": self.backend_tool,
            "dcc": self.entry.dcc_type,
            "dcc_type": self.entry.dcc_type,
            "instance_id": self.entry.instance_id.to_string(),
            "instance_short": local_instance::instance_short(&self.entry),
            "mcp_url": local_instance::mcp_url(&self.entry),
            "source": "local_mcp",
        })
    }
}

fn resolve_tool_route(
    registry_dir: &Path,
    tool_slug: &str,
    dcc_type: Option<&str>,
    instance_id: Option<&str>,
) -> anyhow::Result<ToolRoute> {
    let parsed = parse_local_tool_slug(tool_slug);
    let dcc = dcc_type.or(parsed.dcc_type.as_deref());
    let instance = instance_id.or(parsed.instance_hint.as_deref());
    let entry = local_instance::select_one_routable_entry(registry_dir, dcc, instance)?;
    let backend_tool = parsed.backend_tool;
    Ok(ToolRoute {
        tool_slug: local_instance::local_tool_slug(&entry, &backend_tool),
        entry,
        backend_tool,
    })
}

pub(crate) struct ParsedToolSlug {
    pub(crate) dcc_type: Option<String>,
    pub(crate) instance_hint: Option<String>,
    pub(crate) backend_tool: String,
}

pub(crate) fn parse_local_tool_slug(tool_slug: &str) -> ParsedToolSlug {
    let mut parts = tool_slug.splitn(3, '.');
    let first = parts.next().unwrap_or_default();
    let second = parts.next();
    let third = parts.next();
    match (second, third) {
        (Some(instance), Some(tool))
            if !first.is_empty() && !instance.is_empty() && !tool.is_empty() =>
        {
            ParsedToolSlug {
                dcc_type: Some(first.to_string()),
                instance_hint: Some(instance.to_string()),
                backend_tool: tool.to_string(),
            }
        }
        _ => ParsedToolSlug {
            dcc_type: None,
            instance_hint: None,
            backend_tool: tool_slug.to_string(),
        },
    }
}

fn require_discovery_mcp_url(entry: &ServiceEntry, operation: &str) -> anyhow::Result<String> {
    local_instance::discovery_mcp_url(entry).ok_or_else(|| {
        LocalDiscoveryError::MissingDiscoveryEndpoint {
            dcc_type: entry.dcc_type.clone(),
            instance_short: local_instance::instance_short(entry),
            operation: operation.to_string(),
        }
        .into()
    })
}

async fn list_mcp_tools(mcp_url: &str) -> anyhow::Result<Vec<Value>> {
    let mut client = McpHttpClient::new(mcp_url)?;
    Ok(client
        .tools_list_all()
        .await?
        .into_iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?)
}

async fn mcp_call_tool(
    mcp_url: &str,
    name: &str,
    arguments: Value,
    meta: Option<Value>,
) -> anyhow::Result<Value> {
    let mut client = McpHttpClient::with_timeout(mcp_url, Duration::from_secs(30))?;
    call_initialized_tool(&mut client, name, arguments, meta).await
}

async fn call_initialized_tool(
    client: &mut McpHttpClient,
    name: &str,
    arguments: Value,
    meta: Option<Value>,
) -> anyhow::Result<Value> {
    let mut params = json!({
        "name": name,
        "arguments": arguments,
    });
    if let Some(meta) = meta {
        params["_meta"] = meta;
    }
    let raw = client.request("tools/call", Some(params)).await?;
    let result = decode_call_tool_result(raw)?;
    Ok(serde_json::to_value(result)?)
}

fn decode_call_tool_result(result: Value) -> anyhow::Result<CallToolResult> {
    match serde_json::from_value::<CallToolResult>(result.clone()) {
        Ok(parsed) => Ok(parsed),
        Err(err) => {
            if is_legacy_bare_tool_envelope(&result) {
                let is_error = result.get("success").and_then(Value::as_bool) == Some(false)
                    || result.get("ok").and_then(Value::as_bool) == Some(false);
                let text = serde_json::to_string(&result).unwrap_or_else(|_| result.to_string());
                Ok(CallToolResult {
                    content: vec![ToolContent::Text { text }],
                    structured_content: Some(result),
                    is_error,
                    meta: None,
                })
            } else {
                Err(anyhow::anyhow!("MCP response could not be decoded: {err}"))
            }
        }
    }
}

fn is_legacy_bare_tool_envelope(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.contains_key("content") {
        return false;
    }
    const ENVELOPE_KEYS: &[&str] = &[
        "success",
        "ok",
        "error",
        "message",
        "action",
        "request_id",
        "context",
        "tools",
        "skill_candidates",
    ];
    ENVELOPE_KEYS.iter().any(|key| obj.contains_key(*key))
}

pub(crate) fn call_result_payload(result: &Value) -> Option<Value> {
    if let Some(value) = result
        .get("structuredContent")
        .filter(|value| !value.is_null())
    {
        return Some(value.clone());
    }
    result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|content| content.get("text").and_then(Value::as_str))
        .find_map(|text| serde_json::from_str::<Value>(text).ok())
}

fn extend_tool_hits(hits: &mut Vec<Value>, entry: &ServiceEntry, payload: &Value) {
    for tool in payload
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = tool.get("name").and_then(Value::as_str) else {
            continue;
        };
        hits.push(json!({
            "kind": "tool",
            "slug": local_instance::local_tool_slug(entry, name),
            "backend_tool": name,
            "instance_id": entry.instance_id.to_string(),
            "instance_short": local_instance::instance_short(entry),
            "dcc": entry.dcc_type,
            "dcc_type": entry.dcc_type,
            "summary": tool.get("description").cloned().unwrap_or(Value::Null),
            "loaded": true,
            "scope": "local",
            "source": "local_mcp",
            "mcp_url": local_instance::mcp_url(entry),
        }));
    }
}

fn extend_skill_hits(hits: &mut Vec<Value>, entry: &ServiceEntry, payload: &Value) {
    for skill in payload
        .get("skill_candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let skill_dcc = skill
            .get("dcc")
            .or_else(|| skill.get("dcc_type"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if !skill_dcc.is_empty()
            && !skill_dcc.eq_ignore_ascii_case("any")
            && !skill_dcc.eq_ignore_ascii_case(&entry.dcc_type)
        {
            continue;
        }
        let skill_name = skill
            .get("skill_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let target_tool = skill
            .get("matching_tools")
            .and_then(Value::as_array)
            .and_then(|tools| tools.iter().filter_map(Value::as_str).next());
        hits.push(json!({
            "kind": "skill_candidate",
            "skill_name": skill_name,
            "slug": target_tool.map(|tool| local_instance::local_tool_slug(entry, tool)),
            "target_tool_slug": target_tool.map(|tool| local_instance::local_tool_slug(entry, tool)),
            "matching_tools": skill.get("matching_tools").cloned().unwrap_or_else(|| json!([])),
            "requires_load_skill": true,
            "load_hint": {
                "tool": "load_skill",
                "arguments": { "skill_name": skill_name },
            },
            "instance_id": entry.instance_id.to_string(),
            "instance_short": local_instance::instance_short(entry),
            "dcc": entry.dcc_type,
            "dcc_type": entry.dcc_type,
            "summary": skill.get("description").cloned().unwrap_or(Value::Null),
            "loaded": false,
            "scope": "local",
            "source": "local_mcp",
            "mcp_url": local_instance::mcp_url(entry),
        }));
    }
}

fn attach_local_context(
    payload: &mut Value,
    entry: &ServiceEntry,
    backend_tool: Option<&str>,
    source: &str,
) {
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("source".to_string(), Value::String(source.to_string()));
        obj.insert(
            "dcc_type".to_string(),
            Value::String(entry.dcc_type.clone()),
        );
        obj.insert("dcc".to_string(), Value::String(entry.dcc_type.clone()));
        obj.insert(
            "instance_id".to_string(),
            Value::String(entry.instance_id.to_string()),
        );
        obj.insert(
            "instance_short".to_string(),
            Value::String(local_instance::instance_short(entry)),
        );
        obj.insert(
            "mcp_url".to_string(),
            Value::String(local_instance::mcp_url(entry)),
        );
        if let Some(tool) = backend_tool {
            obj.insert("backend_tool".to_string(), Value::String(tool.to_string()));
            obj.insert(
                "tool_slug".to_string(),
                Value::String(local_instance::local_tool_slug(entry, tool)),
            );
        }
    }
}

fn normalize_required_fields(fields: Vec<String>) -> Vec<String> {
    let mut normalized: Vec<String> = fields
        .into_iter()
        .map(|field| field.trim().to_ascii_lowercase().replace('-', "_"))
        .filter(|field| !field.is_empty())
        .collect();
    if normalized.is_empty() {
        normalized = DEFAULT_REQUIRED_READINESS_FIELDS
            .iter()
            .map(|field| (*field).to_string())
            .collect();
    }
    normalized.sort();
    normalized.dedup();
    normalized
}

fn normalize_readiness_report(value: &Value) -> Option<Value> {
    if let Some(readiness) = value.get("readiness")
        && readiness.is_object()
    {
        return Some(readiness.clone());
    }
    if value.is_object() {
        return Some(value.clone());
    }
    None
}

fn missing_required_fields(readiness: Option<&Value>, required: &[String]) -> Vec<String> {
    required
        .iter()
        .filter(|field| {
            readiness
                .and_then(|report| report.get(field.as_str()))
                .and_then(Value::as_bool)
                != Some(true)
        })
        .cloned()
        .collect()
}

fn guard_metadata(
    entry: &ServiceEntry,
    label: &str,
    expected: Option<&str>,
    keys: &[&str],
) -> anyhow::Result<()> {
    let Some(expected) = expected.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    let actual = metadata_value(entry, keys);
    if Some(expected) != actual {
        anyhow::bail!("expected {label}='{expected}' but instance metadata has {actual:?}");
    }
    Ok(())
}

fn metadata_value<'a>(entry: &'a ServiceEntry, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| entry.metadata.get(*key).map(String::as_str))
        .find(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_rpc_failure_is_classified_as_discovery_unsupported() {
        let host_err = |kind: &str| -> anyhow::Error {
            dcc_mcp_client::McpClientError::JsonRpc {
                code: -32000,
                message: kind.to_string(),
                data: Some(json!({ "kind": kind })),
            }
            .into()
        };
        for kind in [
            "host-died",
            "transport-error",
            "timeout",
            "cancelled",
            "backend-error",
        ] {
            assert!(
                is_direct_discovery_unsupported(&host_err(kind)),
                "Core host-RPC {kind} must enable the gateway fallback"
            );
        }
        assert!(is_direct_discovery_unsupported(
            &{
                dcc_mcp_client::McpClientError::JsonRpc {
                    code: -32601,
                    message: "Method not found".to_string(),
                    data: None,
                }
            }
            .into()
        ));
        // An unrelated application -32000 (no Core host-RPC envelope) must
        // not be silently retried through the gateway.
        assert!(!is_direct_discovery_unsupported(
            &dcc_mcp_client::McpClientError::JsonRpc {
                code: -32000,
                message: "bad argument".to_string(),
                data: None,
            }
            .into()
        ));
    }

    #[test]
    fn refreshed_route_observes_new_lease_on_same_instance() {
        let dir = tempfile::tempdir().unwrap();
        let registry =
            dcc_mcp_transport::discovery::file_registry::FileRegistry::new(dir.path()).unwrap();
        let selected = ServiceEntry::new("blender", "127.0.0.1", 17007);
        registry.register(selected.clone()).unwrap();
        let endpoint = local_instance::mcp_url(&selected);
        assert!(current_tool_entry(dir.path(), &selected, &endpoint, None).is_ok());
        let mut changed = selected.clone();
        changed.acquire_lease(
            "sibling",
            None,
            Some(SystemTime::now() + Duration::from_secs(60)),
        );
        registry.register(changed).unwrap();
        assert!(current_tool_entry(dir.path(), &selected, &endpoint, None).is_err());
        assert!(
            current_tool_entry(
                dir.path(),
                &selected,
                &endpoint,
                Some(&json!({"lease_owner":"sibling"}))
            )
            .is_ok()
        );
    }

    #[test]
    fn local_tool_slug_round_trips() {
        let entry = ServiceEntry::new("maya", "127.0.0.1", 18080);
        let slug = local_instance::local_tool_slug(&entry, "maya_scene__get_session_info");
        let parsed = parse_local_tool_slug(&slug);

        assert_eq!(parsed.dcc_type.as_deref(), Some("maya"));
        assert_eq!(
            parsed.instance_hint.as_deref(),
            Some(local_instance::instance_short(&entry).as_str())
        );
        assert_eq!(parsed.backend_tool, "maya_scene__get_session_info");
    }

    #[test]
    fn load_skill_request_strips_local_routing_fields() {
        let (dcc_type, instance_id, backend_body) = split_load_skill_request(json!({
            "skill_name": "workflow",
            "dcc_type": "maya",
            "dcc": "maya-legacy",
            "instance_id": "abc12345",
            "activate_groups": false
        }))
        .unwrap();

        assert_eq!(dcc_type.as_deref(), Some("maya"));
        assert_eq!(instance_id.as_deref(), Some("abc12345"));
        assert_eq!(
            backend_body,
            json!({
                "skill_name": "workflow",
                "activate_groups": false
            })
        );
    }

    #[test]
    fn reload_result_rejects_backend_failure_envelope() {
        assert!(!reload_result_succeeded(&json!({
            "success": false,
            "error": "no-source-file"
        })));
    }

    #[test]
    fn call_result_rejects_nested_tool_failure_but_accepts_transport_success() {
        assert!(!call_result_succeeded(&json!({
            "success": true,
            "output": {"success": false, "message": "domain failure"}
        })));
        assert!(!call_result_succeeded(&json!({
            "success": false,
            "results": [{"ok": false}]
        })));
        assert!(!call_result_succeeded(&json!({
            "content": [{
                "type": "text",
                "text": r#"{"success":false,"message":"sidecar domain failure"}"#
            }],
            "isError": false
        })));
        assert!(call_result_succeeded(&json!({
            "success": true,
            "output": {"success": true}
        })));
    }

    #[test]
    fn decode_call_tool_result_accepts_legacy_bare_sidecar_envelope() {
        let bare = json!({
            "success": true,
            "message": "ok",
            "context": {"stdout": "maya-2025"},
            "action": "maya_scripting__execute_python",
            "request_id": "1"
        });
        let decoded = decode_call_tool_result(bare.clone()).unwrap();
        assert!(!decoded.is_error);
        assert_eq!(decoded.structured_content, Some(bare));
        assert_eq!(decoded.content.len(), 1);

        let bare_err = json!({
            "success": false,
            "error": "layer_missing",
            "message": "Layer missing"
        });
        let decoded_err = decode_call_tool_result(bare_err.clone()).unwrap();
        assert!(decoded_err.is_error);
        assert_eq!(decoded_err.structured_content, Some(bare_err));

        assert!(decode_call_tool_result(json!({"content": "bad", "success": true})).is_err());
        assert!(decode_call_tool_result(json!({"unrelated": 42})).is_err());
    }

    #[test]
    fn require_discovery_mcp_url_guides_gateway_for_dispatch_only_sidecar() {
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", 18080);
        entry
            .metadata
            .insert("dcc_mcp_role".to_string(), "per-dcc-sidecar".to_string());
        let err = require_discovery_mcp_url(&entry, "listing tools").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("dispatch-only sidecar"));
        assert!(message.contains("--require-gateway"));

        entry.metadata.insert(
            "discovery_mcp_url".to_string(),
            "http://127.0.0.1:18081/mcp".to_string(),
        );
        assert_eq!(
            require_discovery_mcp_url(&entry, "listing tools").unwrap(),
            "http://127.0.0.1:18081/mcp"
        );
    }

    #[test]
    fn call_result_payload_ignores_null_structured_content() {
        let payload = call_result_payload(&json!({
            "structuredContent": null,
            "content": [{"type": "text", "text": r#"{"total":1,"tools":[{"name":"echo"}]}"#}],
            "isError": false
        }))
        .expect("payload from content text");
        assert_eq!(payload["total"], 1);
        assert_eq!(payload["tools"][0]["name"], "echo");
    }

    #[tokio::test]
    async fn local_search_passes_dcc_filter_and_keeps_untyped_loaded_skills() {
        use std::sync::{Arc, Mutex};

        use axum::Json;
        use axum::Router;
        use axum::extract::State;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        #[derive(Clone, Default)]
        struct Capture {
            search_args: Arc<Mutex<Vec<Value>>>,
        }

        async fn mcp_handler(
            State(state): State<Capture>,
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
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/call" => {
                    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
                    let arguments = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    state
                        .search_args
                        .lock()
                        .expect("search_args")
                        .push(arguments.clone());
                    // Mirror fixed `dcc-mcp-http-server`: untyped/cross-DCC loaded
                    // tools (`meta.dcc = ""`) remain visible when `dcc` pre-filter is passed.
                    let _dcc_filter = arguments.get("dcc").and_then(Value::as_str);
                    let tools = vec![json!({
                        "kind": "tool",
                        "name": "test_echo__echo",
                        "description": "Echo input text",
                        "dcc": "",
                        "skill_name": "test-echo",
                        "enabled": true
                    })];
                    let payload = json!({
                        "total": tools.len(),
                        "tools": tools,
                        "skill_candidates": []
                    });
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": body.get("id").cloned().unwrap_or(Value::Null),
                        "result": {
                            "isError": false,
                            "content": [{"type": "text", "text": payload.to_string()}]
                        }
                    }))
                    .into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let state = Capture::default();
        let app = Router::new()
            .route("/mcp", post(mcp_handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("mock", "127.0.0.1", 0);
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("echo".to_string()),
                dcc_type: None,
                instance_id: None,
                limit: Some(25),
                gateway_only: None,
            },
        )
        .await
        .expect("local search succeeds");

        let recorded_args = state.search_args.lock().expect("recorded args");
        // primary, two DCC shards, search_skills, and the list_skills net.
        assert_eq!(recorded_args.len(), 5);
        assert_eq!(
            recorded_args[0].get("dcc").and_then(Value::as_str),
            None,
            "loaded-tool query must keep Core's full matching semantics: {}",
            recorded_args[0]
        );
        let shard_dccs: Vec<&str> = recorded_args[1..3]
            .iter()
            .filter_map(|args| args.get("dcc").and_then(Value::as_str))
            .collect();
        assert_eq!(
            shard_dccs,
            vec!["mock", "any"],
            "candidate queries must cover exact DCC and any shard: {recorded_args:?}"
        );
        assert_eq!(
            recorded_args[3].get("dcc").and_then(Value::as_str),
            None,
            "relevance skill search takes no DCC shard: {}",
            recorded_args[3]
        );
        assert_eq!(result["source"], "local_mcp");
        assert_eq!(result["total"], 1);
        assert_eq!(result["hits"][0]["backend_tool"], "test_echo__echo");

        server.abort();
    }

    #[tokio::test]
    async fn local_search_falls_back_to_tools_list_when_search_tools_returns_empty() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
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
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/list" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "tools": [
                            {
                                "name": "search_tools",
                                "description": "Search tools",
                                "inputSchema": {"type": "object"}
                            },
                            {
                                "name": "load_skill",
                                "description": "Load a skill",
                                "inputSchema": {"type": "object"}
                            },
                            {
                                "name": "test_echo__echo",
                                "description": "Echo input payload",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {"message": {"type": "string"}}
                                }
                            }
                        ]
                    }
                }))
                .into_response(),
                "tools/call" => {
                    let payload = json!({
                        "total": 0,
                        "tools": [],
                        "skill_candidates": []
                    });
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": body.get("id").cloned().unwrap_or(Value::Null),
                        "result": {
                            "isError": false,
                            "content": [{"type": "text", "text": payload.to_string()}]
                        }
                    }))
                    .into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("mock", "127.0.0.1", 0);
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let by_hyphenated_skill = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("test-echo".to_string()),
                dcc_type: None,
                instance_id: None,
                limit: Some(25),
                gateway_only: None,
            },
        )
        .await
        .expect("fallback search finds hyphenated skill tool");
        assert_eq!(by_hyphenated_skill["total"], 1);
        assert_eq!(
            by_hyphenated_skill["hits"][0]["backend_tool"],
            "test_echo__echo"
        );

        let meta_query = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("load_skill".to_string()),
                dcc_type: None,
                instance_id: None,
                limit: Some(25),
                gateway_only: None,
            },
        )
        .await
        .expect("meta query succeeds");
        assert_eq!(
            meta_query["total"], 0,
            "fallback must exclude core server meta-tools: {meta_query}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn local_search_falls_back_to_tools_list_on_method_not_found() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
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
                        "serverInfo": {"name": "minimal-mcp", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/list" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "tools": [{
                            "name": "test_echo__echo",
                            "description": "Echo input payload",
                            "inputSchema": {"type": "object"}
                        }]
                    }
                }))
                .into_response(),
                "tools/call" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "error": {
                        "code": -32601,
                        "message": "search_tools not supported"
                    }
                }))
                .into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("mock", "127.0.0.1", 0);
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("echo".to_string()),
                dcc_type: None,
                instance_id: None,
                limit: Some(25),
                gateway_only: None,
            },
        )
        .await
        .expect("fallback on -32601 succeeds");
        assert_eq!(result["total"], 1);
        assert_eq!(result["hits"][0]["backend_tool"], "test_echo__echo");

        server.abort();
    }

    #[tokio::test]
    async fn describe_local_preserves_non_slug_404_error_on_rest_fallback() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use axum::{Json, Router};
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        async fn mcp_handler(Json(body): Json<Value>) -> impl IntoResponse {
            match body.get("method").and_then(Value::as_str) {
                Some("initialize") => Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(json!(1)),
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "mock", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
                Some("tools/list") => Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(json!(2)),
                    "result": {"tools": []}
                }))
                .into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        async fn rest_describe_404() -> impl IntoResponse {
            (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "kind": "instance-not-found",
                    "message": "instance 'py-1' is no longer available"
                })),
            )
        }

        let app = Router::new()
            .route("/mcp", post(mcp_handler))
            .route("/v1/describe", post(rest_describe_404));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("python", "127.0.0.1", addr.port());
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        let short_id = local_instance::instance_short(&entry);
        file_registry.register(entry).unwrap();

        let err = describe_local(
            registry_dir.path().to_path_buf(),
            format!("python.{short_id}.test_echo__echo_sphere"),
        )
        .await
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("instance-not-found")
                && message.contains("instance 'py-1' is no longer available"),
            "non-slug 404 fallback must preserve server kind and message: {message}"
        );
        assert!(
            !message.contains("Run `dccmcp search` to copy a valid slug"),
            "non-slug 404 fallback must not be rewritten into slug guidance: {message}"
        );

        server.abort();
    }

    #[test]
    fn extend_skill_hits_filters_incompatible_dcc_candidates() {
        let entry = ServiceEntry::new("maya", "127.0.0.1", 18080);
        let payload = json!({
            "skill_candidates": [
                {
                    "skill_name": "blender-mesh",
                    "dcc": "blender",
                    "matching_tools": ["blender_mesh__extrude"],
                    "description": "Blender only"
                },
                {
                    "skill_name": "maya-scene",
                    "dcc": "maya",
                    "matching_tools": ["maya_scene__get_scene_info"],
                    "description": "Maya scene"
                },
                {
                    "skill_name": "shared-diagnostics",
                    "dcc": "any",
                    "matching_tools": ["dcc_diag__ping"],
                    "description": "Any host"
                }
            ]
        });
        let mut hits = Vec::new();
        extend_skill_hits(&mut hits, &entry, &payload);
        let names: Vec<&str> = hits
            .iter()
            .filter_map(|h| h.get("skill_name").and_then(Value::as_str))
            .collect();
        assert_eq!(names, vec!["maya-scene", "shared-diagnostics"]);
    }

    #[tokio::test]
    async fn local_search_and_describe_use_separated_discovery_url_and_fail_without_it() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        async fn sidecar_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let method = body["method"].as_str().unwrap_or_default();
            let id = body["id"].clone();
            match method {
                "initialize" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "sidecar", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                _ => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": format!("method not found: {method}")}
                }))
                .into_response(),
            }
        }

        async fn discovery_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let method = body["method"].as_str().unwrap_or_default();
            let id = body["id"].clone();
            match method {
                "initialize" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "maya-discovery", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/list" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "maya_scene__get_scene_info",
                            "description": "Get Maya scene info",
                            "inputSchema": {"type": "object"}
                        }]
                    }
                }))
                .into_response(),
                "tools/call" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{"type": "text", "text": r#"{"tools":[{"name":"maya_scene__get_scene_info","description":"Get Maya scene info"}]}"#}],
                        "isError": false
                    }
                }))
                .into_response(),
                _ => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "unknown"}
                }))
                .into_response(),
            }
        }

        let sidecar_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sidecar_addr = sidecar_listener.local_addr().unwrap();
        let sidecar_task = tokio::spawn(async move {
            axum::serve(
                sidecar_listener,
                Router::new().route("/mcp", post(sidecar_handler)),
            )
            .await
            .unwrap()
        });

        let disc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let disc_addr = disc_listener.local_addr().unwrap();
        let disc_task = tokio::spawn(async move {
            axum::serve(
                disc_listener,
                Router::new().route("/mcp", post(discovery_handler)),
            )
            .await
            .unwrap()
        });

        // Negative: sidecar without discovery_mcp_url fails with MissingDiscoveryEndpoint (never total: 0)
        let reg_missing = TempDir::new().unwrap();
        let fr_missing = FileRegistry::new(reg_missing.path()).unwrap();
        let mut entry_missing = ServiceEntry::new("maya", "127.0.0.1", sidecar_addr.port());
        entry_missing
            .metadata
            .insert("dcc_mcp_role".to_string(), "per-dcc-sidecar".to_string());
        entry_missing
            .metadata
            .insert("dispatch_status".to_string(), "ready".to_string());
        entry_missing
            .metadata
            .insert("mcp_url".to_string(), format!("http://{sidecar_addr}/mcp"));
        fr_missing.register(entry_missing).unwrap();

        let err = search_local(
            reg_missing.path().to_path_buf(),
            SearchRequest {
                query: Some("scene".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(5),
                gateway_only: None,
            },
        )
        .await
        .expect_err("dispatch-only sidecar without discovery_mcp_url must fail");
        assert!(
            is_direct_discovery_unsupported(&err),
            "unexpected err: {err:?}"
        );

        // Positive: separated discovery_mcp_url succeeds for both search and describe
        let reg_ok = TempDir::new().unwrap();
        let fr_ok = FileRegistry::new(reg_ok.path()).unwrap();
        let mut entry_ok = ServiceEntry::new("maya", "127.0.0.1", sidecar_addr.port());
        let ok_id = entry_ok.instance_id.to_string();
        let ok_short = ok_id[..8].to_string();
        entry_ok
            .metadata
            .insert("dcc_mcp_role".to_string(), "per-dcc-sidecar".to_string());
        entry_ok
            .metadata
            .insert("dispatch_status".to_string(), "ready".to_string());
        entry_ok
            .metadata
            .insert("mcp_url".to_string(), format!("http://{sidecar_addr}/mcp"));
        entry_ok.metadata.insert(
            "discovery_mcp_url".to_string(),
            format!("http://{disc_addr}/mcp"),
        );
        fr_ok.register(entry_ok).unwrap();

        let search_res = search_local(
            reg_ok.path().to_path_buf(),
            SearchRequest {
                query: Some("scene".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(5),
                gateway_only: None,
            },
        )
        .await
        .expect("separated discovery_mcp_url search succeeds");
        assert_eq!(search_res["total"], 1);
        let slug = format!("maya.{ok_short}.maya_scene__get_scene_info");
        let desc_res = describe_local(reg_ok.path().to_path_buf(), slug)
            .await
            .expect("separated discovery_mcp_url describe succeeds");
        assert_eq!(desc_res["tool"]["name"], "maya_scene__get_scene_info");

        sidecar_task.abort();
        disc_task.abort();
    }

    #[tokio::test]
    async fn local_search_with_real_core_server_keeps_untyped_and_cross_dcc_tools_on_mixed_hit() {
        use dcc_mcp_actions::{ToolMeta, ToolRegistry};
        use dcc_mcp_http::{McpHttpConfig, McpHttpServer};
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use std::sync::Arc;
        use tempfile::TempDir;

        let registry = Arc::new(ToolRegistry::new());
        registry.register_action(ToolMeta {
            name: "maya_scene__echo_probe".to_string(),
            description: "Maya echo probe".to_string(),
            dcc: "maya".to_string(),
            ..ToolMeta::default()
        });
        registry.register_action(ToolMeta {
            name: "untyped_echo__echo_probe".to_string(),
            description: "Untyped echo probe".to_string(),
            dcc: String::new(),
            ..ToolMeta::default()
        });
        registry.register_action(ToolMeta {
            name: "blender_mesh__echo_probe".to_string(),
            description: "Blender echo probe".to_string(),
            dcc: "blender".to_string(),
            ..ToolMeta::default()
        });

        let config = McpHttpConfig::default().with_port(0);
        let server = McpHttpServer::new(registry, config);
        let handle = server.start().await.expect("start real core MCP server");

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", handle.port);
        entry.metadata.insert(
            "mcp_url".to_string(),
            format!("http://127.0.0.1:{}/mcp", handle.port),
        );
        file_registry.register(entry).unwrap();

        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("echo_probe".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(25),
                gateway_only: None,
            },
        )
        .await
        .expect("mixed-hit local search against real core server succeeds");

        let hit_names: Vec<&str> = result["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|hit| hit["backend_tool"].as_str())
            .collect();
        assert!(
            hit_names.contains(&"maya_scene__echo_probe"),
            "missing Maya tool in {result}"
        );
        assert!(
            hit_names.contains(&"untyped_echo__echo_probe"),
            "missing untyped loaded tool in {result}"
        );
        assert!(
            hit_names.contains(&"blender_mesh__echo_probe"),
            "missing cross-DCC loaded tool in {result}"
        );

        handle.shutdown().await;
    }

    /// A `search_tools` hit (registered name) and a `tools/list` hit (bare
    /// skill-prefix-stripped alias) are one tool: the duplicate must not
    /// consume a result slot that belongs to another match.
    #[test]
    fn merge_tool_hits_collapses_bare_alias_before_applying_limit() {
        let mut payload = json!({
            "tools": [
                {
                    "name": "maya_animation__set_keyframe",
                    "description": "Set keyframe",
                    "skill_name": "maya-animation"
                }
            ]
        });
        let from_list = vec![
            json!({
                "name": "set_keyframe",
                "description": "Set keyframe",
                "_meta": {"dcc": {"skill_name": "maya-animation"}}
            }),
            json!({
                "name": "maya_animation__get_keyframe",
                "description": "Get keyframe",
                "skill_name": "maya-animation"
            }),
        ];
        merge_tool_hits_into_payload(&mut payload, from_list, 2);
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names.len(),
            2,
            "duplicate alias must not steal a slot: {payload}"
        );
        assert!(names.contains(&"maya_animation__set_keyframe"));
        assert!(
            names.contains(&"maya_animation__get_keyframe"),
            "distinct tool was squeezed out by the alias duplicate: {payload}"
        );
    }

    /// A loaded tool that matches only via Core metadata (category / tag)
    /// must survive even when its DCC is empty and the instance is filtered.
    /// The CLI keeps Core's unfiltered loaded-tool search, then applies the
    /// DCC pre-filter only to unloaded skill candidates.
    #[tokio::test]
    async fn local_search_with_real_core_server_keeps_metadata_only_loaded_tool() {
        use dcc_mcp_actions::{ToolMeta, ToolRegistry};
        use dcc_mcp_http::{McpHttpConfig, McpHttpServer};
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use std::sync::Arc;
        use tempfile::TempDir;

        let registry = Arc::new(ToolRegistry::new());
        registry.register_action(ToolMeta {
            name: "utility__tagged_probe".to_string(),
            description: "A generic utility".to_string(),
            category: "widget".to_string(),
            tags: vec!["sentinel-marker".to_string()],
            dcc: String::new(),
            ..ToolMeta::default()
        });

        let config = McpHttpConfig::default().with_port(0);
        let server = McpHttpServer::new(registry, config);
        let handle = server.start().await.expect("start real core MCP server");

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", handle.port);
        entry.metadata.insert(
            "mcp_url".to_string(),
            format!("http://127.0.0.1:{}/mcp", handle.port),
        );
        file_registry.register(entry).unwrap();

        // "sentinel-marker" only appears in the tool's tags; name and
        // description do not contain it, and the tool has an empty DCC.
        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("sentinel-marker".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(25),
                gateway_only: None,
            },
        )
        .await
        .expect("metadata-only search against real core server succeeds");

        let hit_names: Vec<&str> = result["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|hit| hit["backend_tool"].as_str())
            .collect();
        assert!(
            hit_names.contains(&"utility__tagged_probe"),
            "loaded tool matching only by tag/DCC was lost: {result}"
        );

        handle.shutdown().await;
    }

    /// Core may publish a skill action under a bare name on `tools/list`
    /// while `search_tools` reports its registered `<skill>__<action>` name.
    /// With a tight limit the duplicate must not squeeze out another match.
    #[tokio::test]
    async fn local_search_with_real_core_server_dedups_bare_alias_before_limit() {
        use dcc_mcp_actions::{ToolMeta, ToolRegistry};
        use dcc_mcp_http::{McpHttpConfig, McpHttpServer};
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use std::sync::Arc;
        use tempfile::TempDir;

        let registry = Arc::new(ToolRegistry::new());
        // Two distinct actions in the same skill. Core publishes unique bare
        // names on `tools/list`; `search_tools` uses the registered names.
        registry.register_action(ToolMeta {
            name: "probe_skill__alpha_probe".to_string(),
            description: "Alpha probe".to_string(),
            skill_name: Some("probe-skill".to_string()),
            ..ToolMeta::default()
        });
        registry.register_action(ToolMeta {
            name: "probe_skill__beta_probe".to_string(),
            description: "Beta probe".to_string(),
            skill_name: Some("probe-skill".to_string()),
            ..ToolMeta::default()
        });

        let config = McpHttpConfig::default().with_port(0);
        let server = McpHttpServer::new(registry, config);
        let handle = server.start().await.expect("start real core MCP server");

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", handle.port);
        entry.metadata.insert(
            "mcp_url".to_string(),
            format!("http://127.0.0.1:{}/mcp", handle.port),
        );
        file_registry.register(entry).unwrap();

        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("probe".to_string()),
                dcc_type: None,
                instance_id: None,
                limit: Some(2),
                gateway_only: None,
            },
        )
        .await
        .expect("alias-dedup search against real core server succeeds");

        let hit_names: Vec<&str> = result["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|hit| hit["backend_tool"].as_str())
            .collect();
        // Core publishes these skill actions under bare names on `tools/list`.
        // Both distinct tools must survive the tight limit, whether the CLI
        // keeps the registered or the bare form; no alias may consume a slot.
        let has = |bare: &str, registered: &str| {
            hit_names.contains(&bare) || hit_names.contains(&registered)
        };
        assert!(
            has("alpha_probe", "probe_skill__alpha_probe")
                && has("beta_probe", "probe_skill__beta_probe"),
            "bare aliases squeezed out a distinct tool under limit=2: {result}"
        );

        handle.shutdown().await;
    }

    /// Distinct registered actions sharing a `__` suffix must never collapse:
    /// only a verifiable skill binding authorizes stripping a skill prefix.
    #[test]
    fn merge_tool_hits_keeps_distinct_registered_actions_with_same_suffix() {
        let mut payload = json!({
            "tools": [
                {
                    "name": "custom__paint_layer",
                    "description": "Custom paint layer action"
                },
                {
                    "name": "paint_layer",
                    "description": "Standalone paint layer action"
                }
            ]
        });
        let from_list = vec![json!({
            "name": "paint_layer",
            "description": "Standalone paint layer action"
        })];
        merge_tool_hits_into_payload(&mut payload, from_list, 10);
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"custom__paint_layer"));
        assert!(names.contains(&"paint_layer"));
        assert_eq!(names.len(), 2, "distinct actions must survive: {payload}");
    }

    /// Core's DCC-scoped `search_skills` scans only the exact-DCC shard; the
    /// union of both calls must keep `any`/empty-DCC candidates, and the CLI
    /// must drop incompatible ones before applying the result limit.
    #[test]
    fn finalize_search_payload_unions_candidates_and_filters_dcc_before_limit() {
        let mut payload = json!({
            "tools": [],
            "skill_candidates": [
                {"skill_name": "blender-only", "dcc": "blender"},
                {"skill_name": "maya-only", "dcc": "maya"},
                {"skill_name": "generic-any", "dcc": "any"},
                {"skill_name": "untyped", "dcc": ""}
            ]
        });
        let dcc_scoped = json!({
            "skill_candidates": [
                {"skill_name": "blender-only", "dcc": "blender"},
                {"skill_name": "maya-only", "dcc": "maya"}
            ]
        });
        // The DCC-scoped result is a strict subset here; merging must not
        // overwrite the full result (which carries generic-any/untyped rows).
        assert_eq!(dcc_scoped["skill_candidates"].as_array().unwrap().len(), 2);
        merge_skill_candidates(&mut payload, &dcc_scoped);
        assert!(
            payload["skill_candidates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["skill_name"] == "generic-any"),
            "full result's any-DCC candidate was overwritten: {payload}"
        );
        // The incompatible blender row sorts first; if truncation happened
        // before the DCC filter it would steal a slot from generic-any.
        finalize_search_payload(&mut payload, 2, "maya");
        let names: Vec<&str> = payload["skill_candidates"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["skill_name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["maya-only", "generic-any"],
            "compatible any/empty-DCC candidates must survive the limit: {payload}"
        );
        assert_eq!(payload["total"], 2);
    }

    /// End-to-end: Core's DCC-scoped query only returns exact-DCC candidates.
    /// A generic (`dcc: any`) unloaded skill must still surface in `search_local`.
    #[tokio::test]
    async fn local_search_keeps_generic_unloaded_skill_from_full_result() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "initialize" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/call" => {
                    let args = body
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    // Mimic Core's dcc-shard fast path: the scoped query sees
                    // only exact-DCC skills; the unscoped query sees compatible
                    // generic skills. Keep the sources distinct so the test
                    // proves both are unioned rather than one replacing the
                    // other.
                    let dcc = args.get("dcc").and_then(Value::as_str).unwrap_or_default();
                    let candidates = if dcc.eq_ignore_ascii_case("maya") {
                        vec![json!({
                            "kind": "skill_candidate",
                            "skill_name": "maya-toolkit",
                            "dcc": "maya",
                            "description": "Maya toolkit",
                            "matching_tools": [],
                            "requires_load_skill": true
                        })]
                    } else {
                        vec![json!({
                            "kind": "skill_candidate",
                            "skill_name": "generic-toolkit",
                            "dcc": "any",
                            "description": "Generic toolkit",
                            "matching_tools": [],
                            "requires_load_skill": true
                        })]
                    };
                    let payload = json!({ "tools": [], "skill_candidates": candidates });
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": false,
                            "content": [{"type": "text", "text": payload.to_string()}]
                        }
                    }))
                    .into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("toolkit".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(10),
                gateway_only: None,
            },
        )
        .await
        .expect("local search succeeds");

        let skills: Vec<&str> = result["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["skill_name"].as_str())
            .collect();
        assert!(
            skills.contains(&"generic-toolkit"),
            "generic any-DCC skill lost by dcc-scoped overwrite: {result}"
        );
        assert!(skills.contains(&"maya-toolkit"));

        server.abort();
    }

    /// Core truncates candidates by name before returning. With `limit=1`, an
    /// earlier Blender skill fills the page and the Maya-scoped query sees no
    /// skill (its shard lacks `any`). The CLI must fetch a full candidate page
    /// and apply DCC compatibility before its own budget.
    #[tokio::test]
    async fn local_search_recovers_generic_skill_after_upstream_truncation() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "initialize" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/call" => {
                    let args = body
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let dcc = args.get("dcc").and_then(Value::as_str).unwrap_or_default();
                    let page = args.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize;
                    // Core sorts by skill name then truncates to `page`.
                    let all = [
                        json!({
                            "kind": "skill_candidate",
                            "skill_name": "a-blender-toolkit",
                            "dcc": "blender",
                            "description": "Blender toolkit",
                            "matching_tools": [],
                            "requires_load_skill": true
                        }),
                        json!({
                            "kind": "skill_candidate",
                            "skill_name": "z-shared-toolkit",
                            "dcc": "any",
                            "description": "Shared toolkit",
                            "matching_tools": [],
                            "requires_load_skill": true
                        }),
                    ];
                    // DCC-scoped query reads only the exact-DCC shard (neither
                    // skill is in the blender shard for a maya query).
                    let candidates: Vec<Value> = if dcc.eq_ignore_ascii_case("maya") {
                        Vec::new()
                    } else {
                        let mut kept = all.to_vec();
                        kept.truncate(page);
                        kept
                    };
                    let tools: Vec<Value> = Vec::new();
                    let payload = json!({ "tools": tools, "skill_candidates": candidates });
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": false,
                            "content": [{"type": "text", "text": payload.to_string()}]
                        }
                    }))
                    .into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("toolkit".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(1),
                gateway_only: None,
            },
        )
        .await
        .expect("local search succeeds");

        let skills: Vec<&str> = result["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["skill_name"].as_str())
            .collect();
        assert!(
            skills.contains(&"z-shared-toolkit"),
            "compatible generic skill lost to upstream truncation: {result}"
        );

        server.abort();
    }

    /// Each registered action must count once against the limit. A bare
    /// `tools/list` row for one action must not displace a different action,
    /// but its bare/registered pair must collapse to a single slot.
    #[test]
    fn dedup_bare_and_registered_form_share_one_slot() {
        let mut payload = json!({
            "tools": [
                {"name": "probe_skill__alpha_probe", "skill_name": "probe-skill"},
                {"name": "probe_skill__zeta_probe", "skill_name": "probe-skill"}
            ]
        });
        // Core's tools/list publishes bare aliases for both actions, with an
        // explicit skill binding that authorizes collapsing the pair.
        let from_list = vec![
            json!({
                "name": "alpha_probe",
                "description": "Core bare alias",
                "_meta": {"dcc": {"skill_name": "probe-skill"}}
            }),
            json!({
                "name": "zeta_probe",
                "description": "Core bare alias",
                "_meta": {"dcc": {"skill_name": "probe-skill"}}
            }),
        ];
        merge_tool_hits_into_payload(&mut payload, from_list, 2);
        // Each action occupies one slot: both distinct registered tools survive.
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"probe_skill__alpha_probe"));
        assert!(names.contains(&"probe_skill__zeta_probe"));
        assert!(
            !names
                .iter()
                .any(|n| n.contains("alpha_probe") && *n != "probe_skill__alpha_probe"),
            "bare alias must not consume an extra slot: {payload}"
        );

        // A bare alias with an explicit skill binding owned by a registered
        // action collapses; an unbound bare name stays a distinct action.
        assert!(same_registered_action(
            &json!({"name": "probe_skill__alpha_probe", "skill_name": "probe-skill"}),
            &json!({
                "name": "alpha_probe",
                "_meta": {"dcc": {"skill_name": "probe-skill"}}
            })
        ));
        assert!(!same_registered_action(
            &json!({"name": "probe_skill__alpha_probe", "skill_name": "probe-skill"}),
            &json!({"name": "alpha_probe"})
        ));
        assert!(!same_registered_action(
            &json!({"name": "custom__paint_layer", "description": "Custom action"}),
            &json!({"name": "paint_layer", "description": "Standalone action"})
        ));

        // A list row with its own different skill binding is an independent
        // action, even though its bare name matches a registered action.
        assert!(!same_registered_action(
            &json!({"name": "custom__paint_layer", "skill_name": "custom"}),
            &json!({
                "name": "paint_layer",
                "_meta": {"dcc": {"skill_name": "studio"}}
            })
        ));
        // Separator variants with the same normalized name stay distinct.
        assert!(!same_registered_action(
            &json!({"name": "paint-layer"}),
            &json!({"name": "paint_layer"})
        ));

        // Bound bare aliases must use the registered action's published
        // spelling: `custom__paint-layer` is a distinct action from a bare
        // `paint_layer`, even though normalizing would match their suffixes.
        assert!(!same_registered_action(
            &json!({"name": "custom__paint-layer", "skill_name": "custom"}),
            &json!({
                "name": "paint_layer",
                "_meta": {"dcc": {"skill_name": "custom"}}
            })
        ));
    }

    /// A registered hyphenated action and an inventory row whose bare name
    /// differs only by separator are distinct; the inventory row must not be
    /// collapsed into the registered action.
    #[test]
    fn merge_tool_hits_keeps_bound_hyphen_and_underscore_variants() {
        let mut payload = json!({
            "tools": [
                {
                    "name": "custom__paint-layer",
                    "skill_name": "custom"
                }
            ]
        });
        let from_list = vec![json!({
            "name": "paint_layer",
            "description": "Distinct action",
            "_meta": {"dcc": {"skill_name": "custom"}}
        })];
        merge_tool_hits_into_payload(&mut payload, from_list, 2);
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names.len(),
            2,
            "separator variants collapsed into one action: {payload}"
        );
        assert!(names.contains(&"custom__paint-layer"));
        assert!(names.contains(&"paint_layer"));
    }

    /// A failed DCC-scoped `search_tools` call must not be silently ignored.
    #[tokio::test]
    async fn local_search_errors_when_scoped_candidate_query_fails() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "initialize" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/call" => {
                    let args = body
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    if args.get("dcc").is_some() {
                        // Scoped candidate query fails on the wire.
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32603, "message": "shard unavailable"}
                        }))
                        .into_response()
                    } else {
                        let payload = json!({ "tools": [], "skill_candidates": [] });
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": false,
                                "content": [{"type": "text", "text": payload.to_string()}]
                            }
                        }))
                        .into_response()
                    }
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let err = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("toolkit".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(5),
                gateway_only: None,
            },
        )
        .await
        .expect_err("scoped candidate query failure must not be swallowed");
        assert!(
            err.to_string().contains("skill candidates"),
            "unexpected error: {err}"
        );

        server.abort();
    }

    /// When the primary Core page already fills the caller's limit, a later
    /// scoped candidate failure must not discard that usable page.
    #[tokio::test]
    async fn local_search_keeps_full_core_page_when_candidate_query_fails() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "initialize" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/call" => {
                    let args = body
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    if args.get("dcc").is_some() {
                        // Any later scoped candidate query fails on the wire.
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32603, "message": "shard unavailable"}
                        }))
                        .into_response()
                    } else {
                        // Primary page already fills a tight limit.
                        let payload = json!({
                            "tools": [{"kind": "tool", "name": "echo", "description": "Echo"}],
                            "skill_candidates": []
                        });
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": false,
                                "content": [{"type": "text", "text": payload.to_string()}]
                            }
                        }))
                        .into_response()
                    }
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("echo".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(1),
                gateway_only: None,
            },
        )
        .await
        .expect("full Core page must survive a later candidate failure");
        assert_eq!(result["hits"][0]["backend_tool"], "echo");

        server.abort();
    }

    /// Primary `search_tools` fails with an MCP isError carrying a JSON text
    /// body, and a scoped query would fail on the wire. The `tools/list`
    /// recovery must still run and return the matching loaded tool.
    #[tokio::test]
    async fn local_search_recovers_via_tools_list_when_primary_and_scoped_fail() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tempfile::TempDir;

        #[derive(Clone, Default)]
        struct Calls(Arc<AtomicUsize>);

        async fn mcp_handler(
            axum::extract::State(calls): axum::extract::State<Calls>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "initialize" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/list" => {
                    calls.0.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"tools": [{
                            "name": "test_echo__echo",
                            "description": "Echo input payload",
                            "inputSchema": {"type": "object"}
                        }]}
                    }))
                    .into_response()
                }
                "tools/call" => {
                    // Simulate a failed primary search_tools only; a scoped
                    // query (with `dcc`) would fail on the wire too.
                    let args = body
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    if args.get("dcc").is_some() {
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32603, "message": "shard down"}
                        }))
                        .into_response()
                    } else {
                        let payload = json!({"error": "primary failed", "tools": []});
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": true,
                                "content": [{"type": "text", "text": payload.to_string()}]
                            }
                        }))
                        .into_response()
                    }
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let calls = Calls::default();
        let app = Router::new()
            .route("/mcp", post(mcp_handler))
            .with_state(calls.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("echo".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(5),
                gateway_only: None,
            },
        )
        .await
        .expect("tools/list recovery succeeds despite isError primary");
        assert_eq!(result["hits"][0]["backend_tool"], "test_echo__echo");
        assert!(calls.0.load(Ordering::SeqCst) >= 1);

        server.abort();
    }

    /// A `-32601` from a candidate query must keep its typed error so the
    /// control plane can fall back to the gateway.
    #[tokio::test]
    async fn scoped_candidate_method_not_found_stays_typed() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "initialize" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/call" => {
                    let args = body
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    if args.get("dcc").is_some() {
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": "no discovery"}
                        }))
                        .into_response()
                    } else {
                        let payload = json!({ "tools": [], "skill_candidates": [] });
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": false,
                                "content": [{"type": "text", "text": payload.to_string()}]
                            }
                        }))
                        .into_response()
                    }
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // Exercise the candidate query helper directly so the typed error can
        // be asserted without the outer tools/list recovery consuming it.
        let url = format!("http://{addr}/mcp");
        let mut payload = json!({ "tools": [], "skill_candidates": [] });
        let err = merge_candidates_for_dcc(&url, "anything", "maya", usize::MAX, &mut payload)
            .await
            .expect_err("scoped -32601 must surface");
        assert!(
            is_direct_discovery_unsupported(&err),
            "typed -32601 lost through candidate query context: {err}"
        );

        server.abort();
    }

    /// Core treats `dcc=""` as no filter, so an extra empty-shard query only
    /// repeats the capped unscoped page. An empty-DCC skill ranked past the
    /// cap must still be recalled through the relevance-ranked skill search.
    #[tokio::test]
    async fn local_search_recovers_empty_dcc_skill_past_tool_page_cap() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use tempfile::TempDir;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            match body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "initialize" => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response(),
                "notifications/initialized" => {
                    (StatusCode::ACCEPTED, Json(json!({}))).into_response()
                }
                "tools/call" => {
                    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
                    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let dcc = args.get("dcc").and_then(Value::as_str).unwrap_or_default();
                    let payload = if name == "search_skills" {
                        // Relevance search surfaces the empty-DCC skill by
                        // query, independent of the name-sorted tool page.
                        json!({
                            "skills": [{
                                "name": "generic-toolkit",
                                "description": "Generic toolkit",
                                "dcc": "",
                                "loaded": false,
                                "tools": 1,
                                "tags": [],
                                "search_hint": "toolkit"
                            }]
                        })
                    } else if dcc.eq_ignore_ascii_case("maya") {
                        // Exact-DCC shard has no compatible skill.
                        json!({ "tools": [], "skill_candidates": [] })
                    } else if dcc.eq_ignore_ascii_case("any") {
                        json!({ "tools": [], "skill_candidates": [] })
                    } else {
                        // Unscoped page capped by 100 incompatible blender
                        // candidates; the empty-DCC skill is rank 101.
                        let mut candidates: Vec<Value> = (0..100)
                            .map(|i| {
                                json!({
                                    "kind": "skill_candidate",
                                    "skill_name": format!("blender-{i:03}"),
                                    "dcc": "blender",
                                    "description": "Incompatible",
                                    "matching_tools": [],
                                    "requires_load_skill": true
                                })
                            })
                            .collect();
                        let page =
                            args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
                        candidates.truncate(page);
                        json!({ "tools": [], "skill_candidates": candidates })
                    };
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": false,
                            "content": [{"type": "text", "text": payload.to_string()}]
                        }
                    }))
                    .into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", 0);
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let result = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("toolkit".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(5),
                gateway_only: None,
            },
        )
        .await
        .expect("local search succeeds");

        let skills: Vec<&str> = result["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["skill_name"].as_str())
            .collect();
        assert!(
            skills.contains(&"generic-toolkit"),
            "empty-DCC skill beyond tool page cap was lost: {result}"
        );

        server.abort();
    }

    /// A bare `tools/list` row with no skill binding may be a standalone
    /// action even when a registered `<skill>__<action>` ends in the same
    /// bare name. With no binding to prove they are the same action, both
    /// must survive; and a list-only row must never sort ahead of a Core hit.
    #[test]
    fn merge_tool_hits_keeps_unbound_standalone_action_and_core_first() {
        let mut payload = json!({
            "tools": [
                {
                    "name": "custom__paint_layer",
                    "description": "Custom paint layer action",
                    "skill_name": "custom"
                }
            ]
        });
        let from_list = vec![
            // Unbound list row: an independent standalone action, not an
            // alias of `custom__paint_layer`.
            json!({
                "name": "paint_layer",
                "description": "Standalone paint layer action"
            }),
        ];
        merge_tool_hits_into_payload(&mut payload, from_list, 2);
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(
            names.contains(&"custom__paint_layer"),
            "Core match lost: {payload}"
        );
        assert!(
            names.contains(&"paint_layer"),
            "unbound standalone action swallowed as alias: {payload}"
        );
        assert_eq!(
            names.len(),
            2,
            "exactly two distinct actions expected: {payload}"
        );
    }

    /// An inventory-only `tools/list` row that sorts before a Core match must
    /// not displace the Core match under a tight limit.
    #[test]
    fn merge_tool_hits_keeps_core_match_ahead_of_inventory_only_row() {
        let mut payload = json!({
            "tools": [
                {"name": "custom__paint_layer", "skill_name": "custom"}
            ]
        });
        let from_list = vec![json!({
            "name": "aaa_inventory_only",
            "description": "Loose inventory match"
        })];
        merge_tool_hits_into_payload(&mut payload, from_list, 1);
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["custom__paint_layer"],
            "inventory-only row outranked the Core match: {payload}"
        );
    }

    /// When both `search_skills` and the unscoped `search_tools` page are
    /// capped by 100 incompatible hits, an empty-DCC skill matching the query
    /// must still be recovered through the uncapped `list_skills` net.
    #[tokio::test]
    async fn merge_candidates_recovers_empty_dcc_skill_when_both_pages_cap() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            let payload = match body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "initialize" => {
                    return Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": {"tools": {"listChanged": true}},
                            "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                        }
                    }))
                    .into_response();
                }
                "notifications/initialized" => {
                    return (StatusCode::ACCEPTED, Json(json!({}))).into_response();
                }
                "tools/call" => {
                    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
                    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                    if name == "list_skills" {
                        // Mirror pinned Core: name-sorted catalog, capped at 50
                        // per page with `next_offset`. The compatible empty-DCC
                        // skill sorts into the second page. Only the explicit
                        // projection carries `tags`/`search_hint`; the default
                        // compact projection omits them.
                        let args = params
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let cap = args
                            .get("limit")
                            .and_then(Value::as_u64)
                            .unwrap_or(50)
                            .min(50) as usize;
                        let offset =
                            args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let has_fields = args.get("fields").is_some();
                        let mut all: Vec<Value> = (0..100)
                            .map(|i| {
                                json!({
                                    "name": format!("blender-{i:03}"),
                                    "description": "Incompatible",
                                    "dcc": "blender",
                                    "loaded": false,
                                    "tool_count": 1,
                                    "tags": if has_fields { json!([]) } else { json!(null) },
                                    "search_hint": if has_fields { json!("incompatible") } else { json!(null) }
                                })
                            })
                            .collect();
                        // Name/description deliberately lack the query term:
                        // the only signal is `search_hint`, which the compact
                        // default projection omits. The explicit field request
                        // is what makes this skill discoverable.
                        all.push(json!({
                            "name": "generic-toolkit",
                            "description": "Generic utilities",
                            "dcc": "",
                            "loaded": false,
                            "tool_count": 1,
                            "tags": if has_fields { json!([]) } else { json!(null) },
                            "search_hint": if has_fields { json!("toolkit retopology") } else { json!(null) }
                        }));
                        all.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
                        let end = (offset + cap).min(all.len());
                        let page = all[offset.min(all.len())..end].to_vec();
                        let mut out = json!({
                            "skills": page,
                            "total": all.len(),
                            "offset": offset,
                            "truncated": end < all.len(),
                        });
                        if end < all.len() {
                            out["next_offset"] = json!(end);
                        }
                        out
                    } else if name == "search_skills" {
                        // Relevance page also capped by 100 incompatible hits.
                        json!({
                            "skills": (0..100)
                                .map(|i| json!({
                                    "name": format!("blender-{i:03}"),
                                    "description": "Incompatible",
                                    "dcc": "blender",
                                    "loaded": false,
                                    "tags": [],
                                    "search_hint": "incompatible"
                                }))
                                .collect::<Vec<_>>()
                        })
                    } else {
                        // `search_tools` for `maya`/`any` has no candidates; the
                        // unscoped page is capped by incompatible entries.
                        let dcc = params
                            .get("arguments")
                            .and_then(|a| a.get("dcc"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if !dcc.is_empty() {
                            json!({ "tools": [], "skill_candidates": [] })
                        } else {
                            json!({
                                "tools": [],
                                "skill_candidates": (0..100)
                                    .map(|i| json!({
                                        "kind": "skill_candidate",
                                        "skill_name": format!("blender-{i:03}"),
                                        "dcc": "blender"
                                    }))
                                    .collect::<Vec<_>>()
                            })
                        }
                    }
                }
                _ => return StatusCode::NOT_FOUND.into_response(),
            };
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "isError": false,
                    "content": [{"type": "text", "text": payload.to_string()}]
                }
            }))
            .into_response()
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let url = format!("http://{addr}/mcp");
        let mut payload = json!({ "tools": [], "skill_candidates": [] });
        // `retopology` appears only in the requested `search_hint`, proving
        // the explicit projection is used and the second page is scanned.
        let scan_complete =
            merge_candidates_for_dcc(&url, "retopology", "maya", usize::MAX, &mut payload)
                .await
                .expect("candidate merge succeeds");
        assert!(
            !scan_complete,
            "101 skills span three pages; the scan must report completion"
        );
        let skills: Vec<&str> = payload["skill_candidates"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["skill_name"].as_str())
            .collect();
        assert!(
            skills.contains(&"generic-toolkit"),
            "empty-DCC skill missed when both pages capped: {payload}"
        );

        server.abort();
    }

    /// An unbound bare alias of an already-claimed Core action must rank
    /// behind a genuinely distinct inventory match, so a tight limit keeps
    /// both the Core hit and the independent tool.
    #[test]
    fn unbound_alias_does_not_displace_distinct_inventory_match() {
        let mut payload = json!({
            "tools": [
                {
                    "name": "shape__alpha_paint_layer",
                    "skill_name": "shape"
                }
            ]
        });
        let from_list = vec![
            // Unbound bare alias of the Core hit above.
            json!({"name": "alpha_paint_layer", "description": "Bare alias"}),
            // A distinct inventory-only action.
            json!({"name": "zeta_paint_layer", "description": "Independent action"}),
        ];
        merge_tool_hits_into_payload(&mut payload, from_list, 2);
        let names: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(
            names.contains(&"shape__alpha_paint_layer"),
            "Core hit lost: {payload}"
        );
        assert!(
            names.contains(&"zeta_paint_layer"),
            "distinct action displaced by a bare alias: {payload}"
        );
        assert_eq!(names.len(), 2);
        assert!(
            !names.contains(&"alpha_paint_layer"),
            "redundant alias consumed a slot: {payload}"
        );
    }

    /// A bare alias of a Core hit must not consume the shared tool budget
    /// before a compatible skill candidate is admitted by finalization.
    #[test]
    fn unbound_alias_leaves_room_for_compatible_skill_candidate() {
        let mut payload = json!({
            "tools": [
                {
                    "kind": "tool",
                    "name": "probe_skill__alpha_probe",
                    "skill_name": "probe-skill"
                }
            ],
            "skill_candidates": [
                {
                    "kind": "skill_candidate",
                    "skill_name": "compatible-toolkit",
                    "dcc": "",
                    "description": "Compatible empty-DCC skill"
                }
            ]
        });
        let from_list = vec![json!({
            "name": "alpha_probe",
            "description": "Unbound bare alias of the Core hit"
        })];
        merge_tool_hits_into_payload(&mut payload, from_list, 2);
        finalize_search_payload(&mut payload, 2, "maya");
        let tools: Vec<&str> = payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        let candidates: Vec<&str> = payload["skill_candidates"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["skill_name"].as_str())
            .collect();
        assert_eq!(
            tools,
            vec!["probe_skill__alpha_probe"],
            "bare alias took a shared-quota slot: {payload}"
        );
        assert_eq!(
            candidates,
            vec!["compatible-toolkit"],
            "compatible skill candidate lost its slot: {payload}"
        );
    }

    /// When the bounded catalog scan stops with pages still to read, the
    /// helper must report truncation so callers can mark results incomplete.
    #[tokio::test]
    async fn merge_candidates_reports_truncation_at_page_budget() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            let method = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if method == "initialize" {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response();
            }
            if method == "notifications/initialized" {
                return (StatusCode::ACCEPTED, Json(json!({}))).into_response();
            }
            if method != "tools/call" {
                return StatusCode::NOT_FOUND.into_response();
            }
            let name = body
                .get("params")
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let payload = if name == "list_skills" {
                let args = body.get("params").and_then(|p| p.get("arguments"));
                let offset = args
                    .and_then(|a| a.get("offset"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                // Always report another page, even past the budget.
                json!({
                    "skills": [],
                    "total": 10_000,
                    "offset": offset,
                    "next_offset": offset + 50,
                })
            } else {
                json!({ "tools": [], "skill_candidates": [] })
            };
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "isError": false,
                    "content": [{"type": "text", "text": payload.to_string()}]
                }
            }))
            .into_response()
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let url = format!("http://{addr}/mcp");
        let mut payload = json!({ "tools": [], "skill_candidates": [] });
        let truncated = merge_candidates_for_dcc(&url, "toolkit", "maya", usize::MAX, &mut payload)
            .await
            .expect("candidate merge succeeds");
        assert!(
            truncated,
            "bounded catalog scan must report truncation when pages remain"
        );

        server.abort();
    }

    /// Once the compatible query-matching prefix fills the caller's budget,
    /// the bounded `list_skills` scan must stop instead of issuing all twenty
    /// sequential pages. Later pages can only append, so they cannot change
    /// the returned hit.
    #[tokio::test]
    async fn merge_candidates_stops_scan_when_compatible_prefix_fills_budget() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone, Default)]
        struct Pages(Arc<AtomicUsize>);

        async fn mcp_handler(
            axum::extract::State(pages): axum::extract::State<Pages>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            let method = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if method == "initialize" {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response();
            }
            if method == "notifications/initialized" {
                return (StatusCode::ACCEPTED, Json(json!({}))).into_response();
            }
            if method != "tools/call" {
                return StatusCode::NOT_FOUND.into_response();
            }
            let name = body
                .get("params")
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let payload = if name == "list_skills" {
                let count = pages.0.fetch_add(1, Ordering::SeqCst);
                if count == 0 {
                    // First page supplies one compatible, query-matching skill
                    // and advertises more pages that must never be requested.
                    json!({
                        "skills": [{
                            "name": "toolkit-alpha",
                            "dcc": "",
                            "loaded": false,
                            "description": "A toolkit matching the query",
                            "tags": ["toolkit"]
                        }],
                        "total": 10_000,
                        "offset": 0,
                        "next_offset": 50,
                    })
                } else {
                    json!({
                        "skills": [],
                        "total": 10_000,
                        "offset": count * 50,
                        "next_offset": (count + 1) * 50,
                    })
                }
            } else {
                json!({ "tools": [], "skill_candidates": [] })
            };
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "isError": false,
                    "content": [{"type": "text", "text": payload.to_string()}]
                }
            }))
            .into_response()
        }

        let pages = Pages::default();
        let app = Router::new()
            .route("/mcp", post(mcp_handler))
            .with_state(pages.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let url = format!("http://{addr}/mcp");
        let mut payload = json!({ "tools": [], "skill_candidates": [] });
        let truncated = merge_candidates_for_dcc(&url, "toolkit", "maya", 1, &mut payload)
            .await
            .expect("candidate merge succeeds");
        assert!(!truncated, "scan stopped before any known page went unread");
        assert_eq!(
            pages.0.load(Ordering::SeqCst),
            1,
            "scan must stop once the compatible prefix fills the budget"
        );

        server.abort();
    }

    /// A failed continuation of a known next page must mark the scan
    /// incomplete; the initial call stays best-effort for servers without
    /// `list_skills`.
    #[tokio::test]
    async fn merge_candidates_reports_truncation_when_continuation_fails() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;

        async fn mcp_handler(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            let method = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if method == "initialize" {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {"listChanged": true}},
                        "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                    }
                }))
                .into_response();
            }
            if method == "notifications/initialized" {
                return (StatusCode::ACCEPTED, Json(json!({}))).into_response();
            }
            if method != "tools/call" {
                return StatusCode::NOT_FOUND.into_response();
            }
            let name = body
                .get("params")
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if name != "list_skills" {
                let payload = json!({ "tools": [], "skill_candidates": [] });
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": false,
                        "content": [{"type": "text", "text": payload.to_string()}]
                    }
                }))
                .into_response();
            }
            let offset = body
                .get("params")
                .and_then(|p| p.get("arguments"))
                .and_then(|a| a.get("offset"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if offset == 0 {
                // First page advertises a known next page.
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": false,
                        "content": [{"type": "text", "text": json!({
                            "skills": [], "total": 100, "offset": 0, "next_offset": 50
                        }).to_string()}]
                    }
                }))
                .into_response()
            } else {
                // The requested continuation fails on the wire.
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32000, "message": "continuation failed"}
                }))
                .into_response()
            }
        }

        let app = Router::new().route("/mcp", post(mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let url = format!("http://{addr}/mcp");
        let mut payload = json!({ "tools": [], "skill_candidates": [] });
        let truncated = merge_candidates_for_dcc(&url, "toolkit", "maya", usize::MAX, &mut payload)
            .await
            .expect("candidate merge succeeds despite continuation failure");
        assert!(
            truncated,
            "failed continuation of a known page must mark the scan incomplete"
        );

        server.abort();
    }

    /// A dispatch-only sidecar without a discovery URL must fail with a typed
    /// gateway-retry error before probing its dispatch endpoint, even when a
    /// keyword search would otherwise succeed there.
    #[tokio::test]
    async fn search_local_sidecar_without_discovery_url_uses_typed_gateway_error() {
        use axum::Json;
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use dcc_mcp_transport::discovery::file_registry::FileRegistry;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tempfile::TempDir;

        #[derive(Clone, Default)]
        struct Probes(Arc<AtomicUsize>);

        async fn mcp_handler(
            axum::extract::State(probes): axum::extract::State<Probes>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> Response {
            let accept = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            if body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                == "tools/call"
            {
                probes.0.fetch_add(1, Ordering::SeqCst);
                // A dispatch endpoint forwarding to a host RPC failure would
                // return -32000, not a discovery-unsupported -32601.
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "error": {"code": -32000, "message": "host rpc unavailable"}
                }))
                .into_response();
            }
            Json(json!({
                "jsonrpc": "2.0",
                "id": body.get("id").cloned().unwrap_or(Value::Null),
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": "mock-dcc", "version": "0.1.0"}
                }
            }))
            .into_response()
        }

        let probes = Probes::default();
        let app = Router::new()
            .route("/mcp", post(mcp_handler))
            .with_state(probes.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registry_dir = TempDir::new().unwrap();
        let file_registry = FileRegistry::new(registry_dir.path()).unwrap();
        let mut entry = ServiceEntry::new("maya", "127.0.0.1", addr.port());
        entry
            .metadata
            .insert("dcc_mcp_role".to_string(), "per-dcc-sidecar".to_string());
        entry
            .metadata
            .insert("dispatch_status".to_string(), "ready".to_string());
        entry
            .metadata
            .insert("mcp_url".to_string(), format!("http://{addr}/mcp"));
        file_registry.register(entry).unwrap();

        let err = search_local(
            registry_dir.path().to_path_buf(),
            SearchRequest {
                query: Some("scene".to_string()),
                dcc_type: Some("maya".to_string()),
                instance_id: None,
                limit: Some(5),
                gateway_only: None,
            },
        )
        .await
        .expect_err("dispatch-only sidecar must use typed gateway error");
        assert!(
            is_direct_discovery_unsupported(&err),
            "not a gateway-retryable error: {err}"
        );
        assert_eq!(
            probes.0.load(Ordering::SeqCst),
            0,
            "dispatch endpoint must not be probed without a discovery URL"
        );

        server.abort();
    }
}
