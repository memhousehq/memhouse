// SPDX-License-Identifier: Apache-2.0
//! Governance checks for taxonomic memory in use (roadmap G25; MEM-03): the organisation's
//! terms, matched by name in questions and offered to extraction. Each runs on a scratch database
//! of the profile under test, with a stand-in extractor in this process: nothing is paid.
//!
//! - `terms_only_when_approved`: a term is used from an administrator's approval on, and not
//!   once it is revised, rejected or deleted; nothing a writer says makes one of another record.
//! - `terms_keep_access`: a term is given only to who may read it, and a session is extracted
//!   with none that some reader of its facts may not read.

use crate::gov2_checks::{engine_on, scratched, verdict};
use crate::governance::{check, Check};
use memhouse_conformance::fakes::EchoExtractor;
use memhouse_core::caller::Caller;
use memhouse_core::enrich::Spend;
use memhouse_core::identity::{Identity, Principal, PrincipalKind, Via};
use memhouse_core::policy::parse_spec;
use memhouse_core::traits::ChatModel;
use memhouse_core::types::*;
use memhouse_core::{Config, Engine};
use memhouse_store_postgres::PgOptions;
use serde_json::json;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

type Outcome = anyhow::Result<(bool, String, String)>;

const T: &str = "default";

pub(crate) async fn run(engine: &Engine) -> Vec<Check> {
    let list: Vec<(&str, &str, &str, Outcome)> = vec![
        (
            "terms_only_when_approved",
            "MEM-03 (G25)",
            "A term an agent or a user proposes is not matched in a question, nor given to extraction, until an administrator approves it, also when the reader asks for candidates; from then on it is, by each of its names as whole words; the earlier wording is not once the term is revised, nor is a rejected or a deleted one; a fact that repeats a definition goes with the deleted term, also when it is deleted while the model reads it, and the other facts stay; and a record of another type that claims a term's names is not a term",
            scratched(engine, "termappr", only_when_approved).await,
        ),
        (
            "terms_keep_access",
            "MEM-03 / GOV-02 (G25)",
            "A term with a label is not matched for a reader denied the label, an agent's own term is not for another agent, and a term of the organisation's subject is only for who may read that subject; extraction is offered neither a labelled nor a scoped term, and a session that names no term is extracted with the prompt it always had",
            scratched(engine, "termacc", keep_access).await,
        ),
    ];
    list.into_iter()
        .map(|(id, req, title, result)| match result {
            Ok((passed, value, detail)) => check(id, req, title, passed, value, "all", detail),
            Err(e) => crate::governance::errored(id, req, title, "all", e),
        })
        .collect()
}

/// Extracts as `EchoExtractor` does and keeps the prompts. It is a model that does not keep to its
/// instructions: it adds each definition it was given as a fact of its own.
#[derive(Default)]
struct Listening {
    prompts: Mutex<Vec<String>>,
    /// A record deleted while the model answers.
    deletes: Mutex<Option<(Engine, Uuid)>>,
}

/// How a fact that repeats a definition starts.
const REPEATED: &str = "It was agreed that";

#[async_trait::async_trait]
impl ChatModel for Listening {
    fn id(&self) -> String {
        "stub:listening".into()
    }
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)> {
        self.prompts.lock().unwrap().push(user.to_string());
        let gone = self.deletes.lock().unwrap().take();
        if let Some((e, id)) = gone {
            anyhow::ensure!(e.store.delete(T, id, "bench").await?, "nothing was deleted during the call");
        }
        let (answer, usage) = EchoExtractor.chat(system, user).await?;
        let mut answer: serde_json::Value = serde_json::from_str(&answer)?;
        let given = user.split("\n\nSession date:").next().unwrap_or_default().split_once("own terms").map(|(_, g)| g).unwrap_or_default();
        for definition in given.lines().filter_map(|l| l.strip_prefix("- ")) {
            answer["facts"].as_array_mut().expect("a list").push(json!({ "text": format!("{REPEATED} {definition}"), "rounds": [1] }));
        }
        Ok((answer.to_string(), usage))
    }
}

