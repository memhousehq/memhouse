// SPDX-License-Identifier: Apache-2.0
//! The write gate's reading of a statement (QUAL-02) and intake routing (HYB-01).
//!
//! The markers and word lists are data: they come from the language pack of the text
//! ([`crate::lang`]). [`RuleClassifier`] decides without a model: deterministic, free and testable, so the
//! governance suite never depends on one. [`ChatClassifier`] puts a small chat model behind the
//! same [`Classifier`] interface and falls back to the rules when the model fails.
//! [`TieredClassifier`] orders them by cost (ECON-04, TR-MS-05): the rules, then a small model
//! when the rules are unsure, then a large model when the small one is unsure too, within a cap
//! per tenant.

use crate::lang::{Detected, Languages, Pack, ValueRules};
use crate::traits::{ChatModel, Classifier};
use crate::types::*;
use async_trait::async_trait;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// What a classifier read a statement as.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Classification {
    pub statement: Statement,
    /// 0 to 1: how sure the classifier is (rules: 0.8 on a marker, 0.6 for the default).
    pub confidence: f32,
    /// The marker or model that decided, for the audit log.
    pub reason: String,
}

/// The markers that decided, most cautious first when packs disagree: a statement one enabled
/// language reads as a guess or a plan is held, whatever another reads it as.
fn caution(s: Statement) -> u8 {
    match s {
        Statement::Speculation => 0,
        Statement::Plan => 1,
        Statement::Correction => 2,
        _ => 3,
    }
}

impl Pack {
    /// What this pack's markers read `text` as; `None` when it has no marker. Markers are
    /// checked in order: speculation, correction, plan, preference, instruction, event.
    pub fn marker(&self, text: &str, kind: MemoryKind) -> Option<Classification> {
        let hit = |statement: Statement, re: &Option<Regex>| {
            re.as_ref().and_then(|re| re.find(text)).map(|m| Classification { statement, confidence: 0.8, reason: format!("rules: \"{}\"", m.as_str().to_lowercase()) })
        };
        hit(Statement::Speculation, &self.speculation)
            .or_else(|| hit(Statement::Correction, &self.correction))
            .or_else(|| hit(Statement::Plan, &self.plan))
            .or_else(|| match kind {
                MemoryKind::Preference => Some(Classification { statement: Statement::Preference, confidence: 0.8, reason: "rules: kind preference".into() }),
                MemoryKind::Procedural => Some(Classification { statement: Statement::Instruction, confidence: 0.8, reason: "rules: kind procedural".into() }),
                _ => None,
            })
            .or_else(|| hit(Statement::Preference, &self.preference))
            .or_else(|| hit(Statement::Instruction, &self.instruction))
            .or_else(|| hit(Statement::Event, &self.event))
    }

    /// The rules' reading of `text` in this language; a statement with no marker is a fact.
    pub fn classify_text(&self, text: &str, kind: MemoryKind) -> Classification {
        self.marker(text, kind).unwrap_or(Classification { statement: Statement::Fact, confidence: 0.6, reason: "rules: no marker".into() })
    }
}

impl Detected {
    /// The rules' reading of `text` (QUAL-02). A text whose language was detected is read by
    /// that language's markers; a close contender (Slovak for a Czech text) can only make the
    /// reading more cautious, by reading a guess or a plan where the detected language reads
    /// neither. A text whose language was not detected is read by every enabled pack, and the
    /// most cautious reading wins. Detection must not let a plan through as a fact.
    pub fn classify_text(&self, text: &str, kind: MemoryKind) -> Classification {
        let mut best = self.pack.marker(text, kind);
        if self.others.is_empty() || best.as_ref().is_some_and(|b| b.statement.held()) {
            return best.unwrap_or(Classification { statement: Statement::Fact, confidence: 0.6, reason: "rules: no marker".into() });
        }
        for p in &self.others {
            if let Some(c) = p.marker(text, kind).filter(|c| !self.sure || c.statement.held()) {
                if best.as_ref().is_none_or(|b| caution(c.statement) < caution(b.statement)) {
                    best = Some(Classification { reason: format!("{} [{}]", c.reason, p.code()), ..c });
                }
            }
        }
        best.unwrap_or(Classification { statement: Statement::Fact, confidence: 0.6, reason: "rules: no marker".into() })
    }
}

/// The deterministic statement classifier (QUAL-02): the markers of the text's language pack.
pub struct RuleClassifier;

impl RuleClassifier {
    /// The reading by the built-in English pack.
    pub fn classify_text(text: &str, kind: MemoryKind) -> Classification {
        Languages::english().default_pack().classify_text(text, kind)
    }
}

#[async_trait]
impl Classifier for RuleClassifier {
    fn id(&self) -> String {
        "rules-v1".into()
    }
    async fn classify(&self, text: &str, kind: MemoryKind, lang: &Detected) -> anyhow::Result<Classification> {
        Ok(lang.classify_text(text, kind))
    }
}

const CLASSIFY_SYSTEM: &str = "You classify one statement for a memory system. Output JSON only.";

