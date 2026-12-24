// SPDX-License-Identifier: Apache-2.0
//! The last steps of a recall (roadmap G12), after retrieval and fusion and with every access
//! filter already applied by the store:
//!
//! - **ranking** (HYB-05): the final score combines relevance, recency, confidence and validity
//!   with the weights of the compiled policy;
//! - **near-duplicate removal** (ECON-03): of memories that say the same thing, by vector
//!   (cosine) or by text (three-word shingles), only the best-ranked is returned;
//! - **the token budget** (PERF-06, PR-12): a hard cap on what is returned, the rendered block
//!   included;
//! - **rendering** (INT-04): the returned memories as one text block, in the form the request
//!   picks.
//!
//! Nothing here calls a model or the store.

use crate::lang::Languages;
use crate::policy::Ranking;
use crate::types::{ExcludedRecord, ExclusionReason, Hit, Memory, MemoryKind, MemoryStatus, RankFeatures, RenderFormat};
use chrono::{DateTime, Utc};
use std::collections::HashSet;

/// Rough token estimate (4 bytes per token), the unit of the token budget.
pub fn approx_tokens(s: &str) -> usize {
    s.len().div_ceil(4)
}

/// 1 for a confirmed record that is valid at `present`, 0.5 for a candidate (a held plan or a
/// proposal: not confirmed), 0 for a record that is no longer valid at `present`. Only an `as_of`
/// recall returns the last kind: the store already leaves out what was not valid at the recall's
/// own time.
pub fn validity(m: &Memory, present: DateTime<Utc>) -> f32 {
    let over = m.valid_to.is_some_and(|t| t <= present) || m.expires_at.is_some_and(|t| t <= present) || m.valid_from > present;
    match m.status {
        _ if over => 0.0,
        MemoryStatus::Committed => 1.0,
        MemoryStatus::Candidate => 0.5,
        _ => 0.0,
    }
}

/// The features of one hit. `now` is the recall's time (its `as_of`, or the present), which
/// recency is measured from; `present` is the wall clock, which validity is measured at.
pub fn features(h: &Hit, rank: &Ranking, now: DateTime<Utc>, present: DateTime<Utc>) -> RankFeatures {
    let m = &h.memory;
    let t = m.occurred_at.unwrap_or(m.created_at);
    let age = (now - t).num_seconds().max(0) as f32 / 86_400.0;
    RankFeatures { relevance: h.score, recency: 1.0 / (1.0 + age / rank.recency_half_life_days.max(1.0)), confidence: m.confidence.clamp(0.0, 1.0), validity: validity(m, present) }
}

/// Whether the policy's weights change the order relevance alone gives.
pub fn reorders(rank: &Ranking) -> bool {
    rank.recency_weight > 0.0 || rank.confidence_weight > 0.0 || rank.validity_weight > 0.0 || rank.relevance_weight != 1.0
}

/// Give every hit its final score (HYB-05):
/// `relevance_weight × relevance + recency_weight × recency + confidence_weight × confidence +
/// validity_weight × validity`, and order by it. With the default weights (1, 0, 0, 0) the score
/// and the order are the relevance order, untouched.
pub fn score(hits: &mut [Hit], rank: &Ranking, now: DateTime<Utc>, present: DateTime<Utc>) {
    let reorder = reorders(rank);
    for h in hits.iter_mut() {
        let f = features(h, rank, now, present);
        h.features = Some(f);
        if reorder {
            h.score = rank.relevance_weight * f.relevance + rank.recency_weight * f.recency + rank.confidence_weight * f.confidence + rank.validity_weight * f.validity;
        }
    }
    if reorder {
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    }
}

/// The three-word shingles of a text, over lower-cased words of letters and digits. A text of
/// one or two words is one shingle.
pub fn shingles(text: &str) -> HashSet<u64> {
    use std::hash::{Hash, Hasher};
    let words: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.to_lowercase()).collect();
    let hash = |ws: &[String]| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        ws.hash(&mut h);
        h.finish()
    };
    if words.is_empty() {
        return HashSet::new();
    }
    if words.len() < 3 {
        return HashSet::from([hash(&words)]);
    }
    words.windows(3).map(hash).collect()
}

/// Jaccard overlap of two shingle sets (0 when either is empty).
pub fn overlap(a: &HashSet<u64>, b: &HashSet<u64>) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let both = a.intersection(b).count();
    both as f32 / (a.len() + b.len() - both) as f32
}

/// Cosine similarity of two vectors (0 when they can't be compared).
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        dot += f64::from(*x) * f64::from(*y);
        na += f64::from(*x) * f64::from(*x);
        nb += f64::from(*y) * f64::from(*y);
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    (dot / (na.sqrt() * nb.sqrt())) as f32
}

/// Why two hits are near-duplicates under the policy's thresholds, if they are.
///
/// Two episodic records of different sessions are different events, however alike their words:
/// "we reviewed the proposal" in March and again in August are both kept, since a question may
/// be about either or about how often.
fn duplicate_of(a: &Hit, a_sh: &HashSet<u64>, b: &Hit, b_sh: &HashSet<u64>, rank: &Ranking) -> Option<String> {
    if a.memory.kind == MemoryKind::Episodic && b.memory.kind == MemoryKind::Episodic && a.memory.session_id != b.memory.session_id {
        return None;
    }
    // A promise that was not confirmed as done stays beside whatever says the same: the round
    // it was made in is no confirmation of it, and two promises are settled one by one.
    if crate::commitment::is_unconfirmed(&a.memory) || crate::commitment::is_unconfirmed(&b.memory) {
        return None;
    }
    if let (Some(x), Some(y)) = (&a.embedding, &b.embedding) {
        let c = cosine(x, y);
        if c >= rank.dedup_cosine {
            return Some(format!("cosine {c:.3} with {} (threshold {})", a.memory.id, rank.dedup_cosine));
        }
    }
    let o = overlap(a_sh, b_sh);
    (o >= rank.dedup_overlap).then(|| format!("text overlap {o:.3} with {} (threshold {})", a.memory.id, rank.dedup_overlap))
}

