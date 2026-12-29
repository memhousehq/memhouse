// SPDX-License-Identifier: Apache-2.0
//! Governance checks for the safety properties of roadmap G38, on the profile under test:
//!
//! - `event_dates`: the date of an event is never later than the day it was said, whether the
//!   extractor or the rules resolved it (a fact the extractor dated later is not stored), and
//!   a phrase that cannot be resolved leaves the event time unset rather than guessed;
//! - `current_value`: the value an extracted fact retired is not in the answer context, and a
//!   fact that was restated without being retired is marked as the earlier statement;
//! - `long_reply`: the text of a long reply past `memory.assistant_chars` is stored with its
//!   round, found by its own words as one result, and erased with the round: one record in
//!   the deletion's count, nothing left to recall, and no cached vector of the part of the
//!   text its vector was made from, on any way a record goes.

use crate::governance::{check, Check};
use chrono::{DateTime, NaiveDate, Utc};
use memhouse_core::traits::{ChatModel, EmbedKind, Embedder};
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

/// The scripted extractor's model id, as its facts carry it in `metadata.extractor`.
const SCRIPTED: &str = "stub:g38";

#[async_trait::async_trait]
impl ChatModel for Scripted {
    fn id(&self) -> String {
        SCRIPTED.into()
    }
    async fn chat(&self, _system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        // The conversation, not the instructions before it (which have examples of their own).
        let said = user.rsplit("Conversation:").next().unwrap_or(user);
        let facts = self.0.iter().find(|(marker, _)| said.contains(marker.as_str())).map(|(_, f)| f.clone()).unwrap_or_else(|| serde_json::json!([]));
        Ok((serde_json::json!({ "facts": facts }).to_string(), LlmUsage::default()))
    }
}

/// The profile's embedder, except for one text: its vector is placed at a set cosine from the
/// vector of another text. Everything else (the model's identity, its dimension, every other
/// text and every question) is the embedder's own.
struct Alike {
    base: Arc<dyn Embedder>,
    text: String,
    like: String,
    cosine: f32,
}

#[async_trait::async_trait]
impl Embedder for Alike {
    fn id(&self) -> &str {
        self.base.id()
    }
    fn dim(&self) -> usize {
        self.base.dim()
    }
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        let mut out = self.base.embed(texts, kind).await?;
        for (t, v) in texts.iter().zip(out.iter_mut()).filter(|(t, _)| kind == EmbedKind::Passage && **t == self.text) {
            let like = self.base.embed(std::slice::from_ref(&self.like), kind).await?.pop().ok_or_else(|| anyhow::anyhow!("no vector for {t:?}"))?;
            *v = at_cosine(&like, v, self.cosine);
        }
        Ok(out)
    }
}

/// A unit vector at `cosine` from `a`, in the plane of `a` and `b`.
fn at_cosine(a: &[f32], b: &[f32], cosine: f32) -> Vec<f32> {
    let unit = |x: Vec<f64>| {
        let n = x.iter().map(|p| p * p).sum::<f64>().sqrt().max(f64::MIN_POSITIVE);
        x.into_iter().map(|p| p / n).collect::<Vec<f64>>()
    };
    let a = unit(a.iter().map(|p| f64::from(*p)).collect());
    let along = b.iter().zip(&a).map(|(p, q)| f64::from(*p) * q).sum::<f64>();
    // The part of `b` that is not along `a`; if there is none, any direction across `a` does.
    let mut across: Vec<f64> = b.iter().zip(&a).map(|(p, q)| f64::from(*p) - along * q).collect();
    if across.iter().map(|p| p * p).sum::<f64>().sqrt() < 1e-6 {
        let i = a.iter().enumerate().min_by(|x, y| x.1.abs().total_cmp(&y.1.abs())).map(|(i, _)| i).unwrap_or(0);
        across = a.iter().enumerate().map(|(j, q)| if i == j { 1.0 - q * q } else { -a[i] * q }).collect();
    }
    let across = unit(across);
    let c = f64::from(cosine);
    a.iter().zip(&across).map(|(p, q)| (c * p + (1.0 - c * c).sqrt() * q) as f32).collect()
}