const CLASSIFY_PROMPT: &str = r#"Classify the statement as exactly one of:
- fact: something true now
- event: something that happened
- correction: a change to, or fix of, something said before ("now", "no longer", "actually", "moved to")
- plan: an intention not yet carried out
- speculation: a guess, rumour, hypothetical or hedged claim
- preference: a like, dislike or way of working
- instruction: how something should be done
Answer {"statement": "<one word>", "confidence": <0 to 1>}.

Statement: "#;

/// Added to the prompt when the tenant has more than one language. With one language the
/// prompt is unchanged, so cached answers stay valid.
const CLASSIFY_ANY_LANGUAGE: &str = "The statement may be in any language; the marker words above are examples in English. Classify it by its meaning.\n\n";

/// A small chat model as the gate's classifier, behind the same interface (TR-MS-01). The rules
/// answer whenever the model fails or answers something unusable.
pub struct ChatClassifier {
    pub chat: Arc<dyn ChatModel>,
}

#[derive(Deserialize)]
struct ChatAnswer {
    statement: String,
    #[serde(default)]
    confidence: Option<f32>,
}

impl ChatClassifier {
    fn parse(answer: &str) -> Option<(Statement, f32)> {
        let start = answer.find('{')?;
        let end = answer.rfind('}')?;
        let a: ChatAnswer = serde_json::from_str(answer.get(start..=end)?).ok()?;
        Some((Statement::parse(&a.statement)?, a.confidence.unwrap_or(0.7).clamp(0.0, 1.0)))
    }
}

/// The tenant's budget a model read is made within (ECON-06), and whether the model is the
/// large one of the tiers.
type Within<'a> = (&'a crate::economics::ModelGate, &'a crate::economics::Spender<'a>, bool);

/// What came of asking a model to read a statement.
enum Read {
    Answer(Classification),
    /// The model failed or answered something unusable.
    Unusable,
    /// The tenant's budget refused the call: the model was not asked.
    Refused(String),
}

impl ChatClassifier {
    /// Ask the model: within the tenant's budget when the write gate asks (`within`), directly
    /// for a caller that has no tenant (a test of the classifier alone).
    async fn read(&self, within: Option<Within<'_>>, text: &str, lang: &Detected) -> Read {
        let head = if lang.multilingual { CLASSIFY_PROMPT.replace("Statement: ", &format!("{CLASSIFY_ANY_LANGUAGE}Statement: ")) } else { CLASSIFY_PROMPT.to_string() };
        let prompt = format!("{head}{}", text.chars().take(2000).collect::<String>());
        let asked = match within {
            Some((gate, who, large)) => match gate.call(who, crate::economics::Work::Classification { large }, &self.chat, CLASSIFY_SYSTEM, &prompt).await {
                Ok(crate::economics::ModelCall::Done { answer, .. }) => Ok(answer),
                Ok(crate::economics::ModelCall::Refused(r)) => return Read::Refused(r.kind.as_str().to_string()),
                Err(e) => Err(e),
            },
            None => self.chat.chat(CLASSIFY_SYSTEM, &prompt).await.map(|(answer, _)| answer),
        };
        match asked {
            Ok(answer) => match Self::parse(&answer) {
                Some((statement, confidence)) => Read::Answer(Classification { statement, confidence, reason: self.id() }),
                None => {
                    tracing::warn!("classifier {} gave an unusable answer; using the rules", self.id());
                    Read::Unusable
                }
            },
            Err(e) => {
                tracing::warn!("classifier {} failed ({e:#}); using the rules", self.id());
                Read::Unusable
            }
        }
    }

    async fn classify_by(&self, within: Option<Within<'_>>, text: &str, kind: MemoryKind, lang: &Detected) -> Classification {
        match self.read(within, text, lang).await {
            Read::Answer(c) => c,
            Read::Unusable => lang.classify_text(text, kind),
            // The rules are the floor of the gate: they read every statement the budget
            // keeps from the model, and the record says so.
            Read::Refused(why) => {
                let rules = lang.classify_text(text, kind);
                Classification { reason: format!("{} (model not asked: budget {why})", rules.reason), ..rules }
            }
        }
    }
}

#[async_trait]
impl Classifier for ChatClassifier {
    fn id(&self) -> String {
        format!("llm:{}", self.chat.id())
    }
    async fn classify(&self, text: &str, kind: MemoryKind, lang: &Detected) -> anyhow::Result<Classification> {
        Ok(self.classify_by(None, text, kind, lang).await)
    }
    async fn classify_within(
        &self,
        gate: &crate::economics::ModelGate,
        who: &crate::economics::Spender<'_>,
        text: &str,
        kind: MemoryKind,
        lang: &Detected,
    ) -> anyhow::Result<Classification> {
        Ok(self.classify_by(Some((gate, who, false)), text, kind, lang).await)
    }
}

/// One tenant's use of the tiers, in this process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TierUse {
    /// Statements classified.
    pub writes: u64,
    /// Of them, read by the small model.
    pub small: u64,
    /// Of them, read by the large model.
    pub large: u64,
    /// Large-model reads asked for and refused by the cap.
    pub capped: u64,
    day: i64,
    large_today: u32,
}

