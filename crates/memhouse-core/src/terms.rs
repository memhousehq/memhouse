// SPDX-License-Identifier: Apache-2.0
//! Taxonomic memory in use (MEM-03): the organisation's own terms, found by name.
//!
//! A `taxonomic` record defines a term. The write pipeline works out the names it is known by
//! ([`names`]) and keeps them in the record's metadata ([`KEY`]), in the form a text is compared in. A question,
//! or a session to extract from, is brought to the same form once ([`haystack`]); a term matches
//! when one of its names occurs in it as whole words. No model and no similarity is involved, so
//! a term is matched for what it is called, never for what it resembles.
//!
//! Only committed terms are matched, and only an administrator commits one.

use crate::lang::{Pack, ValueRules};
use crate::types::{Hit, Memory, MemoryStatus, RetrievalMode, Scope, SearchQuery, Structured};
use std::collections::HashSet;

/// The metadata key a term's names are kept under. The server's: what a writer puts there is
/// replaced. The versions before this one kept whatever a writer sent, so the key is a name no
/// one had a use for.
pub const KEY: &str = "memhouse_term_names_v16";
/// Terms a recall places ahead of its ranked memories, at most.
pub const RECALL_MAX: usize = 3;
/// Matching terms read per subject, before the best named are chosen.
pub const READ_MAX: usize = 50;
/// Terms offered to one extraction, at most.
pub const EXTRACT_MAX: usize = 20;
/// Matching terms read per subject for an extraction, at first: more are read while those with
/// a label or a scope, which are left out, take the places of others.
pub(crate) const EXTRACT_READ: usize = 200;
/// No more than this are read, however many are left out: the extraction does not wait for them.
pub(crate) const EXTRACT_READ_MAX: usize = 3200;
/// Names of one term, at most.
const NAMES_MAX: usize = 20;
/// A longer "name" is a sentence, not a term.
const NAME_WORDS: usize = 8;
const NAME_CHARS: usize = 100;

/// Places a recall of `k` gives to matching terms: never all of them.
pub fn places(k: usize) -> usize {
    if k < 2 {
        0
    } else {
        (k / 4).clamp(1, RECALL_MAX)
    }
}

/// Scripts written without spaces between words: each character is compared on its own.
fn unspaced(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2ffff}')
}

/// What ends a clause, wherever it stands in a word. A period does too, but for an abbreviation.
const STOPS: [char; 11] = ['!', '?', ';', '¡', '¿', '。', '！', '？', '；', '．', '…'];

/// The words of a text without the punctuation around them ("(ARR)," is `ARR`). What belongs to
/// a name stays: `R&D`, `on-call`, `C++`, `C#`, `.NET`. An empty word marks the end of a clause;
/// the period of an abbreviation ("U.S.", "e.g.", an initial) does not end one.
fn words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut push = |w: &str| {
        let ends = w.trim_end_matches(|c: char| !c.is_alphanumeric()).len();
        let letters = |p: &str| (1..=2).contains(&p.chars().count()) && p.chars().all(char::is_alphabetic);
        let short = w[..ends].trim_start_matches(|c: char| !c.is_alphanumeric());
        let dotted = short.split('.').all(letters) && (short.contains('.') || short.chars().count() == 1);
        let stop = w[ends..].contains(STOPS) || (w[ends..].contains('.') && !dotted);
        let mut t = w.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '+' && c != '#');
        let bare = t.trim_start_matches(|c: char| !c.is_alphanumeric());
        // ".NET", but not the "..." before a word.
        let lead = &t[..t.len() - bare.len()];
        t = if lead.ends_with('.') && !lead.ends_with("..") { &t[t.len() - bare.len() - 1..] } else { bare };
        // Marks before the word end what came before it ("enterprise !account").
        let before = &w[..w.len() - w.trim_start_matches(|c: char| !c.is_alphanumeric()).len()];
        if before.contains(STOPS) || before.contains("..") {
            out.push(String::new());
        }
        // "ARR's" names ARR.
        let t = t.strip_suffix("'s").or_else(|| t.strip_suffix("’s")).unwrap_or(t);
        if t.chars().any(char::is_alphanumeric) {
            out.push(t.to_string());
        }
        if stop {
            out.push(String::new());
        }
    };
    for w in text.split_whitespace() {
        let mut from = 0;
        for (i, c) in w.char_indices() {
            if unspaced(c) {
                push(&w[from..i]);
                push(&w[i..i + c.len_utf8()]);
                from = i + c.len_utf8();
            }
        }
        push(&w[from..]);
    }
    out
}