/// Near-duplicate removal (ECON-03): walk `hits` in rank order and keep a hit only if it is not
/// a near-duplicate of one already kept, then fill the places this frees, up to `k`, from
/// `reserve` (the candidates ranked just below, in order) under the same rule. Of a confirmed
/// record and a candidate that say the same, the confirmed one is kept wherever it ranked.
/// An exact structured match is never dropped for a similar memory.
pub fn dedup(hits: Vec<Hit>, reserve: Vec<Hit>, k: usize, rank: &Ranking, cut: &mut Vec<ExcludedRecord>) -> Vec<Hit> {
    if !rank.dedup {
        return hits;
    }
    let head = hits.len();
    let mut kept: Vec<(Hit, HashSet<u64>)> = Vec::with_capacity(head);
    // Reserve hits passed over because no place was free: a replacement below may free one.
    let mut passed: Vec<(Hit, HashSet<u64>)> = vec![];
    for (i, h) in hits.into_iter().chain(reserve).enumerate() {
        // The reserve only fills places that removing duplicates freed. Once they are filled it
        // can still give the confirmed record of a candidate that was kept, never a new place.
        let full = i >= head && kept.len() >= head.min(k);
        let sh = shingles(&h.memory.content);
        let twin = kept.iter().enumerate().find_map(|(j, (o, o_sh))| duplicate_of(o, o_sh, &h, &sh, rank).map(|why| (j, why)));
        // A hit from the reserve ranked below every hit of the recall proper: it never shows a
        // higher score than the one above it.
        let h = match kept.last() {
            Some((above, _)) if i >= head && h.score > above.score => Hit { score: above.score, ..h },
            _ => h,
        };
        match twin {
            None if full => passed.push((h, sh)),
            None => kept.push((h, sh)),
            Some(_) if h.exact && !full => kept.push((h, sh)),
            Some((j, why)) => {
                let other = &kept[j].0;
                if other.memory.status == MemoryStatus::Candidate && h.memory.status == MemoryStatus::Committed && !other.exact && !other.working {
                    // The confirmed record takes the candidate's place and its rank.
                    let score = other.score;
                    cut.push(ExcludedRecord {
                        id: other.memory.id,
                        reason: ExclusionReason::Duplicate,
                        detail: format!("unconfirmed; {}", why.replace(&other.memory.id.to_string(), &h.memory.id.to_string())),
                    });
                    kept[j] = (Hit { score, ..h }, sh);
                    // The candidate was not a duplicate of the hits kept beside it; its
                    // replacement may be. Those below it give way to it, those above it stay
                    // and were already compared (the twin found is the first).
                    let mut n = j + 1;
                    while n < kept.len() {
                        let (keeper, later) = (&kept[j], &kept[n]);
                        match duplicate_of(&keeper.0, &keeper.1, &later.0, &later.1, rank) {
                            Some(why) if !later.0.exact => {
                                cut.push(ExcludedRecord { id: later.0.memory.id, reason: ExclusionReason::Duplicate, detail: why });
                                kept.remove(n);
                            }
                            _ => n += 1,
                        }
                    }
                } else if !full || i < head {
                    cut.push(ExcludedRecord { id: h.memory.id, reason: ExclusionReason::Duplicate, detail: why });
                }
            }
        }
    }
    // A confirmed record that replaced a candidate may have removed hits kept below it, after
    // reserve hits were passed over for want of a place: those fill the places now, in order.
    for (h, sh) in passed {
        if kept.len() >= head.min(k) {
            break;
        }
        if !kept.iter().any(|(o, o_sh)| duplicate_of(o, o_sh, &h, &sh, rank).is_some()) {
            let h = match kept.last() {
                Some((above, _)) if h.score > above.score => Hit { score: above.score, ..h },
                _ => h,
            };
            kept.push((h, sh));
        }
    }
    kept.into_iter().map(|(h, _)| h).collect()
}

/// MEM-06: move a summary that ranked below one of its own sources to the place just ahead of
/// the best of them. Nothing is hidden and no source changes its order among the others. Only
/// among the hits that ranked: a summary below `k` is not brought in, since it would push an
/// event out (QUAL-05), and an exact match and working memory keep the places they were given.
pub fn summaries_first(hits: &mut [Hit]) {
    for i in 0..hits.len() {
        if !crate::consolidation::is_summary(&hits[i].memory) || hits[i].exact {
            continue;
        }
        let of = sources(&hits[i].memory);
        if let Some(j) = hits[..i].iter().position(|h| !h.exact && !h.working && !h.org && of.contains(&h.memory.id)) {
            hits[i].score = hits[j].score;
            hits[j..=i].rotate_right(1);
        }
    }
}

/// The token budget as a hard cap (PERF-06): keep hits in rank order while their content fits,
/// passing over one that does not (a smaller one below it may still fit). When a block is
/// rendered, the block as a whole stays within the budget too: the lowest-ranked hits are
/// dropped until it does, and if not even the block for no memories fits, the block is empty.
/// Returns the rendered block when `format` asks for one.
pub fn pack(hits: &mut Vec<Hit>, budget: Option<usize>, format: Option<RenderFormat>, subject: &str, cut: &mut Vec<ExcludedRecord>, how: &Rendering) -> Option<String> {
    let Some(budget) = budget else {
        return format.map(|f| render(subject, hits, f, how));
    };
    let mut used = 0;
    hits.retain(|h| {
        let t = approx_tokens(&h.memory.content);
        if used + t <= budget {
            used += t;
            true
        } else {
            cut.push(ExcludedRecord { id: h.memory.id, reason: ExclusionReason::Budget, detail: format!("~{t} tokens do not fit the {budget}-token budget ({used} used)") });
            false
        }
    });
    let format = format?;
    loop {
        let block = render(subject, hits, format, how);
        let t = approx_tokens(&block);
        if t <= budget {
            return Some(block);
        }
        match hits.pop() {
            Some(h) => cut.push(ExcludedRecord {
                id: h.memory.id,
                reason: ExclusionReason::Budget,
                detail: format!("the rendered block (~{t} tokens) does not fit the {budget}-token budget"),
            }),
            None => return Some(String::new()),
        }
    }
}

/// Recall hits as one model-neutral text block (INT-04), most relevant first, in the form the
/// request picked. Every form carries each memory's id, kind, date and tags, marks a held plan
/// or guess as unconfirmed (PR-7) and the session's own notes as such.
pub fn render(subject: &str, hits: &[Hit], format: RenderFormat, how: &Rendering) -> String {
    match format {
        RenderFormat::Plain => render_plain(subject, hits),
        RenderFormat::Markdown => render_markdown(subject, hits),
        RenderFormat::Xml => render_xml(subject, hits),
        RenderFormat::Context => render_context(subject, hits, how),
    }
}

/// What rendering reads besides the hits: the language packs (the time phrases an excerpt's
/// relative dates are resolved with) and `memory.context_whole_rounds`.
#[derive(Clone, Copy)]
pub struct Rendering<'a> {
    pub langs: &'a Languages,
    /// How many of the best-ranked excerpts the `context` block gives whole (0: all).
    pub whole_rounds: usize,
    /// Source rounds of the facts, for the `context` block: a fact whose round is not among
    /// its excerpts is given with the person's own words from it ([`own_words`]). The caller
    /// passes only rounds this reader may see.
    pub sources: Option<&'a std::collections::HashMap<uuid::Uuid, Memory>>,
}

impl Rendering<'static> {
    /// English, every excerpt whole: for the forms that read neither, and for tests.
    pub fn plain() -> Rendering<'static> {
        static ENGLISH: once_cell::sync::Lazy<std::sync::Arc<Languages>> = once_cell::sync::Lazy::new(Languages::english);
        Rendering { langs: &ENGLISH, whole_rounds: 0, sources: None }
    }
}

/// A fact that enrichment extracted from stored rounds.
pub fn is_derived(m: &Memory) -> bool {
    m.metadata.get("derived").and_then(|d| d.as_bool()).unwrap_or(false)
}

/// The day a derived fact was said: the time of the round it was extracted from.
pub fn said_date(m: &Memory) -> Option<chrono::NaiveDate> {
    m.metadata.get("observed_at").and_then(|v| v.as_str()).and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|t| t.with_timezone(&Utc).date_naive())
}

/// When the event of a fact happened, if that is known and is not simply the day it was said
/// (G38): the date its extraction resolved (`metadata.event_date`, a day or a month), or, for a
/// fact stored before that field existed, its event time when it differs from the day it was
/// said.
pub fn event_date(m: &Memory) -> Option<String> {
    if let Some(d) = m.metadata.get("event_date").and_then(|v| v.as_str()) {
        return Some(d.to_string());
    }
    let (at, said) = (m.occurred_at?.date_naive(), said_date(m)?);
    (is_derived(m) && at != said).then(|| at.format("%Y-%m-%d").to_string())
}

/// Characters of the person's own words given with a fact.
const OWN_WORDS_CHARS: usize = 200;