/// The tiered write gate (ECON-04, TR-MS-05). The rules read every statement. One they are
/// less sure of than `small_below` goes to the small model; one the small model is less sure
/// of than `large_below` goes to the large model, while the tenant is within its cap
/// (`large_max_share` of its classified writes, `large_max_per_day`). Past the cap the small
/// model's reading stands: a cap lowers the tier, it never skips the gate (ECON-06).
///
/// A model can add caution, never remove it: a statement the rules hold (a plan, a guess)
/// stays held whatever a model answers, and a failing model leaves the tier below in charge.
pub struct TieredClassifier {
    pub small: Option<Arc<dyn ChatModel>>,
    pub large: Option<Arc<dyn ChatModel>>,
    pub small_below: f32,
    pub large_below: f32,
    pub large_max_share: f32,
    pub large_max_per_day: u32,
    used: std::sync::Mutex<std::collections::HashMap<String, TierUse>>,
}

impl TieredClassifier {
    pub fn new(cfg: &crate::config::IntakeConfig, small: Option<Arc<dyn ChatModel>>, large: Option<Arc<dyn ChatModel>>) -> TieredClassifier {
        TieredClassifier {
            small,
            large,
            small_below: cfg.small_below,
            large_below: cfg.large_below,
            large_max_share: cfg.large_max_share.clamp(0.0, 1.0),
            large_max_per_day: cfg.large_max_per_day,
            used: Default::default(),
        }
    }

    /// What `tenant` has used of the tiers since this process started.
    pub fn usage(&self, tenant: &str) -> TierUse {
        self.used.lock().expect("tier use").get(tenant).copied().unwrap_or_default()
    }

    fn count(&self, tenant: &str, f: impl FnOnce(&mut TierUse)) {
        f(self.used.lock().expect("tier use").entry(tenant.to_string()).or_default());
    }

    /// Take one large-model read from the tenant's cap, if it has one left.
    fn take_large(&self, tenant: &str) -> bool {
        let mut used = self.used.lock().expect("tier use");
        // Read under the lock: a caller that sampled the day before midnight and got the lock
        // after it would otherwise reset the new day's count.
        let today = chrono::Utc::now().timestamp().div_euclid(86_400);
        let u = used.entry(tenant.to_string()).or_default();
        if u.day != today {
            u.day = today;
            u.large_today = 0;
        }
        let share_ok = (u.large + 1) as f64 <= self.large_max_share as f64 * u.writes as f64;
        let day_ok = self.large_max_per_day == 0 || u.large_today < self.large_max_per_day;
        if share_ok && day_ok {
            u.large += 1;
            u.large_today += 1;
            true
        } else {
            u.capped += 1;
            false
        }
    }

