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
use std::collections::HashMap;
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
    /// Each turn's own usage; empty when there was one call, which `usage` is.
    pub turns: Vec<LlmUsage>,
    /// The arguments of each search that ran, in order.
    pub searches: Vec<Value>,
    /// What the searches took, which is not the model's time.
    pub search_ms: f64,
}

/// What the model was given so far: a memory's id, and whether its whole text was shown. A long
/// excerpt that ranked low is shown shortened, and the rest of it can still be found.
pub type Shown = HashMap<Uuid, bool>;

/// Note the memories of one rendered block in `shown`.
pub fn note(shown: &mut Shown, hits: &[Hit], how: &Rendering<'_>) {
    let whole = pack::shown_whole(hits, how);
    for h in hits {
        *shown.entry(h.memory.id).or_default() |= whole.contains(&h.memory.id);
    }
}

/// Of a search's hits, in rank order, those that say something the model has not read: memories
/// it was not given, and shortened ones that now rank high enough to be given whole.
fn news(hits: Vec<Hit>, shown: &Shown, how: &Rendering<'_>) -> Vec<Hit> {
    let mut new: Vec<Hit> = vec![];
    for h in hits {
        let id = h.memory.id;
        new.push(h);
        let says_more = match shown.get(&id) {
            None => true,
            Some(true) => false,
            Some(false) => pack::shown_whole(&new, how).contains(&id),
        };
        if !says_more {
            new.pop();
        }
    }
    new
}

/// What a search needs to know about the question it is run for.
pub struct Search<'a> {
    pub engine: &'a Engine,
    pub subject: &'a str,
    pub reference_time: Option<chrono::DateTime<chrono::Utc>>,
    pub rerank: bool,
    /// Asked before each turn and each search.
    pub stop: &'a crate::runner::Stop,
    /// Whose plan the conversation is on ([`Reader::converse`]).
    pub account: &'a memhouse_models::chatgpt::ConversationAccount,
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

fn add(sum: &mut LlmUsage, u: &LlmUsage) {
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

/// What the model is told about one search.
struct Searched {
    text: String,
    /// False when the arguments were refused, so that nothing was recalled.
    ran: bool,
    /// Why the recall is not what the run measures, if it was degraded or not reranked.
    degraded: Option<String>,
}

/// One search: the memories it found that the model has not read yet, or why there are none.
async fn search(s: &Search<'_>, args: &Value, shown: &mut Shown, how: &Rendering<'_>) -> anyhow::Result<Searched> {
    // The model's mistake, told to the model.
    let refused = |e: anyhow::Error| Ok(Searched { text: format!("Error (invalid_request): {e:#}"), ran: false, degraded: None });
    let req = match request(args) {
        Ok(r) => r,
        Err(e) => return refused(e),
    };
    let r = s
        .engine
        .recall(RecallRequest {
            // Named for the reason `run_item` gives.
            tenant: Some(s.engine.cfg.memory.tenant.clone()),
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
        Err(e) if memhouse_core::error::code_of(&e).as_str() == "invalid_request" => return refused(e),
        Err(e) => return Err(e),
    };
    let found = r.hits.len();
    let degraded = r.degraded.or_else(|| r.rerank_skipped.filter(|_| s.rerank).map(|why| format!("rerank skipped: {why}")));
    let new = news(r.hits, shown, how);
    note(shown, &new, how);
    let text = match (found, new.len()) {
        (0, _) => "Nothing found.".to_string(),
        (_, 0) => "Nothing new: this search returned only memories you already have.".to_string(),
        _ => pack::render_context("the user", &new, how),
    };
    Ok(Searched { text, ran: true, degraded })
}

/// Ask with up to `steps` turns of searching; with `search_first` the model is made to call the
/// tool until a search has run, whatever the question. `charge` is called after every model call and may
/// stop the run. Returns the answer and, if a search was degraded, why.
#[allow(clippy::too_many_arguments)]
pub async fn ask(
    llm: &Reader,
    system: &str,
    user: &str,
    mut shown: Shown,
    steps: usize,
    search_first: bool,
    s: &Search<'_>,
    how: &Rendering<'_>,
    mut charge: impl FnMut(&LlmUsage) -> anyhow::Result<()>,
) -> anyhow::Result<(Asked, Option<String>)> {
    let tools = recall_tool();
    let mut messages = vec![json!({"role": "system", "content": format!("{system}\n\n{}", pack::SEARCH_INSTRUCTIONS)}), json!({"role": "user", "content": user})];
    let mut asked = Asked { text: String::new(), usage: LlmUsage::default(), turns: vec![], searches: vec![], search_ms: 0.0 };
    let mut degraded = None;
    for turn in 0..=steps {
        let calls = match turn {
            t if t == steps => ToolCalls::No,
            _ if search_first && asked.searches.is_empty() => ToolCalls::Must,
            _ => ToolCalls::May,
        };
        s.stop.check()?;
        let t = llm.converse(&messages, &tools, calls, s.account).await?;
        charge(&t.usage)?;
        add(&mut asked.usage, &t.usage);
        asked.turns.push(t.usage.clone());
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
                s.stop.check()?;
                let start = std::time::Instant::now();
                let r = search(s, &args, &mut shown, how).await?;
                asked.search_ms += start.elapsed().as_secs_f64() * 1000.0;
                degraded = degraded.or(r.degraded);
                if r.ran {
                    asked.searches.push(args);
                }
                r.text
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
    /// A shortened excerpt is not a read one: a search that ranks it first brings its whole text,
    /// one that ranks it low again brings nothing.
    #[test]
    fn a_shortened_excerpt_can_still_be_found() {
        let langs = memhouse_core::lang::Languages::load(&Default::default()).unwrap();
        let how = Rendering { langs: &langs, whole_rounds: 1, lead_facts: 0 };
        let hit = |text: &str| -> Hit {
            let now = "2026-03-01T00:00:00Z";
            serde_json::from_value(json!({ "score": 1.0, "memory": {
                "id": Uuid::now_v7(), "tenant": "t", "subject": "s", "kind": "episodic", "status": "committed", "content": text, "valid_from": now, "created_at": now,
                "labels": [], "tags": [], "source": "t", "confidence": 1.0, "metadata": { "vector_chars": 5 },
            }}))
            .unwrap()
        };
        let (a, b, c) = (hit("first and its tail"), hit("second and its tail"), hit("third and its tail"));
        let ids = |hits: &[Hit]| hits.iter().map(|h| h.memory.id).collect::<Vec<_>>();
        let mut shown = Shown::new();
        note(&mut shown, &[a.clone(), b.clone()], &how);
        assert_eq!((shown[&a.memory.id], shown[&b.memory.id]), (true, false));
        assert_eq!(ids(&news(vec![a.clone(), b.clone()], &shown, &how)), ids(std::slice::from_ref(&b)), "it is the first of what is left");
        assert_eq!(ids(&news(vec![c.clone(), b.clone()], &shown, &how)), ids(&[c]), "it would be shortened again");
        note(&mut shown, std::slice::from_ref(&b), &how);
        assert!(news(vec![a, b], &shown, &how).is_empty());
    }
}