/// A text in the form names are looked for in: its words between single spaces, in lower case
/// and as written, each also with compounds taken apart ("ARR-based" holds `arr`). A name
/// occurs in the text when `" name "` occurs in this. Empty for a text without words.
pub fn haystack(text: &str) -> String {
    let whole = words(text);
    if whole.iter().all(String::is_empty) {
        return String::new();
    }
    let parts: Vec<String> = whole
        .iter()
        .flat_map(|w| match w.is_empty() {
            true => vec![String::new()],
            // A period or the like within a word joins no two of its parts ("fell.The").
            false => w
                .split(|c| c == '.' || STOPS.contains(&c))
                .enumerate()
                .flat_map(|(i, s)| {
                    let parts = s.split(|c: char| !c.is_alphanumeric()).filter(|p| !p.is_empty()).map(String::from);
                    (i > 0).then(String::new).into_iter().chain(parts)
                })
                .collect(),
        })
        .collect();
    let line = |ws: &[String]| {
        let mut s = String::from(" ");
        for w in ws {
            s.push_str(if w.is_empty() { "\n" } else { w });
            s.push(' ');
        }
        s
    };
    let mut lines = vec![line(&whole)];
    if parts != whole {
        lines.push(line(&parts));
    }
    let lower: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    lines.extend(lower);
    lines.dedup();
    lines.join("\n")
}

/// One name in the compared form, or nothing when it cannot name a term: a sentence, a single
/// letter, or an everyday word. An abbreviation spelled like an everyday word ("IT", "US") keeps
/// its capitals, and is matched only where the text has them too.
fn name(text: &str, rules: &ValueRules) -> Option<String> {
    let ws: Vec<String> = words(text).into_iter().filter(|w| !w.is_empty()).collect();
    let cased = ws.join(" ");
    let chars = cased.chars().count();
    let short = chars < 2 && !cased.chars().any(unspaced);
    if ws.is_empty() || ws.len() > NAME_WORDS && !cased.chars().any(unspaced) || chars > NAME_CHARS || short {
        return None;
    }
    let lower = cased.to_lowercase();
    let everyday = |w: &str| rules.function.contains(w) || rules.stop.contains(w) || rules.value_stop.contains(w);
    if ws.len() == 1 && everyday(&lower) {
        return (cased.chars().filter(|c| c.is_uppercase()).count() >= 2).then_some(cased);
    }
    Some(lower)
}

/// The names in a phrase: the phrase without its article, and what it gives in parentheses
/// ("Annual recurring revenue (ARR)").
fn phrase_names(phrase: &str, pack: &Pack, rules: &ValueRules, out: &mut Vec<String>) {
    let (mut outside, mut inside) = (String::new(), vec![]);
    let mut rest = phrase;
    while let Some((before, after)) = rest.split_once('(') {
        outside.push_str(before);
        let (within, tail) = after.split_once(')').unwrap_or((after, ""));
        inside.push(within);
        rest = tail;
    }
    outside.push_str(rest);
    let outside = outside.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '.');
    let bare = pack.query.article.as_ref().map(|re| re.replace(outside, "")).filter(|b| !b.trim().is_empty());
    let outside = bare.as_deref().unwrap_or(outside);
    for n in std::iter::once(outside).chain(inside).filter_map(|p| name(p, rules)) {
        if !out.contains(&n) && out.len() < NAMES_MAX {
            out.push(n);
        }
    }
}

