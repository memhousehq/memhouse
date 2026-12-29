// SPDX-License-Identifier: Apache-2.0
//! Asynchronous enrichment: a small LLM reads each stored session and writes back short,
//! dated, self-contained facts (events, preferences, plans, changes). Ingest only queues a
//! job, so writes stay fast and recall keeps working on the raw rounds while jobs run; facts
//! become searchable as each job lands.
//!
//! Facts are ordinary memories: they pass the write gate (redaction, injection quarantine),
//! carry the session and message refs of the rounds they came from, and are deleted with
//! those rounds. Extraction answers are cached by content, so a repeated session costs nothing.

use crate::dating::{self, Known, Range};
use crate::engine::{content_hash, Engine, Origin, StillThere};
use crate::types::*;
use chrono::{DateTime, Utc};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::Instrument;
use uuid::Uuid;

/// Bump when the prompt or output format changes: it is part of the cache key.
///
/// `facts-v2` (G38): the date of an event is written into the fact's text as an absolute date
/// and returned as `date` only when it can be worked out; a changed value is stated as the new
/// value; things that are counted later are one fact each.
///
/// `facts-v3`: a word that names no time ("recently", "lately", "just") gives no date, where v2
/// often made it the week before; and the time of what the user did comes from the user's words,
/// not from the assistant's.
///
/// `facts-v4`: every date comes with the user's words that give it (`when`), and those words are
/// looked for in what the user said ([`quoted`]): a date nobody stated does not stand.
///
/// `facts-v5`: a day or month said without a year is the latest one before the session (for a
/// plan the next one), where v4 often left it out because "the year was not specified".
pub const PROMPT_VERSION: &str = "facts-v5";

const SYSTEM: &str = "You extract long-term memories from a conversation so an assistant can answer questions about it months later. Output JSON only.";

const INSTRUCTIONS: &str = r#"Extract every durable piece of information about the user (or, in a group chat, about each named person): facts about their life, events they took part in, things they bought, did, planned, owned, liked or disliked, people they mentioned, numbers, names, places, and anything they changed or updated.

Rules:
- One fact per item, self-contained and specific: keep names, titles, brands, amounts and counts. Write "the user" for the user, real names for named people.
- One fact per event or item, so they can be counted later: three trips are three facts, not one.
- Time: every fact about something that happened or is planned says when, in its text, as an absolute date worked out from the session date: "on 14 July 2023" for a day, "in the week of 3 July 2023" for a week, "in June 2023" for a month, "in 2021" for a year. Never leave "yesterday", "last week", "recently", "next month" or "the session date" in a fact.
- A line "(dates: ...)" under a round gives the dates that the relative phrases of that round stand for: use them as they are.
- "date" is the date of the event the fact is about: YYYY-MM-DD, or YYYY-MM when only the month is known, or YYYY when only the year is known (for a week, its Monday). It is never later than the session date, except for a plan, where it is the planned date. Use null when the fact has no time of its own (a preference, a trait, a relationship) or when the time cannot be worked out ("a while ago", "when I was younger"): never guess a date.
- A day or a month said without a year is the latest one before the session date, and for a plan the next one after it. A weekday said with it never changes the year. A weekday alone ("on Tuesday"), for something that happened, is the latest such day before the session date. Never write that the year is unknown or not specified.
- "when" is the user's own words that give that time, copied exactly from any round ("last week", "on the 3rd", "yesterday"), without anything added. A date needs these words: if you cannot copy them, "when" and "date" are both null and the text names no day, week or month for the event.
- "recently", "lately", "these days", "the other day", "just", "finally", "a few days ago", "a few weeks ago" and "a few months ago" name no date: a fact that has only such words gets "when": null and "date": null, and its text says "shortly before", "a few weeks before" and so on with the session date, or "as of" it for something that goes on. Do not turn them into a day or a week, nor into the session date.
- A period the user asks about ("add up what I spent in the past month") is not the time of each thing they then mention: those have no date unless the user gives one.
- When something happened to the user is known only from the user's own words. If the assistant mentions a time the user did not give or confirm ("so that was a month ago?"), leave it out.
- Examples, for a session dated 2023-05-16 (Tuesday):
  "Someone scratched my car last week" -> {"text": "Someone scratched the user's car in the week of 8 May 2023 (the week before 16 May 2023).", "kind": "event", "when": "last week", "date": "2023-05-08"}
  "We got back from Rio yesterday" -> {"text": "The user got back from Rio on 15 May 2023.", "kind": "event", "when": "yesterday", "date": "2023-05-15"}
  "The concert was last weekend" -> {"text": "The user went to the concert on the weekend of 13 May 2023.", "kind": "event", "when": "last weekend", "date": "2023-05-13"}
  "My parents stayed with us in November" -> {"text": "The user's parents stayed with the user in November 2022.", "kind": "event", "when": "in November", "date": "2022-11"}
  "I just joined a rowing club" -> {"text": "The user joined a rowing club shortly before 16 May 2023.", "kind": "event", "when": null, "date": null}
  "I've been baking a lot lately" -> {"text": "The user bakes a lot, as of 16 May 2023.", "kind": "fact", "when": null, "date": null}
  "We might repaint the kitchen next month" -> {"text": "The user may repaint the kitchen in June 2023.", "kind": "plan", "when": "next month", "date": "2023-06"}
  "I ran a marathon a few years ago" -> {"text": "The user ran a marathon a few years before 2023.", "kind": "event", "when": null, "date": null}
- When the user changes or updates something (a new address, job, count, record, routine), state the new value as a fact and say what it replaces: "The user's commute now takes 30 minutes (it was 45 minutes before)."
- Include preferences and opinions as facts ("the user prefers ..."), and plans with the date they are planned for.
- Include what the assistant recommended or provided only when the user asked for something specific about themselves.
- Skip generic knowledge, small talk and assistant boilerplate. If nothing is worth remembering, return {"facts": []}.
- "rounds" lists the round numbers the fact comes from.

Output format:
{"facts": [{"text": "...", "kind": "event|fact|preference|plan", "when": "the user's words or null", "date": "YYYY-MM-DD, YYYY-MM, YYYY or null", "rounds": [1]}]}"#;

/// Added for a server with more than one language (G36): facts stay in the language they were
/// stated in, so the statement gate and the keyword search read them with the right pack.
const ANY_LANGUAGE: &str = "\n\nThe conversation may be in any language. Write each fact's \"text\" in the language it was stated in (in that language, write the equivalent of \"the user\"); keep the JSON keys and the \"kind\" values in English.";

#[derive(Debug, serde::Deserialize)]
struct Extracted {
    #[serde(default)]
    facts: Vec<ExtractedFact>,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct ExtractedFact {
    text: String,
    #[serde(default)]
    kind: Option<String>,
    /// The user's words that give the date, as the model copied them.
    #[serde(default)]
    when: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    rounds: Vec<serde_json::Value>,
    /// What the fact is about, as the model named it ([`crate::category::tags`] reads it).
    #[serde(default)]
    categories: serde_json::Value,
}

/// Process-wide enrichment spend, so `max_cost_usd` holds across workers.
#[derive(Default)]
pub struct Spend {
    micro_usd: AtomicU64,
    /// Per tenant: the jobs extracted, and those the large model read (ECON-04's cap).
    tiers: std::sync::Mutex<std::collections::HashMap<String, TenantTiers>>,
    unpriced: AtomicBool,
}

#[derive(Default)]
struct TenantTiers {
    sessions: std::collections::HashSet<String>,
    large: std::collections::HashSet<String>,
}

impl Spend {
    /// Count one extracted session of `tenant`: once per session (its subject and session
    /// id), however many jobs the session has and however often one is retried.
    fn session(&self, tenant: &str, session: &str) {
        let mut t = self.tiers.lock().expect("tiers");
        t.entry(tenant.to_string()).or_default().sessions.insert(session.to_string());
    }

    /// Take one large-model extraction from the tenant's share (`large_max_share` of its
    /// extracted sessions in this process), if it has one left. A session that already holds
    /// one keeps it on a retry.
    fn take_large(&self, tenant: &str, session: &str, max_share: f32) -> bool {
        let mut t = self.tiers.lock().expect("tiers");
        let e = t.entry(tenant.to_string()).or_default();
        if e.large.contains(session) {
            return true;
        }
        let ok = (e.large.len() + 1) as f64 <= max_share.clamp(0.0, 1.0) as f64 * e.sessions.len() as f64;
        if ok {
            e.large.insert(session.to_string());
        }
        ok
    }

    /// Sessions extracted for `tenant` in this process, and those of them the large model read.
    pub fn tiers(&self, tenant: &str) -> (u64, u64) {
        self.tiers.lock().expect("tiers").get(tenant).map(|e| (e.sessions.len() as u64, e.large.len() as u64)).unwrap_or_default()
    }

    /// A model call came back with tokens and no cost: the spend is no longer known. True the
    /// first time.
    fn mark_unpriced(&self) -> bool {
        !self.unpriced.swap(true, Ordering::Relaxed)
    }

    /// Whether some call's cost is unknown, so `max_cost_usd` cannot be enforced exactly.
    pub fn unpriced(&self) -> bool {
        self.unpriced.load(Ordering::Relaxed)
    }

    pub fn add(&self, usd: f64) -> f64 {
        let add = (usd * 1e6).round() as u64;
        (self.micro_usd.fetch_add(add, Ordering::Relaxed) + add) as f64 / 1e6
    }
    pub fn usd(&self) -> f64 {
        self.micro_usd.load(Ordering::Relaxed) as f64 / 1e6
    }
}

/// A round as the extractor is given it ([`render`]): what is shown in full, and the reply that
/// is cut to `assistant_chars`.
fn parts(r: &Memory) -> (&str, Option<&str>) {
    match crate::engine::reply_at(&r.content) {
        Some(p) if p > 0 => (&r.content[..p - 1], Some(&r.content[p..])),
        // A round that is one `assistant:` message (a session that opens with a reply) is
        // left as it has been shown since replies were kept whole: the extractions of
        // the published benchmark runs are cached under those prompts.
        Some(_) => (r.content.as_str(), None),
        None => (crate::engine::vector_text(r), None),
    }
}

/// About how many tokens of a round the extractor is shown.
pub fn shown_tokens(r: &Memory, assistant_chars: usize) -> usize {
    let (whole, reply) = parts(r);
    crate::pack::approx_tokens(whole) + reply.map_or(0, |a| a.chars().take(assistant_chars).count() / 4)
}

/// How rounds that arrive one ingest at a time are read together (`[enrich] gather_*`). On LoCoMo,
/// chunks of about 2,000 tokens gave better answers than one turn at a time, with a twentieth
/// of the calls (docs/benchmarks.md).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gather {
    pub tokens: usize,
    pub quiet_secs: u64,
    pub max_wait_secs: u64,
    pub assistant_chars: usize,
}

impl Gather {
    pub fn of(cfg: &crate::config::EnrichConfig) -> Option<Gather> {
        let g = Gather { tokens: cfg.gather_tokens, quiet_secs: cfg.gather_quiet_secs, max_wait_secs: cfg.gather_max_wait_secs, assistant_chars: cfg.assistant_chars };
        (g.tokens > 0).then_some(g)
    }

