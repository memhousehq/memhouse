// SPDX-License-Identifier: Apache-2.0
//! `--answer-steps`: the answer model may search again before it answers, as an agent with the
//! MCP `recall` tool does. It starts from the same answer context as answer prompt 3 and gets
//! the product's own tool: the schema and description come from the MCP server, a search is a
//! recall through the public engine API, and its answer is the recall's own `context` block.
//! Nothing here knows which benchmark, question type or gold answer it runs on.

use crate::reader::Reader;
use memhouse_core::pack::{self, Rendering};
use memhouse_core::types::*;
use memhouse_core::Engine;
use memhouse_models::{LlmUsage, ToolCalls};
use serde_json::{json, Value};
use std::collections::HashSet;
use uuid::Uuid;

/// Arguments of the MCP `recall` tool the model is offered. The others (scopes, tags, records,
/// files) have nothing to select in a benchmark conversation.
const ARGUMENTS: [&str; 4] = ["query", "mode", "occurred_from", "occurred_to"];
/// Memories one search returns.
const SEARCH_K: usize = 12;
/// Searches run from one turn of the model; more are refused, so a turn cannot flood the context.
const SEARCHES_PER_TURN: usize = 4;

pub struct Asked {
    pub text: String,
    /// All turns together: tokens, cost, time.
    pub usage: LlmUsage,
    /// The arguments of each search, in order.
    pub searches: Vec<Value>,
}

/// What a search needs to know about the question it is run for.
pub struct Search<'a> {
    pub engine: &'a Engine,
    pub subject: &'a str,
    pub reference_time: Option<chrono::DateTime<chrono::Utc>>,
    pub rerank: bool,
}

/// The MCP `recall` tool as a chat-completions tool, with the arguments offered here.
pub fn recall_tool() -> Value {
    let tools = memhouse_server::mcp::tools();
    let t = tools.as_array().and_then(|ts| ts.iter().find(|t| t["name"] == "recall")).expect("the MCP server has a recall tool");
    let props: serde_json::Map<String, Value> = ARGUMENTS.iter().map(|a| (a.to_string(), t["inputSchema"]["properties"][a].clone())).collect();
    json!([{ "type": "function", "function": {
        "name": "recall",
        "description": t["description"],
        "parameters": { "type": "object", "properties": props, "required": ["query"] },
    }}])
}

pub fn add(sum: &mut LlmUsage, u: &LlmUsage) {
    sum.prompt_tokens += u.prompt_tokens;
    sum.completion_tokens += u.completion_tokens;
    sum.cost_usd = match (sum.cost_usd, u.cost_usd) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
    };
    sum.cost_reported = u.cost_reported;
    sum.ms += u.ms;
    // A further turn is not a retry: only failed attempts add to the first.
    sum.attempts = sum.attempts.max(1) + u.attempts.saturating_sub(1);
}

/// The arguments of one tool call as a recall. A date may come without a time, as over MCP.
fn request(args: &Value) -> anyhow::Result<RecallRequest> {
    let mut picked = serde_json::Map::new();
    for a in ARGUMENTS {
        let Some(v) = args.get(a).filter(|v| !v.is_null() && v.as_str() != Some("")) else { continue };
        let day = a.starts_with("occurred_").then(|| v.as_str().and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())).flatten();
        picked.insert(a.to_string(), day.map(|d| json!(format!("{d}T00:00:00Z"))).unwrap_or_else(|| v.clone()));
    }
    Ok(serde_json::from_value(Value::Object(picked))?)
}