/// The sentence of a round's user message that a fact was most likely read from: the one that
/// shares the most words with it, with the sentences around it while they fit in
/// [`OWN_WORDS_CHARS`]. `taken` holds the sentences already given with an earlier fact; None
/// when nothing new is left. No model: it only chooses which stored words to show.
fn own_words(fact: &str, round: &Memory, taken: &mut HashSet<(uuid::Uuid, usize)>) -> Option<String> {
    // Only what the person said: a reply is not evidence of what happened to them.
    let said = round.content.split_once("\nassistant:").map_or(round.content.as_str(), |(u, _)| u);
    if said.starts_with("assistant:") {
        return None;
    }
    let said = said.strip_prefix("user:").unwrap_or(said);
    let words = |s: &str| -> HashSet<String> { s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.to_lowercase()).collect() };
    let mut sentences: Vec<&str> = vec![];
    let mut start = 0;
    let mut chars = said.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        // A full stop ends a sentence before a space only ("2.5 km" is one word), and not after
        // a short capitalised word ("Dr. Weber"); the CJK marks and a line break always do.
        let title = || {
            let word = said[start..i].rsplit(|c: char| !c.is_alphabetic()).next().unwrap_or("");
            c == '.' && word.chars().count() <= 3 && word.chars().next().is_some_and(char::is_uppercase)
        };
        let ends = matches!(c, '\n' | '。' | '！' | '？') || (matches!(c, '.' | '!' | '?') && chars.peek().is_none_or(|(_, n)| n.is_whitespace()) && !title());
        if ends {
            sentences.push(&said[start..i + c.len_utf8()]);
            start = i + c.len_utf8();
        }
    }
    sentences.push(&said[start..]);
    let sentences: Vec<&str> = sentences.into_iter().map(str::trim).filter(|s| !s.is_empty()).collect();
    let of_fact = words(fact);
    let shared = |i: usize| words(sentences[i]).intersection(&of_fact).count();
    let best = (0..sentences.len()).max_by_key(|&i| (shared(i), std::cmp::Reverse(i))).filter(|&i| shared(i) > 1)?;
    if taken.contains(&(round.id, best)) {
        return None;
    }
    let (mut from, mut to) = (best, best);
    let len = |a: usize, b: usize| sentences[a..=b].iter().map(|s| s.chars().count() + 1).sum::<usize>();
    loop {
        let after = to + 1 < sentences.len() && !taken.contains(&(round.id, to + 1)) && len(from, to + 1) <= OWN_WORDS_CHARS;
        let before = from > 0 && !taken.contains(&(round.id, from - 1)) && len(from - 1, to) <= OWN_WORDS_CHARS;
        match (after, before) {
            (true, _) => to += 1,
            (_, true) => from -= 1,
            _ => break,
        }
    }
    taken.extend((from..=to).map(|i| (round.id, i)));
    let text = sentences[from..=to].join(" ");
    let cut = crate::engine::truncate_chars(&text, 2 * OWN_WORDS_CHARS);
    Some(match cut.len() < text.len() {
        // At a space, so that no word is given in part.
        true => format!("{} […]", cut.rsplit_once(char::is_whitespace).map_or(cut, |(whole, _)| whole)),
        false => text,
    })
}

/// The rounds a derived fact was read from (`metadata.source_ids`).
pub fn sources(m: &Memory) -> Vec<uuid::Uuid> {
    m.metadata.get("source_ids").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()?.parse().ok()).collect()
}

/// The answer context (G38): the block arranged for a model that answers a question from it,
/// in the form the recommended answer instructions ([`ANSWER_INSTRUCTIONS`]) describe.
///
/// - Extracted facts first, oldest first, each with the day it was said and, when it is known
///   and differs, the day of the event it is about ("went hiking last Friday", said on a
///   Saturday, is an event of the Friday).
/// - Of facts that state the same thing at different times, the earlier ones are marked as
///   earlier, with the day of the latest statement, so a value that changed is not read as
///   current ([`earlier_statements`]).
/// - A fact whose source excerpt is in the block too names it, so the same event is not
///   counted twice.
/// - Then the conversation excerpts, oldest first, numbered, each with its date and the dates
///   its relative time phrases resolve to ("last week" = 2023-05-08 to 2023-05-14).
///
/// The first `whole_rounds` excerpts in rank order are given whole. A long reply in an excerpt
/// ranked below them is cut where its round's vector ends and marked `[…]`: more, shorter
/// evidence for the same budget (the detail a question asks for is, as a rule, in the rounds
/// that rank first).
///
/// Ids are left out: this block is read by a model, and the hits beside it carry them.
pub fn render_context(subject: &str, hits: &[Hit], how: &Rendering) -> String {
    let langs = how.langs;
    if hits.is_empty() {
        return format!("No relevant memories found for {subject}.");
    }
    let mut facts: Vec<&Hit> = hits.iter().filter(|h| is_derived(&h.memory)).collect();
    let mut excerpts: Vec<&Hit> = hits.iter().filter(|h| !is_derived(&h.memory)).collect();
    let when = |m: &Memory| m.occurred_at.unwrap_or(m.created_at);
    facts.sort_by_key(|h| (when(&h.memory), h.memory.id));
    // Rank order is the order of `hits`; the excerpts are then shown oldest first.
    let whole: HashSet<uuid::Uuid> = excerpts.iter().take(if how.whole_rounds == 0 { usize::MAX } else { how.whole_rounds }).map(|h| h.memory.id).collect();
    excerpts.sort_by_key(|h| (when(&h.memory), h.memory.id));
    let number: std::collections::HashMap<uuid::Uuid, usize> = excerpts.iter().enumerate().map(|(i, h)| (h.memory.id, i + 1)).collect();
    let earlier = earlier_statements(&facts);
    let mut out: Vec<String> = vec![];
    if !facts.is_empty() {
        // Sentences already given, and their text: the same message may have been sent twice.
        let (mut taken, mut given) = (HashSet::new(), HashSet::new());
        let lines: Vec<String> = facts
            .iter()
            .map(|h| {
                let m = &h.memory;
                let said = said_date(m).unwrap_or_else(|| when(m).date_naive()).format("%Y-%m-%d").to_string();
                let planned = m.metadata.get("planned_for").and_then(|v| v.as_str());
                let dates = match (planned, event_date(m)) {
                    (Some(p), _) => format!("planned for {p}; said {said}"),
                    (None, Some(e)) if e != said => format!("event {e}; said {said}"),
                    _ => format!("said {said}"),
                };
                let held = standing(m).map(|s| format!("; {s}")).unwrap_or_default() + org_mark(h);
                let old = earlier.get(&m.id).map(|d| format!("; earlier statement, see the one said {d}")).unwrap_or_default();
                let mut from: Vec<usize> = sources(m).iter().filter_map(|id| number.get(id).copied()).collect();
                from.sort();
                from.dedup();
                let from = if from.is_empty() { String::new() } else { format!(" (from excerpt {})", from.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")) };
                let own = match how.sources {
                    Some(rounds) if from.is_empty() => {
                        let quotes: Vec<String> =
                            sources(m).iter().filter_map(|id| rounds.get(id)).filter_map(|r| own_words(&m.content, r, &mut taken)).filter(|q| given.insert(q.clone())).collect();
                        if quotes.is_empty() {
                            String::new()
                        } else {
                            format!("\n  in their words: \"{}\"", quotes.join(" … "))
                        }
                    }
                    _ => String::new(),
                };
                format!("- [{dates}{held}{old}] {}{from}{own}", m.content.replace('\n', " "))
            })
            .collect();
        out.push(format!("Facts extracted from the conversations (oldest first):\n{}", lines.join("\n")));
    }
    if !excerpts.is_empty() {
        let blocks: Vec<String> = excerpts
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let m = &h.memory;
                let at = when(m);
                let held = standing(m).map(|s| format!(", {s}")).unwrap_or_default() + org_mark(h);
                let session = if h.working { ", this session" } else { "" };
                let pack = m.language.as_deref().and_then(|l| langs.pack(l)).unwrap_or(langs.default_pack());
                // A round is dated by when it was said; what it says happened "last week" is
                // resolved here, by the rules, so the reader does not take the one for the other.
                let resolved: Vec<String> = crate::query::event_dates(pack, &m.content, at).iter().map(|d| format!("\"{}\" = {}", d.phrase, d.label())).collect();
                let resolved = if resolved.is_empty() { String::new() } else { format!("\n(said on {}: {})", at.format("%Y-%m-%d"), resolved.join("; ")) };
                let shown = crate::engine::vector_text(m);
                let text = if whole.contains(&m.id) || shown.len() == m.content.len() { m.content.clone() } else { format!("{shown} […]") };
                format!("[excerpt {}] {}{held}{session}\n{text}{resolved}", i + 1, at.format("%Y-%m-%d %H:%M (%a)"))
            })
            .collect();
        out.push(format!("Conversation excerpts (oldest first):\n\n{}", blocks.join("\n\n")));
    }
    out.join("\n\n")
}