    fn size<'a>(&self, rounds: impl Iterator<Item = &'a Memory>) -> usize {
        rounds.map(|r| shown_tokens(r, self.assistant_chars)).sum()
    }

    /// Whether `new` rounds may join the job of `waiting` ones of the same conversation: there is
    /// room, and they are the same people's to read. A fact may cite rounds of the whole job,
    /// so rounds of another scope, user or label are never read with these.
    pub fn joins(&self, waiting: &[Memory], new: &[&Memory]) -> bool {
        let Some(first) = waiting.first() else { return false };
        let alike = |r: &Memory| r.scope == first.scope && crate::intake::same_labels(&r.labels, &first.labels) && r.provenance.user == first.provenance.user;
        waiting.iter().chain(new.iter().copied()).all(alike) && self.size(waiting.iter()) + self.size(new.iter().copied()) <= self.tokens
    }

    /// When a job of these rounds, queued `waited_secs` ago, is due, in seconds from now, if
    /// nothing joins it: at once when it is full.
    pub fn due_in(&self, rounds: &[&Memory], waited_secs: u64) -> u64 {
        if self.size(rounds.iter().copied()) >= self.tokens {
            return 0;
        }
        self.quiet_secs.min(self.max_wait_secs.saturating_sub(waited_secs))
    }
}

/// A date as the extractor is given it.
fn day_line(t: Option<DateTime<Utc>>) -> String {
    t.map(|t| t.format("%Y-%m-%d (%A)").to_string()).unwrap_or_else(|| "unknown".into())
}

/// Render a session for the extractor: rounds numbered from 1, user text in full, assistant
/// replies cut to `assistant_chars`. Returns the text and the total user characters.
///
/// A reply is told from the user's words by the `assistant:` line it starts with. A round
/// whose reply has another speaker's name has no such line, and where a reply starts in it
/// cannot be read back from the text: a message stored on its own ("Caroline: …", how a
/// conversation between people is ingested) starts with a name too, and is all user text.
/// Such a round is shown whole, as it always was, but no further than the part its vector is
/// made from (`metadata.vector_chars`, set when a reply in it is long): that is the text the
/// round was stored with before replies were kept whole (G38), so a long reply under another
/// name is not sent to the extractor in full.
///
/// Under a round, `dates` lists what the rules resolve its relative time phrases to ("last
/// Thursday" = 2023-12-14), so the calendar arithmetic is done by the rules and the model
/// only has to use the result (G38: small models miscount weekdays). Only the user's words are
/// read for them ([`crate::engine::user_words`]): the prompt tells the model to use these dates
/// as they are, so a phrase of the assistant's reply would date what the user did.
fn render(rounds: &[Memory], assistant_chars: usize, dates: impl Fn(&Memory, &str) -> Vec<crate::query::EventDate>) -> (String, usize) {
    let mut out = String::new();
    let mut user_chars = 0;
    // Rounds of several days read together: each day opens with its own date line, since a
    // relative phrase counts from the day it was said. Rounds of one day are shown as before.
    let day = |r: &Memory| r.occurred_at.map(|t| t.date_naive());
    let many_days = rounds.iter().any(|r| day(r) != day(&rounds[0]));
    for (i, r) in rounds.iter().enumerate() {
        if many_days && (i == 0 || day(r) != day(&rounds[i - 1])) {
            out.push_str(&format!("[Session date: {}]\n", day_line(r.occurred_at)));
        }
        out.push_str(&format!("[round {}]\n", i + 1));
        let (user, assistant) = parts(r);
        user_chars += user.chars().count();
        out.push_str(user.trim());
        if assistant.is_none() && user.len() < r.content.len() {
            out.push_str(" …");
        }
        out.push('\n');
        if let Some(a) = assistant {
            let cut: String = a.chars().take(assistant_chars).collect();
            out.push_str(cut.trim());
            if a.chars().count() > assistant_chars {
                out.push_str(" …");
            }
            out.push('\n');
        }
        let resolved: Vec<String> = dates(r, crate::engine::user_words(user)).iter().map(|d| format!("\"{}\" = {}", d.phrase, d.label())).collect();
        if !resolved.is_empty() {
            out.push_str(&format!("(dates: {})\n", resolved.join("; ")));
        }
    }
    (out, user_chars)
}

/// What was said in the rounds, as far as [`render`] shows it, without the marks it adds around
/// it (round numbers, speakers, resolved dates): the text a term is looked for in.
fn said(rounds: &[Memory], assistant_chars: usize) -> String {
    let mut out = String::new();
    for r in rounds {
        let (text, _) = render(std::slice::from_ref(r), assistant_chars, |_, _| vec![]);
        for (i, line) in text.lines().skip(1).enumerate() {
            // A speaker opens the round's text or, for a reply, its own line.
            let speaker = line.split_once(": ").filter(|(who, _)| if i == 0 { !who.is_empty() && who.split_whitespace().count() <= 3 } else { *who == "assistant" });
            out.push_str(speaker.map_or(line, |(_, t)| t));
            out.push('\n');
        }
        // A clause ends with the round: no term is made of the end of one and the start of the next.
        out.push_str(".\n");
    }
    out
}

/// Parse the model's answer: the JSON object in the text. A truncated answer (the model hit its
/// token limit) still yields every complete fact object before the cut.
fn parse(text: &str) -> anyhow::Result<Vec<ExtractedFact>> {
    parse_answer(text).map(|(f, _)| f)
}

/// The facts of an answer, and whether the answer was complete (false: cut at the token limit,
/// only the facts before the cut were recovered).
fn parse_answer(text: &str) -> anyhow::Result<(Vec<ExtractedFact>, bool)> {
    let keep = |v: Vec<ExtractedFact>| v.into_iter().filter(|f| f.text.trim().chars().count() >= 8).collect::<Vec<_>>();
    let start = text.find('{').ok_or_else(|| anyhow::anyhow!("no JSON object in extractor output"))?;
    if let Some(end) = text.rfind('}') {
        if let Ok(e) = serde_json::from_str::<Extracted>(&text[start..=end]) {
            return Ok((keep(e.facts), true));
        }
    }
    let list = text[start..].find('[').map(|i| start + i + 1).ok_or_else(|| anyhow::anyhow!("no fact list in extractor output"))?;
    let mut facts = vec![];
    let (mut depth, mut in_str, mut esc, mut obj_start) = (0usize, false, false, None);
    for (i, c) in text[list..].char_indices() {
        if in_str {
            match (esc, c) {
                (true, _) => esc = false,
                (false, '\\') => esc = true,
                (false, '"') => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => {
                if depth == 0 {
                    obj_start = Some(list + i);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if let (0, Some(s0)) = (depth, obj_start.take()) {
                    if let Ok(f) = serde_json::from_str::<ExtractedFact>(&text[s0..=list + i]) {
                        facts.push(f);
                    }
                }
            }
            ']' if depth == 0 => break,
            _ => {}
        }
    }
    if facts.is_empty() {
        anyhow::bail!("could not parse extractor output");
    }
    Ok((keep(facts), false))
}

/// The rounds a fact cites (1-based), as indexes into the session; empty when it cites none or
/// only rounds that do not exist.
fn cited(f: &ExtractedFact, n: usize) -> Vec<usize> {
    f.rounds.iter().filter_map(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))).filter_map(|i| (i as usize).checked_sub(1)).filter(|i| *i < n).collect()
}

fn content_words(s: &str) -> std::collections::HashSet<String> {
    // Five letters stand for the word, so "moving" in the fact meets "moved" in the round.
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4 && !w.chars().any(|c| c.is_ascii_digit()))
        .map(|w| w.to_lowercase().chars().take(5).collect::<String>())
        .filter(|w| w != "user" && w != "users")
        .collect()
}

/// Confidence of one extracted fact, 0.3 to 0.95 (the "confidence score on extracted facts" of
/// ECON-04): the part of its content words found in the rounds it cites. A fact that cites no
/// round is compared with the whole session and loses a tenth. Deterministic and free: it says
/// how well the fact is grounded in what was said, not whether the model felt sure. Numbers
/// and dates are left out, since the extractor rewrites them ("last week" becomes a date).
pub fn fact_confidence(fact: &str, cited_rounds: &str, cites: bool) -> f32 {
    let words = content_words(fact);
    if words.is_empty() {
        return 0.3;
    }
    let source = content_words(cited_rounds);
    let found = words.iter().filter(|w| source.contains(*w)).count() as f32 / words.len() as f32;
    let c = 0.3 + 0.65 * found;
    if cites {
        c
    } else {
        (c - 0.1).max(0.3)
    }
}

/// Confidence of a session's extraction: the mean of its facts'. An answer cut at the token
/// limit is capped at 0.5 (facts are missing), and an answer with no facts for a session with
/// plenty of user text scores 0.4 (the model may have given up).
fn session_confidence(facts: &[f32], complete: bool, user_chars: usize) -> f32 {
    if facts.is_empty() {
        return if user_chars >= 400 { 0.4 } else { 0.9 };
    }
    let mean = facts.iter().sum::<f32>() / facts.len() as f32;
    if complete {
        mean
    } else {
        mean.min(0.5)
    }
}

/// Each fact with its confidence against the rounds it cites.
fn with_confidence(facts: Vec<ExtractedFact>, rounds: &[Memory]) -> Vec<(ExtractedFact, f32)> {
    facts
        .into_iter()
        .map(|f| {
            let idx = cited(&f, rounds.len());
            let source: String = if idx.is_empty() {
                rounds.iter().map(|r| r.content.as_str()).collect::<Vec<_>>().join("\n")
            } else {
                idx.iter().map(|i| rounds[*i].content.as_str()).collect::<Vec<_>>().join("\n")
            };
            let c = fact_confidence(&f.text, &source, !idx.is_empty());
            (f, c)
        })
        .collect()
}

/// Extraction-cache key: model, prompt version and the full prompt (so the same session,
/// shown the same way, is never paid for twice).
pub fn cache_key(model: &str, prompt: &str) -> String {
    content_hash(&format!("{PROMPT_VERSION}\u{1f}{model}\u{1f}{prompt}"))
}

/// Letters and digits in lower case with one space between words, for comparing a quotation.
fn plain(s: &str) -> String {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect::<Vec<_>>().join(" ")
}

/// Whether `part` stands in `text` as whole words ("march" is not in "marching band"), both
/// given by [`plain`]. A day may lack the ending it was said with: "May 10" is in "May 10th".
/// Scripts written without spaces have no words to tell apart.
fn has_words(text: &str, part: &str) -> bool {
    let unspaced = |c: char| matches!(c, '\u{0e00}'..='\u{0eff}' | '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}');
    if part.chars().any(unspaced) {
        return text.contains(part);
    }
    let (text, part): (Vec<&str>, Vec<&str>) = (text.split(' ').collect(), part.split(' ').collect());
    text.windows(part.len()).any(|w| starts_with(w, &part))
}

fn starts_with(text: &[&str], part: &[&str]) -> bool {
    let same =
        |a: &str, b: &str| a == b || (b.bytes().all(|c| c.is_ascii_digit()) && !b.is_empty() && a.strip_prefix(b).is_some_and(|end| ["st", "nd", "rd", "th"].contains(&end)));
    text.len() >= part.len() && text.iter().zip(part).all(|(a, b)| same(a, b))
}