/// One search: the memories it found that the model has not been given yet, or why there are none.
/// The second value is the reason when the recall was degraded.
async fn search(s: &Search<'_>, args: &Value, shown: &mut HashSet<Uuid>, how: &Rendering<'_>) -> anyhow::Result<(String, Option<String>)> {
    let req = match request(args) {
        Ok(r) => r,
        // The model's mistake, told to the model.
        Err(e) => return Ok((format!("Error (invalid_request): {e:#}"), None)),
    };
    let r = s
        .engine
        .recall(RecallRequest {
            subject: Some(s.subject.to_string()),
            k: Some(SEARCH_K),
            reference_time: s.reference_time,
            rerank: Some(s.rerank),
            render_format: Some(RenderFormat::Context),
            actor: Some("bench".into()),
            ..req
        })
        .await;
    let r = match r {
        Ok(r) => r,
        Err(e) if memhouse_core::error::code_of(&e).as_str() == "invalid_request" => return Ok((format!("Error (invalid_request): {e:#}"), None)),
        Err(e) => return Err(e),
    };
    let found = r.hits.len();
    let new: Vec<Hit> = r.hits.into_iter().filter(|h| shown.insert(h.memory.id)).collect();
    let text = match (found, new.len()) {
        (0, _) => "Nothing found.".to_string(),
        (_, 0) => "Nothing new: this search returned only memories you already have.".to_string(),
        _ => pack::render_context("the user", &new, how),
    };
    Ok((text, r.degraded))
}

/// Ask with up to `steps` turns of searching; with `search_first` the first turn has to search,
/// whatever the question. `charge` is called after every model call and may
/// stop the run. Returns the answer and, if a search was degraded, why.
#[allow(clippy::too_many_arguments)]
pub async fn ask(
    llm: &Reader,
    system: &str,
    user: &str,
    given: impl IntoIterator<Item = Uuid>,
    steps: usize,
    search_first: bool,
    s: &Search<'_>,
    how: &Rendering<'_>,
    mut charge: impl FnMut(&LlmUsage) -> anyhow::Result<()>,
) -> anyhow::Result<(Asked, Option<String>)> {
    let tools = recall_tool();
    let mut shown: HashSet<Uuid> = given.into_iter().collect();
    let mut messages = vec![json!({"role": "system", "content": format!("{system}\n\n{}", pack::SEARCH_INSTRUCTIONS)}), json!({"role": "user", "content": user})];
    let mut asked = Asked { text: String::new(), usage: LlmUsage::default(), searches: vec![] };
    let mut degraded = None;
    for turn in 0..=steps {
        let calls = match turn {
            t if t == steps => ToolCalls::No,
            0 if search_first => ToolCalls::Must,
            _ => ToolCalls::May,
        };
        let t = llm.converse(&messages, &tools, calls).await?;
        charge(&t.usage)?;
        add(&mut asked.usage, &t.usage);
        let calls = t.message["tool_calls"].as_array().cloned().unwrap_or_default();
        if calls.is_empty() || turn == steps {
            asked.text = t.message["content"].as_str().unwrap_or_default().to_string();
            break;
        }
        messages.push(t.message);
        for (i, c) in calls.iter().enumerate() {
            let args: Value = c["function"]["arguments"].as_str().and_then(|a| serde_json::from_str(a).ok()).unwrap_or_default();
            // Every call needs an answer, or the provider refuses the next request.
            let text = if i < SEARCHES_PER_TURN {
                let (text, why) = search(s, &args, &mut shown, how).await?;
                degraded = degraded.or(why);
                asked.searches.push(args);
                text
            } else {
                format!("Not run: at most {SEARCHES_PER_TURN} searches at once.")
            };
            messages.push(json!({"role": "tool", "tool_call_id": c["id"], "content": text}));
        }
    }
    Ok((asked, degraded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tool_is_the_products_own() {
        let t = recall_tool();
        let p = &t[0]["function"]["parameters"];
        for a in ARGUMENTS {
            assert!(p["properties"][a].is_object(), "{a} is not an argument of the MCP recall tool: {p}");
        }
        assert!(t[0]["function"]["description"].as_str().unwrap().contains("recall again"), "{t}");
    }

    #[test]
    fn arguments_are_read_as_over_mcp() {
        let r = request(&json!({"query": "bakery", "mode": "keyword", "occurred_from": "2026-03-01", "occurred_to": "", "k": 500, "tenant": "other"})).unwrap();
        assert_eq!((r.query.as_str(), r.mode, r.k, r.tenant.as_deref()), ("bakery", Some(RetrievalMode::Keyword), None, None));
        assert_eq!(r.occurred_from.unwrap().to_rfc3339(), "2026-03-01T00:00:00+00:00");
        assert!(r.occurred_to.is_none());
        assert!(request(&json!({"mode": "keyword"})).is_err(), "a search needs a query");
        assert!(request(&json!({"query": "x", "occurred_from": "last week"})).is_err());
    }
}