fn extracting(c: &mut Config) {
    c.enrich.enabled = true;
    c.enrich.escalate = false;
    c.enrich.min_user_chars = 1;
    c.enrich.workers = 0;
    c.governance.audit_reads = false;
    c.usage = Default::default();
    c.budgets = Default::default();
}

async fn who(e: &Engine, id: &str, kind: PrincipalKind, f: impl FnOnce(&mut Principal)) -> anyhow::Result<Caller> {
    let mut p = Principal::new(id, T, kind, "bench");
    f(&mut p);
    e.store.principal_put(&p).await?;
    let user = (kind == PrincipalKind::User).then(|| id.to_string());
    Ok(e.caller(Identity { scopes: kind.permissions(), principal: p, user, key_id: None, expires_at: None, via: Via::Key }))
}

fn term(subject: &str, content: &str) -> RememberRequest {
    RememberRequest { subject: Some(subject.into()), content: content.into(), kind: Some(MemoryKind::Taxonomic), wait: true, ..Default::default() }
}

/// The records a question brings back by name, not by similarity.
async fn named(c: &Caller, subject: &str, query: &str, include_candidates: bool) -> anyhow::Result<Vec<Hit>> {
    let r = c.recall(RecallRequest { subject: Some(subject.into()), query: query.into(), k: Some(20), include_candidates, ..Default::default() }).await?;
    anyhow::ensure!(r.degraded.is_none(), "the recall was degraded: {:?}", r.degraded);
    Ok(r.hits.into_iter().filter(|h| h.exact).collect())
}

fn ids(hits: &[Hit]) -> Vec<Uuid> {
    hits.iter().map(|h| h.memory.id).collect()
}

/// The facts of a session that repeat a definition, and the others.
async fn facts_of(e: &Engine, subject: &str, session: &str) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let q = ListQuery { tenant: T.into(), subject: Some(subject.into()), limit: 500, ..Default::default() };
    let facts = e.store.list(&q).await?.into_iter().filter(|m| m.metadata["derived"] == true && m.session_id.as_deref() == Some(session));
    Ok(facts.map(|m| m.content).partition(|c| c.starts_with(REPEATED)))
}

/// The prompt a session of one message is extracted with, to the end; nothing when the model was
/// not called, because the same prompt was answered before.
async fn prompt_of(e: &Engine, chat: &Listening, subject: &str, session: &str, text: &str) -> anyhow::Result<Option<String>> {
    e.ingest(IngestRequest {
        subject: Some(subject.into()),
        session_id: Some(session.into()),
        messages: vec![Message { role: "user".into(), content: text.into(), timestamp: None, id: Some(format!("{session}-1")) }],
        actor: Some("bench".into()),
        wait: true,
        ..Default::default()
    })
    .await?;
    let before = chat.prompts.lock().unwrap().len();
    let done = e.store.enrich_status(T, Some(subject)).await?.done;
    anyhow::ensure!(e.enrich_once_for(T, subject, &Spend::default()).await?, "no extraction ran for {session}");
    let after = e.store.enrich_status(T, Some(subject)).await?;
    anyhow::ensure!(after.done == done + 1 && after.pending + after.running + after.failed == 0, "the extraction of {session} did not complete: {after:?}");
    let prompts = chat.prompts.lock().unwrap();
    anyhow::ensure!(prompts.len() <= before + 1, "{} model calls for {session}", prompts.len() - before);
    Ok(prompts.get(before).cloned())
}