/// Whether the user said the words the extractor copied for a date (`facts-v4`), in these
/// rounds. The assistant's words do not count. This needs no list of time words, so it
/// holds in every language; what the words mean is worked out in [`settle`]. A quotation with a
/// gap ("on Monday ... last week") is looked for part by part, and words left out without a mark
/// are allowed within one sentence: "due in early April" stands on "due to give birth in early
/// April".
fn quoted<'a>(f: &'a ExtractedFact, rounds: &[&Memory]) -> Option<&'a str> {
    let told = rounds.iter().map(|r| crate::engine::user_words(&r.content)).collect::<Vec<_>>().join("\n");
    let whole = plain(&told);
    let sentences: Vec<String> = told.split(['.', '!', '?', '\n']).map(plain).collect();
    // The words of `part` in this order, with others between them in one place. Each side must
    // have a word of its own: "a month ago" is not said by "a few weeks ago, and last month".
    let in_order = |part: &str, sentence: &str| {
        let (part, sentence): (Vec<&str>, Vec<&str>) = (part.split(' ').collect(), sentence.split(' ').collect());
        let at = |words: &[&str], from: usize| (from..sentence.len()).find(|i| starts_with(&sentence[*i..], words));
        let own = |words: &[&str]| words.iter().any(|w| w.chars().count() > 2);
        (1..part.len()).any(|k| {
            let (first, second) = part.split_at(k);
            own(first) && own(second) && at(first, 0).is_some_and(|i| at(second, i + k).is_some())
        })
    };
    let quote = f.when.as_deref()?;
    let parts: Vec<String> = quote.replace('…', "...").split("...").map(plain).filter(|p| !p.is_empty()).collect();
    let said = |p: &String| has_words(&whole, p) || sentences.iter().any(|s| in_order(p, s));
    (!parts.is_empty() && parts.iter().all(said)).then_some(quote)
}

/// The times of a fact after they were checked against what the user said ([`settle`]).
#[derive(Debug, Clone, Default, PartialEq)]
struct Settled {
    text: String,
    /// When it happened, or for a plan the day it is planned for.
    event: Option<Range>,
    /// The day of what is still to come, for a fact that is not a plan.
    due: Option<Range>,
    /// What became of the extractor's date: `kept`, `corrected`, `unresolved` or `unsupported`;
    /// nothing when it gave none.
    outcome: Option<&'static str>,
    /// The rounds the fact stands on: those it cites, and one that a date in it was taken from.
    /// They are its sources, so erasing any of them erases the fact.
    sources: Vec<usize>,
    /// When it was said: the latest of the rounds it was said in. One that is a source only for a
    /// date of the text, or for its time, does not move it.
    said: Option<DateTime<Utc>>,
}

/// What the words quoted for a date turned out to mean.
#[derive(Clone, Copy, PartialEq)]
enum Meaning {
    /// When it happened, or the day a plan is for.
    Event(Range),
    /// Still to come, for a fact that is not a plan.
    Due(Range),
    /// Something past that a plan speaks about: right in its text, but not when it is due.
    About(Range),
}

impl Meaning {
    fn range(&self) -> Range {
        match self {
            Meaning::Event(r) | Meaning::Due(r) | Meaning::About(r) => *r,
        }
    }
}

/// Check the dates of an extracted fact, in its field and in its text, against the user's
/// words ([`crate::dating`]). A date stands when the rules arrive at it from the words the
/// extractor quotes, or when the user said it by its name. The precision is that of the words:
/// "last month" is a month, whatever day the extractor chose. An event is never dated after the
/// day it was said, and a plan never before it.
///
/// A date that does not stand is corrected where the words have one meaning, and otherwise
/// left out; in the text the user's own words take its place. `None` when the text cannot be
/// told without a date nobody gave. Without a time it was said there is nothing to work a date
/// out from: only a plan keeps the extractor's.
fn settle<'a>(f: &ExtractedFact, rounds: &[Memory], session_time: Option<DateTime<Utc>>, pack: impl Fn(&Memory) -> &'a crate::lang::Pack) -> Option<Settled> {
    let text = f.text.trim().to_string();
    let plan = f.kind.as_deref() == Some("plan");
    let given = f.date.as_deref().and_then(Range::parse);
    let mut sources = cited(f, rounds.len());
    if sources.is_empty() {
        sources = (0..rounds.len()).collect();
    }
    sources.sort_unstable();
    sources.dedup();
    let others: Vec<usize> = (0..rounds.len()).filter(|i| !sources.contains(i)).collect();
    let of = |list: &[usize]| list.iter().map(|i| &rounds[*i]).collect::<Vec<_>>();
    let words_of = |i: usize| crate::engine::user_words(&rounds[i].content);
    let Some(session_said) = said_at(&of(&sources), session_time) else {
        let event = given.filter(|_| plan && quoted(f, &of(&sources)).is_some());
        return Some(Settled { text, event, sources, ..Default::default() });
    };
    let time = |i: usize| rounds[i].occurred_at.or(session_time).unwrap_or(session_said);
    let mut out = Settled::default();
    let mut about = None;
    // The words quoted for the date, and the round their time counts from.
    let mut quote = None;
    if let Some(given) = given {
        let agrees = |r: &Range| r.agrees(&given);
        // The rounds the words were said in: of those the fact cites, or else of the others. A
        // quotation put together from several cited rounds means something only where it means
        // the same in each: which of them gave "tomorrow" is not known.
        let said_in = |list: &[usize]| list.iter().copied().filter(|i| quoted(f, &[&rounds[*i]]).is_some()).collect::<Vec<_>>();
        let pieces = if quoted(f, &of(&sources)).is_some() { sources.clone() } else { vec![] };
        let found = [(said_in(&sources), true), (pieces, false), (said_in(&others), true)].into_iter().find(|(l, _)| !l.is_empty());
        if let Some((from, whole)) = found {
            let q = f.when.as_deref().unwrap_or_default();
            // What the words mean, said in one round.
            let meaning = |i: usize| -> Option<Meaning> {
                let read = |ahead: bool| dating::resolve(pack(&rounds[i]), q, given, time(i), ahead);
                let (here, other) = (read(plan), read(!plan));
                match here {
                    // "On June 1st", dated the way the kind of fact speaks against: the words
                    // may as well mean the other year, and are left to speak for themselves.
                    Some(r) if !agrees(&r) && other.is_some_and(|o| agrees(&o)) => None,
                    Some(r) => Some(Meaning::Event(r)),
                    None if !plan => other.map(Meaning::Due),
                    None => dating::only_past(pack(&rounds[i]), q, given, time(i)).map(Meaning::About),
                }
            };
            let all: Vec<(usize, Option<Meaning>)> = from.iter().map(|i| (*i, meaning(*i))).collect();
            // "Yesterday", said on two days: the one that agrees with the extractor's date, if
            // only one does, and otherwise neither.
            let mut fits: Vec<_> = all.iter().filter(|(_, m)| !whole || m.is_some_and(|m| agrees(&m.range()))).collect();
            if fits.is_empty() {
                fits = all.iter().collect();
            }
            let chosen = fits.first().filter(|first| fits.iter().all(|m| m.1 == first.1));
            out.outcome = Some("unresolved");
            if let Some(m) = chosen.and_then(|c| c.1) {
                out.outcome = Some(if agrees(&m.range()) { "kept" } else { "corrected" });
                match m {
                    Meaning::Event(r) => out.event = Some(r),
                    Meaning::Due(r) => out.due = Some(r),
                    Meaning::About(r) => about = Some(r),
                }
            }
            let day = |i: usize| time(i).date_naive();
            let from = chosen.map_or(from[0], |c| c.0);
            // Words from rounds of several days were said on no one of them, and stand in no text.
            let one_day = whole || sources.iter().all(|i| day(*i) == day(from));
            quote = one_day.then(|| (q, day(from)));
            if !sources.contains(&from) {
                sources.push(from);
            }
        } else {
            out.outcome = Some("unsupported");
            let named = |list: &[usize]| list.iter().find_map(|i| dating::stated(pack(&rounds[*i]), words_of(*i), given, time(*i), plan).map(|r| (*i, r)));
            if let Some((i, r)) = named(&sources).or_else(|| named(&others)) {
                (out.event, out.outcome) = (Some(r), Some("kept"));
                if !sources.contains(&i) {
                    sources.push(i);
                }
            }
        }
    }
    // A date that was not confirmed stands nowhere, whatever else the user said, unless they
    // said it in full.
    let refused = given.filter(|_| out.outcome != Some("kept"));
    // The times named in a round. What only the reply names is no time of an event, nor of
    // another fact whose date the user's words did not confirm.
    let event = f.kind.as_deref() == Some("event");
    let named = |i: usize| {
        let (words, pack) = (words_of(i), pack(&rounds[i]));
        let mut all = dating::named_in(pack, words, time(i), false);
        if !event && refused.is_none() {
            all.extend(dating::named_in(pack, &rounds[i].content[words.len()..], time(i), true));
        }
        all
    };
    let mut known: Vec<Known> = sources.iter().flat_map(|i| named(*i)).collect();
    known.extend(out.event.into_iter().chain(out.due).chain(about).map(|range| Known { range, whole: true, loose: false }));
    // Words that are not in the text yet, and few enough to be a time and not a sentence.
    let told = plain(&text);
    let first = pack(&rounds[*sources.last()?]);
    let words = quote.filter(|(q, _)| plain(q).split(' ').count() <= 6 && !has_words(&told, &plain(q)) && dating::tells_when(first, q));
    // "As of" the day it was said is of the rounds it was said in. One that only names a date
    // of the text, below, does not move it.
    out.said = said_at(&of(&sources), session_time);
    let said = out.said.unwrap_or(session_said).date_naive();
    // The quoted words count from the round they were said in, which may be an earlier one.
    let words = words.zip(given).map(|((q, on), given)| (q, given, on));
    let tell = |known: &[Known]| dating::rewrite(&text, known, refused, words, said, !event);
    let mut told = tell(&known);
    // A date of the text that another round names: that round becomes a source as well.
    for i in &others {
        if sources.contains(i) || told.as_ref().is_some_and(|t| t.0 == text) {
            continue;
        }
        let more: Vec<Known> = known.iter().copied().chain(named(*i)).collect();
        let with = tell(&more);
        if with != told {
            (told, known) = (with, more);
            sources.push(*i);
        }
    }
    let (rewritten, unread) = told?;
    // A date that does not stand, in a form or a language the text is not read in: its year and,
    // for a day, its number, where the user said no such year or no such number.
    if let Some(g) = refused {
        let has = |text: &str, n: u32| text.split(|c: char| !c.is_ascii_digit()).any(|w| w.parse() == Ok(n));
        let said = |n: u32| sources.iter().any(|i| has(words_of(*i), n));
        let (year, day) = (chrono::Datelike::year(&g.start) as u32, (g.start == g.end).then(|| chrono::Datelike::day(&g.start)));
        if has(&unread, year) && (!said(year) || day.is_some_and(|d| has(&unread, d) && !said(d))) {
            return None;
        }
    }
    out.text = rewritten;
    // A round without a time of its own is read against the session's, which is that of the
    // first round that has one: a date worked out so stands on that round too.
    let has_date = out.event.or(out.due).is_some() || dating::dated(&out.text);
    if has_date && sources.iter().any(|i| rounds[*i].occurred_at.is_none()) {
        if let Some(clock) = rounds.iter().position(|r| r.occurred_at.is_some()).filter(|c| !sources.contains(c)) {
            sources.push(clock);
        }
    }
    sources.sort_unstable();
    out.sources = sources;
    Some(out)
}

