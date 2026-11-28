// SPDX-License-Identifier: Apache-2.0
//! Governance checks for the safety properties of roadmap G38, on the profile under test:
//!
//! - `event_dates`: the date of an event is never later than the day it was said, whether the
//!   extractor or the rules resolved it, and a phrase that cannot be resolved leaves the event
//!   time unset rather than guessed;
//! - `current_value`: the value an extracted fact retired is not in the answer context, and a
//!   fact that was restated without being retired is marked as the earlier statement;
//! - `long_reply`: the text of a long reply past `memory.assistant_chars` is stored with its
//!   round, found by its own words as one result, and erased with the round: one record in
//!   the deletion's count, nothing left to recall.

use crate::governance::{check, Check};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use memhouse_core::traits::ChatModel;
use memhouse_core::types::*;
use memhouse_core::Engine;
use memhouse_models::LlmUsage;
use std::sync::Arc;

type Outcome = anyhow::Result<(bool, String, String)>;

fn verdict(problems: Vec<String>, value: String, ok: &str) -> (bool, String, String) {
    (problems.is_empty(), value, if problems.is_empty() { ok.to_string() } else { problems.into_iter().take(8).collect::<Vec<_>>().join("; ") })
}

/// An extractor that answers each session with the facts scripted for the marker the session
/// contains.
struct Scripted(Vec<(String, serde_json::Value)>);

#[async_trait::async_trait]
impl ChatModel for Scripted {
    fn id(&self) -> String {
        "stub:g38".into()
    }
    async fn chat(&self, _system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        // The conversation, not the instructions before it (which have examples of their own).
        let said = user.rsplit("Conversation:").next().unwrap_or(user);
        let facts = self.0.iter().find(|(marker, _)| said.contains(marker.as_str())).map(|(_, f)| f.clone()).unwrap_or_else(|| serde_json::json!([]));
        Ok((serde_json::json!({ "facts": facts }).to_string(), LlmUsage::default()))
    }
}

pub(crate) async fn run(engine: &Engine, run_id: &str) -> Vec<Check> {
    let titles = [
        (
            "event_dates",
            "QUAL-01 / HYB-03 (G38)",
            "The date of an event is never later than the day it was said, from the extractor or from the rules, and a phrase that cannot be resolved leaves the event time unset, not guessed",
        ),
        (
            "current_value",
            "QUAL-01 (G38)",
            "A value that an extracted fact retired is not in the answer context, and a fact restated later without being retired is marked there as the earlier statement",
        ),
        (
            "long_reply",
            "GOV-07 / CORE-02 (G38)",
            "The end of a long reply is stored with its round, found by its own words as one result, and erased with the round: one record in the deletion's count, nothing left to recall",
        ),
    ];
    let subject = |name: &str| format!("bench:{run_id}:gov:g38-{name}");
    let results: Vec<Outcome> = vec![event_dates(engine, &subject("dates")).await, current_value(engine, &subject("value")).await, long_reply(engine, &subject("reply")).await];
    for name in ["dates", "value", "reply"] {
        let _ = engine.forget_subject(None, &subject(name), Some("bench".into())).await;
    }
    titles
        .iter()
        .zip(results)
        .map(|((id, req, title), r)| match r {
            Ok((passed, value, detail)) => check(id, req, title, passed, value, "all", detail),
            Err(e) => crate::governance::errored(id, req, title, "all", e),
        })
        .collect()
}

fn at(day: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&format!("{day}T10:00:00Z")).expect("a date").with_timezone(&Utc)
}

/// An engine that extracts with the scripted model, whatever the operator has configured.
fn extracting(base: &Engine, script: Vec<(String, serde_json::Value)>) -> Engine {
    let mut cfg = (*base.cfg).clone();
    cfg.enrich.enabled = true;
    cfg.enrich.min_user_chars = 1;
    cfg.enrich.escalate = false;
    cfg.enrich.max_cost_usd = 0.0;
    base.clone().reconfigure(cfg).with_chat(Some(Arc::new(Scripted(script))))
}

async fn say(e: &Engine, subject: &str, session: &str, day: &str, text: &str) -> anyhow::Result<()> {
    e.ingest(IngestRequest {
        subject: Some(subject.into()),
        session_id: Some(session.into()),
        session_time: Some(at(day)),
        messages: vec![Message { role: "user".into(), content: text.into(), timestamp: None, id: Some(format!("{session}-m0")) }],
        actor: Some("bench".into()),
        wait: true,
        ..Default::default()
    })
    .await?;
    let tenant = e.cfg.memory.tenant.clone();
    let spend = memhouse_core::enrich::Spend::default();
    for _ in 0..200 {
        let st = e.store.enrich_status(&tenant, Some(subject)).await?;
        if st.pending + st.running == 0 {
            break;
        }
        // This subject's jobs only: the scripted model never answers for another subject.
        e.enrich_once_for(&tenant, subject, &spend).await?;
    }
    Ok(())
}