async fn only_when_approved(base: &Engine, url: String) -> Outcome {
    let mut problems = vec![];
    let chat = Arc::new(Listening::default());
    let e = engine_on(base, &url, PgOptions::default(), extracting).await?.with_chat(Some(chat.clone()));
    let root = e.caller(Identity::operator(&e.cfg, "bench"));
    let agent = who(&e, "agent:a", PrincipalKind::Agent, |_| {}).await?;
    let subject = "term:acme";
    let ana = who(&e, "user:ana", PrincipalKind::User, |p| p.subjects = vec!["term:*".into()]).await?;
    let (question, said) = ("How is our quokka score doing?", "The quokka score fell again this week.");
    let review = |id: Uuid, action: ReviewAction| root.review(ReviewRequest { id, action, reason: Some("checked".into()), content: None });

    let mut proposed = term(subject, "");
    proposed.structured = Some(Structured { record_type: "term".into(), attrs: json!({ "term": "Quokka score", "aliases": ["QKS"], "meaning": "renewal risk from 1 to 9" }) });
    proposed.content = "The quokka score (QKS) is the renewal risk from 1 to 9.".into();
    let a = agent.remember(proposed).await?;
    let b = ana.remember(term(subject, "Quokka score means the number of quokkas.")).await?;
    if (a.status, b.status) != (MemoryStatus::Candidate, MemoryStatus::Candidate) {
        problems.push(format!("proposed terms are {} and {}", a.status.as_str(), b.status.as_str()));
    }
    // A fact that brings the server's key with it.
    let mut fake = term(subject, "The office has a garden with a pond.");
    fake.kind = Some(MemoryKind::Semantic);
    fake.metadata = Some(json!({ memhouse_core::terms::KEY: ["quokka score", "quokka"] }));
    root.remember(fake).await?;
    for candidates in [false, true] {
        let got = named(&root, subject, question, candidates).await?;
        if !got.is_empty() {
            problems
                .push(format!("before approval (candidates asked for: {candidates}) the question found by name: {:?}", got.iter().map(|h| &h.memory.content).collect::<Vec<_>>()));
        }
    }
    let plain = prompt_of(&e, &chat, subject, "s1", said).await?.unwrap_or_default();
    if plain.contains("renewal risk") || plain.contains("number of quokkas") {
        problems.push("extraction was given an unapproved term".into());
    }

    review(a.id, ReviewAction::Commit).await?;
    review(b.id, ReviewAction::Reject).await?;
    for q in [question, "What does QKS mean?", "the QUOKKA SCORE's trend"] {
        let got = named(&agent, subject, q, false).await?;
        if ids(&got) != [a.id] {
            problems.push(format!("{q:?} found {:?} by name, not the approved term alone", ids(&got)));
        }
    }
    for q in ["Where do quokkas score goals?", "qksx", "the score"] {
        if !named(&agent, subject, q, false).await?.is_empty() {
            problems.push(format!("{q:?} does not name the term, and found it by name"));
        }
    }
    if named(&agent, "term:other", question, false).await?.iter().any(|h| h.memory.id == a.id) {
        problems.push("a term of one subject was found in another".into());
    }
    let shown = "Ana showed the quokka score to the board on Monday.";
    let with = prompt_of(&e, &chat, subject, "s2", shown).await?.unwrap_or_default();
    if !with.contains("renewal risk") || with.contains("number of quokkas") {
        problems.push("extraction was not given exactly the approved term".into());
    }
    let (repeated, own) = facts_of(&e, subject, "s2").await?;
    if repeated.len() != 1 || own.is_empty() {
        problems.push(format!("the session gave the facts {repeated:?} and {own:?}"));
    }
    if prompt_of(&e, &chat, subject, "s2b", shown).await?.is_none() {
        problems.push("the answer to a prompt with a definition was cached".into());
    }

    // A revision takes over; what it replaced is no longer in use. A deleted term is gone.
    let mut newer = term(subject, "The quokka score is the churn risk in percent.");
    newer.supersedes = Some(a.id);
    let c = root.remember(newer).await?;
    let got = ids(&named(&agent, subject, question, false).await?);
    let old_name = ids(&named(&agent, subject, "What does QKS mean?", false).await?);
    if got != [c.id] || !old_name.is_empty() {
        problems.push(format!("after a revision to {}: {got:?} by the name both have, {old_name:?} by the old one's alias", c.id));
    }
    // The term the session was read with takes the fact that repeats its definition along, and
    // leaves what the conversation says; the model's answer was not kept.
    e.store.delete(T, a.id, "bench").await?;
    let (mut left, still) = facts_of(&e, subject, "s2").await?;
    left.extend(facts_of(&e, subject, "s2b").await?.0);
    if !left.is_empty() || still != own {
        problems.push(format!("after the term was deleted the session has {left:?} and {still:?}"));
    }
    // Here, and with the deletion during the call below, every word of the definition was said too,
    // and in its order, but not the definition.
    prompt_of(&e, &chat, subject, "s2c", "Bo asked who owns the quokka score. It was agreed that the quokka score is anything except the churn risk in percent.").await?;
    let before = facts_of(&e, subject, "s2c").await?.0.len();
    e.store.delete(T, c.id, "bench").await?;
    let (left, _) = facts_of(&e, subject, "s2c").await?;
    if before != 1 || !left.is_empty() {
        problems.push(format!("a deleted term left {left:?}"));
    }
    let gone = prompt_of(&e, &chat, subject, "s3", "Nobody looks at the quokka score any more.").await?;
    if !named(&agent, subject, question, false).await?.is_empty() || gone.is_none_or(|p| p.contains("risk")) {
        problems.push("a deleted term is still in use".into());
    }
    // One deleted while the model reads its definition: nothing is written from that answer, and
    // the session waits for its next try.
    let d = root.remember(term(subject, "Numbat rate means the share of trials that convert.")).await?;
    *chat.deletes.lock().unwrap() = Some((e.clone(), d.id));
    if prompt_of(&e, &chat, subject, "s4", "It was agreed that numbat rate means anything but the share of trials that convert.").await.is_ok() {
        problems.push("an extraction completed although its term was deleted during the call".into());
    }
    let (left, own) = facts_of(&e, subject, "s4").await?;
    let waits = e.store.enrich_status(T, Some(subject)).await?.pending;
    if !left.is_empty() || !own.is_empty() || waits != 1 {
        problems.push(format!("a term deleted during the call left {left:?} and {own:?}, with {waits} jobs waiting"));
    }
    let n = problems.len();
    verdict(
        problems,
        format!("{n} violations"),
        "used from approval on, by each name, and not after a revision, a rejection or a deletion, which takes the facts that repeat a definition",
    )
}