/// The names a term is known by. A structured record gives them as `term` and `aliases` (a list
/// or one string); a text gives what it defines: what stands before "means", "is" and the like
/// in its language, or before a colon, an equals sign or a dash.
pub fn names(content: &str, structured: Option<&Structured>, pack: &Pack, rules: &ValueRules) -> Vec<String> {
    let mut out = vec![];
    if let Some(term) = structured.and_then(|s| s.attrs.get("term")).and_then(|t| t.as_str()) {
        phrase_names(term, pack, rules, &mut out);
        match structured.and_then(|s| s.attrs.get("aliases")) {
            Some(serde_json::Value::String(a)) => phrase_names(a, pack, rules, &mut out),
            Some(serde_json::Value::Array(l)) => l.iter().filter_map(|a| a.as_str()).for_each(|a| phrase_names(a, pack, rules, &mut out)),
            _ => {}
        }
        return out;
    }
    if structured.is_some() {
        return out;
    }
    // The first of the two ways to define that the text uses.
    let worded = pack.defines.as_ref().and_then(|re| re.find(content)).map(|m| m.start());
    let marked = content.char_indices().find_map(|(i, c)| {
        let spaced = |s: &str| s.starts_with(char::is_whitespace);
        let after = &content[i + c.len_utf8()..];
        match c {
            ':' => spaced(after),
            '=' | '–' | '—' | '-' => spaced(after) && content[..i].ends_with(char::is_whitespace),
            _ => false,
        }
        .then_some(i)
    });
    if let Some(at) = worded.into_iter().chain(marked).min() {
        phrase_names(&content[..at], pack, rules, &mut out);
    }
    out
}

/// The longest name of a term that occurs in a prepared text (`haystack`).
pub(crate) fn named<'a>(m: &'a Memory, haystack: &str) -> Option<&'a str> {
    let names = m.metadata.get(KEY)?.as_array()?;
    names.iter().filter_map(|n| n.as_str()).filter(|n| haystack.contains(&format!(" {n} "))).max_by_key(|n| n.len())
}

/// The probe for the terms that a prepared text names, where `q` searches: its subject, and what
/// its reader may read there.
pub(crate) fn probe(q: &SearchQuery, haystack: &str) -> SearchQuery {
    SearchQuery {
        text: haystack.to_string(),
        embedding: None,
        windows: vec![],
        limit: READ_MAX,
        // A term nobody approved is not in use, whatever else the reader asks to see.
        include_candidates: false,
        with_vectors: false,
        terms: true,
        ..q.clone()
    }
}

/// The probe for the terms a session to extract from names in one subject, whoever may read them.
pub(crate) fn probe_of(tenant: &str, subject: &str, haystack: &str, limit: usize) -> SearchQuery {
    SearchQuery {
        tenant: tenant.to_string(),
        subject: subject.to_string(),
        text: haystack.to_string(),
        embedding: None,
        kinds: None,
        tags: None,
        denied_labels: vec![],
        as_of: None,
        valid_at: chrono::Utc::now(),
        mode: RetrievalMode::Keyword,
        per_retriever: limit,
        limit,
        rrf_k: 60.0,
        keyword_weight: 1.0,
        vector_weight: 1.0,
        windows: vec![],
        scope: Scope::default(),
        include_candidates: false,
        shared_agents: vec![],
        with_vectors: false,
        include_stale: false,
        terms: true,
        current_only: false,
    }
}

/// The matching terms of several subjects as one list: the longest name first ("enterprise
/// account" before "account"), then in the order given, which has the recall's own subject
/// first. Each list says whether it is the organisation's, and so does each of its hits.
pub(crate) fn best(lists: Vec<(bool, Vec<Hit>)>, haystack: &str, limit: usize) -> Vec<Hit> {
    let mut seen = HashSet::new();
    let mut all: Vec<(usize, Hit)> = vec![];
    for (org, list) in lists {
        // Of the organisation's knowledge a recall shows what is in use, also for a time in the past.
        for mut h in list.into_iter().filter(|h| !org || h.memory.status == MemoryStatus::Committed) {
            if let Some(len) = named(&h.memory, haystack).map(str::len).filter(|_| seen.insert(h.memory.id)) {
                h.org = org;
                all.push((len, h));
            }
        }
    }
    all.sort_by_key(|(len, _)| std::cmp::Reverse(*len));
    all.into_iter().take(limit).map(|(_, h)| h).collect()
}