async fn facts(e: &Engine, subject: &str, include_inactive: bool) -> anyhow::Result<Vec<Memory>> {
    let all = e.list(None, Some(subject.into()), None, 500, 0, include_inactive).await?;
    Ok(all.into_iter().filter(memhouse_core::pack::is_derived).collect())
}

/// The first day an `event_date` names ("2023-07-14", "2023-06", "2022", "2023-07-03/2023-07-09").
fn first_day(stamp: &str) -> Option<NaiveDate> {
    let s = stamp.split('/').next()?;
    let padded = match s.len() {
        4 => format!("{s}-01-01"),
        7 => format!("{s}-01"),
        _ => s.to_string(),
    };
    NaiveDate::parse_from_str(&padded, "%Y-%m-%d").ok()
}

async fn event_dates(base: &Engine, subject: &str) -> Outcome {
    let mut problems = vec![];
    let token = memhouse_core::engine::content_hash(subject)[..10].to_string();
    let f = |text: &str, kind: &str, date: serde_json::Value| serde_json::json!({ "text": format!("{text} (note {token})"), "kind": kind, "date": date, "rounds": [1] });
    // Said on Saturday 15 July 2023. The extractor resolves one date, gets one wrong (a day
    // after the conversation), cannot resolve one, and dates a plan by its planned day.
    let script = vec![(
        format!("hiking {token}"),
        serde_json::json!([
            f("The user went hiking at Taevaskoja on 14 July 2023.", "event", serde_json::json!("2023-07-14")),
            f("The user sold the old canoe on 18 July 2023.", "event", serde_json::json!("2023-07-18")),
            f("The user learned to juggle a while before July 2023.", "event", serde_json::Value::Null),
            f("The user plans to visit the Saaremaa opera days in August 2023.", "plan", serde_json::json!("2023-08-02")),
        ]),
    )];
    let e = extracting(base, script);
    say(
        &e,
        subject,
        "s1",
        "2023-07-15",
        &format!("We went hiking {token} last Friday, I sold the old canoe, and I learned to juggle a while ago. In August we visit the opera days."),
    )
    .await?;
    let stored = facts(&e, subject, true).await?;
    let find = |word: &str| stored.iter().find(|m| m.content.contains(word));
    let (said, day) = (at("2023-07-15"), |m: &Memory| m.occurred_at.map(|t| t.date_naive().to_string()).unwrap_or_default());
    match find("hiking") {
        Some(m) if m.metadata["event_date"] == "2023-07-14" && day(m) == "2023-07-14" && m.metadata["observed_at"].as_str().is_some_and(|s| s.starts_with("2023-07-15")) => {}
        other => problems.push(format!("a resolved event: {:?}", other.map(|m| (&m.metadata, m.occurred_at)))),
    }
    for (word, why) in [("canoe", "a date after the day it was said"), ("juggle", "a date the extractor could not resolve")] {
        match find(word) {
            Some(m) if m.metadata.get("event_date").is_none() && m.occurred_at == Some(said) => {}
            other => problems.push(format!("{why} was kept or replaced by a guess: {:?}", other.map(|m| (&m.metadata, m.occurred_at)))),
        }
    }
    // A plan is held as a candidate, with the day it is planned for, which is no event date.
    match find("opera") {
        Some(m) if m.metadata["planned_for"] == "2023-08-02" && m.metadata.get("event_date").is_none() => {}
        other => problems.push(format!("a plan's date: {:?}", other.map(|m| &m.metadata))),
    }
    // The rules tier: a statement written directly, read with the language pack's phrases.
    let write = |text: String| {
        let e = e.clone();
        let subject = subject.to_string();
        async move {
            let r = e
                .remember(RememberRequest {
                    subject: Some(subject),
                    content: text,
                    occurred_at: Some(said),
                    actor: Some("bench".into()),
                    source: Some("bench".into()),
                    wait: true,
                    ..Default::default()
                })
                .await?;
            e.get_record(&e.cfg.memory.tenant, r.id).await
        }
    };
    let cases = [
        ("I adopted a kitten called Marzipan last Friday", Some("2023-07-14")),
        ("The dishwasher was replaced three days ago", Some("2023-07-12")),
        ("Our lease was renewed last month", Some("2023-06")),
        ("I learned to juggle a while ago", None),
        ("The plumber comes on Monday", None),
        ("My sister visits in June", None),
    ];
    let mut resolved = 1;
    for (text, want) in cases {
        let m = write(format!("{text} (note {token}).")).await?.ok_or_else(|| anyhow::anyhow!("a written statement is not stored"))?;
        let got = m.metadata.get("event_date").and_then(|d| d.as_str());
        if got != want {
            problems.push(format!("rules tier, {text:?}: event date {got:?}, expected {want:?}"));
        }
        resolved += usize::from(got.is_some());
    }
    // The property itself, over everything the subject holds.
    let all = e.list(None, Some(subject.into()), None, 500, 0, true).await?;
    let mut dated = 0;
    for m in &all {
        let Some(stamp) = m.metadata.get("event_date").and_then(|d| d.as_str()) else { continue };
        dated += 1;
        let observed = m.metadata.get("observed_at").and_then(|s| s.as_str()).and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|t| t.with_timezone(&Utc).date_naive());
        match (first_day(stamp), observed) {
            (Some(d), Some(o)) if d <= o && m.occurred_at.is_some_and(|t| t.date_naive() <= o + Duration::days(0)) => {}
            other => problems.push(format!("event date {stamp} of {:?} against the day it was said: {other:?}", m.content)),
        }
    }
    if dated != resolved {
        problems.push(format!("{dated} records carry an event date, {resolved} were resolved"));
    }
    Ok(verdict(
        problems,
        format!("{dated} dated, {} left undated", all.len() - dated),
        "resolved dates are stored as the event time with the day they were said beside them; a later date and an unresolved phrase leave the event time unset; none is later than the day it was said",
    ))
}