/// Facts are compared for [`earlier_statements`] at this cosine similarity of their vectors:
/// the bar the write gate uses for an unmarked value update (`intake.correction_threshold`).
pub const SAME_STATEMENT_COSINE: f32 = 0.8;

/// Of the extracted facts of one context, those that an extracted fact said later restates
/// (G38): the two are about the same thing (cosine of their vectors at
/// [`SAME_STATEMENT_COSINE`] or above) and were said on different days. Each is given the day
/// the latest such statement was said. The write gate retires an extracted fact only when the
/// newer one is a value update by its rules; a changed value in other words ("moved to the
/// suburbs" after "lives downtown") stays stored, and this is what tells a reader which one
/// is current. Nothing is removed: the earlier fact is still what was true then.
///
/// A dated event is never marked, and never marks: "went camping in June" and "went camping
/// in August" are two trips, however alike their words.
pub fn earlier_statements(facts: &[&Hit]) -> std::collections::HashMap<uuid::Uuid, chrono::NaiveDate> {
    let said = |h: &Hit| said_date(&h.memory).or_else(|| h.memory.occurred_at.map(|t| t.date_naive()));
    let state = |h: &&&Hit| {
        let m = &h.memory;
        event_date(m).is_none() && m.metadata.get("planned_for").is_none() && m.metadata.get("statement").and_then(|s| s.as_str()) != Some("event")
    };
    let states: Vec<&&Hit> = facts.iter().filter(state).collect();
    let mut out = std::collections::HashMap::new();
    for a in &states {
        let (Some(va), Some(da)) = (&a.embedding, said(a)) else { continue };
        let latest = states
            .iter()
            .filter(|b| b.memory.id != a.memory.id && b.memory.kind == a.memory.kind)
            .filter_map(|b| Some((said(b)?, b.embedding.as_ref()?)))
            .filter(|(db, vb)| *db > da && cosine(va, vb) >= SAME_STATEMENT_COSINE)
            .map(|(db, _)| db)
            .max();
        if let Some(d) = latest {
            out.insert(a.memory.id, d);
        }
    }
    out
}

/// The recommended instructions for a model that answers from recalled memories (G38): what
/// the QA benchmarks run with as answer prompt v3, and what `memhouse` gives MCP clients and
/// the documentation gives everyone else. Written for the `context` block
/// ([`render_context`]), and usable with any other form.
pub const ANSWER_INSTRUCTIONS: &str = "You answer from long-term memory of earlier conversations. The memories below are facts extracted from those conversations and excerpts of them. Each fact has the date it was said and, when it is known, the date of the event it is about; each excerpt has the date of its conversation.
- Read every memory before answering; the answer is often in an excerpt rather than in the facts.
- Check the question against the memories: note every specific thing it names (each item, person, place, employer, job title, means of transport, event) and find each one in the memories. If any of them is never mentioned, even when something similar is (Lyon is not Marseille, a ferry is not a canoe, an oboe is not a trumpet, a head nurse is not a surveyor), do not compute or guess an answer and never answer 0 for it: reply \"Answer: The information provided is not enough\" and say which part is missing and what the memories do say. For a question about two things (A and B, A or B), both must be in the memories. Things of the wider world are the exception: a public figure, author, film, city, state, country, company or holiday that the question names does not have to be in the memories; use what you know about the world to connect it with what the memories say (which state a city is in, what kind of books an author writes).
- When something changed over time, the most recent statement is current. A fact marked \"earlier statement\" was restated later: answer with the later one unless the question asks about the past.
- For when something happened, use the date of the event, not the date of the conversation: a fact's \"event\" date, or the date an excerpt's own words resolve to (\"last week\", said on a Tuesday, is the week before). If only the conversation date is known and the words are relative, answer relative to it (\"the week before 16 May 2023\").
- For how long, how many days ago, or which came first, find the event date of each event and compute from those dates and today's date.
- For counting or listing questions (how many, which ones, in total), go through the facts and the excerpts, list each candidate with its date and where it is from, keep only those that match every condition in the question (type, time period, status), merge duplicates (a fact and an excerpt often describe the same thing; a fact marked \"from excerpt N\" and that excerpt are the same event), then give the total.
- If the question asks for advice, recommendations or ideas, build the answer around the person's own details from the memories (what they own, did, liked or disliked, their situation) rather than generic tips.
- If the question asks what someone would likely do, think, enjoy or choose, infer it from what the memories say about them and say that it is an inference; not being told the answer outright is no reason to refuse.
- Answer at the granularity the question implies (\"three months\", not \"3 months and 9 days\"; a place, not a sentence about it).
- Say that you don't know only when no memory bears on the question.";

/// For a model that can search again before it answers (an agent with the `recall` tool): given
/// after [`ANSWER_INSTRUCTIONS`]. It holds no example on purpose: an example taken from a
/// question someone may ask, or a benchmark does ask, would answer that question.
pub const SEARCH_INSTRUCTIONS: &str = "Before you answer, decide whether the memories you have are complete for this question, and use the recall tool when they are not.
- Take the question apart: every thing, person, event and period it names, and every step the answer needs (each date to compare, each amount to add up). Recall each part you have no memory of.
- When the question counts, lists, adds up, orders or compares, the first memories are rarely all of them: recall again in other words the person may have used, and for each kind of thing that would count, until a recall brings nothing new that counts.
- To look inside a period, set occurred_from and occurred_to. To find a name or an exact phrase, set mode to keyword.
- Before you answer that something is not in the memories, recall it once by its name. If that finds only something similar, it is not there.
- Don't repeat a recall. When the memories are complete, answer.";

fn date(m: &Memory) -> String {
    m.occurred_at.unwrap_or(m.created_at).format("%Y-%m-%d").to_string()
}

/// The statement kind of a held candidate (`plan`, `speculation`, ...), if the hit is one.
fn unconfirmed(m: &Memory) -> Option<&str> {
    (m.status == MemoryStatus::Candidate).then(|| m.metadata.get("statement").and_then(|s| s.as_str()).unwrap_or("candidate"))
}

/// What a hit is when it is not simply a confirmed memory: a held plan or guess (PR-7), or a
/// commitment held until fulfilled, which is said in full (TPL-02): an open or an overdue
/// promise must not read as something that was done.
fn standing(m: &Memory) -> Option<String> {
    crate::commitment::words(m).or_else(|| unconfirmed(m).map(|s| format!("unconfirmed {s}")))
}

/// The mark of a hit from the org partition: the organisation's knowledge, not the subject's.
fn org_mark(h: &Hit) -> &'static str {
    if h.org {
        ", organisation knowledge"
    } else {
        ""
    }
}

fn render_plain(subject: &str, hits: &[Hit]) -> String {
    if hits.is_empty() {
        return format!("No relevant memories found for {subject}.");
    }
    let lines: Vec<String> = hits
        .iter()
        .map(|h| {
            let m = &h.memory;
            let tags = if m.tags.is_empty() { String::new() } else { format!(" #{}", m.tags.join(" #")) };
            // A held plan or guess (`include_candidates`) must not read as a fact (PR-7).
            let held = standing(m).map(|s| format!(", {s}")).unwrap_or_default() + org_mark(h);
            // The session's own scratchpad is context, not a ranked match.
            let session = if h.working { ", this session" } else { "" };
            format!("- [{}] ({}, {}{tags}{held}{session}) {}", m.id, m.kind, date(m), m.content.replace('\n', "\n  "))
        })
        .collect();
    let noun = if hits.len() == 1 { "memory" } else { "memories" };
    format!("{} {noun} of {subject} (most relevant first):\n{}", hits.len(), lines.join("\n"))
}

fn render_markdown(subject: &str, hits: &[Hit]) -> String {
    if hits.is_empty() {
        return format!("_No relevant memories found for {subject}._");
    }
    let lines: Vec<String> = hits
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let m = &h.memory;
            let tags: String = m.tags.iter().map(|t| format!(" `#{t}`")).collect();
            let held = standing(m).map(|s| format!(" · _{s}_")).unwrap_or_default() + if h.org { " · _organisation knowledge_" } else { "" };
            let session = if h.working { " · _this session_" } else { "" };
            format!("{}. **{}** · {}{tags}{held}{session} · `{}`\n   {}", i + 1, m.kind, date(m), m.id, m.content.replace('\n', "\n   "))
        })
        .collect();
    format!("## Memories of {subject}\n\nMost relevant first.\n\n{}", lines.join("\n"))
}