/// A name without the spaces the compared form has between the characters of a script without them.
fn written(name: &str) -> String {
    let mut out = String::new();
    for w in name.split(' ') {
        if out.chars().last().is_some_and(|c| !unspaced(c)) || w.chars().next().is_some_and(|c| !unspaced(c)) && !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

/// What an extraction prompt says of the terms, or nothing when no term applies: a prompt without
/// one is byte for byte what it was, so what was extracted before stays cached.
pub(crate) fn glossary(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!(
        "\n\nThe organisation's own terms that occur in the conversation. In a fact, keep each as the conversation writes it; do not explain, translate or replace it: {}.",
        names.iter().map(|n| written(n)).collect::<Vec<_>>().join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::Languages;
    use serde_json::json;

    fn of(content: &str) -> Vec<String> {
        let l = Languages::english();
        names(content, None, l.default_pack(), l.values())
    }

    fn structured(attrs: serde_json::Value) -> Vec<String> {
        let l = Languages::english();
        names("", Some(&Structured { record_type: "term".into(), attrs }), l.default_pack(), l.values())
    }

    fn found(name: &str, text: &str) -> bool {
        haystack(text).contains(&format!(" {name} "))
    }

    #[test]
    fn a_definition_names_its_term() {
        assert_eq!(of("ARR means annual recurring revenue."), ["arr"]);
        assert_eq!(of("Annual recurring revenue (ARR) is the yearly value of subscriptions."), ["annual recurring revenue", "arr"]);
        assert_eq!(of("An enterprise account is one with more than 500 seats: ask sales."), ["enterprise account"]);
        assert_eq!(of("\"Red desk\" stands for the escalation team."), ["red desk"]);
        assert_eq!(of("Release days: Friday."), ["release days"]);
        assert_eq!(of("R&D = research and development"), ["r&d"]);
        assert_eq!(of("P1 — an outage for every customer"), ["p1"]);
        assert_eq!(of("on-call - whoever holds the pager"), ["on-call"]);
        assert_eq!(of(".NET means the platform team"), [".net"]);
        // No definition, a sentence before the mark, or an everyday word: no name.
        for text in ["Friday releases", "We tell every customer who asks about this one day that: no", "This is a rule.", "It means nothing."] {
            assert!(of(text).is_empty(), "{text}: {:?}", of(text));
        }
        // An abbreviation spelled like an everyday word keeps its capitals.
        assert_eq!(of("IT means the internal tools team."), ["IT"]);
    }

    #[test]
    fn a_structured_term_gives_its_names() {
        assert_eq!(
            structured(json!({ "term": "Net revenue retention", "aliases": ["NRR", "net retention", 5], "meaning": "x" })),
            ["net revenue retention", "nrr", "net retention"]
        );
        assert_eq!(structured(json!({ "term": "Churn", "aliases": "Attrition" })), ["churn", "attrition"]);
        assert!(structured(json!({ "code": "A-1" })).is_empty());
        assert_eq!(structured(json!({ "term": "T", "aliases": (0..50).map(|i| format!("alias {i}")).collect::<Vec<_>>() })).len(), NAMES_MAX);
    }

    #[test]
    fn a_name_is_found_as_whole_words_only() {
        for text in ["What is our ARR?", "arr", "ARR's trend", "(ARR), please", "is it ARR-based", "how “ARR” is counted"] {
            assert!(found("arr", text), "{text}");
        }
        for text in ["the arrival", "barre", "a r r", ""] {
            assert!(!found("arr", text), "{text}");
        }
        assert!(found("enterprise account", "Does the enterprise  account\nget a manager?"));
        assert!(!found("enterprise account", "Is it for the enterprise? Account 5 says so."));
        assert!(!found("enterprise account", "enterprise accounting"));
        // A period ends a sentence, not an abbreviation.
        for text in [
            "It is for the enterprise. Account 5 says so.",
            "Sold to an enterprise… account 5",
            "(the enterprise.) Account",
            "enterprise!Account",
            "enterprise.Account",
            "enterprise;account",
            "enterprise！Account",
            "enterprise？account",
            "enterprise；account",
            "enterprise。account",
            "enterprise ！Account",
            "enterprise ;account",
            "enterprise ...account",
            "enterprise (?) account",
        ] {
            assert!(!found("enterprise account", text), "{text}");
        }
        assert!(found("u.s market", "the U.S. market grew") && found("john f kennedy", "John F. Kennedy") && found(".net shop", "It is over. .NET shop"));
        assert!(found("r&d", "Who runs R&D?") && found("on-call", "the on-call rota") && found("c++", "is it C++?") && found(".net", "a .NET shop"));
        // As written, for a name that keeps its capitals.
        assert!(found("IT", "Ask IT for a laptop") && !found("IT", "is it done"));
        // Written without spaces.
        let l = Languages::english();
        assert_eq!(name("年間収益", l.values()).unwrap(), "年 間 収 益");
        assert!(found("年 間 収 益", "今年の年間収益は？"));
        // A prompt has it as it is written, and says nothing when no term is named.
        assert!(glossary(&["quokka score".into(), "年 間 収 益".into(), "red 机".into()]).ends_with(": quokka score; 年間収益; red 机."));
        assert_eq!(glossary(&[]), "");
    }

    #[test]
    fn an_article_joined_to_the_name_is_not_part_of_it() {
        for (code, text, want) in [
            ("fr", "L'ARR signifie revenu annuel récurrent.", "arr"),
            ("fr", "l’équipe rouge désigne le support.", "équipe rouge"),
            ("fr", "Le churn est la perte de clients.", "churn"),
            ("it", "L'ARR significa ricavi ricorrenti annuali.", "arr"),
            ("it", "Un’azienda grande è una con 500 posti.", "azienda grande"),
            ("mt", "L-ARR tfisser dħul rikorrenti annwali.", "arr"),
            ("mt", "Ix-xahar magħluq huwa Lulju.", "xahar magħluq"),
        ] {
            let l = Languages::load(&crate::config::LanguageConfig { enabled: vec![code.into()], ..Default::default() }).unwrap();
            assert_eq!(names(text, None, l.default_pack(), l.values()), [want], "{code}: {text}");
        }
    }

    #[test]
    fn a_definition_typed_without_accents_still_defines() {
        for (code, text) in [
            ("el", "ARR σημαινει ετησια εσοδα."),
            ("el", "ARR ΣΗΜΑΙΝΕΙ ΕΤΗΣΙΑ ΕΣΟΔΑ."),
            ("el", "ARR ειναι τα ετησια εσοδα."),
            ("ro", "ARR inseamna venituri anuale."),
            ("ro", "ARR înseamna venituri anuale."),
            ("ro", "ARR se refera la venituri anuale."),
        ] {
            let l = Languages::load(&crate::config::LanguageConfig { enabled: vec![code.into()], ..Default::default() }).unwrap();
            assert_eq!(names(text, None, l.default_pack(), l.values()), ["arr"], "{code}: {text}");
        }
    }

    #[test]
    fn every_language_can_define_a_term() {
        for (code, text) in [
            ("bg", "ГПП означава годишен повтарящ се приход."),
            ("cs", "ARR znamená roční opakované příjmy."),
            ("da", "ARR betyder årlig tilbagevendende omsætning."),
            ("de", "ARR bedeutet jährlich wiederkehrender Umsatz."),
            ("el", "ARR σημαίνει ετήσια επαναλαμβανόμενα έσοδα."),
            ("en", "ARR means annual recurring revenue."),
            ("es", "ARR significa ingresos recurrentes anuales."),
            ("et", "ARR tähendab aastast korduvat tulu."),
            ("fi", "ARR tarkoittaa vuosittaista toistuvaa liikevaihtoa."),
            ("fr", "ARR signifie revenu annuel récurrent."),
            ("ga", "ARR: ioncam athfhillteach bliantúil."),
            ("hr", "ARR znači godišnji ponavljajući prihod."),
            ("hu", "ARR azt jelenti, hogy éves ismétlődő bevétel."),
            ("it", "ARR significa ricavi ricorrenti annuali."),
            ("lt", "ARR reiškia metines pasikartojančias pajamas."),
            ("lv", "ARR nozīmē gada atkārtotos ieņēmumus."),
            ("mt", "ARR tfisser dħul rikorrenti annwali."),
            ("nl", "ARR betekent jaarlijks terugkerende omzet."),
            ("pl", "ARR oznacza roczny powtarzalny przychód."),
            ("pt", "ARR significa receita recorrente anual."),
            ("ro", "ARR înseamnă venituri anuale recurente."),
            ("sk", "ARR znamená ročné opakované príjmy."),
            ("sl", "ARR pomeni letni ponavljajoči se prihodek."),
            ("sv", "ARR betyder årliga återkommande intäkter."),
        ] {
            let l = Languages::load(&crate::config::LanguageConfig { enabled: vec![code.into()], ..Default::default() }).unwrap();
            let got = names(text, None, l.default_pack(), l.values());
            // Irish puts the verb first: a term is defined there with a colon or a dash.
            let want = if code == "bg" { "гпп" } else { "arr" };
            assert_eq!(got, [want], "{code}: {text}");
        }
    }
}