/// When a fact was said: the time of the round it cites, or of the latest of several (all of
/// the session's when it cites none), since it was said by then; the session's time when the
/// rounds carry none. The bound of the fact's event date, and its `observed_at`.
fn said_at(src: &[&Memory], session_time: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    src.iter().filter_map(|r| r.occurred_at).max().or(session_time)
}

fn kind_of(k: Option<&str>) -> MemoryKind {
    match k.unwrap_or("fact") {
        "preference" => MemoryKind::Preference,
        "plan" => MemoryKind::Commitment,
        _ => MemoryKind::Semantic,
    }
}

/// The rounds a derived fact names as its sources (`metadata.source_ids`).
fn source_ids(m: &Memory) -> Vec<Uuid> {
    m.metadata["source_ids"].as_array().into_iter().flatten().filter_map(|v| v.as_str()?.parse().ok()).collect()
}

/// A claimed job that is put back to wait, not failed (ECON-06): the tenant's model budget is
/// used up for the period, or its storage quota leaves no room for the facts.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{reason}")]
pub struct Deferred {
    pub until: DateTime<Utc>,
    pub reason: String,
    /// `updated_at` of the tenant's budget that refused: one changed since makes the job due.
    pub budget_at: Option<DateTime<Utc>>,
}

/// Extract the facts of a made-up session with `chat`, as a job would: what `memhouse enrich
/// test` shows. Nothing is read from the store or written to it.
pub async fn try_model(chat: &dyn crate::traits::ChatModel) -> anyhow::Result<(Vec<String>, LlmUsage)> {
    let prompt =
        format!("{INSTRUCTIONS}\n\nSession date: 2026-03-10 (Tuesday)\n\nConversation:\n[round 1]\nuser: I adopted a grey cat named Miso yesterday, and I prefer tea to coffee.\n");
    let (answer, usage) = chat.chat(SYSTEM, &prompt).await?;
    Ok((parse(&answer)?.into_iter().map(|f| f.text).collect(), usage))
}

/// Enrichment as a job of the [`crate::intake::JobRunner`]: one session per run.
pub struct EnrichWorker {
    pub engine: Engine,
    pub spend: Arc<Spend>,
}

#[async_trait::async_trait]
impl crate::intake::Job for EnrichWorker {
    fn name(&self) -> &'static str {
        "enrichment"
    }
    async fn run_once(&self) -> anyhow::Result<bool> {
        if self.engine.chat.as_ref().is_some_and(|c| c.paused().is_some()) {
            return Ok(false);
        }
        self.engine.enrich_once(&self.spend).await
    }
}

/// One try of a claimed job.
struct Attempt<'a> {
    job: &'a EnrichJob,
    spend: &'a Spend,
    /// Just before the job was claimed. What the job is counted under starts here, not at each model
    /// call, so a tenant's erasure in between is noticed.
    began: std::time::Instant,
}

impl Engine {
    /// Start `n` enrichment workers on this runtime. They poll the queue until `stop` is set.
    pub fn spawn_enrichment(&self, n: usize, stop: Arc<AtomicBool>, spend: Arc<Spend>) -> Vec<tokio::task::JoinHandle<()>> {
        use crate::intake::JobRunner;
        crate::intake::LocalRunner::new(stop).spawn(Arc::new(EnrichWorker { engine: self.clone(), spend }), n)
    }

    /// Claim and process one job. Returns false when the queue is empty.
    pub async fn enrich_once(&self, spend: &Spend) -> anyhow::Result<bool> {
        let this = self.now();
        let began = std::time::Instant::now();
        let Some(job) = this.store.enrich_claim(1, 300).await?.pop() else { return Ok(false) };
        this.enrich_claimed(job, spend, began).await
    }

    /// Claim and process one job of this subject only (a replay, a test: nothing of another
    /// subject or tenant is touched). Returns false when the subject has none to claim.
    pub async fn enrich_once_for(&self, tenant: &str, subject: &str, spend: &Spend) -> anyhow::Result<bool> {
        let began = std::time::Instant::now();
        let Some(job) = self.store.enrich_claim_for(tenant, subject, 1, 300).await?.pop() else { return Ok(false) };
        self.enrich_claimed(job, spend, began).await
    }

    /// `began` is from before the claim: an erasure between the claim and here is noticed too.
    async fn enrich_claimed(&self, job: EnrichJob, spend: &Spend, began: std::time::Instant) -> anyhow::Result<bool> {
        let span = tracing::info_span!("memhouse.enrich", memhouse.enrich_job = job.id, memhouse.subject = %job.subject, memhouse.facts = tracing::field::Empty, otel.status_code = tracing::field::Empty);
        let attempt = Attempt { job: &job, spend, began };
        match Box::pin(self.enrich_job(&attempt)).instrument(span.clone()).await {
            Ok((key, outcome)) => {
                span.record("memhouse.facts", outcome.facts);
                crate::metrics::inc("memhouse_operations_total", &[("op", "enrich"), ("outcome", "ok")], 1.0);
                self.meter_op(began, &job.tenant, "enrich", "enrich", "ok");
                self.store.enrich_finish(job.id, job.attempts, key.as_deref(), &outcome).await?
            }
            // The budget or the quota said "not now" (ECON-06): the job waits, with the reason
            // on its row, and is not a failed attempt. A replay's job has no next period to
            // wait for: it fails, and the replay is not scored.
            Err(e) if e.downcast_ref::<Deferred>().is_some() => {
                let d = e.downcast_ref::<Deferred>().cloned().expect("checked above");
                crate::metrics::inc("memhouse_operations_total", &[("op", "enrich"), ("outcome", "deferred")], 1.0);
                self.meter_op(began, &job.tenant, "enrich", "enrich", "deferred");
                if crate::economics::is_scratch(&job.tenant) {
                    self.store.enrich_fail(job.id, job.attempts, &d.reason, 0).await?;
                } else {
                    tracing::info!("enrichment job {} deferred until {}: {}", job.id, d.until, d.reason);
                    self.store.enrich_defer(job.id, job.attempts, d.until, &d.reason, d.budget_at).await?;
                }
            }
            // Not the job's fault, and not one of its attempts: a plan's limit can last hours.
            Err(e) if e.is::<crate::traits::ModelUnavailable>() => {
                self.meter_op(began, &job.tenant, "enrich", "enrich", "deferred");
                crate::metrics::inc("memhouse_operations_total", &[("op", "enrich"), ("outcome", "deferred")], 1.0);
                let secs = e.downcast_ref::<crate::traits::ModelUnavailable>().map_or(60, |u| u.retry_after.as_secs().max(1) as i64);
                self.store.enrich_release(job.id, job.attempts, &format!("{e:#}"), secs).await?;
            }
            Err(e) => {
                span.record("otel.status_code", "ERROR");
                crate::metrics::inc("memhouse_operations_total", &[("op", "enrich"), ("outcome", "error")], 1.0);
                self.meter_op(began, &job.tenant, "enrich", "enrich", "error");
                tracing::warn!("enrichment job {} failed (attempt {}): {e:#}", job.id, job.attempts);
                self.store.enrich_fail(job.id, job.attempts, &format!("{e:#}"), self.cfg.enrich.max_attempts).await?;
            }
        }
        Ok(true)
    }