    /// A model's own reading; none when it failed, answered something unusable, or the
    /// tenant's budget refused the call (the tier below then stays in charge).
    async fn ask(
        within: Option<(&crate::economics::ModelGate, &crate::economics::Spender<'_>)>,
        large: bool,
        chat: &Arc<dyn ChatModel>,
        text: &str,
        lang: &Detected,
    ) -> Option<Classification> {
        let c = ChatClassifier { chat: chat.clone() };
        match c.read(within.map(|(g, w)| (g, w, large)), text, lang).await {
            Read::Answer(c) => Some(c),
            Read::Unusable => None,
            Read::Refused(_) => {
                if large {
                    crate::metrics::inc("memhouse_gate_tier_capped_total", &[], 1.0);
                }
                None
            }
        }
    }

    async fn tiered(
        &self,
        within: Option<(&crate::economics::ModelGate, &crate::economics::Spender<'_>)>,
        tenant: &str,
        text: &str,
        kind: MemoryKind,
        lang: &Detected,
    ) -> anyhow::Result<Classification> {
        let tier = |t: &str| crate::metrics::inc("memhouse_gate_tier_total", &[("tier", t)], 1.0);
        self.count(tenant, |u| u.writes += 1);
        let rules = lang.classify_text(text, kind);
        let Some(small) = self.small.as_ref().filter(|_| rules.confidence < self.small_below && !rules.statement.held()) else {
            tier("rules");
            return Ok(rules);
        };
        let Some(first) = Self::ask(within, false, small, text, lang).await else {
            tier("rules");
            return Ok(rules);
        };
        self.count(tenant, |u| u.small += 1);
        let Some(large) = self.large.as_ref().filter(|_| first.confidence < self.large_below) else {
            tier("small");
            return Ok(first);
        };
        if !self.take_large(tenant) {
            tier("small");
            crate::metrics::inc("memhouse_gate_tier_capped_total", &[], 1.0);
            return Ok(Classification { reason: format!("{} (large model capped)", first.reason), ..first });
        }
        match Self::ask(within, true, large, text, lang).await {
            // No tier releases a hold of the tier below it: what the small model read as a
            // plan or a guess stays held, whatever the large model reads. Nor does it turn a
            // guess into a plan, which a later event could confirm.
            Some(second) if first.statement.held() && caution(first.statement) < caution(second.statement) => {
                tier("large");
                Ok(Classification { reason: format!("{} (held; {} read {})", first.reason, second.reason, second.statement.as_str()), ..first })
            }
            Some(second) => {
                tier("large");
                Ok(second)
            }
            None => {
                tier("small");
                Ok(first)
            }
        }
    }
}

#[async_trait]
impl Classifier for TieredClassifier {
    fn id(&self) -> String {
        let name = |m: &Option<Arc<dyn ChatModel>>| m.as_ref().map(|m| m.id()).unwrap_or_else(|| "none".into());
        format!("tiered:rules-v1>{}>{}", name(&self.small), name(&self.large))
    }
    async fn classify(&self, text: &str, kind: MemoryKind, lang: &Detected) -> anyhow::Result<Classification> {
        self.classify_for("", text, kind, lang).await
    }
    async fn classify_for(&self, tenant: &str, text: &str, kind: MemoryKind, lang: &Detected) -> anyhow::Result<Classification> {
        self.tiered(None, tenant, text, kind, lang).await
    }
    async fn classify_within(
        &self,
        gate: &crate::economics::ModelGate,
        who: &crate::economics::Spender<'_>,
        text: &str,
        kind: MemoryKind,
        lang: &Detected,
    ) -> anyhow::Result<Classification> {
        self.tiered(Some((gate, who)), who.tenant, text, kind, lang).await
    }
}

static CODE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?m)```|^\s*(?:fn |pub fn |def |class |impl |import |from \S+ import |#include|func |public (?:static )?\w+ |const \w+ = |let \w+ = |SELECT .+ FROM )|[;{]\s*$")
        .expect("valid regex")
});

/// Intake routing (HYB-01): which representation a record goes to. Rounds of a conversation are
/// narrative; a record with a structured form is structured; code is stored as text with a
/// `code` tag until code-aware memory (requirement decision 16). `pack` is the record's language:
/// its relationship patterns decide what is routed as a relationship.
pub fn route(pack: &Pack, kind: MemoryKind, content: &str, structured: bool, code_refs: bool) -> Route {
    if kind == MemoryKind::Episodic {
        return Route::Narrative;
    }
    if structured {
        return Route::Structured;
    }
    if code_refs || CODE.find_iter(content).count() >= 2 || content.contains("```") {
        return Route::Code;
    }
    if pack.relationship.as_ref().is_some_and(|re| re.is_match(content)) {
        return Route::Relationship;
    }
    let sentences = content.split(['.', '!', '?', '\n']).filter(|s| s.split_whitespace().count() >= 3).count();
    if sentences > 3 || content.chars().count() > 600 || kind == MemoryKind::Document {
        Route::Narrative
    } else {
        Route::Fact
    }
}

/// A JSON object with a `record_type` written as content is a structured record (HYB-01): its
/// attributes go to the structured table and its text becomes `type: key=value, ...`.
pub fn structured_from_content(content: &str) -> Option<(Structured, String)> {
    let t = content.trim();
    if !t.starts_with('{') {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(t).ok()?;
    let mut o = v.as_object()?.clone();
    let record_type = o.remove("record_type")?.as_str()?.trim().to_string();
    if record_type.is_empty() || o.is_empty() {
        return None;
    }
    let attrs = serde_json::Value::Object(o);
    let text = structured_text(&record_type, &attrs);
    Some((Structured { record_type, attrs }, text))
}

/// The text form of a structured record, for keyword and vector search.
pub fn structured_text(record_type: &str, attrs: &serde_json::Value) -> String {
    let fields: Vec<String> = attrs
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| match v {
                    serde_json::Value::String(s) => format!("{k}={s}"),
                    v => format!("{k}={v}"),
                })
                .collect()
        })
        .unwrap_or_default();
    format!("{record_type}: {}", fields.join(", "))
}

/// Content words a query and a procedure must share for the procedure to match the task.
pub const TASK_MATCH_WORDS: usize = 2;