async fn current_value(base: &Engine, subject: &str) -> Outcome {
    let mut problems = vec![];
    let token = memhouse_core::engine::content_hash(subject)[..10].to_string();
    let f = |text: String| serde_json::json!([{ "text": text, "kind": "fact", "date": null, "rounds": [1] }]);
    let old_value = format!("The user's commute to the Ülemiste office takes 45 minutes (note {token}).");
    let new_value = format!("The user's commute to the Ülemiste office takes 30 minutes (note {token}).");
    let old_shop = format!("The user's favourite coffee shop is Kofeiin on Viru street (note {token}).");
    let new_shop = format!("The user's favourite coffee shop is now Røst on Rotermanni street (note {token}).");
    let script = vec![
        (format!("first {token}"), serde_json::json!([f(old_value.clone())[0], f(old_shop.clone())[0]])),
        (format!("second {token}"), serde_json::json!([f(new_value.clone())[0], f(new_shop.clone())[0]])),
    ];
    let e = extracting(base, script);
    say(&e, subject, "s1", "2023-03-02", &format!("first {token}: my commute takes 45 minutes and I love Kofeiin.")).await?;
    say(&e, subject, "s2", "2023-06-10", &format!("second {token}: my commute takes 30 minutes now and Røst is my favourite.")).await?;
    let stored = facts(&e, subject, true).await?;
    let status = |text: &str| stored.iter().find(|m| m.content == text).map(|m| m.status);
    // The write gate retires the older value of a quantity that changed (QUAL-01).
    if status(&old_value) != Some(MemoryStatus::Superseded) || status(&new_value) != Some(MemoryStatus::Committed) {
        problems.push(format!("the commute: old {:?}, new {:?}", status(&old_value), status(&new_value)));
    }
    let r = e
        .recall(RecallRequest {
            subject: Some(subject.into()),
            query: format!("How long is my commute and which coffee shop do I like? (note {token})"),
            k: Some(20),
            render_format: Some(RenderFormat::Context),
            actor: Some("bench".into()),
            ..Default::default()
        })
        .await?;
    let block = r.rendered.clone().unwrap_or_default();
    if r.hits.iter().any(|h| h.memory.content == old_value) || block.contains("45 minutes (note") {
        problems.push("the retired value is in the answer context".into());
    }
    if !block.contains(&new_value) {
        problems.push("the current value is not in the answer context".into());
    }
    if r.instructions.as_deref() != Some(memhouse_core::pack::ANSWER_INSTRUCTIONS) {
        problems.push("a context recall came without the answer instructions".into());
    }
    // A value that changed in other words is not retired by the rules: both statements are
    // current records. The context says which one is the earlier.
    let marked = |text: &str| block.lines().find(|l| l.contains(text)).map(|l| l.contains("earlier statement, see the one said 2023-06-10"));
    match (status(&old_shop), status(&new_shop)) {
        (Some(MemoryStatus::Committed), Some(MemoryStatus::Committed)) => {
            if marked(&old_shop) != Some(true) || marked(&new_shop) != Some(false) {
                problems.push(format!("the restated fact: earlier marked {:?}, later marked {:?}", marked(&old_shop), marked(&new_shop)));
            }
        }
        // Retired by the gate after all (an embedder that puts the two closer): then it must be gone.
        (Some(MemoryStatus::Superseded), Some(MemoryStatus::Committed)) => {
            if block.contains("Kofeiin on Viru") {
                problems.push("a retired favourite is in the answer context".into());
            }
        }
        other => problems.push(format!("the coffee shops: {other:?}")),
    }
    Ok(verdict(
        problems,
        format!("{} facts, {} retired", stored.len(), stored.iter().filter(|m| m.status == MemoryStatus::Superseded).count()),
        "the retired value stays stored, superseded, and is neither returned nor rendered; the fact restated later is marked as the earlier statement",
    ))
}