    async fn enrich_job(&self, attempt: &Attempt<'_>) -> anyhow::Result<(Option<String>, EnrichOutcome)> {
        let Attempt { job, spend, .. } = *attempt;
        let chat = self.chat.as_ref().ok_or_else(|| anyhow::anyhow!("enrichment is enabled but no LLM is configured"))?;
        let cfg = &self.cfg.enrich;
        let model = chat.id();
        let mut rounds = self.store.get_many(&job.tenant, &job.round_ids).await?;
        rounds.retain(|m| m.status == MemoryStatus::Committed);
        // In the order they were said. Rounds of one time keep the order they were queued in: the
        // numbers in their metadata start again with every ingest.
        let place: std::collections::HashMap<_, _> = job.round_ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        rounds.sort_by_key(|m| (m.occurred_at, place.get(&m.id).copied()));
        let mut outcome = EnrichOutcome { model: model.clone(), ..Default::default() };
        if rounds.is_empty() {
            outcome.skipped = true;
            outcome.tier = "rules".into();
            return Ok((None, outcome));
        }
        let session_time = rounds.iter().find_map(|r| r.occurred_at);
        // The relative time phrases of each round, resolved by the rules of its language
        // against the time it was said.
        let resolve = |r: &Memory, shown: &str| match r.occurred_at.or(session_time) {
            Some(said) => {
                let pack = r.language.as_deref().and_then(|l| self.languages.pack(l)).unwrap_or(self.languages.default_pack());
                crate::query::event_dates(pack, shown, said)
            }
            None => vec![],
        };
        let (text, user_chars) = render(&rounds, cfg.assistant_chars, resolve);
        if user_chars < cfg.min_user_chars {
            // The rules tier: nothing in the session is worth a model call.
            outcome.skipped = true;
            outcome.tier = "rules".into();
            outcome.rounds = rounds.len();
            crate::metrics::inc("memhouse_enrich_tier_total", &[("tier", "rules")], 1.0);
            return Ok((None, outcome));
        }
        let days: std::collections::HashSet<_> = rounds.iter().map(|r| r.occurred_at.map(|t| t.date_naive())).collect();
        let date_line = if days.len() > 1 { "given above the rounds of each day, and it holds for those rounds".to_string() } else { day_line(session_time) };
        // With one language the prompt is unchanged, so what was extracted before stays cached.
        let any_language = if self.languages.packs().len() > 1 { ANY_LANGUAGE } else { "" };
        // They help a fact keep a name; the session is extracted without them when they cannot be read.
        let terms = self.terms_for_extraction(job, &said(&rounds, cfg.assistant_chars)).await.unwrap_or_else(|e| {
            tracing::warn!("enrichment job {} is extracted without the organisation's terms: {e:#}", job.id);
            vec![]
        });
        let glossary = crate::terms::glossary(&terms);
        // Switched off, the prompt is as it was, for the same reason.
        let categories = if cfg.categories { crate::category::instructions() } else { String::new() };
        let prompt = format!("{INSTRUCTIONS}{categories}{any_language}{glossary}\n\nSession date: {date_line}\n\nConversation:\n{text}");
        outcome.rounds = rounds.len();
        outcome.tier = "small".into();
        // A tenant at its storage quota has no room for facts: the job waits an hour without
        // a model call, not paid for and then thrown away (ECON-06).
        // The budget is read first, so a change made while the quota is checked is noticed.
        let budget_at = self.store.budget_get(&job.tenant).await?.map(|b| b.updated_at);
        if let Err(e) = self.quota_check(&job.tenant, "enrich", 0, 0).await {
            if crate::error::coded(&e) == Some(crate::error::ErrorCode::QuotaExceeded) {
                return Err(Deferred { until: Utc::now() + chrono::Duration::hours(1), reason: format!("{e:#}"), budget_at }.into());
            }
            return Err(e);
        }
        let (key, answer) = self.extract(chat, &prompt, attempt, &rounds, &mut outcome, false).await?;
        let (facts, complete) = parse_answer(&answer)?;
        let mut facts = with_confidence(facts, &rounds);
        let confidence = session_confidence(&facts.iter().map(|(_, c)| *c).collect::<Vec<_>>(), complete, user_chars);
        outcome.confidence = Some(confidence);
        let session = format!("{}\u{1f}{}", job.subject, job.session_id);
        spend.session(&job.tenant, &session);
        let mut extractor = model.clone();
        // The last tier (ECON-04, TR-MS-05): an unsure extraction is done again by the large
        // model, while the tenant is within its share. If that fails, the small model's facts
        // stand: escalation never loses a session.
        if let Some(large) = self.chat_large.as_ref().filter(|_| cfg.escalate && confidence < cfg.escalate_below) {
            if spend.take_large(&job.tenant, &session, cfg.large_max_share) {
                let mut again = EnrichOutcome { model: large.id(), ..Default::default() };
                match self.extract(large, &prompt, attempt, &rounds, &mut again, true).await.and_then(|(_, a)| parse_answer(&a)) {
                    Ok((better, _)) => {
                        facts = with_confidence(better, &rounds);
                        extractor = large.id();
                        outcome.tier = "large".into();
                        outcome.model = large.id();
                    }
                    // The budget lowered the tier (ECON-06): the small model's facts stand,
                    // and the job's record says why.
                    Err(e) if e.downcast_ref::<crate::economics::Refusal>().is_some() => {
                        outcome.capped = true;
                        outcome.budget = Some(format!("{e:#}"));
                        crate::metrics::inc("memhouse_enrich_tier_capped_total", &[], 1.0);
                    }
                    Err(e) => tracing::warn!("enrichment job {}: the large model failed ({e:#}); keeping the small model's facts", job.id),
                }
                outcome.cached &= again.cached;
                outcome.calls += again.calls;
                outcome.usage.prompt_tokens += again.usage.prompt_tokens;
                outcome.usage.completion_tokens += again.usage.completion_tokens;
                outcome.usage.cost_usd = match (outcome.usage.cost_usd, again.usage.cost_usd) {
                    (None, None) => None,
                    (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
                };
            } else {
                outcome.capped = true;
                crate::metrics::inc("memhouse_enrich_tier_capped_total", &[], 1.0);
            }
        }
        crate::metrics::inc("memhouse_enrich_tier_total", &[("tier", &outcome.tier)], 1.0);
        // Kept for a second try only where another embedding model may take over (INT-08).
        let again = self.handover.is_some().then(|| facts.clone());
        outcome.facts = match self.store_facts(attempt, &rounds, session_time, facts, &extractor).await {
            Ok(n) => n,
            // The switch fell between the facts' vectors and their insert: they are stored with
            // the next model's. What was extracted stands, and so do its calls and their cost.
            Err(e) => match (self.successor().await, again) {
                (Some(next), Some(facts)) => next.store_facts(attempt, &rounds, session_time, facts, &extractor).await?,
                _ => return Err(e),
            },
        };
        Ok((Some(key), outcome))
    }

    /// The names of the approved terms a session names (MEM-03), of its subject and of the
    /// organisation's subjects. Never their definitions: what a model is given can come back in a
    /// fact, which would outlive the term and be read by who may not read it. A name is in the
    /// session anyway. That it is a term is not: one with a label or a scope is left out.
    async fn terms_for_extraction(&self, job: &EnrichJob, text: &str) -> anyhow::Result<Vec<String>> {
        let haystack = crate::terms::haystack(text);
        if haystack.is_empty() {
            return Ok(vec![]);
        }
        let policy = self.policy_for(&job.tenant).await?;
        let orgs = policy.policy.recall.org_subjects.iter().filter(|o| **o != job.subject);
        let subjects: Vec<(bool, &String)> = std::iter::once((false, &job.subject)).chain(orgs.map(|o| (true, o))).collect();
        let mut limit = crate::terms::EXTRACT_READ;
        let lists = loop {
            let probes: Vec<_> = subjects.iter().map(|(_, s)| crate::terms::probe_of(&job.tenant, s, &haystack, limit)).collect();
            let mut lists = self.store.search_many(&probes).await?;
            let mut short = false;
            for l in lists.iter_mut() {
                let full = l.len() >= limit;
                l.retain(|h| h.memory.labels.is_empty() && h.memory.scope == crate::types::Scope::default());
                short |= full && l.len() < crate::terms::EXTRACT_MAX;
            }
            if !short || limit >= crate::terms::EXTRACT_READ_MAX {
                break lists;
            }
            limit *= 4;
        };
        let best = crate::terms::best(subjects.iter().map(|(org, _)| *org).zip(lists).collect(), &haystack, crate::terms::EXTRACT_MAX);
        let mut out: Vec<String> = vec![];
        for name in best.iter().filter_map(|h| crate::terms::named(&h.memory, &haystack)) {
            // Two terms may share a name.
            if !out.iter().any(|n| n == name) {
                out.push(name.to_string());
            }
        }
        Ok(out)
    }

    /// One extraction by `chat`: from the cache when this prompt was answered before, else a
    /// model call within `max_cost_usd`, while the `rounds` the prompt shows are still stored.
    /// Returns the cache key and the answer; tokens, cost and
    /// the call are added to `outcome`.
    async fn extract(
        &self,
        chat: &Arc<dyn crate::traits::ChatModel>,
        prompt: &str,
        attempt: &Attempt<'_>,
        rounds: &[Memory],
        outcome: &mut EnrichOutcome,
        large: bool,
    ) -> anyhow::Result<(String, String)> {
        let Attempt { job, spend, began } = *attempt;
        let cfg = &self.cfg.enrich;
        let model = chat.id();
        let key = cache_key(&model, prompt);
        // An answer cut at the token limit is kept for that limit only: with a higher one the
        // session is read again.
        let limit = if large { cfg.large_llm.max_tokens } else { cfg.llm.max_tokens };
        let cut_key = cache_key(&format!("{model} cut at {limit}"), prompt);
        // An erasure removes a job with its rounds, and the cached answers the job names. A job
        // that is gone has no rounds left to read: its answer is neither kept nor used.
        const GONE: &str = "the session's rounds were deleted while it was being read: nothing extracted from them is kept";
        let (key, answer) = match self.store.llm_cache_get(&key).await? {
            Some(a) => (key, Some(a)),
            None => match self.store.llm_cache_get(&cut_key).await? {
                Some(a) => (cut_key.clone(), Some(a)),
                None => (key, None),
            },
        };
        if let Some(a) = answer {
            // The answer an earlier job left is this job's too from here on.
            anyhow::ensure!(self.store.llm_cache_put_for(job.id, &key, &model, &a).await?, GONE);
            outcome.cached = true;
            return Ok((key, a));
        }
        outcome.cached = false;
        if cfg.max_cost_usd > 0.0 && spend.usd() >= cfg.max_cost_usd {
            anyhow::bail!("enrichment spend ${:.4} reached max_cost_usd {}", spend.usd(), cfg.max_cost_usd);
        }
        // A cap that cannot be checked is not a cap: once a call has come back without a cost,
        // the optional tier stops (the small model's facts stand), and the operator is told.
        if large && cfg.max_cost_usd > 0.0 && spend.unpriced() {
            anyhow::bail!("max_cost_usd is set but a model call reported no cost: the large model is not called until the provider reports costs or a price is configured");
        }
        // An LLM call in the GenAI conventions, so LLM-observability tools show it (TR-OPS-06).
        let span = tracing::info_span!(
            "gen_ai.chat",
            gen_ai.operation.name = "chat",
            gen_ai.system = "openai",
            gen_ai.request.model = %model,
            gen_ai.usage.input_tokens = tracing::field::Empty,
            gen_ai.usage.output_tokens = tracing::field::Empty,
            memhouse.cost_usd = tracing::field::Empty,
            memhouse.enrich_job = job.id,
        );
        // Within the tenant's budget (ECON-06): the call's largest cost is reserved first.
        let origin = Origin::Rounds(&job.tenant, rounds);
        let who = crate::economics::Spender { tenant: &job.tenant, principal: "enrich", began, may: &StillThere { engine: self, origin: &origin } };
        let work = crate::economics::Work::Extraction { large };
        let (a, usage) = match self.model_gate().call(&who, work, chat, SYSTEM, prompt).instrument(span.clone()).await? {
            crate::economics::ModelCall::Done { answer, usage, .. } => (answer, usage),
            // The large model is optional: its refusal leaves the small model's facts.
            crate::economics::ModelCall::Refused(r) if large => return Err(r.into()),
            // At the cap the session waits for the next period; its rounds stay searchable.
            crate::economics::ModelCall::Refused(r) if r.kind == crate::economics::RefusalKind::Cap => {
                return Err(Deferred { until: r.until, reason: r.message, budget_at: r.budget_at }.into())
            }
            // The budget could not be read: no call, and the job is tried again like any failure.
            crate::economics::ModelCall::Refused(r) => return Err(r.into()),
        };
        span.record("gen_ai.usage.input_tokens", usage.prompt_tokens);
        span.record("gen_ai.usage.output_tokens", usage.completion_tokens);
        span.record("memhouse.cost_usd", usage.cost_usd.unwrap_or(0.0));
        crate::metrics::inc("memhouse_enrich_cost_usd_total", &[], usage.cost_usd.unwrap_or(0.0));
        crate::metrics::inc("memhouse_enrich_tokens_total", &[("type", "prompt")], usage.prompt_tokens as f64);
        crate::metrics::inc("memhouse_enrich_tokens_total", &[("type", "completion")], usage.completion_tokens as f64);
        spend.add(usage.cost_usd.unwrap_or(0.0));
        if usage.cost_usd.is_none() && usage.prompt_tokens + usage.completion_tokens > 0 && cfg.max_cost_usd > 0.0 && spend.mark_unpriced() {
            tracing::warn!("enrichment: {model} reported tokens but no cost, so max_cost_usd cannot count its calls; the large model will not be called");
        }
        outcome.usage = usage;
        outcome.calls += 1;
        // Cache only answers that parse, so a malformed one is retried next time.
        let (_, complete) = parse_answer(&a)?;
        let key = if complete { key } else { cut_key };
        anyhow::ensure!(self.store.llm_cache_put_for(job.id, &key, &model, &a).await?, GONE);
        Ok((key, a))
    }

    /// The extracted facts through stages 4 to 7 of the write pipeline: the gate (injection
    /// check, statement classifier: plans held, corrections superseding the facts they correct),
    /// routing, embedding, and one insert with their audit events.
    async fn store_facts(
        &self,
        attempt: &Attempt<'_>,
        rounds: &[Memory],
        session_time: Option<DateTime<Utc>>,
        facts: Vec<(ExtractedFact, f32)>,
        model: &str,
    ) -> anyhow::Result<usize> {
        let job = attempt.job;
        use crate::intake::{Entry, IntakeWrite, Item};
        let now = Utc::now();
        let policy = self.policy_for(&job.tenant).await?;
        let mut items: Vec<Item> = vec![];
        let mut seen = std::collections::HashSet::new();
        for (f, confidence) in facts {
            // Facts go through the same stages as any write, under the tenant's policy now.
            let kind = kind_of(f.kind.as_deref());
            if !policy.allows(kind) {
                continue;
            }
            // Cited rounds (1-based); none or out of range means the whole session.
            let plan = f.kind.as_deref() == Some("plan");
            // A date nobody stated is not kept, neither beside the text nor in it. The rest of
            // the fact is: a fact is dropped only when its text cannot be told without the date.
            let pack = |r: &Memory| -> &crate::lang::Pack { r.language.as_deref().and_then(|l| self.languages.pack(l)).unwrap_or(self.languages.default_pack()) };
            let settled = settle(&f, rounds, session_time, pack);
            let outcome = settled.as_ref().map_or(Some("dropped"), |s| s.outcome);
            if let Some(outcome) = outcome {
                crate::metrics::inc("memhouse_enrich_event_dates_total", &[("outcome", outcome)], 1.0);
            }
            // Without an event time the fact is dated by when it was said, and carries no event
            // date: an unresolved "a while ago" is not given a guessed day (G38). A session's
            // rounds may be days apart: the fact is judged against its own.
            let Some(Settled { text, event, due, sources, said, .. }) = settled else { continue };
            let src: Vec<&Memory> = sources.iter().map(|i| &rounds[*i]).collect();
            let refs: Vec<String> = src.iter().filter_map(|r| r.turn_ref.clone()).collect();
            let Ok((content, redactions)) = self.redact(&policy, &text).await else { continue };
            let hash = content_hash(&format!("fact\u{1f}{}\u{1f}{}", job.session_id, content));
            if seen.contains(&hash) {
                continue;
            }
            seen.insert(hash.clone());
            // Noon of the first day, and never after it was said: a fact dated on the day it was
            // said in the morning is not placed in that day's afternoon, where a recall as of
            // the time in between would miss it.
            let noon = |r: &Range| r.start.and_hms_opt(12, 0, 0).map(|t| t.and_utc());
            let when = event.as_ref().and_then(noon).map(|t| if plan { t } else { said.map_or(t, |s| t.min(s)) }).or(said);
            let mut metadata = serde_json::json!({
                "derived": true,
                "extractor": model,
                "prompt_version": PROMPT_VERSION,
                "source_ids": src.iter().map(|r| r.id.to_string()).collect::<Vec<_>>(),
                // The size of what the fact stands for, in tokens: the meter's estimate of the
                // tokens a recall of this fact avoids reads it (ECON-01).
                "source_tokens": src.iter().map(|r| crate::engine::approx_tokens(&r.content)).sum::<usize>(),
                "observed_at": said,
            });
            if let Some(at) = &event {
                metadata[if plan { "planned_for" } else { "event_date" }] = serde_json::json!(at.stamp());
            }
            // The day of what is still to come is kept as a plan's is, and the fact is dated by
            // when it was said: it holds already.
            if let Some(day) = &due {
                metadata["planned_for"] = serde_json::json!(day.stamp());
            }
            if !redactions.is_empty() {
                metadata["redactions"] = serde_json::json!(redactions);
            }
            let mem = Memory {
                id: Uuid::now_v7(),
                tenant: job.tenant.clone(),
                subject: job.subject.clone(),
                kind,
                status: MemoryStatus::Candidate,
                content,
                // The conversation it was said in: a job may hold rounds of several.
                session_id: src.first().and_then(|r| r.session_id.clone()).or_else(|| Some(job.session_id.clone())),
                turn_ref: Some(refs.join(",")).filter(|r| !r.is_empty()),
                occurred_at: when,
                valid_from: when.unwrap_or(now),
                valid_to: None,
                supersedes: None,
                labels: vec![],
                tags: if self.cfg.enrich.categories { crate::category::tags(&f.categories) } else { vec![] },
                source: format!("enrich:{model}"),
                confidence,
                metadata,
                created_at: now,
                expires_at: None,
                scope: src.first().map(|r| r.scope.clone()).unwrap_or_default(),
                provenance: Provenance {
                    agent: Some("enrich".into()),
                    user: src.first().and_then(|r| r.provenance.user.clone()),
                    policy_version: Some(policy.version.clone()),
                    request_key: None,
                    extractor: Some(model.to_string()),
                    extractor_config: Some(PROMPT_VERSION.to_string()),
                },
                language: None,
                stale_since: None,
            };
            let mut it = Item::new(NewMemory::new(mem, hash), None, redactions);
            it.derived = true;
            it.hint = match f.kind.as_deref() {
                Some("plan") => Some(Statement::Plan),
                Some("event") => Some(Statement::Event),
                Some("preference") => Some(Statement::Preference),
                _ => None,
            };
            items.push(it);
        }
        let existing = self.store.existing_hashes(&job.tenant, &job.subject, &items.iter().map(|i| i.rec.content_hash.clone()).collect::<Vec<_>>()).await?;
        items.retain(|i| !existing.contains(&i.rec.content_hash));
        if items.is_empty() {
            return Ok(0);
        }
        // The gate may ask a model too: neither it nor the embedder is given a fact whose rounds
        // were deleted meanwhile, above all when the facts are stored a second time (INT-08).
        let origin = Origin::Rounds(&job.tenant, rounds);
        self.gate_stage(&policy, Entry::Commit, &mut items, attempt.began, &origin).await?;
        self.route_stage(&mut items);
        self.embed_stage(&mut items, &origin).await?;
        let (supersede, confirm) = self.resolve_stage(&policy, &job.tenant, &job.subject, Entry::Commit, &mut items).await?;
        let count = |s: MemoryStatus| items.iter().filter(|i| i.rec.memory.status == s).count();
        let (held, rejected, quarantined) = (count(MemoryStatus::Candidate), count(MemoryStatus::Rejected), count(MemoryStatus::Quarantined));
        // One event for the batch; each change to another record (a supersession, a confirmed
        // plan) also gets its own.
        let mut audit: Vec<_> = self.record_audit(&items, &job.subject).into_iter().filter(|a| a.action == "memory.supersede" || a.action == "memory.admit").collect();
        audit.insert(
            0,
            crate::intake::AuditEntry {
                actor: "enrich".into(),
                action: "memory.enrich".into(),
                subject: Some(job.subject.clone()),
                memory_id: None,
                detail: serde_json::json!({ "session": job.session_id, "job": job.id, "facts": items.len(), "held": held, "rejected": rejected, "quarantined": quarantined, "superseded": supersede.len(), "confirmed": confirm.len(), "model": model }),
            },
        );
        let n = items.len();
        let signals = crate::intake::signals_of(&items);
        // The rounds the facts were read from must still be stored when the facts are written
        // (checked in the insert's transaction): a deletion that ran during the model call took
        // the rounds and this job with it, and nothing derived from them lands after it (TR-WF-01).
        let mut requires: Vec<Uuid> = items.iter().flat_map(|i| source_ids(&i.rec.memory)).collect();
        requires.sort();
        requires.dedup();
        let w = IntakeWrite {
            proposal: None,
            tenant: job.tenant.clone(),
            records: items.into_iter().map(|i| i.rec).collect(),
            supersede,
            confirm,
            signals,
            requires,
            audit,
            enriches: Some((job.id, job.attempts)),
            ..Default::default()
        };
        anyhow::ensure!(self.store.apply_intake(&w).await?, "another worker has claimed the job since its lease ran out: its facts are that worker's to store");
        Ok(n)
    }

    /// Wait until the subject has no pending or running jobs (benchmarks; tests).
    pub async fn enrich_wait(&self, tenant: Option<String>, subject: &str, timeout: Duration) -> anyhow::Result<EnrichStatus> {
        let tenant = tenant.unwrap_or_else(|| self.cfg.memory.tenant.clone());
        let start = std::time::Instant::now();
        loop {
            let st = self.store.enrich_status(&tenant, Some(subject)).await?;
            if st.pending + st.running == 0 || start.elapsed() > timeout {
                return Ok(st);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fact_is_as_sure_as_it_is_grounded_in_its_rounds() {
        let round = "user: I moved to Porto last week and I adopted a cat named Miso.";
        let grounded = fact_confidence("The user adopted a cat named Miso on 2023-05-02.", round, true);
        let invented = fact_confidence("The user enjoys skiing in Austria every winter.", round, true);
        assert!(grounded > 0.9 && invented < 0.5, "{grounded} {invented}");
        // The same fact without a cited round is a tenth less sure; numbers alone say nothing.
        assert!((grounded - fact_confidence("The user adopted a cat named Miso on 2023-05-02.", round, false) - 0.1).abs() < 1e-6);
        assert_eq!(fact_confidence("2023 05 02", round, true), 0.3);
        // A session: the mean; capped when the answer was cut; low when nothing came of a long one.
        assert!((session_confidence(&[0.9, 0.5], true, 900) - 0.7).abs() < 1e-6);
        assert_eq!(session_confidence(&[0.9, 0.9], false, 900), 0.5);
        assert_eq!(session_confidence(&[], true, 900), 0.4);
        assert_eq!(session_confidence(&[], true, 80), 0.9);
        // The cut is seen by the parser.
        assert!(!parse_answer("{\"facts\": [{\"text\": \"The user sold a bike\", \"rounds\": [1]}, {\"text\": \"The user mo").unwrap().1);
        assert!(parse_answer("{\"facts\": [{\"text\": \"The user sold a bike\", \"rounds\": [7]}]}").unwrap().1);
    }

    #[test]
    fn rounds_are_gathered_up_to_a_size_and_only_with_their_like() {
        let round = |text: &str| -> Memory {
            serde_json::from_value(serde_json::json!({
                "id": Uuid::now_v7(), "tenant": "t", "subject": "s", "kind": "episodic", "status": "committed", "content": text,
                "valid_from": "2023-12-17T10:00:00Z", "source": "t", "confidence": 1.0, "created_at": "2023-12-17T10:00:00Z"
            }))
            .unwrap()
        };
        let cfg = crate::config::EnrichConfig { gather_tokens: 100, assistant_chars: 40, ..Default::default() };
        let g = Gather::of(&cfg).unwrap();
        assert_eq!(Gather::of(&crate::config::EnrichConfig { gather_tokens: 0, ..cfg }), None);
        let (small, large) = (round(&format!("user: {}", "word ".repeat(20))), round(&format!("user: {}", "word ".repeat(200))));
        assert!(g.joins(std::slice::from_ref(&small), &[&small]) && !g.joins(std::slice::from_ref(&small), &[&large]) && !g.joins(&[], &[&small]));
        // Of a reply only what the extractor is shown counts.
        let reply = round(&format!("user: Hi.\nassistant: {}", "é".repeat(5000)));
        assert!(shown_tokens(&reply, 40) < 20 && g.joins(std::slice::from_ref(&small), &[&reply]));
        // A round that is only a reply is shown whole, and counts whole.
        assert!(shown_tokens(&round(&format!("assistant: {}", "word ".repeat(200))), 40) > 100);
        let labelled = |l: [&str; 2]| Memory { labels: l.map(String::from).to_vec(), ..small.clone() };
        assert!(g.joins(&[labelled(["hr", "private"])], &[&labelled(["private", "hr"])]));
        for change in [|m: &mut Memory| m.scope.agent = Some("a".into()), |m: &mut Memory| m.labels = vec!["hr".into()], |m: &mut Memory| m.provenance.user = Some("u".into())] {
            let mut other = small.clone();
            change(&mut other);
            assert!(!g.joins(std::slice::from_ref(&small), &[&other]));
        }
        // Full: at once. Else after the quiet time, and never past the longest wait.
        assert_eq!((g.due_in(&[&large], 0), g.due_in(&[&small], 0), g.due_in(&[&small], 1700), g.due_in(&[&small], 9999)), (0, 300, 100, 0));
    }

    #[test]
    fn the_large_tier_keeps_to_the_tenants_share() {
        let s = Spend::default();
        for session in ["s1", "s2", "s3"] {
            s.session("a", session);
        }
        assert!(!s.take_large("a", "s3", 0.3));
        // A retry, or another job of the same session, is the same session: it makes no room.
        for _ in 0..5 {
            s.session("a", "s3");
        }
        assert!(!s.take_large("a", "s3", 0.3));
        s.session("a", "s4");
        assert!(s.take_large("a", "s4", 0.3));
        // The session that holds the slot keeps it on a retry; another one gets none.
        assert!(s.take_large("a", "s4", 0.3));
        assert!(!s.take_large("a", "s2", 0.3));
        assert_eq!((s.tiers("a"), s.tiers("b")), ((4, 1), (0, 0)));
    }

    #[test]
    fn the_extractor_is_shown_the_dates_the_rules_resolve() {
        let round = |text: &str| {
            let mut m: Memory = serde_json::from_value(serde_json::json!({
                "id": Uuid::now_v7(), "tenant": "t", "subject": "s", "kind": "episodic", "status": "committed", "content": text,
                "valid_from": "2023-12-17T10:00:00Z", "source": "t", "confidence": 1.0, "created_at": "2023-12-17T10:00:00Z"
            }))
            .unwrap();
            m.occurred_at = Some("2023-12-17T10:00:00Z".parse().unwrap());
            m
        };
        let langs = crate::lang::Languages::english();
        let resolve = |r: &Memory, shown: &str| crate::query::event_dates(langs.default_pack(), shown, r.occurred_at.unwrap());
        let (text, user_chars) = render(&[round("user: My son fell off his bike last Thursday.\nassistant: Oh no!"), round("user: I like tea.")], 300, resolve);
        assert_eq!(
            text,
            "[round 1]\nuser: My son fell off his bike last Thursday.\nassistant: Oh no!\n(dates: \"last thursday\" = 2023-12-14 (Thu))\n[round 2]\nuser: I like tea.\n"
        );
        assert_eq!(user_chars, "user: My son fell off his bike last Thursday.".len() + "user: I like tea.".len());
        // Rounds of several days: each day has its own date line, and one day needs none.
        let mut later = round("user: I sold the bike yesterday.");
        later.occurred_at = Some("2023-12-20T10:00:00Z".parse().unwrap());
        let (text, _) = render(&[round("user: I like tea."), round("user: And jam."), later], 300, resolve);
        assert_eq!(
            text,
            "[Session date: 2023-12-17 (Sunday)]\n[round 1]\nuser: I like tea.\n[round 2]\nuser: And jam.\n[Session date: 2023-12-20 (Wednesday)]\n[round 3]\nuser: I sold the bike yesterday.\n(dates: \"yesterday\" = 2023-12-19 (Tue))\n"
        );
        // What a term is looked for in has neither the marks nor the speakers.
        let talk = [round("user: My round trip.\nassistant: Dates: none."), round("Red Desk: hello")];
        assert_eq!(said(&talk, 300), "My round trip.\nDates: none.\n.\nhello\n.\n");
        // Two rounds do not make a term together; one round may, over its own lines.
        let across = |rounds: &[Memory]| crate::terms::haystack(&said(rounds, 300)).contains(" enterprise account ");
        assert!(!across(&[round("user: We sell to enterprise"), round("user: Account 5 is closed.")]));
        assert!(across(&[round("user: Hello"), round("user: One enterprise\naccount is closed.")]));
        // A phrase of the reply is not resolved, whether the user gave a time or not: "just got
        // back" is not dated by the assistant's "three weeks ago". Nor is a round that is only
        // a reply.
        let replies = [
            round("user: I just got back from the lake, and I called Ann yesterday.\nassistant: So you went to the lake three weeks ago?"),
            round("user: I like tea.\nassistant: Tea reached Europe last year, so to say."),
            round("assistant: Did you sleep well last week?"),
        ];
        let (text, _) = render(&replies, 300, resolve);
        assert_eq!(text.lines().filter(|l| l.starts_with("(dates:")).collect::<Vec<_>>(), ["(dates: \"yesterday\" = 2023-12-16 (Sat))"]);
        assert!(text.contains("three weeks ago?"), "the reply itself is still shown");
        // A message stored on its own under a speaker's name is user text, in full.
        let named = round("Caroline: I went to the pride parade last week, it was wonderful.");
        assert_eq!(render(std::slice::from_ref(&named), 10, resolve).0, format!("[round 1]\n{}\n(dates: \"last week\" = 2023-12-04 to 2023-12-10)\n", named.content));
        // A long reply under another name: shown as far as the round's vector reads, the
        // text such a round was stored with before, not the whole reply.
        let head = "user: Where is my order?\nsupport: It left the warehouse.";
        let mut long = round(&format!("{head} {}", "And more about it. ".repeat(40)));
        long.metadata = serde_json::json!({ "vector_chars": head.chars().count() });
        let (text, user_chars) = render(&[long], 10, resolve);
        assert_eq!((text.as_str(), user_chars), (format!("[round 1]\n{head} …\n").as_str(), head.chars().count()));
    }

    #[test]
    fn salvages_truncated_output() {
        let f = parse("{\"facts\": [{\"text\": \"The user sold a bike {red}\", \"rounds\": [1]}, {\"text\": \"The user moved to Lis").unwrap();
        assert_eq!(f.len(), 1);
        assert!(parse("nothing here").is_err());
    }

    #[test]
    fn parses_fenced_json_and_dates() {
        let f = parse(
            "```json\n{\"facts\": [{\"text\": \"The user bought an air fryer\", \"kind\": \"event\", \"date\": \"2023-03-15\", \"rounds\": [2, \"3\"]}, {\"text\": \"ok\"}]}\n```",
        )
        .unwrap();
        assert_eq!(f.len(), 1);
        for date in ["2023-03-15", "2023-03", "2021"] {
            assert_eq!(Range::parse(date).unwrap().stamp(), date);
        }
        assert!(["null", "soon", "20231", "2023-02-30"].iter().all(|d| Range::parse(d).is_none()));
    }

    fn round(content: &str, at: Option<&str>) -> Memory {
        let mut m: Memory = serde_json::from_value(serde_json::json!({
            "id": Uuid::now_v7(), "tenant": "t", "subject": "s", "kind": "episodic", "status": "committed", "content": content,
            "valid_from": "2023-07-10T10:00:00Z", "source": "t", "confidence": 1.0, "created_at": "2023-07-10T10:00:00Z"
        }))
        .unwrap();
        m.occurred_at = at.map(|a| a.parse().unwrap());
        m
    }

    fn extracted(text: &str, kind: &str, when: &str, date: &str) -> ExtractedFact {
        let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
        ExtractedFact { text: text.into(), kind: some(kind), when: some(when), date: some(date), rounds: vec![], categories: serde_json::Value::Null }
    }

    /// `facts-v4`: a date stands only on words the user said, in any round and any language.
    #[test]
    fn a_date_needs_words_the_user_said() {
        let rounds = [
            round("user: We saw the regatta — last\nSaturday, it was great.\nassistant: So three weeks ago?", None),
            round("user: Am Dienstag war ich beim Zahnarzt.\nassistant: Oh.", None),
            round("Red Desk: moved on the 3rd", None),
        ];
        let said = |when: &str| quoted(&extracted("x", "event", when, ""), &rounds.iter().collect::<Vec<_>>()).is_some();
        for when in ["last Saturday", "\"Last  saturday,\"", "am Dienstag", "on the 3rd", "the regatta … last Saturday", "regatta ... great", "Dienstag beim Zahnarzt"] {
            assert!(said(when), "{when}");
        }
        // Nothing quoted, words nobody said, words only the assistant said, half a quotation.
        for not in
            ["", "...", "last week", "three weeks ago", "last Saturday ... in May", "Zahnarzt Dienstag", "regatta Dienstag", "we last", "it regatta", "last Sat", "ed on the 3rd"]
        {
            assert!(!said(not), "{not}");
        }
    }

    /// What is stored is what the user's words name: the extractor's date is kept, corrected
    /// or left out, in the field and in the text. Said on Friday 26 May 2023.
    #[test]
    fn a_date_is_worked_out_from_the_users_words() {
        let langs = crate::lang::Languages::english();
        let at = Some("2023-05-26T10:00:00Z");
        let run = |user: &str, f: ExtractedFact| {
            let r = [round(&format!("user: {user}\nassistant: Was that on 3 March 2021, or two weeks ago?"), at)];
            let s = settle(&f, &r, r[0].occurred_at, |_| langs.default_pack())?;
            Some((s.text, s.event.map(|e| e.stamp()).unwrap_or_default(), s.due.map(|e| e.stamp()).unwrap_or_default()))
        };
        let want = |text: &str, event: &str, due: &str| Some((text.to_string(), event.to_string(), due.to_string()));
        // Right as it is; and a week is a week, not its Monday.
        let f = extracted("The user got a dog on 25 May 2023.", "event", "yesterday", "2023-05-25");
        assert_eq!(run("I got a dog yesterday", f), want("The user got a dog on 25 May 2023.", "2023-05-25", ""));
        let f = extracted("The user got a dog in the week of 15 May 2023 (the week before 26 May 2023).", "event", "last week", "2023-05-15");
        assert_eq!(run("I got a dog last week", f), want("The user got a dog in the week of 15 May 2023 (the week before 26 May 2023).", "2023-05-15/2023-05-21", ""));
        // Finer than the words, or against them: corrected.
        let f = extracted("The user got a dog on 12 April 2023.", "event", "last month", "2023-04-12");
        assert_eq!(run("I got a dog last month", f), want("The user got a dog (\"last month\", said on 26 May 2023).", "2023-04", ""));
        let f = extracted("The user got a dog in the week of 15 May 2023.", "event", "two weekends ago", "2023-05-15");
        assert_eq!(run("I got a dog two weekends ago", f), want("The user got a dog (\"two weekends ago\", said on 26 May 2023).", "2023-05-13/2023-05-14", ""));
        let f = extracted("The user woke late on Friday, 19 May 2023.", "event", "on Friday this week", "2023-05-19");
        assert_eq!(run("I woke late on Friday this week", f).unwrap().1, "2023-05-26");
        // A day or a month with no year, against the kind of the fact, and a feast that is no
        // plain Friday: not corrected.
        for (when, date) in [("on the 10th", "2023-04-10"), ("on Black Friday", "2023-05-19"), ("Tuesday, February 28, 2023", "2023-02-27")] {
            let f = extracted("The user sold a desk.", "event", when, date);
            assert_eq!(run(&format!("I sold a desk {when}"), f), want("The user sold a desk.", "", ""), "{when}");
        }
        let f = extracted("The user went to Rome from 10 to 14 February 2023.", "event", "February 10th to 14th", "2023-02-10");
        assert_eq!(run("I was in Rome February 10th to 14th", f), want("The user went to Rome from 10 to 14 February 2023.", "2023-02-10/2023-02-14", ""));
        // No exact time in the words: they stay, and no date does.
        let f = extracted("The user got a dog in the week of 1 May 2023.", "event", "a few weeks ago", "2023-05-01");
        assert_eq!(run("I got a dog a few weeks ago", f), want("The user got a dog (\"a few weeks ago\", said on 26 May 2023).", "", ""));
        // Nothing said about a time, with a date in the field or in the text alone.
        for date in ["2023-05-26", ""] {
            let f = extracted("The user thinks of buying a dog on 26 May 2023.", "fact", "", date);
            assert_eq!(run("I think of buying a dog", f), want("The user thinks of buying a dog as of 26 May 2023.", "", ""));
        }
        // The date by its name needs no quotation; words only the reply said are none.
        let f = extracted("The user got a dog on 16 February 2023.", "event", "", "2023-02-16");
        assert_eq!(run("I got a dog, it was February 16th", f), want("The user got a dog on 16 February 2023.", "2023-02-16", ""));
        let f = extracted("The user got a dog in the week of 8 May 2023.", "event", "two weeks ago", "2023-05-08");
        assert_eq!(run("I got a dog", f), want("The user got a dog.", "", ""));
        // A date only the reply names, in full: none of the user's event.
        let f = extracted("The user got a dog on 3 March 2021.", "event", "", "2021-03-03");
        assert_eq!(run("I got a dog", f), want("The user got a dog.", "", ""));
        // Still to come; and a day that may as well be past is left to the words.
        let f = extracted("The user has deadlines in the week of 5 June 2023.", "fact", "in the next two weeks", "2023-06-05");
        assert_eq!(run("I have deadlines in the next two weeks", f), want("The user has deadlines (\"in the next two weeks\", said on 26 May 2023).", "", "2023-05-26/2023-06-11"));
        let f = extracted("The user bought a ring on 1 June 2023.", "event", "on June 1st", "2023-06-01");
        assert_eq!(run("I bought a ring on June 1st", f).unwrap().1, "");
        let f = extracted("The user plans a giveaway on 1 April 2023.", "plan", "on April 1st", "2023-04-01");
        assert_eq!(run("We plan a giveaway on April 1st", f), want("The user plans a giveaway (\"on April 1st\", said on 26 May 2023).", "", ""));
        // A plan that speaks of something past: its date stands in the text, and is not when it is due.
        let f = extracted("The user plans to buy the game seen in April 2023.", "plan", "last month", "2023-04");
        assert_eq!(run("I plan to buy the game I saw last month", f), want("The user plans to buy the game seen in April 2023.", "", ""));
        // The time a plan speaks of is as exact as the words, too.
        let f = extracted("The user plans to buy the game seen on 12 April 2023.", "plan", "last month", "2023-04-12");
        assert_eq!(run("I plan to buy the game I saw last month", f), want("The user plans to buy the game seen (\"last month\", said on 26 May 2023).", "", ""));
        // "Around" a day is not on it, quoted or not; and stays where the text says so too.
        for (when, text) in [("", "The user got a dog."), ("around 3 May 2023", "The user got a dog (\"around 3 May 2023\", said on 26 May 2023).")] {
            let f = extracted("The user got a dog on 3 May 2023.", "event", when, "2023-05-03");
            assert_eq!(run("I got a dog around 3 May 2023", f), want(text, "", ""));
            let f = extracted("The user got a dog around 3 May 2023.", "event", when, "2023-05-03");
            assert_eq!(run("I got a dog around 3 May 2023", f), want("The user got a dog around 3 May 2023.", "", ""));
        }
        // The Sunday only the reply names does not stand as the weekend it is in.
        let r = [round("user: I may see a show\nassistant: On 28 May 2023?", at)];
        let f = extracted("The user may see a show on the weekend of 27 May 2023.", "fact", "", "2023-05-28");
        assert_eq!(settle(&f, &r, r[0].occurred_at, |_| langs.default_pack()).unwrap().text, "The user may see a show.");
        // Nor does a day of the reply other than the one given for the fact.
        let f = extracted("The user may see a show on 28 May 2023.", "fact", "", "2023-05-30");
        assert_eq!(settle(&f, &r, r[0].occurred_at, |_| langs.default_pack()).unwrap().text, "The user may see a show.");
        // Part of another word is no quotation.
        let f = extracted("The user joined a band in March 2023.", "event", "March", "2023-03");
        assert_eq!(run("I joined a marching band", f), want("The user joined a band.", "", ""));
        // The sentence needs the date, and nobody gave it.
        let f = extracted("The wedding is on 27 May 2023.", "event", "", "2023-05-27");
        assert_eq!(run("There is a wedding", f), None);
        // Another language: the words are read by its pack, the text is not, so a date that
        // does not stand takes the fact with it.
        let f = extracted("Der Nutzer kaufte am 24. Mai 2023 einen Hund.", "event", "", "2023-05-24");
        assert_eq!(run("Ich habe einen Hund", f.clone()), None);
        // The year alone, said of something else, does not bear out the day.
        assert_eq!(run("Ich habe einen Hund, und 2023 war ein gutes Jahr", f), None);
        // Without a time it was said, an event has no date, and a plan keeps its own.
        let r = [round("user: We go on 2 August 2023", None)];
        let day = |kind: &str| settle(&extracted("x", kind, "on 2 August 2023", "2023-08-02"), &r, None, |_| langs.default_pack()).unwrap().event;
        assert_eq!((day("event"), day("plan").map(|d| d.stamp())), (None, Some("2023-08-02".into())));
    }

    /// A fact is said when the round it cites was, not when the session began.
    #[test]
    fn a_fact_is_dated_against_the_round_it_cites() {
        let langs = crate::lang::Languages::english();
        let (first, second, undated) = (round("user: hi", Some("2023-07-10T10:00:00Z")), round("user: hi", Some("2023-07-15T10:00:00Z")), round("user: hi", None));
        let session = first.occurred_at;
        // Said in the second round, five days into the session.
        assert_eq!(said_at(&[&second], session), second.occurred_at);
        // The words count from the round they were said in, whatever the fact cites.
        let rounds = [first.clone(), Memory { content: "user: I went hiking yesterday".into(), ..second.clone() }];
        let hike = settle(&extracted("The user went hiking on 14 July 2023.", "event", "yesterday", "2023-07-14"), &rounds, session, |_| langs.default_pack()).unwrap();
        assert_eq!(hike.event.unwrap().stamp(), "2023-07-14");
        // That round is a source of the fact, which is said by then, and goes with it.
        let mut cites = extracted("The user went hiking on 14 July 2023.", "event", "yesterday", "2023-07-14");
        cites.rounds = vec![serde_json::json!(1)];
        let hike = settle(&cites, &rounds, session, |_| langs.default_pack()).unwrap();
        assert_eq!((hike.event.unwrap().stamp(), hike.sources, hike.said), ("2023-07-14".into(), vec![0, 1], second.occurred_at));
        // Said on two days: the day of the round the fact cites, whatever is said in another.
        let both = [Memory { content: "user: I bought a bike yesterday".into(), ..first.clone() }, rounds[1].clone()];
        cites.rounds = vec![serde_json::json!(2)];
        let hike = settle(&cites, &both, session, |_| langs.default_pack()).unwrap();
        assert_eq!((hike.event.unwrap().stamp(), hike.sources), ("2023-07-14".into(), vec![1]));
        // Words left in the text are of the day they were said, not of the latest round cited.
        let dog = [
            Memory { content: "user: I got a dog last month".into(), ..first.clone() },
            Memory { content: "user: The dog is brown".into(), occurred_at: Some("2023-08-15T10:00:00Z".parse().unwrap()), ..second.clone() },
        ];
        let s = settle(&extracted("The user got a brown dog on 12 June 2023.", "event", "last month", "2023-06-12"), &dog, session, |_| langs.default_pack()).unwrap();
        assert_eq!((s.text.as_str(), s.event.unwrap().stamp(), s.said), ("The user got a brown dog (\"last month\", said on 10 July 2023).", "2023-06".into(), dog[1].occurred_at));
        // A quotation in pieces from two days: "tomorrow" is of one of them, which is not known.
        let pieces = |second: &Memory| {
            let r = [Memory { content: "user: I may go tomorrow".into(), ..first.clone() }, Memory { content: "user: It is to the dentist".into(), ..second.clone() }];
            let s = settle(&extracted("The user may see a doctor on 16 July 2023.", "fact", "tomorrow ... dentist", "2023-07-16"), &r, session, |_| langs.default_pack()).unwrap();
            (s.text, s.due.map(|d| d.stamp()))
        };
        assert_eq!(pieces(&second), ("The user may see a doctor.".into(), None));
        assert_eq!(pieces(&first), ("The user may see a doctor (\"tomorrow ... dentist\", said on 10 July 2023).".into(), Some("2023-07-11".into())));
        // Nothing cited, and a date that is neither: not certain.
        let f = extracted("The user went hiking.", "event", "yesterday", "2023-07-12");
        assert_eq!(settle(&f, &both, session, |_| langs.default_pack()).unwrap().event, None);
        // A date in the text alone that another round names.
        let named = [rounds[1].clone(), Memory { content: "user: The bike race is on 3 May 2023, you know".into(), ..second.clone() }];
        let mut f = extracted("The user went hiking after the race of 3 May 2023.", "event", "", "");
        f.rounds = vec![serde_json::json!(1)];
        let hike = settle(&f, &named, session, |_| langs.default_pack()).unwrap();
        assert_eq!((hike.text, hike.sources), (f.text.clone(), vec![0, 1]));
        // It does not move the day the fact was said.
        let named = [first.clone(), Memory { content: "user: The bike race is on 3 August 2023".into(), ..second.clone() }];
        let mut f = extracted("As of 10 July 2023, the user trains for the race of 3 August 2023.", "fact", "", "");
        f.rounds = vec![serde_json::json!(1)];
        let trains = settle(&f, &named, session, |_| langs.default_pack()).unwrap();
        assert_eq!((trains.text, trains.sources, trains.said), (f.text.clone(), vec![0, 1], first.occurred_at));
        // A round with no time of its own is read against the session's: the round that gives
        // that time is a source of the date, and of no fact without one.
        let borrowed = [first.clone(), Memory { content: "user: I went hiking yesterday, I like it".into(), ..undated.clone() }];
        for (text, when, date, sources) in [("The user went hiking on 9 July 2023.", "yesterday", "2023-07-09", vec![0, 1]), ("The user likes hiking.", "", "", vec![1])] {
            let mut f = extracted(text, "event", when, date);
            f.rounds = vec![serde_json::json!(2)];
            let s = settle(&f, &borrowed, session, |_| langs.default_pack()).unwrap();
            assert_eq!((s.text.as_str(), s.sources), (text, sources));
        }
        // Several rounds, or none cited (the whole session): said by the latest of them.
        assert_eq!(said_at(&[&first, &second], session), second.occurred_at);
        // Rounds without a time of their own: the session's.
        assert_eq!(said_at(&[&undated], session), session);
    }
}