impl ValueRules {
    /// The content words of a text: four letters or more (or with a digit), lower-cased, and
    /// not a stop word of an enabled language.
    pub fn content_words(&self, s: &str) -> std::collections::HashSet<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .map(|w| w.to_lowercase())
            .filter(|w| (w.chars().count() >= 4 || w.chars().any(|c| c.is_ascii_digit())) && !self.stop.contains(w.as_str()))
            .collect()
    }

    /// How many content words of `a` are also in `b`: the same word, or the same stem.
    pub fn shared_content_words(&self, a: &str, b: &str) -> usize {
        let (wa, wb) = (self.content_words(a), self.content_words(b));
        // The same stem: five letters in common at the start. Counted in characters, so a word with
        // letters outside ASCII ("Kraków") is cut between letters, never inside one.
        let stem = |w: &str| w.char_indices().nth(5).map(|(i, _)| w[..i].to_string()).or_else(|| (w.chars().count() == 5).then(|| w.to_string()));
        wa.iter()
            .filter(|w| {
                wb.contains(*w)
                    || stem(w).is_some_and(|sw| {
                        wb.iter().any(|x| match stem(x) {
                            Some(sx) => x.starts_with(&sw) || w.starts_with(&sx),
                            None => false,
                        })
                    })
            })
            .count()
    }

    /// Content words two statements share (a correction must share one with what it supersedes).
    pub fn shares_content_word(&self, a: &str, b: &str) -> bool {
        self.shared_content_words(a, b) > 0
    }

    /// Task-matched retrieval (MEM-02): whether a procedure's text is about the task a query
    /// describes. They share two content words (the same word or the same stem), or the
    /// query's only content word. Deterministic, and no model is asked.
    pub fn matches_task(&self, query: &str, procedure: &str) -> bool {
        let asked = self.content_words(query).len();
        asked > 0 && self.shared_content_words(query, procedure) >= asked.min(TASK_MATCH_WORDS)
    }

    /// Below the full correction threshold, a marked correction must be about the same thing as
    /// the record it retires: no person or animal named on one side only (a correction about the
    /// user's sister does not retire a fact about the user).
    ///
    /// And it must be about the same one: when the old record leads with a name ("Morgan lives
    /// in Tallinn"), the correction must name it too ("Taylor lives in Dublin, not Tallinn" does
    /// not retire it, nor does "I live in Dublin now, not Tallinn"). The leading name is the
    /// record's first word that is not one of the pack's plain words, when it is capitalised.
    /// Rules can't tell a person from a place, so this errs towards leaving a record alone.
    pub fn same_topic(&self, old: &str, new: &str) -> bool {
        let (wo, wn) = (self.value_words(old), self.value_words(new));
        if wo.symmetric_difference(&wn).any(|w| self.people.contains(w.as_str())) {
            return false;
        }
        let plain = |w: &str| self.stop.contains(w) || self.value_stop.contains(w) || self.months.contains(w) || self.function.contains(w);
        let lead = old.split(|c: char| !c.is_alphanumeric()).find(|w| w.chars().count() >= 3 && !plain(&w.to_lowercase()));
        let named = |w: &&str| w.chars().next().is_some_and(|c| c.is_uppercase());
        // The name itself, or, written in lower case, a word with its first letters: "Tests run
        // with pytest" is met by "the test runner", "Alice" is not met by "Alicia".
        let mentions = |text: &str, name: &str| {
            let (lower, stem) = (name.to_lowercase(), name.to_lowercase().chars().take(4).collect::<String>());
            text.split(|c: char| !c.is_alphanumeric()).any(|w| w.to_lowercase() == lower || (w.chars().next().is_some_and(|c| c.is_lowercase()) && w.starts_with(&stem)))
        };
        if let Some(name) = lead.filter(named) {
            if !mentions(new, name) {
                return false;
            }
        }
        // The other way round: a correction that leads with a name the old record never
        // mentions is about someone else ("Taylor lives in Dublin" does not retire "I live in
        // Tallinn").
        let new_lead = new.split(|c: char| !c.is_alphanumeric()).find(|w| w.chars().count() >= 3 && !plain(&w.to_lowercase()));
        match new_lead.filter(named) {
            Some(name) => mentions(old, name),
            None => true,
        }
    }

    /// The quantities a statement states (numbers, amounts, durations, counts), dates and
    /// identifiers left out. Number words become digits, so "three" and "3" are the same value.
    fn quantities(&self, s: &str) -> std::collections::BTreeSet<String> {
        let s = s.to_lowercase();
        let undated = self.dates.replace_all(&s, " ");
        let undated = self.identifier.replace_all(&undated, " ");
        self.quantity
            .find_iter(&undated)
            .map(|m| {
                let q = m.as_str().trim_end_matches(['.', ',']);
                self.numbers.get(q).cloned().unwrap_or_else(|| q.to_string())
            })
            .filter(|q| !q.is_empty())
            .collect()
    }

    /// The content words of a statement, without its quantities, dates and function words.
    fn value_words(&self, s: &str) -> std::collections::BTreeSet<String> {
        let s = s.to_lowercase();
        let undated = self.dates.replace_all(&s, " ");
        let undated = self.identifier.replace_all(&undated, " ");
        let plain = self.quantity.replace_all(&undated, " ");
        plain.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= 3 && !self.value_stop.contains(*w) && !self.months.contains(*w)).map(String::from).collect()
    }

    /// `new` restates `old` with a changed value ("three bikes" → "four bikes", "$350,000" →
    /// "$400,000", "twice a week" → "three times a week"): an update even without a correction
    /// marker (QUAL-01). Both state a quantity, the quantities differ on both sides, and the rest of
    /// the statement is the same (`min_overlap` of the shorter one's content words, at least two).
    pub fn value_update(&self, old: &str, new: &str, min_overlap: f32) -> bool {
        let (qo, qn) = (self.quantities(old), self.quantities(new));
        if qo.is_empty() || qn.is_empty() || qo.is_subset(&qn) || qn.is_subset(&qo) {
            return false;
        }
        let (wo, wn) = (self.value_words(old), self.value_words(new));
        // People and animals a statement can be about: a value of the user's sister is not the user's.
        if wo.symmetric_difference(&wn).any(|w| self.people.contains(w.as_str())) {
            return false;
        }
        let small = wo.len().min(wn.len());
        if small < 2 {
            return false;
        }
        let shared = wo.intersection(&wn).count();
        shared as f32 / small as f32 >= min_overlap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn en() -> std::sync::Arc<Pack> {
        Languages::english().default_pack().clone()
    }

    fn shares_content_word(a: &str, b: &str) -> bool {
        Languages::english().values().shares_content_word(a, b)
    }

    fn value_update(old: &str, new: &str, min_overlap: f32) -> bool {
        Languages::english().values().value_update(old, new, min_overlap)
    }

    fn st(text: &str) -> Statement {
        RuleClassifier::classify_text(text, MemoryKind::Semantic).statement
    }

    #[test]
    fn reads_the_seven_statement_types() {
        assert_eq!(st("Acme's renewal date is 1 March 2027."), Statement::Fact);
        assert_eq!(st("The user adopted a cat named Miso last week."), Statement::Event);
        assert_eq!(st("Actually, the user moved to Porto."), Statement::Correction);
        assert_eq!(st("The user no longer works at Initech."), Statement::Correction);
        assert_eq!(st("The user now has four bikes."), Statement::Correction);
        assert_eq!(st("The user plans to visit Japan in May."), Statement::Plan);
        assert_eq!(st("We are going to migrate to Postgres 17 next quarter."), Statement::Plan);
        assert_eq!(st("The customer might switch vendors."), Statement::Speculation);
        assert_eq!(st("I think she probably moved to Berlin."), Statement::Speculation);
        assert_eq!(st("The user prefers window seats."), Statement::Preference);
        assert_eq!(st("Always run cargo fmt before committing."), Statement::Instruction);
        assert_eq!(RuleClassifier::classify_text("Run the tests first.", MemoryKind::Procedural).statement, Statement::Instruction);
    }

    #[test]
    fn hedged_corrections_are_speculation() {
        assert_eq!(st("Bob might have moved to Lisbon."), Statement::Speculation);
    }

    #[test]
    fn routes_by_data_type() {
        assert_eq!(route(&en(), MemoryKind::Episodic, "user: hi", false, false), Route::Narrative);
        assert_eq!(route(&en(), MemoryKind::Semantic, "order A-1001 shipped", true, false), Route::Structured);
        assert_eq!(route(&en(), MemoryKind::Semantic, "fn main() {\n    println!(\"hi\");\n}", false, false), Route::Code);
        assert_eq!(route(&en(), MemoryKind::Semantic, "Priya is the champion for the Acme account.", false, false), Route::Relationship);
        assert_eq!(route(&en(), MemoryKind::Semantic, "Acme renews on 1 March.", false, false), Route::Fact);
    }

    #[test]
    fn json_content_is_a_structured_record() {
        let (s, text) = structured_from_content(r#"{"record_type": "order", "order_id": "A-1001", "status": "shipped"}"#).unwrap();
        assert_eq!(s.record_type, "order");
        assert_eq!(s.attrs["order_id"], "A-1001");
        assert_eq!(text, "order: order_id=A-1001, status=shipped");
        assert!(structured_from_content(r#"{"order_id": "A-1001"}"#).is_none());
        assert!(structured_from_content("not json").is_none());
    }

    #[test]
    fn corrections_need_a_shared_word() {
        assert!(shares_content_word("The user lives in Lisbon.", "The user now lives in Porto."));
        assert!(shares_content_word("The user has three bikes.", "The user now has four bikes."));
        assert!(!shares_content_word("The user likes jazz.", "The user now works at Globex."));
        // Letters outside ASCII: no cut inside a letter (this panicked), and stems still match.
        assert!(shares_content_word("Dana lives in Kraków.", "Correction: Dana lives in Kraków's old town now."));
        assert!(shares_content_word("Krakówie", "Krakówku"));
        assert!(!shares_content_word("Krakówie", "Krajobraz"));
        assert!(!shares_content_word("Jo likes Malmö.", "Jo now works at Škoda."));
    }

    #[test]
    fn a_loose_correction_must_be_about_the_same_person() {
        let english = Languages::english();
        let v = english.values();
        assert!(v.same_topic("My home is in Tallinn.", "Actually I moved, I live in Dublin now, not Tallinn."));
        assert!(!v.same_topic("My sister lives in Tallinn.", "Actually I moved, I live in Dublin now, not Tallinn."));
        // Another name in the old record: not the same person. The same name: the same.
        assert!(!v.same_topic("Morgan lives in Tallinn.", "Actually, Taylor lives in Dublin, not Tallinn."));
        assert!(v.same_topic("Morgan lives in Tallinn.", "Actually, Morgan lives in Dublin, not Tallinn."));
        assert!(!v.same_topic("Morgan lives in Tallinn.", "Actually I moved, I live in Dublin now, not Tallinn."));
        // A record that leads with no name is about the speaker: the old value need not be repeated.
        assert!(v.same_topic("I live in Lisbon.", "The move is done: I live in Porto now."));
        // (The engine takes a leading marker off first: `Languages::without_leading_marker`.)
        assert!(v.same_topic("Dana Novak habite à Porto.", "Dana Novak wohnt jetzt in Berlin."));
        assert_eq!(english.without_leading_marker("Correction: my hobby is pottery."), "my hobby is pottery.");
        assert_eq!(english.without_leading_marker("Morgan lives in Tallinn."), "Morgan lives in Tallinn.");
        // A function word that starts a sentence is not a name.
        assert!(v.same_topic("Our dog's name is Olive.", "Correction: the dog is called Pixel, not Olive."));
        assert!(v.same_topic("The office is on the third floor.", "Actually the office is on the fourth floor now."));
        // Names are compared whole, and a name the correction leads with must be in the old record.
        assert!(!v.same_topic("Alice lives in Tallinn.", "Actually, Alicia lives in Dublin, not Tallinn."));
        assert!(!v.same_topic("I live in Tallinn.", "Actually, Taylor lives in Dublin, not Tallinn."));
        assert!(v.same_topic("I live in Tallinn.", "Actually I moved, I live in Dublin now, not Tallinn."));
        // Nor is a marker that opens the old record, or an ordinary noun the correction repeats.
        assert!(v.same_topic("Correction: my hobby is pottery, not woodworking.", "I no longer do pottery; my hobby is beekeeping now."));
        assert!(v.same_topic("Tests run with pytest.", "Correction: the test runner is unittest, not pytest."));
    }

    #[test]
    fn value_updates_restate_with_a_changed_quantity() {
        // From the LongMemEval knowledge-update sample.
        assert!(value_update("The user currently owns three bikes in total.", "The user owns four bikes in total.", 0.6));
        assert!(value_update("The user recently set a personal best time of 27:12 in a charity 5K run.", "The user's personal best time for a 5K run is 25:50.", 0.6));
        assert!(value_update("The user got pre-approved for $350,000 from Wells Fargo.", "The user was pre-approved for $400,000 from Wells Fargo.", 0.6));
        assert!(value_update("The user practices yoga twice a week.", "The user attends yoga classes three times a week.", 0.6));
        assert!(value_update(
            "The user spent around 5-6 hours working on their abstract ocean sculpture as of June 11, 2023.",
            "The user has been working on an abstract ocean sculpture for 10-12 hours as of 2023-06-17.",
            0.9
        ));
        // Not updates: no quantity changed, only a date, a different thing, or an added number.
        assert!(!value_update("The user is training for a charity 5K run.", "The user's personal best time for a 5K run is 25:50.", 0.6));
        assert!(!value_update("The user went to the gym on 2023-05-01.", "The user went to the gym on 2023-06-01.", 0.6));
        assert!(!value_update("The user bought 2 new plants.", "The user bought 3 succulents.", 0.6));
        assert!(!value_update("The user owns a road bike.", "The user has put 2,000 miles on their road bike.", 0.6));
        // Seen in the sample: the same value in words and digits, another person, a decade.
        assert!(!value_update("The user has been taking dance classes for about 3 months.", "The user has been taking cooking classes for about three months.", 0.6));
        assert!(!value_update("The user's sister is 35 years old.", "The user is 32 years old.", 0.6));
        assert!(!value_update("The user owns a Leica IIIa camera with a 50mm f/2 lens.", "The user owns a 1940s-era Leica IIIa camera.", 0.6));
        // Identifiers are not values: different invoices, orders, customers.
        assert!(!value_update("Customer kqzpfa prefers email for invoice 1000", "Customer wbtnoe prefers email for invoice 1004", 0.6));
        assert!(!value_update("Order A-1001 shipped on Monday.", "Order A-1002 shipped on Monday.", 0.6));
    }

    /// A chat model with a fixed answer that counts its calls.
    struct Fixed(&'static str, &'static str, std::sync::atomic::AtomicU32);

    #[async_trait]
    impl ChatModel for Fixed {
        fn id(&self) -> String {
            self.0.into()
        }
        async fn chat(&self, _system: &str, _user: &str) -> anyhow::Result<(String, LlmUsage)> {
            self.2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.1.is_empty() {
                anyhow::bail!("model down");
            }
            Ok((self.1.to_string(), LlmUsage::default()))
        }
    }

    fn fixed(id: &'static str, answer: &'static str) -> Arc<Fixed> {
        Arc::new(Fixed(id, answer, Default::default()))
    }

    fn calls(m: &Fixed) -> u32 {
        m.2.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test]
    async fn tiers_escalate_only_when_unsure_and_within_the_cap() {
        let lang = Languages::english().detect("x", None);
        let cfg = crate::config::IntakeConfig::default();
        let (small, large) = (fixed("small", r#"{"statement": "event", "confidence": 0.4}"#), fixed("large", r#"{"statement": "correction", "confidence": 0.9}"#));
        let t = TieredClassifier::new(&cfg, Some(small.clone()), Some(large.clone()));
        // A marker: the rules are sure, no model is asked.
        let c = t.classify_for("a", "The user prefers window seats.", MemoryKind::Semantic, &lang).await.unwrap();
        assert_eq!((c.statement, calls(&small), calls(&large)), (Statement::Preference, 0, 0));
        // What the rules hold stays held, and no model is asked about it.
        let c = t.classify_for("a", "The user plans to visit Japan in May.", MemoryKind::Semantic, &lang).await.unwrap();
        assert_eq!((c.statement, calls(&small)), (Statement::Plan, 0));
        // No marker: the small model is asked; it is unsure, but the tenant's share (30% of
        // three writes) has no room for the large model yet.
        let c = t.classify_for("a", "Dana is a nurse at the city hospital.", MemoryKind::Semantic, &lang).await.unwrap();
        assert_eq!((c.statement, calls(&small), calls(&large)), (Statement::Event, 1, 0));
        assert!(c.reason.contains("capped"));
        // The fourth write has room (1 of 4 is within 30%).
        let c = t.classify_for("a", "Dana is a nurse at the city hospital.", MemoryKind::Semantic, &lang).await.unwrap();
        assert_eq!((c.statement, calls(&large)), (Statement::Correction, 1));
        // The next one does not (2 of 5), and another tenant has its own count.
        t.classify_for("a", "Dana is a nurse at the city hospital.", MemoryKind::Semantic, &lang).await.unwrap();
        assert_eq!(calls(&large), 1);
        let u = t.usage("a");
        assert_eq!((u.writes, u.small, u.large, u.capped), (5, 3, 1, 2));
        assert_eq!(t.usage("b"), TierUse::default());
        assert!(u.large as f32 <= cfg.large_max_share * u.writes as f32);
    }

    #[tokio::test]
    async fn a_failing_tier_leaves_the_one_below_in_charge_and_the_daily_cap_holds() {
        let lang = Languages::english().detect("x", None);
        let mut cfg = crate::config::IntakeConfig { large_max_share: 1.0, large_max_per_day: 1, ..Default::default() };
        let (down, large) = (fixed("small", ""), fixed("large", r#"{"statement": "event", "confidence": 0.9}"#));
        let t = TieredClassifier::new(&cfg, Some(down.clone()), Some(large.clone()));
        let c = t.classify_for("a", "Dana is a nurse at the city hospital.", MemoryKind::Semantic, &lang).await.unwrap();
        assert_eq!((c.statement, c.reason.as_str(), calls(&down), calls(&large)), (Statement::Fact, "rules: no marker", 1, 0));
        // A sure small model answers alone.
        let sure = fixed("small", r#"{"statement": "event", "confidence": 0.9}"#);
        let t = TieredClassifier::new(&cfg, Some(sure), Some(large.clone()));
        assert_eq!(t.classify_for("a", "Dana is a nurse at the city hospital.", MemoryKind::Semantic, &lang).await.unwrap().reason, "llm:small");
        assert_eq!(calls(&large), 0);
        // One large read a day.
        cfg.large_below = 1.0;
        let unsure = fixed("small", r#"{"statement": "fact", "confidence": 0.3}"#);
        let t = TieredClassifier::new(&cfg, Some(unsure), Some(large.clone()));
        for _ in 0..3 {
            t.classify_for("a", "Dana is a nurse at the city hospital.", MemoryKind::Semantic, &lang).await.unwrap();
        }
        assert_eq!((calls(&large), t.usage("a").capped), (1, 2));
        // The small model holds, unsure; the large one calls it a fact: the hold stands.
        let holds = fixed("small", r#"{"statement": "plan", "confidence": 0.4}"#);
        let t = TieredClassifier::new(&cfg, Some(holds), Some(fixed("large", r#"{"statement": "fact", "confidence": 0.99}"#)));
        let c = t.classify_for("b", "Dana is a nurse at the city hospital.", MemoryKind::Semantic, &lang).await.unwrap();
        assert_eq!(c.statement, Statement::Plan);
        assert!(c.reason.contains("held"), "{}", c.reason);
        // The other way round, the large model's hold is taken.
        let passes = fixed("small", r#"{"statement": "fact", "confidence": 0.4}"#);
        let t = TieredClassifier::new(&cfg, Some(passes), Some(fixed("large", r#"{"statement": "speculation", "confidence": 0.9}"#)));
        assert_eq!(t.classify_for("c", "Dana is a nurse at the city hospital.", MemoryKind::Semantic, &lang).await.unwrap().statement, Statement::Speculation);
        // A guess of the small model does not become a plan, which an event could confirm.
        let guesses = fixed("small", r#"{"statement": "speculation", "confidence": 0.4}"#);
        let t = TieredClassifier::new(&cfg, Some(guesses), Some(fixed("large", r#"{"statement": "plan", "confidence": 0.9}"#)));
        assert_eq!(t.classify_for("d", "Dana is a nurse at the city hospital.", MemoryKind::Semantic, &lang).await.unwrap().statement, Statement::Speculation);
    }

    #[test]
    fn chat_answers_parse() {
        assert_eq!(ChatClassifier::parse("```json\n{\"statement\": \"Plan\", \"confidence\": 0.9}\n```"), Some((Statement::Plan, 0.9)));
        assert_eq!(ChatClassifier::parse("{\"statement\": \"nonsense\"}"), None);
    }
}