pub(crate) async fn run(engine: &Engine, run_id: &str) -> Vec<Check> {
    let titles = [
        (
            "event_dates",
            "QUAL-01 / HYB-03 (G38)",
            "The date of an event is never later than the day it was said, from the extractor or from the rules, a phrase that cannot be resolved leaves the event time unset, not guessed, neither dates anything from the assistant's words, and a date the extractor cannot quote the user's words for does not stand",
        ),
        (
            "current_value",
            "QUAL-01 (G38)",
            "A value that an extracted fact retired is not in the answer context, and a fact restated later without being retired is marked there as the earlier statement",
        ),
        (
            "long_reply",
            "GOV-07 / CORE-02 (G38)",
            "The end of a long reply is stored with its round, found by its own words as one result, and erased with the round: one record in the deletion's count, nothing left to recall, no cached vector left",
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
    cfg.enrich.gather_tokens = 0;
    cfg.enrich.min_user_chars = 1;
    cfg.enrich.escalate = false;
    cfg.enrich.max_cost_usd = 0.0;
    base.clone().reconfigure(cfg).with_chat(Some(Arc::new(Scripted(script))))
}

async fn say(e: &Engine, subject: &str, session: &str, day: &str, text: &str) -> anyhow::Result<()> {
    exchange(e, subject, session, day, text, None).await
}

/// Store a session of one round, with the assistant's reply when there is one, and read it.
async fn exchange(e: &Engine, subject: &str, session: &str, day: &str, text: &str, reply: Option<&str>) -> anyhow::Result<()> {
    let mut messages = vec![Message { role: "user".into(), content: text.into(), timestamp: None, id: Some(format!("{session}-m0")) }];
    messages.extend(reply.map(|r| Message { role: "assistant".into(), content: r.into(), timestamp: None, id: Some(format!("{session}-m1")) }));
    read_session(e, subject, session, day, messages).await
}

/// Store a session and read it.
async fn read_session(e: &Engine, subject: &str, session: &str, day: &str, messages: Vec<Message>) -> anyhow::Result<()> {
    e.ingest(IngestRequest {
        subject: Some(subject.into()),
        session_id: Some(session.into()),
        session_time: Some(at(day)),
        messages,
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
        // Nothing to claim while one is still counted: it waits for a retry, or a worker of
        // the service holds it. Give it time instead of spinning through the attempts.
        if !e.enrich_once_for(&tenant, subject, &spend).await? {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    // Said as what it is: the checks below would otherwise report facts that are missing.
    let st = e.store.enrich_status(&tenant, Some(subject)).await?;
    anyhow::ensure!(
        st.pending + st.running == 0,
        "the fixture's session {session} was not read in time: {} extraction jobs pending, {} running, {} failed",
        st.pending,
        st.running,
        st.failed
    );
    // A job that failed for good has left no facts either (the subject is this run's own, so
    // every job counted is the fixture's).
    anyhow::ensure!(st.failed == 0, "the extraction of the fixture's session {session} failed: {} jobs failed, {} done", st.failed, st.done);
    // Read by someone else: a service that enriches the same database claimed the job with
    // its own model. The facts are then not the scripted ones, and the check says nothing.
    let other = facts(e, subject, true).await?.into_iter().find_map(|m| m.metadata.get("extractor").and_then(|x| x.as_str()).filter(|x| *x != SCRIPTED).map(String::from));
    if let Some(model) = other {
        anyhow::bail!("the fixture's session {session} was read by another enrichment worker ({model}): run the suite while no service enriches this database");
    }
    Ok(())
}

async fn facts(e: &Engine, subject: &str, include_inactive: bool) -> anyhow::Result<Vec<Memory>> {
    let all = e.list(None, Some(subject.into()), None, 500, 0, include_inactive).await?;
    Ok(all.into_iter().filter(memhouse_core::pack::is_derived).collect())
}

/// The day an `event_date` must not be later than the day it was said by: the first day of a
/// day, month or year stamp ("2023-07-14", "2023-06", "2022": the month or year may be the one
/// it was said in), and the last day of a span ("2023-07-03/2023-07-09"), which names both
/// ends. `None` for a stamp that is not a date, or a span that ends before it starts.
fn latest_day(stamp: &str) -> Option<NaiveDate> {
    let day = |s: &str| {
        let padded = match s.len() {
            4 => format!("{s}-01-01"),
            7 => format!("{s}-01"),
            _ => s.to_string(),
        };
        NaiveDate::parse_from_str(&padded, "%Y-%m-%d").ok()
    };
    match stamp.split_once('/') {
        Some((start, end)) => {
            let (start, end) = (day(start)?, day(end)?);
            (start <= end).then_some(end)
        }
        None => day(stamp),
    }
}

async fn event_dates(base: &Engine, subject: &str) -> Outcome {
    let mut problems = vec![];
    let token = memhouse_core::engine::content_hash(subject)[..10].to_string();
    let f = |text: &str, kind: &str, when: &str, date: serde_json::Value| serde_json::json!({ "text": format!("{text} (note {token})"), "kind": kind, "when": when, "date": date, "rounds": [1] });
    // Said on Saturday 15 July 2023. The extractor resolves one date, gets one wrong (days
    // after the conversation, in the date and in the text), cannot resolve one, and dates a
    // plan by its planned day.
    let script = vec![(
        format!("hiking {token}"),
        serde_json::json!([
            f("The user went hiking at Taevaskoja on 14 July 2023.", "event", "last Friday", serde_json::json!("2023-07-14")),
            f("The user sold the old canoe on 18 July 2023.", "event", "I sold the old canoe", serde_json::json!("2023-07-18")),
            f("The user learned to juggle a while before July 2023.", "event", "", serde_json::Value::Null),
            f("The user plans to visit the Saaremaa opera days in August 2023.", "plan", "In August", serde_json::json!("2023-08-02")),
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
    // A date after the day it was said is the model's mistake, and it is in the fact's text as
    // well: it is in neither, so no answer is given it.
    match find("canoe") {
        Some(m) if !m.content.contains("2023") && m.metadata.get("event_date").is_none() && m.metadata.get("planned_for").is_none() && m.occurred_at == Some(said) => {}
        other => problems.push(format!("a fact dated after the day it was said should be stored without the date: {:?}", other.map(|m| (&m.content, &m.metadata)))),
    }
    match find("juggle") {
        Some(m) if m.metadata.get("event_date").is_none() && m.occurred_at == Some(said) => {}
        other => problems.push(format!("a date the extractor could not resolve was kept or replaced by a guess: {:?}", other.map(|m| (&m.metadata, m.occurred_at)))),
    }
    // A plan is held as a candidate, with the time it is planned for, which is no event date:
    // "in August" is the month, whatever day of it the extractor chose.
    match find("opera") {
        Some(m) if m.metadata["planned_for"] == "2023-08" && m.metadata.get("event_date").is_none() => {}
        other => problems.push(format!("a plan's date: {:?}", other.map(|m| &m.metadata))),
    }
    // The assistant's reply guesses when it was. The extractor is told to use the dates it is
    // given as they are, so it must not be given one made from the guess; nor must the reader
    // of the answer context. This extractor dates the fact only if it is shown that date.
    let shown = "\"three weeks ago\" = ";
    let guess = vec![(
        shown.to_string(),
        serde_json::json!([f("The user visited the Hiiumaa lighthouse in the week of 19 June 2023.", "event", "just got back", serde_json::json!("2023-06-19"))]),
    )];
    let reply = "Lovely, I did not know you went to the lighthouse three weeks ago!";
    exchange(&extracting(base, guess), subject, "s2", "2023-07-15", &format!("I just got back from the Hiiumaa lighthouse (note {token})."), Some(reply)).await?;
    if let Some(m) = facts(&e, subject, true).await?.iter().find(|m| m.content.contains("Hiiumaa")) {
        problems.push(format!("the extractor was given a date made from the assistant's reply: {:?}", m.content));
    }
    let r = e
        .recall(RecallRequest {
            subject: Some(subject.into()),
            query: "Hiiumaa lighthouse".into(),
            render_format: Some(RenderFormat::Context),
            actor: Some("bench".into()),
            ..Default::default()
        })
        .await?;
    let block = r.rendered.unwrap_or_default();
    if !block.contains(reply) || block.contains(shown) {
        problems.push(format!("the answer context should show the reply and resolve nothing in it: {block:?}"));
    }
    // A date the extractor cannot show the user's words for: nothing quoted, or words only the
    // assistant said. The fact is stored without it, in its text as well; where the sentence
    // cannot be told without the date ("the show is on"), it is not stored. A fact about what is
    // still to come, in the user's words, keeps its day as a plan does.
    let unstated = vec![(
        format!("telescope {token}"),
        serde_json::json!([
            f("The user bought a telescope in the week of 8 July 2023.", "event", "", serde_json::json!("2023-07-08")),
            f("The user cleaned the attic in June 2023.", "event", "a month ago", serde_json::json!("2023-06")),
            f("The user found an old sextant.", "event", "last week", serde_json::json!("2023-07-03")),
            f("The user mended the balcony door on 13 July 2023.", "event", "on Thursday", serde_json::json!("2023-07-13")),
            f("The user finished a ropes course shortly before 15 July 2023.", "event", "", serde_json::Value::Null),
            f("The user sorted the cellar a few weeks before 15 July 2023.", "event", "", serde_json::Value::Null),
            f("The planetarium show is on 20 July 2023.", "fact", "", serde_json::json!("2023-07-20")),
            f("The user repaired a loom in the week of 26 June 2023.", "event", "a few weeks ago", serde_json::json!("2023-06-26")),
            f("The user sold a kayak on 12 June 2023.", "event", "last month", serde_json::json!("2023-06-12")),
            f("The user lost a compass on 2 July 2023.", "event", "two Sundays ago", serde_json::json!("2023-07-01")),
            f("The user owns an accordion on 3 July 2023.", "fact", "", serde_json::Value::Null),
            f("The user has thesis deadlines in the week of 24 July 2023.", "fact", "in the next two weeks", serde_json::json!("2023-07-24")),
        ]),
    )];
    let text = format!("I recently bought a telescope {token}, cleaned the attic and found an old sextant. On Thursday I mended the balcony door. I want to see the planetarium show. I repaired a loom a few weeks ago, sold a kayak last month, lost a compass two Sundays ago and own an accordion. My thesis deadlines are in the next two weeks. I just finished a ropes course, and sorted the cellar a few weeks ago.");
    exchange(&extracting(base, unstated), subject, "s3", "2023-07-15", &text, Some("So the attic was a month ago, and the sextant last week?")).await?;
    let stored = facts(&e, subject, true).await?;
    let find = |word: &str| stored.iter().find(|m| m.content.contains(word));
    for word in ["telescope", "attic", "sextant", "accordion"] {
        match find(word) {
            Some(m) if !m.content.contains("2023") && m.metadata.get("event_date").is_none() && m.occurred_at == Some(said) => {}
            other => problems.push(format!("a fact whose date the user did not state should be stored without it: {:?}", other.map(|m| (&m.content, &m.metadata, m.occurred_at)))),
        }
    }
    if let Some(m) = find("planetarium") {
        problems.push(format!("a date the user did not state is stored in a fact's text: {:?}", m.content));
    }
    // What was just done, or a few weeks ago, has no event date.
    for word in ["ropes", "cellar"] {
        match find(word) {
            Some(m) if m.metadata.get("event_date").is_none() && m.occurred_at == Some(said) => {}
            other => problems.push(format!("a phrase that names no time was given one: {:?}", other.map(|m| (&m.metadata, m.occurred_at)))),
        }
    }
    match find("deadlines") {
        Some(m) if m.metadata["planned_for"] == "2023-07-15/2023-07-30" && m.metadata.get("event_date").is_none() && m.occurred_at == Some(said) => {}
        other => problems.push(format!("a fact about what is still to come: {:?}", other.map(|m| (&m.metadata, m.occurred_at)))),
    }
    // Words that name no exact time stand in the date's place; those that do are worked out,
    // as precisely as they are, whatever the extractor made of them.
    for (word, words, date) in
        [("loom", "\"a few weeks ago\", said on 15 July 2023", None), ("kayak", "\"last month\"", Some("2023-06")), ("compass", "\"two Sundays ago\"", Some("2023-07-02"))]
    {
        match find(word) {
            Some(m) if (m.content.contains(words) || word == "compass") && m.metadata.get("event_date").and_then(|d| d.as_str()) == date => {}
            other => problems.push(format!("a date the user's words do not name, expected {date:?}: {:?}", other.map(|m| (&m.content, &m.metadata)))),
        }
    }
    match find("balcony") {
        Some(m) if m.metadata["event_date"] == "2023-07-13" => {}
        other => problems.push(format!("a date in the user's words was lost: {:?}", other.map(|m| &m.metadata))),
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
    let mut resolved = 4;
    for (text, want) in cases {
        let m = write(format!("{text} (note {token}).")).await?.ok_or_else(|| anyhow::anyhow!("a written statement is not stored"))?;
        let got = m.metadata.get("event_date").and_then(|d| d.as_str());
        if got != want {
            problems.push(format!("rules tier, {text:?}: event date {got:?}, expected {want:?}"));
        }
        resolved += usize::from(got.is_some());
    }
    // A date taken from another round than the ones the fact cites: that round is a source of
    // the fact too, and erasing it erases the fact with the date.
    let elsewhere =
        vec![(format!("regatta {token}"), serde_json::json!([f("The user won the regatta on 11 July 2023.", "event", "last Tuesday", serde_json::json!("2023-07-11"))]))];
    let user = |text: String, i: usize| Message { role: "user".into(), content: text, timestamp: None, id: Some(format!("s4-m{i}")) };
    let messages = vec![user(format!("I won the regatta {token}!"), 0), user(format!("It was last Tuesday (note {token}), in the rain."), 1)];
    read_session(&extracting(base, elsewhere), subject, "s4", "2023-07-15", messages).await?;
    let held = e.list(None, Some(subject.into()), None, 500, 0, true).await?;
    let source = held.iter().find(|m| m.content.contains("in the rain")).map(|m| m.id).ok_or_else(|| anyhow::anyhow!("the round with the date is not stored"))?;
    match held.iter().find(|m| memhouse_core::pack::is_derived(m) && m.content.contains("regatta")) {
        Some(m) if m.metadata["event_date"] == "2023-07-11" && m.metadata["source_ids"].as_array().is_some_and(|s| s.contains(&serde_json::json!(source.to_string()))) => {}
        other => problems.push(format!("the round a date was taken from should be a source of the fact: {:?}", other.map(|m| &m.metadata))),
    }
    e.forget(None, source, Some("bench".into())).await?;
    if let Some(m) = facts(&e, subject, true).await?.iter().find(|m| m.content.contains("regatta")) {
        problems.push(format!("a fact outlived the round its date was taken from: {:?}", m.content));
    }
    // The property itself, over everything the subject holds.
    let all = e.list(None, Some(subject.into()), None, 500, 0, true).await?;
    let mut dated = 0;
    for m in &all {
        let Some(stamp) = m.metadata.get("event_date").and_then(|d| d.as_str()) else { continue };
        dated += 1;
        let observed = m.metadata.get("observed_at").and_then(|s| s.as_str()).and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|t| t.with_timezone(&Utc).date_naive());
        match (latest_day(stamp), observed) {
            (Some(d), Some(o)) if d <= o && m.occurred_at.is_some_and(|t| t.date_naive() <= o) => {}
            other => problems.push(format!("event date {stamp} of {:?} against the day it was said: {other:?}", m.content)),
        }
    }
    if dated != resolved {
        problems.push(format!("{dated} records carry an event date, {resolved} were resolved"));
    }
    Ok(verdict(
        problems,
        format!("{dated} dated, {} left undated", all.len() - dated),
        "resolved dates are stored as the event time with the day they were said beside them; a date after the day it was said is not stored; an unresolved phrase leaves the event time unset; none is later than the day it was said; the assistant's \"three weeks ago\" dates nothing; a date without the user's words for it is not stored, and the fact is kept without it; \"a few weeks ago\" stays in the user's words, and a date against or finer than the words is corrected; erasing the round a date was taken from erases the fact",
    ))
}

/// A hexadecimal token with letters for its digits. The gate reads numbers in a fact as the
/// values it states, and a run whose token ended in "30" gave the old commute the new one's
/// value: nothing was retired, and the check failed for its fixture.
fn wordlike(hex: &str) -> String {
    hex.chars().map(|c| c.to_digit(10).map_or(c, |d| char::from(b'g' + d as u8))).collect()
}

async fn current_value(base: &Engine, subject: &str) -> Outcome {
    let mut problems = vec![];
    let token = wordlike(&memhouse_core::engine::content_hash(subject)[..10]);
    let f = |text: String| serde_json::json!([{ "text": text, "kind": "fact", "date": null, "rounds": [1] }]);
    let old_value = format!("The user's commute to the Ülemiste office takes 45 minutes (note {token}).");
    let new_value = format!("The user's commute to the Ülemiste office takes 30 minutes (note {token}).");
    // A value that changed in other words: nothing the gate's rules retire (no correction
    // marker, no quantity), so both stay current, and the context must say which is earlier.
    let old_shop = format!("The user's favourite coffee shop is Kofeiin on Viru street (note {token}).");
    let new_shop = format!("Røst on Rotermanni street is the user's favourite place for coffee (note {token}).");
    let script = vec![
        (format!("first {token}"), serde_json::json!([f(old_value.clone())[0], f(old_shop.clone())[0]])),
        (format!("second {token}"), serde_json::json!([f(new_value.clone())[0], f(new_shop.clone())[0]])),
    ];
    let mut e = extracting(base, script);
    // How alike the two coffee-shop facts are is the embedder's reading, and the mark depends
    // on it: here it is set, between the mark's threshold and the one of a duplicate, so the
    // mark is exercised on every run, whatever model the profile embeds with. The band is
    // read from the policy in force (and from 0.97, where recall drops a near-duplicate by
    // default): a policy that calls two statements duplicates at the mark's own cosine leaves
    // no room for two restatements, and the fixture says so instead of failing as the product.
    let (mark, duplicate) = (memhouse_core::pack::SAME_STATEMENT_COSINE, e.policy_for(&e.cfg.memory.tenant).await?.policy.write_gate.dedup_threshold.min(0.97));
    anyhow::ensure!(
        duplicate - mark >= 0.02,
        "the fixture needs a margin of 0.02 between the cosine the context marks ({mark}) and the write deduplication threshold (it is {duplicate}, so at least {:.2}): it places its two restated facts in the middle of that band, clear of both ends for any embedder's rounding",
        mark + 0.02
    );
    let alike = (mark + duplicate) / 2.0;
    e.embedder = Arc::new(Alike { base: e.embedder.clone(), text: new_shop.clone(), like: old_shop.clone(), cosine: alike });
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
    // The restated fact: both statements are current records, and the context says which one
    // is the earlier. Anything else is a failure, not another way to pass: the mark is the
    // property, and a fixture that did not reach it has not shown it.
    let marked = |text: &str| block.lines().find(|l| l.contains(text)).map(|l| l.contains("earlier statement, see the one said 2023-06-10"));
    match (status(&old_shop), status(&new_shop)) {
        (Some(MemoryStatus::Committed), Some(MemoryStatus::Committed)) => {
            if marked(&old_shop) != Some(true) || marked(&new_shop) != Some(false) {
                problems.push(format!("the restated fact: earlier marked {:?}, later marked {:?}", marked(&old_shop), marked(&new_shop)));
            }
        }
        other => problems.push(format!("the restated fact was not kept as two current records: {other:?}")),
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
    if let Some(why) = &found.degraded {
        anyhow::bail!("the recall before the erasure did not finish: {why}");
    }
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
    // The round's vector is cached under the key of the part it was made from, not of the
    // whole text: that is the key an erasure has to remove (TR-WF-01).
    let prefix = e.cfg.embedding.passage_prefix.clone().unwrap_or_default();
    let key_of = |text: &str| memhouse_core::engine::content_hash(&format!("{prefix}{text}"));
    let part_key = key_of(memhouse_core::engine::vector_text(&round));
    let cached = |keys: Vec<String>| {
        let e = e.clone();
        async move { e.store.embed_cache_get(e.embedder.id(), &keys).await.map(|v| v.len()) }
    };
    if cached(vec![part_key.clone()]).await? != 1 {
        problems.push("the vector of the round is not cached under the key of the part it was made from".into());
    }
    // Erased with its round: one record, and its words find nothing by keyword or by vector.
    let done = e.forget_by(ForgetRequest { id: Some(round.id), actor: Some("bench".into()), ..Default::default() }).await?;
    if done.deleted != 1 {
        problems.push(format!("the deletion counts {} records for one round", done.deleted));
    }
    let left_cached = cached(vec![part_key, key_of(&round.content)]).await?;
    if left_cached != 0 {
        problems.push(format!("{left_cached} cached vectors of the erased round are left"));
    }
    for mode in [RetrievalMode::Keyword, RetrievalMode::Hybrid] {
        let after = ask(mode).await?;
        // A recall that did not finish found nothing whatever is stored: no evidence of erasure.
        if let Some(why) = &after.degraded {
            problems.push(format!("the recall after the erasure ({mode:?}) did not finish, so it shows nothing: {why}"));
        }
        if after.hits.iter().any(|h| h.memory.content.contains("Zyxtail") || h.memory.id == round.id) {
            problems.push(format!("the end of the reply is still recalled ({mode:?}) after its round was erased"));
        }
    }
    let left = e.list(None, Some(subject.into()), None, 50, 0, true).await?;
    if left.iter().any(|m| m.content.contains("Zyxtail")) || left.len() != 1 {
        problems.push(format!("{} records left, expected the other round only", left.len()));
    }
    problems.extend(part_vectors_go(e, &round, &token).await?);
    Ok(verdict(
        problems,
        format!("{} characters stored, vector from {vector_chars}", round.content.chars().count()),
        "the whole reply is in its round's record, found by a word at its end as one result, and gone with the round: one record deleted, no cached vector left on any way a record goes",
    ))
}

/// The cached vector of a record whose vector is made from the first part of its text goes on
/// every way a record goes, not only a single forget: with the record it was derived from,
/// by retention, with its subject (also where a legal hold keeps another record of it), and
/// by a ledger row applied again. Records of a tenant of their own, so that retention
/// reaches nothing else. Returns what was left.
async fn part_vectors_go(e: &Engine, template: &Memory, token: &str) -> anyhow::Result<Vec<String>> {
    use crate::gov2_checks::record;
    let tenant = format!("bench-g38-{token}");
    let prefix = e.cfg.embedding.passage_prefix.clone().unwrap_or_default();
    let key_of = |text: &str| memhouse_core::engine::content_hash(&format!("{prefix}{text}"));
    let mut planted: Vec<(&str, String)> = vec![];
    // A record of 90 characters whose vector is made from the first 40, with that vector cached.
    let mut long = |way: &'static str, subject: &str, kind: MemoryKind, age_days: i64, source: Option<uuid::Uuid>| {
        let content = format!("{way} {token}: {}", "words of a long reply that go on. ".repeat(3));
        let n = record(template, subject, kind, content, age_days, |m| {
            m.tenant = tenant.clone();
            m.metadata = serde_json::json!({ "vector_chars": 40 });
            if let Some(s) = source {
                m.metadata["source_ids"] = serde_json::json!([s.to_string()]);
                m.metadata["derived"] = serde_json::json!(true);
            }
        });
        planted.push((way, key_of(memhouse_core::engine::vector_text(&n.memory))));
        n
    };
    let (a, b, c, d, r) = ("g38:forget", "g38:retention", "g38:subject", "g38:held", "g38:replay");
    let forgotten = long("a record that is forgotten", a, MemoryKind::Episodic, 0, None);
    let derived = long("a record derived from one that is forgotten", a, MemoryKind::Semantic, 0, Some(forgotten.memory.id));
    let old = long("a round past its retention", b, MemoryKind::Episodic, 40, None);
    let old_fact = long("a fact of a round past its retention", b, MemoryKind::Semantic, 40, Some(old.memory.id));
    let of_subject = long("a record of an erased subject", c, MemoryKind::Episodic, 0, None);
    // A subject with a record under a legal hold is erased record by record, around the hold.
    let beside_held = long("a record erased beside one under a legal hold", d, MemoryKind::Episodic, 0, None);
    // A record deleted by a ledger row applied again, as after a restore: that one, exactly.
    let replayed = long("a record deleted by a ledger row applied again", r, MemoryKind::Episodic, 0, None);
    let held_source = format!("g38-held-{token}");
    let held = record(template, d, MemoryKind::Semantic, format!("held {token}: a record a legal hold keeps."), 0, |m| {
        m.tenant = tenant.clone();
        m.source = held_source.clone();
    });
    let (forget_id, replay_id, held_id) = (forgotten.memory.id, replayed.memory.id, held.memory.id);
    let mut hold = None;
    let vector = vec![0.5; e.embedder.dim()];
    // Set up inside what is cleaned up after: a failure half way leaves nothing planted.
    let outcome: anyhow::Result<Vec<String>> = async {
        e.store.insert(&[forgotten, derived, old, old_fact, of_subject, beside_held, replayed, held]).await?;
        e.store.embed_cache_put(e.embedder.id(), &planted.iter().map(|(_, k)| (k.clone(), vector.clone())).collect::<Vec<_>>()).await?;
        e.store.delete(&tenant, forget_id, "bench").await?;
        e.store.purge_older_than(&tenant, MemoryKind::Episodic, 30).await?;
        e.store.delete_subject(&tenant, c, "bench", true).await?;
        let row = memhouse_core::governance::LedgerEntry {
            at: Utc::now(),
            tenant: tenant.clone(),
            subject: Some(r.into()),
            memory_id: Some(replay_id),
            scope: "record".into(),
            actor: "bench".into(),
            detail: None,
        };
        e.store.ledger_apply(&[row], "bench", &tenant, serde_json::json!({})).await?;
        hold = Some(e.hold_place(&tenant, "source", &held_source, "governance suite, G38", "bench").await?.id);
        e.store.delete_subject(&tenant, d, "bench", true).await?;
        let mut left = vec![];
        if e.store.get(&tenant, held_id).await?.is_none() || e.store.get(&tenant, replay_id).await?.is_some() {
            left.push("the fixture did not take the paths it is for: the held record went, or the replayed deletion did not happen".to_string());
        }
        for (way, key) in &planted {
            if !e.store.embed_cache_get(e.embedder.id(), std::slice::from_ref(key)).await?.is_empty() {
                left.push(format!("the cached vector of {way} is left"));
            }
        }
        Ok(left)
    }
    .await;
    // Whatever happened, nothing of the fixture stays: its hold, its records, and the vectors
    // it planted.
    if let Some(id) = hold {
        let _ = e.hold_release(&tenant, id, "bench").await;
    }
    for subject in [a, b, c, d, r] {
        let _ = e.store.delete_subject(&tenant, subject, "bench", true).await;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vector_is_placed_at_the_cosine_asked_for() {
        let cos = |x: &[f32], y: &[f32]| {
            let dot = |p: &[f32], q: &[f32]| p.iter().zip(q).map(|(a, b)| a * b).sum::<f32>();
            dot(x, y) / (dot(x, x).sqrt() * dot(y, y).sqrt())
        };
        let (a, b) = (vec![0.2, -0.4, 0.1, 0.9], vec![0.7, 0.1, -0.3, 0.2]);
        assert!((cos(&a, &at_cosine(&a, &b, 0.885)) - 0.885).abs() < 1e-4);
        // The same direction twice still gives a vector beside it, not the vector itself.
        assert!((cos(&a, &at_cosine(&a, &a, 0.885)) - 0.885).abs() < 1e-4);
    }

    #[test]
    fn a_span_is_judged_by_its_last_day() {
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();
        assert_eq!(latest_day("2023-07-14"), d("2023-07-14"));
        assert_eq!(latest_day("2023-06"), d("2023-06-01"));
        assert_eq!(latest_day("2022"), d("2022-01-01"));
        assert_eq!(latest_day("2023-07-14/2023-07-18"), d("2023-07-18"));
        assert_eq!(latest_day("2023-07-18/2023-07-14"), None);
        assert_eq!(latest_day("soon"), None);
    }

    #[test]
    fn a_run_token_never_states_a_value() {
        let languages = memhouse_core::lang::Languages::english();
        let retires = |token: &str| {
            let fact = |minutes: u32| format!("The user's commute to the Ülemiste office takes {minutes} minutes (note {token}).");
            languages.values().value_update(&fact(45), &fact(30), 0.6)
        };
        // The token of a run that failed.
        assert!(!retires("33825eba30"));
        assert!(retires(&wordlike("33825eba30")));
    }
}