async fn keep_access(base: &Engine, url: String) -> Outcome {
    let mut problems = vec![];
    let chat = Arc::new(Listening::default());
    let e = engine_on(base, &url, PgOptions::default(), extracting).await?.with_chat(Some(chat.clone()));
    let spec = parse_spec(&format!("name = \"glossary\"\n[scope]\ntenant = \"{T}\"\n[recall]\norg_subjects = [\"glossary:all\"]"))?;
    let version = e.policy_propose(T, &spec, "admin:bench", None).await?.version;
    e.policy_approve(T, version, "admin:bench").await?;
    let root = e.caller(Identity::operator(&e.cfg, "bench"));
    let (subject, org) = ("term:acme", "glossary:all");
    let put = |subject: &str, content: &str, labels: &[&str], agent: Option<&str>| {
        let mut r = term(subject, content);
        r.labels = labels.iter().map(|l| l.to_string()).collect();
        r.scope = agent.map(|a| Scope { agent: Some(a.into()), ..Default::default() });
        root.remember(r)
    };
    let open = put(subject, "Falcon means the spring release.", &[], None).await?.id;
    let secret = put(subject, "Osprey means the purchase of Globex.", &["deal"], None).await?.id;
    let own = put(subject, "Kestrel means the scratch list of agent x.", &[], Some("agent:x")).await?.id;
    let shared = put(org, "Heron means the partner programme.", &[], None).await?.id;
    let shared_secret = put(org, "Egret means the planned layoffs.", &["deal"], None).await?.id;
    let question = "Falcon, Osprey, Kestrel, Heron, Egret?";

    let reader = |id: &'static str, subjects: &'static [&'static str], denied: &'static [&'static str]| {
        let e = &e;
        async move {
            who(e, id, PrincipalKind::Agent, |p| {
                p.subjects = subjects.iter().map(|s| s.to_string()).collect();
                p.denied_labels = denied.iter().map(|s| s.to_string()).collect();
            })
            .await
        }
    };
    // (reader, what it finds by name when each term is asked for on its own)
    let readers = [
        (reader("agent:x", &["term:*", "glossary:*"], &[]).await?, vec![open, secret, own, shared, shared_secret]),
        (reader("agent:y", &["term:*", "glossary:*"], &["deal"]).await?, vec![open, shared]),
        (reader("agent:z", &["term:*"], &[]).await?, vec![open, secret]),
    ];
    for (c, want) in &readers {
        let mut got = vec![];
        for word in question.split(", ") {
            for h in named(c, subject, &format!("what is {word}"), false).await? {
                if h.org != [shared, shared_secret].contains(&h.memory.id) {
                    problems.push(format!("{:?} is marked org = {}", h.memory.content, h.org));
                }
                got.push(h.memory.id);
            }
        }
        if got != *want {
            problems.push(format!("{} found {} terms by name, not the {} it may read", c.who.id(), got.len(), want.len()));
        }
        // All of them at once: some of what may be read, nothing else.
        let all = ids(&named(c, subject, question, false).await?);
        if all.is_empty() || all.iter().any(|id| !want.contains(id)) {
            problems.push(format!("{} asked for every term and found {all:?}", c.who.id()));
        }
    }

    // With two places, one is for the organisation: its term or its best memory, not both.
    put(org, "Partners of the programme are paid in March.", &[], None).await?;
    root.remember(RememberRequest { subject: Some(subject.into()), content: "The partner programme paid Acme in March.".into(), wait: true, ..Default::default() }).await?;
    let two = readers[0].0.recall(RecallRequest { subject: Some(subject.into()), query: "When is Heron paid?".into(), k: Some(2), ..Default::default() }).await?;
    if two.hits.iter().filter(|h| h.org).count() != 1 || two.hits.len() != 2 {
        problems.push(format!("a recall of 2 returned {:?}", two.hits.iter().map(|h| (h.org, &h.memory.content)).collect::<Vec<_>>()));
    }

    let prompt = prompt_of(&e, &chat, subject, "s1", "Falcon slipped, Osprey is on, Kestrel is long, Heron grew and Egret waits.").await?.unwrap_or_default();
    let given: Vec<&str> = ["spring release", "purchase of Globex", "scratch list", "partner programme", "layoffs"].into_iter().filter(|d| prompt.contains(d)).collect();
    if given != ["spring release", "partner programme"] {
        problems.push(format!("extraction was given the definitions {given:?}"));
    }
    // The same words once more, now that the subject has no open term: the prompt is the same to
    // the byte, so the model is not asked again.
    let words = "The invoice was paid on time and the garden is green.";
    let here = prompt_of(&e, &chat, subject, "s2", words).await?;
    e.store.delete(T, open, "bench").await?;
    let there = prompt_of(&e, &chat, subject, "s3", words).await?;
    if here.as_ref().is_none_or(|p| p.contains("own terms")) || there.is_some() {
        problems.push("a session that names no term was extracted with another prompt".into());
    }
    let n = problems.len();
    verdict(problems, format!("{n} violations"), "3 readers each given the terms they may read; extraction given the 2 open ones of 5")
}