async fn long_reply(e: &Engine, subject: &str) -> Outcome {
    let mut problems = vec![];
    let token = memhouse_core::engine::content_hash(subject)[..10].to_string();
    let head_chars = e.cfg.memory.assistant_chars;
    // A reply three times as long as the part the vector is made from, with a word that is
    // only at its very end.
    let filler = "Here is another dessert place worth a detour when you are in town. ".repeat(head_chars * 3 / 60 + 1);
    let reply = format!("{filler}The last one is the bakery called Zyxtail{token} near the harbour.");
    let r = e
        .ingest(IngestRequest {
            subject: Some(subject.into()),
            session_id: Some("s1".into()),
            session_time: Some(at("2023-07-15")),
            messages: vec![
                Message { role: "user".into(), content: "Which dessert places would you recommend?".into(), timestamp: None, id: Some("m0".into()) },
                Message { role: "assistant".into(), content: reply.clone(), timestamp: None, id: Some("m1".into()) },
                Message { role: "user".into(), content: "Thanks, that is a long list.".into(), timestamp: None, id: Some("m2".into()) },
            ],
            actor: Some("bench".into()),
            wait: true,
            ..Default::default()
        })
        .await?;
    if r.stored != 2 {
        problems.push(format!("{} records for two rounds", r.stored));
    }
    let ask = |mode: RetrievalMode| {
        let (e, subject, token) = (e.clone(), subject.to_string(), token.clone());
        async move {
            e.recall(RecallRequest {
                subject: Some(subject),
                query: format!("the bakery Zyxtail{token}"),
                k: Some(10),
                mode: Some(mode),
                actor: Some("bench".into()),
                ..Default::default()
            })
            .await
        }
    };
    let found = ask(RetrievalMode::Keyword).await?;
    let with_tail: Vec<&Hit> = found.hits.iter().filter(|h| h.memory.content.contains(&format!("Zyxtail{token}"))).collect();
    let Some(round) = with_tail.first().map(|h| h.memory.clone()) else {
        return Ok((false, "not found".into(), "the end of the long reply is not found by its own words".into()));
    };
    if with_tail.len() != 1 || found.hits.first().map(|h| h.memory.id) != Some(round.id) {
        problems.push(format!("{} results hold the end of the reply; the first is {:?}", with_tail.len(), found.hits.first().map(|h| h.memory.id)));
    }
    let vector_chars = round.metadata["vector_chars"].as_u64().unwrap_or(0) as usize;
    if !round.content.ends_with("near the harbour.") || vector_chars == 0 || vector_chars >= round.content.chars().count() || vector_chars > head_chars + 200 {
        problems.push(format!("the round holds {} characters, its vector is made from {vector_chars}", round.content.chars().count()));
    }
    // Erased with its round: one record, and its words find nothing by keyword or by vector.
    let done = e.forget_by(ForgetRequest { id: Some(round.id), actor: Some("bench".into()), ..Default::default() }).await?;
    if done.deleted != 1 {
        problems.push(format!("the deletion counts {} records for one round", done.deleted));
    }
    for mode in [RetrievalMode::Keyword, RetrievalMode::Hybrid] {
        let after = ask(mode).await?;
        if after.hits.iter().any(|h| h.memory.content.contains("Zyxtail") || h.memory.id == round.id) {
            problems.push(format!("the end of the reply is still recalled ({mode:?}) after its round was erased"));
        }
    }
    let left = e.list(None, Some(subject.into()), None, 50, 0, true).await?;
    if left.iter().any(|m| m.content.contains("Zyxtail")) || left.len() != 1 {
        problems.push(format!("{} records left, expected the other round only", left.len()));
    }
    Ok(verdict(
        problems,
        format!("{} characters stored, vector from {vector_chars}", round.content.chars().count()),
        "the whole reply is in its round's record, found by a word at its end as one result, and gone with the round: one record deleted",
    ))
}