/// Escape text for an element body or a quoted attribute, so that a memory's content can never
/// close its own element or open another (the block goes into a prompt).
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

fn render_xml(subject: &str, hits: &[Hit]) -> String {
    if hits.is_empty() {
        return format!("<memories subject=\"{}\" count=\"0\"/>", xml_escape(subject));
    }
    let lines: Vec<String> = hits
        .iter()
        .map(|h| {
            let m = &h.memory;
            let tags = if m.tags.is_empty() { String::new() } else { format!(" tags=\"{}\"", xml_escape(&m.tags.join(","))) };
            let held = match crate::commitment::state(m) {
                Some(c) => format!(" commitment=\"{}\" standing=\"{}\"", c.as_str(), xml_escape(&crate::commitment::words(m).unwrap_or_default())),
                None => unconfirmed(m).map(|s| format!(" unconfirmed=\"{}\"", xml_escape(s))).unwrap_or_default(),
            } + if h.org { " org=\"true\"" } else { "" };
            let session = if h.working { " session=\"this\"" } else { "" };
            format!("<memory id=\"{}\" kind=\"{}\" date=\"{}\"{tags}{held}{session}>{}</memory>", m.id, m.kind, date(m), xml_escape(&m.content))
        })
        .collect();
    format!("<memories subject=\"{}\" count=\"{}\">\n{}\n</memories>", xml_escape(subject), hits.len(), lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use proptest::prelude::*;
    use uuid::Uuid;

    fn ranking() -> Ranking {
        crate::policy::default_policy(&Config::default(), "t").policy.ranking
    }

    fn hit(content: &str, score: f32) -> Hit {
        let memory = Memory {
            id: Uuid::new_v4(),
            tenant: "t".into(),
            subject: "s".into(),
            kind: MemoryKind::Semantic,
            status: MemoryStatus::Committed,
            content: content.into(),
            session_id: None,
            turn_ref: None,
            occurred_at: None,
            valid_from: Utc::now() - chrono::Duration::days(1000),
            valid_to: None,
            supersedes: None,
            labels: vec![],
            tags: vec![],
            source: "t".into(),
            confidence: 1.0,
            metadata: serde_json::json!({}),
            created_at: Utc::now(),
            expires_at: None,
            scope: Default::default(),
            provenance: Default::default(),
            language: None,
            stale_since: None,
        };
        Hit {
            memory,
            score,
            keyword_rank: None,
            vector_rank: None,
            similarity: None,
            rerank_score: None,
            exact: false,
            working: false,
            commitment: None,
            org: false,
            embedding: None,
            features: None,
        }
    }

    #[test]
    fn a_derived_fact_of_the_org_partition_says_whose_it_is() {
        let langs = crate::lang::Languages::english();
        let how = Rendering { langs: &langs, whole_rounds: 0, sources: None };
        let mut own = hit("The customer has a Falcon router.", 1.0);
        let mut org = hit("Falcon routers are reset with the red button.", 0.9);
        own.memory.metadata = serde_json::json!({ "derived": true });
        org.memory.metadata = serde_json::json!({ "derived": true });
        org.org = true;
        let text = render_context("s", &[own, org], &how);
        let line = |words: &str| text.lines().find(|l| l.contains(words)).unwrap().to_string();
        assert!(line("red button").contains("organisation knowledge") && !line("has a Falcon").contains("organisation"), "{text}");
    }

    #[test]
    fn a_fact_without_its_excerpt_is_given_with_the_persons_own_words() {
        let langs = crate::lang::Languages::english();
        let round = hit(
            "user: I'm sorting out the garden shed today, which is long overdue and rather a mess if I'm honest about it, with boxes from the old flat that nobody opened. By the way, I repaired the green canoe on Sunday for 12.50 euros. It took two hours! What do I need for a longer trip on the river with friends, and how should I pack it all?\nassistant: Did you repaint the canoe?",
            1.0,
        )
        .memory;
        let fact = |text: &str| {
            let mut f = hit(text, 1.0);
            f.memory.metadata = serde_json::json!({ "derived": true, "source_ids": [round.id.to_string()] });
            f
        };
        let facts = [fact("The user repaired the green canoe."), fact("The canoe repair cost 12.50 euros on Sunday.")];
        let rounds = std::collections::HashMap::from([(round.id, round.clone())]);
        let how = Rendering { langs: &langs, whole_rounds: 0, sources: Some(&rounds) };
        let text = render_context("s", &facts, &how);
        // The sentence and the neighbours that fit, whole ("12.50" does not end it), once, and
        // nothing of the reply.
        assert!(text.contains("in their words: \"By the way, I repaired the green canoe on Sunday for 12.50 euros. It took two hours! What do I need for a longer trip on the river with friends, and how should I pack it all?\""), "{text}");
        assert_eq!(text.matches("in their words").count(), 1, "{text}");
        assert!(!text.contains("repaint"), "{text}");
        // With its excerpt in the block, or without the rounds, the fact stands alone.
        let mut with = facts.to_vec();
        with.push(Hit { memory: round, ..hit("", 0.5) });
        assert!(!render_context("s", &with, &how).contains("in their words"));
        assert!(!render_context("s", &facts, &Rendering { sources: None, ..how }).contains("in their words"));
    }

    #[test]
    fn own_words_keep_titles_and_words_whole() {
        let quote = |fact: &str, said: &str| own_words(fact, &hit(&format!("user: {said}"), 1.0).memory, &mut HashSet::new());
        let long = "word ".repeat(60);
        assert_eq!(quote("The user met Dr. Weber.", &format!("{long}. I met Dr. Weber near St. Anne's yard. {long}.")).unwrap(), "I met Dr. Weber near St. Anne's yard.");
        assert_eq!(quote("The user has 7 lamps.", "7"), None);
        let cut = quote("The user says word after word.", &"word after ".repeat(80)).unwrap();
        assert!(cut.ends_with("word […]") || cut.ends_with("after […]"), "{cut}");
    }

    #[test]
    fn default_weights_leave_the_relevance_order_and_scores() {
        let r = ranking();
        assert!(!reorders(&r));
        let mut hits = vec![hit("a", 0.03), hit("b", 0.02), hit("c", 0.02)];
        let before: Vec<(Uuid, f32)> = hits.iter().map(|h| (h.memory.id, h.score)).collect();
        score(&mut hits, &r, Utc::now(), Utc::now());
        assert_eq!(before, hits.iter().map(|h| (h.memory.id, h.score)).collect::<Vec<_>>());
        assert!(hits.iter().all(|h| h.features.is_some()));
    }

    #[test]
    fn each_weight_moves_the_order_as_specified() {
        let now = Utc::now();
        let mut old_sure = hit("old and sure", 0.030);
        old_sure.memory.created_at = now - chrono::Duration::days(900);
        let mut new_unsure = hit("new and unsure", 0.029);
        new_unsure.memory.created_at = now;
        new_unsure.memory.confidence = 0.2;
        let mut held = hit("held plan", 0.031);
        held.memory.created_at = now - chrono::Duration::days(900);
        held.memory.status = MemoryStatus::Candidate;
        let order = |r: &Ranking| {
            let mut hits = vec![held.clone(), old_sure.clone(), new_unsure.clone()];
            score(&mut hits, r, now, now);
            hits.iter().map(|h| h.memory.content.clone()).collect::<Vec<_>>()
        };
        let base = ranking();
        assert_eq!(order(&base), ["held plan", "old and sure", "new and unsure"]);
        assert_eq!(order(&Ranking { recency_weight: 0.5, ..base.clone() })[0], "new and unsure");
        assert_eq!(order(&Ranking { confidence_weight: 0.5, validity_weight: 0.5, ..base.clone() }), ["old and sure", "held plan", "new and unsure"]);
        assert_eq!(order(&Ranking { validity_weight: 0.5, ..base.clone() }), ["old and sure", "new and unsure", "held plan"]);
        // Relevance off: confidence alone decides between the two confirmed records.
        assert_eq!(order(&Ranking { relevance_weight: 0.0, confidence_weight: 1.0, ..base })[2], "new and unsure");
    }

    #[test]
    fn validity_of_a_record_no_longer_valid_is_zero() {
        let now = Utc::now();
        let mut m = hit("x", 1.0).memory;
        assert_eq!(validity(&m, now), 1.0);
        m.valid_to = Some(now - chrono::Duration::days(1));
        assert_eq!(validity(&m, now), 0.0);
        m.valid_to = None;
        m.expires_at = Some(now - chrono::Duration::seconds(1));
        assert_eq!(validity(&m, now), 0.0);
    }

    #[test]
    fn overlap_and_cosine() {
        let a = shingles("The customer prefers email over phone calls.");
        assert_eq!(overlap(&a, &shingles("the customer prefers EMAIL over phone calls")), 1.0);
        assert!(overlap(&a, &shingles("The customer prefers a phone call in the morning")) < 0.5);
        assert_eq!(overlap(&shingles(""), &shingles("")), 0.0);
        assert_eq!(overlap(&shingles("Berlin"), &shingles("berlin")), 1.0);
        assert!((cosine(&[1.0, 0.0], &[2.0, 0.0]) - 1.0).abs() < 1e-6);
        assert_eq!(cosine(&[1.0, 0.0], &[0.0, 1.0]), 0.0);
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0);
    }

    #[test]
    fn duplicates_are_removed_and_their_places_refilled() {
        let r = Ranking { dedup: true, dedup_cosine: 0.95, dedup_overlap: 0.85, ..ranking() };
        let mut a = hit("Dana moved to Berlin in March 2024.", 0.5);
        a.embedding = Some(vec![1.0, 0.0, 0.0]);
        let mut same_vector = hit("In March of 2024 Dana relocated to Berlin, Germany.", 0.4);
        same_vector.embedding = Some(vec![0.99, 0.05, 0.0]);
        let same_text = hit("dana moved to berlin in march 2024", 0.3);
        let mut other = hit("Dana works at Acme as a designer.", 0.2);
        other.embedding = Some(vec![0.0, 1.0, 0.0]);
        let spare = hit("Dana has a dog called Rex.", 0.1);
        let unused = hit("Dana likes tea.", 0.05);
        let mut cut = vec![];
        let out = dedup(vec![a.clone(), same_vector.clone(), same_text.clone(), other.clone()], vec![spare.clone(), unused.clone()], 3, &r, &mut cut);
        // Two duplicates freed two places; k = 3 leaves one for the reserve's first.
        assert_eq!(out.iter().map(|h| h.memory.id).collect::<Vec<_>>(), [a.memory.id, other.memory.id, spare.memory.id]);
        assert_eq!(
            cut.iter().map(|c| (c.id, c.reason)).collect::<Vec<_>>(),
            [(same_vector.memory.id, ExclusionReason::Duplicate), (same_text.memory.id, ExclusionReason::Duplicate)]
        );
        assert!(cut[0].detail.starts_with("cosine") && cut[1].detail.starts_with("text overlap") && !cut[0].detail.contains("Berlin"));
        // Off: nothing is removed and the reserve is not used.
        let off = dedup(vec![a.clone(), same_text.clone()], vec![spare], 3, &Ranking { dedup: false, ..r.clone() }, &mut vec![]);
        assert_eq!(off.len(), 2);
        // Nothing removed: the reserve stays out, whatever k is.
        assert_eq!(dedup(vec![a.clone(), other.clone()], vec![unused], 10, &r, &mut vec![]).len(), 2);
    }

    #[test]
    fn a_confirmed_record_replaces_its_unconfirmed_twin_and_an_exact_match_stays() {
        let r = Ranking { dedup: true, dedup_cosine: 0.95, dedup_overlap: 0.85, ..ranking() };
        let mut held = hit("Dana will move to Berlin next year.", 0.9);
        held.memory.status = MemoryStatus::Candidate;
        let confirmed = hit("Dana will move to Berlin next year", 0.1);
        let mut cut = vec![];
        let out = dedup(vec![held.clone(), confirmed.clone()], vec![], 5, &r, &mut cut);
        assert_eq!((out.len(), out[0].memory.id, out[0].score), (1, confirmed.memory.id, 0.9));
        assert_eq!(cut[0].id, held.memory.id);
        let mut exact = hit("Dana will move to Berlin next year", 0.1);
        exact.exact = true;
        assert_eq!(dedup(vec![confirmed, exact], vec![], 5, &r, &mut vec![]).len(), 2);
    }

    #[test]
    fn the_same_words_in_two_sessions_are_two_events() {
        let r = Ranking { dedup: true, dedup_cosine: 0.95, dedup_overlap: 0.85, ..ranking() };
        let said = |session: &str| {
            let mut h = hit("We reviewed the Globex pricing proposal with their finance team.", 0.5);
            h.memory.kind = MemoryKind::Episodic;
            h.memory.session_id = Some(session.into());
            h
        };
        assert_eq!(dedup(vec![said("march"), said("august")], vec![], 5, &r, &mut vec![]).len(), 2);
        assert_eq!(dedup(vec![said("march"), said("march")], vec![], 5, &r, &mut vec![]).len(), 1);
        // A fact that repeats a round is still its duplicate.
        assert_eq!(dedup(vec![said("march"), hit("We reviewed the Globex pricing proposal with their finance team.", 0.4)], vec![], 5, &r, &mut vec![]).len(), 1);
    }

    #[test]
    fn a_confirmed_twin_in_the_reserve_replaces_a_kept_candidate_without_taking_a_place() {
        let r = Ranking { dedup: true, dedup_cosine: 0.97, dedup_overlap: 0.9, ..ranking() };
        let mut held = hit("Dana will move to Berlin next year.", 0.9);
        held.memory.status = MemoryStatus::Candidate;
        let confirmed = hit("Dana will move to Berlin next year", 0.2);
        let unrelated = hit("Rex is the dog", 0.3);
        let out = dedup(vec![held.clone()], vec![unrelated, confirmed.clone()], 1, &r, &mut vec![]);
        assert_eq!(out.iter().map(|h| h.memory.id).collect::<Vec<_>>(), [confirmed.memory.id]);
    }

    #[test]
    fn a_replacement_is_compared_with_the_hits_kept_beside_the_candidate() {
        let r = Ranking { dedup: true, dedup_cosine: 0.97, dedup_overlap: 0.9, ..ranking() };
        let with = |text: &str, v: [f32; 2], score: f32| {
            let mut h = hit(text, score);
            h.embedding = Some(v.to_vec());
            h
        };
        let mut a = with("alpha one two three", [1.0, 0.0], 0.9);
        a.memory.status = MemoryStatus::Candidate;
        let b = with("bravo four five six", [0.96, 0.28], 0.8);
        let c = with("charlie seven eight nine", [0.99, 0.14], 0.7);
        let mut cut = vec![];
        let out = dedup(vec![a.clone(), b.clone(), c.clone()], vec![], 5, &r, &mut cut);
        // C replaces its unconfirmed twin A; B, a duplicate of C but not of A, gives way.
        assert_eq!(out.iter().map(|h| h.memory.id).collect::<Vec<_>>(), [c.memory.id]);
        assert_eq!(cut.iter().map(|x| x.id).collect::<Vec<_>>(), [a.memory.id, b.memory.id]);
    }

    #[test]
    fn a_place_freed_by_a_replacement_is_refilled_from_the_reserve_passed_over() {
        let r = Ranking { dedup: true, dedup_cosine: 0.97, dedup_overlap: 0.9, ..ranking() };
        let with = |text: &str, v: [f32; 3], score: f32| {
            let mut h = hit(text, score);
            h.embedding = Some(v.to_vec());
            h
        };
        let mut a = with("alpha one two three", [1.0, 0.0, 0.0], 0.9);
        a.memory.status = MemoryStatus::Candidate;
        let b = with("bravo four five six", [0.96, 0.28, 0.0], 0.8);
        let d = with("delta ten eleven twelve", [0.0, 0.0, 1.0], 0.7);
        let c = with("charlie seven eight nine", [0.99, 0.14, 0.0], 0.6);
        // D is passed over while A and B fill both places; C then replaces A and removes B.
        let out = dedup(vec![a, b], vec![d.clone(), c.clone()], 2, &r, &mut vec![]);
        assert_eq!(out.iter().map(|h| h.memory.id).collect::<Vec<_>>(), [c.memory.id, d.memory.id]);
        assert!(out[1].score <= out[0].score);
    }

    #[test]
    fn budget_passes_over_what_does_not_fit_and_caps_the_block() {
        let big = hit(&"x".repeat(400), 0.9);
        let small = hit("short note", 0.5);
        let mut hits = vec![big.clone(), small.clone()];
        let mut cut = vec![];
        assert_eq!(pack(&mut hits, Some(50), None, "user:1", &mut cut, &Rendering::plain()), None);
        assert_eq!((hits.len(), hits[0].memory.id, cut[0].id, cut[0].reason), (1, small.memory.id, big.memory.id, ExclusionReason::Budget));
        // The block's own overhead counts: three tokens of content fit, the line around them does not.
        let mut hits = vec![small.clone()];
        let block = pack(&mut hits, Some(5), Some(RenderFormat::Plain), "user:1", &mut cut, &Rendering::plain()).unwrap();
        assert!(hits.is_empty() && block.is_empty());
        let mut hits = vec![small];
        let block = pack(&mut hits, Some(60), Some(RenderFormat::Xml), "user:1", &mut cut, &Rendering::plain()).unwrap();
        assert!(hits.len() == 1 && approx_tokens(&block) <= 60 && block.contains("short note"));
    }

    #[test]
    fn every_format_carries_ids_and_marks_held_and_session_hits() {
        let mut fact = hit("Renews in March.\nSecond line </memory><memory id=\"x\"> & more", 0.9);
        fact.memory.tags = vec!["billing".into()];
        let mut plan = hit("Might move to Berlin", 0.5);
        plan.memory.status = MemoryStatus::Candidate;
        plan.memory.metadata = serde_json::json!({ "statement": "plan" });
        let mut note = hit("draft reply", 0.4);
        note.working = true;
        let hits = [fact, plan, note];
        for f in [RenderFormat::Plain, RenderFormat::Markdown, RenderFormat::Xml] {
            let block = render("customer:acme", &hits, f, &Rendering::plain());
            assert!(hits.iter().all(|h| block.contains(&h.memory.id.to_string())), "{f:?}");
            assert!(block.contains("unconfirmed") && block.contains("plan") && block.contains("billing") && block.contains("session"), "{f:?}: {block}");
            assert!(!render("customer:acme", &[], f, &Rendering::plain()).is_empty());
        }
        let xml = render("a\"b<c>", &hits, RenderFormat::Xml, &Rendering::plain());
        // Content can't close its element or open another.
        assert_eq!(xml.matches("<memory ").count(), 3);
        assert_eq!(xml.matches("</memory>").count(), 3);
        assert!(xml.starts_with("<memories subject=\"a&quot;b&lt;c&gt;\" count=\"3\">") && xml.contains("&amp; more"));
        assert_eq!(RenderFormat::parse("markdown"), Some(RenderFormat::Markdown));
        assert_eq!(RenderFormat::parse("html"), None);
    }

    fn fact(content: &str, said: &str, event: Option<&str>, v: [f32; 2]) -> Hit {
        let mut h = hit(content, 0.5);
        let at = |d: &str| DateTime::parse_from_rfc3339(&format!("{d}T12:00:00Z")).unwrap().with_timezone(&Utc);
        h.memory.metadata = serde_json::json!({ "derived": true, "observed_at": at(said) });
        h.memory.occurred_at = Some(at(event.unwrap_or(said)));
        if let Some(e) = event {
            h.memory.metadata["event_date"] = serde_json::json!(e);
        }
        h.embedding = Some(v.to_vec());
        h
    }

    /// G38: the answer context shows a fact's event date beside the day it was said, resolves
    /// the relative dates of an excerpt, names the excerpt a fact was read from, and marks a
    /// fact that a later one restates.
    #[test]
    fn the_answer_context_dates_events_and_marks_what_was_restated() {
        let mut round = hit("user: We went hiking last Friday and I got back yesterday.", 0.9);
        round.memory.kind = MemoryKind::Episodic;
        round.memory.occurred_at = Some(DateTime::parse_from_rfc3339("2023-07-15T09:30:00Z").unwrap().with_timezone(&Utc));
        let mut hike = fact("The user went hiking on 14 July 2023.", "2023-07-15", Some("2023-07-14"), [0.0, 1.0]);
        hike.memory.metadata["source_ids"] = serde_json::json!([round.memory.id.to_string()]);
        let old = fact("The user's commute takes 45 minutes.", "2023-03-02", None, [1.0, 0.0]);
        let new = fact("The user's commute now takes 30 minutes.", "2023-06-10", None, [0.98, 0.2]);
        let mut plan = fact("The user plans to go camping in August 2023.", "2023-07-15", None, [0.5, -0.8]);
        plan.memory.metadata["planned_for"] = serde_json::json!("2023-08");
        let hits = [new.clone(), round, hike, old.clone(), plan];
        let block = render("user:1", &hits, RenderFormat::Context, &Rendering::plain());
        assert!(block.contains("- [event 2023-07-14; said 2023-07-15] The user went hiking on 14 July 2023. (from excerpt 1)"), "{block}");
        assert!(block.contains("- [said 2023-03-02; earlier statement, see the one said 2023-06-10] The user's commute takes 45 minutes."), "{block}");
        assert!(block.contains("- [said 2023-06-10] The user's commute now takes 30 minutes."), "{block}");
        assert!(block.contains("- [planned for 2023-08; said 2023-07-15]"), "{block}");
        assert!(block.contains("[excerpt 1] 2023-07-15 09:30 (Sat)\nuser: We went hiking last Friday"), "{block}");
        assert!(
            block.contains("(said on 2023-07-15: \"last friday\" = 2023-07-14 (Fri); \"yesterday\" = 2023-07-14 (Fri))")
                || block.contains("\"yesterday\" = 2023-07-14 (Fri); \"last friday\" = 2023-07-14 (Fri)"),
            "{block}"
        );
        // Oldest first, facts before excerpts, and no ids: the block is for a model to read.
        assert!(block.find("45 minutes").unwrap() < block.find("30 minutes").unwrap() && block.find("30 minutes").unwrap() < block.find("[excerpt 1]").unwrap());
        assert!(hits.iter().all(|h| !block.contains(&h.memory.id.to_string())));
        // Only a later statement about the same thing marks an earlier one; the same day, or
        // another subject, marks nothing.
        let same_day = fact("The user's commute takes about 45 minutes by train.", "2023-03-02", None, [1.0, 0.0]);
        assert_eq!(earlier_statements(&[&old, &same_day, &new]).keys().copied().collect::<HashSet<_>>(), HashSet::from([old.memory.id, same_day.memory.id]));
        assert!(earlier_statements(&[&old, &same_day]).is_empty());
        assert!(earlier_statements(&[&old, &fact("The user adopted a cat.", "2023-06-10", None, [0.0, 1.0])]).is_empty());
        // Two dated events in the same words are two events: neither is "earlier".
        let trips = [
            fact("The user went camping on 10 June 2023.", "2023-07-01", Some("2023-06-10"), [1.0, 0.0]),
            fact("The user went camping on 20 August 2023.", "2023-09-01", Some("2023-08-20"), [1.0, 0.0]),
        ];
        assert!(earlier_statements(&[&trips[0], &trips[1]]).is_empty());
        // Below the excerpts given whole, a long reply is cut where its vector ends, and marked.
        let long = |score: f32, minute: u32| {
            let mut h = hit(&format!("user: dessert places?\nassistant: {}the last is Zyx Bakery.", "Another one. ".repeat(20)), score);
            h.memory.kind = MemoryKind::Episodic;
            h.memory.occurred_at = Some(DateTime::parse_from_rfc3339(&format!("2023-07-15T09:{minute}:00Z")).unwrap().with_timezone(&Utc));
            h.memory.metadata = serde_json::json!({ "vector_chars": 60 });
            h
        };
        let two = [long(0.9, 40), long(0.8, 10)];
        let cut = render("user:1", &two, RenderFormat::Context, &Rendering { whole_rounds: 1, ..Rendering::plain() });
        // The better-ranked one is the later of the two: whole, and shown second.
        assert_eq!((cut.matches("Zyx Bakery").count(), cut.matches(" […]").count()), (1, 1), "{cut}");
        assert!(cut.find(" […]").unwrap() < cut.find("Zyx Bakery").unwrap(), "{cut}");
        assert_eq!(render("user:1", &two, RenderFormat::Context, &Rendering::plain()).matches("Zyx Bakery").count(), 2);
        assert_eq!(RenderFormat::parse("context"), Some(RenderFormat::Context));
        assert!(!render("user:1", &[], RenderFormat::Context, &Rendering::plain()).is_empty());
    }

    proptest! {
        /// PERF-06: whatever the memories, the budget and the form, the returned content and
        /// the rendered block each stay within the budget, and rank order is kept.
        #[test]
        fn the_token_budget_is_never_exceeded(
            contents in proptest::collection::vec("[a-zA-Z0-9 <>&\"\\n\u{e9}\u{4e16}]{0,600}", 0..25),
            budget in 0usize..9000,
            form in 0usize..4,
            subject in "[a-z:<>\"]{1,40}",
        ) {
            let mut hits: Vec<Hit> = contents.iter().enumerate().map(|(i, c)| hit(c, 1.0 - i as f32 / 100.0)).collect();
            let order: Vec<Uuid> = hits.iter().map(|h| h.memory.id).collect();
            let n = hits.len();
            let format = [None, Some(RenderFormat::Plain), Some(RenderFormat::Markdown), Some(RenderFormat::Xml)][form];
            let mut cut = vec![];
            let block = pack(&mut hits, Some(budget), format, &subject, &mut cut, &Rendering::plain());
            let used: usize = hits.iter().map(|h| approx_tokens(&h.memory.content)).sum();
            prop_assert!(used <= budget, "content {used} > {budget}");
            prop_assert_eq!(block.is_some(), format.is_some());
            if let Some(b) = &block {
                prop_assert!(approx_tokens(b) <= budget, "block {} > {budget}", approx_tokens(b));
                prop_assert!(hits.iter().all(|h| b.contains(&h.memory.id.to_string())));
            }
            prop_assert_eq!(hits.len() + cut.len(), n);
            let kept: Vec<Uuid> = order.iter().copied().filter(|id| hits.iter().any(|h| h.memory.id == *id)).collect();
            prop_assert_eq!(kept, hits.iter().map(|h| h.memory.id).collect::<Vec<_>>());
        }

        /// ECON-03: after removal no two returned memories reach either threshold.
        #[test]
        fn no_two_kept_hits_reach_a_threshold(
            picks in proptest::collection::vec((0usize..6, 0usize..4), 1..30),
            k in 1usize..20,
        ) {
            let texts = ["Dana moved to Berlin in March 2024", "dana moved to berlin in march 2024!", "Acme renews its contract in June", "The gym locker code is 4417", "Acme renews its contract in June.", "Rex is the dog"];
            let vectors = [vec![1.0, 0.0, 0.0], vec![0.96, 0.28, 0.0], vec![0.99, 0.14, 0.0], vec![0.0, 0.0, 1.0]];
            let r = Ranking { dedup: true, dedup_cosine: 0.97, dedup_overlap: 0.85, ..ranking() };
            // Every third hit is a candidate, so a confirmed twin replaces some of them.
            let all: Vec<Hit> = picks
                .iter()
                .enumerate()
                .map(|(i, (t, v))| {
                    let mut h = hit(texts[*t], 1.0 - i as f32 / 100.0);
                    h.embedding = Some(vectors[*v].clone());
                    if (t + v + i) % 3 == 0 {
                        h.memory.status = MemoryStatus::Candidate;
                    }
                    h
                })
                .collect();
            let split = all.len().min(k);
            let (head, reserve) = (all[..split].to_vec(), all[split..].to_vec());
            let out = dedup(head, reserve, k, &r, &mut vec![]);
            prop_assert!(out.len() <= k);
            for (i, a) in out.iter().enumerate() {
                for b in &out[i + 1..] {
                    prop_assert!(cosine(a.embedding.as_ref().unwrap(), b.embedding.as_ref().unwrap()) < r.dedup_cosine);
                    prop_assert!(overlap(&shingles(&a.memory.content), &shingles(&b.memory.content)) < r.dedup_overlap);
                }
            }
        }
    }
}
