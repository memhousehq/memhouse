// SPDX-License-Identifier: Apache-2.0
//! `--second-look`: an answer that says the information is not enough is not final. The model is
//! given the same memories, its own reply and one request to check it. Every such answer is
//! checked, right or wrong: nothing here knows whether the question can be answered.
//!
//! `--first-answers <run directory>` takes the first answers of an earlier run of the same
//! questions, so that two runs differ in the second look alone: chance in the first answers,
//! which is larger than most effects, stays out of the comparison.

use crate::runner::{ItemResult, QaResult};
use anyhow::Context as _;
use std::collections::HashMap;

/// On trial: moves to the product's answer instructions if it proves itself. It holds no example
/// taken from a benchmark question.
pub const REQUEST: &str = "You replied that the information is not enough. Check that reply once more against the memories above before it is final:
1. Name what you said is missing.
2. Find the one to three memories that come closest to it, and quote each with its date.
3. Decide whether one of them is the thing asked about in other words, or gives it by a calculation, or gives it approximately. A date that is only approximate is enough to put events in order or to count in weeks or months: say \"about\". An item that fits the question but is described in other words counts.
4. If so, answer the question. If the closest memories are about something else (another person, place, thing or event), keep your reply: a question can ask about something that never came up.
End with a line \"Answer: <final answer>\".";

/// Whether a reply says that the memories do not hold the answer: its last "Answer:" line, or the
/// whole reply when it has none.
pub fn says_not_enough(reply: &str) -> bool {
    let end = reply.to_lowercase().replace('’', "'");
    let end = end.rfind("answer:").map_or(end.as_str(), |i| &end[i..]);
    [
        "not enough",
        "don't know",
        "do not know",
        "insufficient",
        "cannot be determined",
        "can't be determined",
        "cannot determine",
        "can't determine",
        "not provided",
        "isn't enough",
    ]
    .iter()
    .any(|p| end.contains(p))
}

/// The user message of the second look: the first one, the reply to it, and the request.
pub fn message(user: &str, reply: &str) -> String {
    format!("{user}\n\n---\nYour reply was:\n{}\n\n---\n{REQUEST}", reply.trim())
}

/// The answers of an earlier run by question id. One that already had a second look gives its
/// first answer no more, so such a run is refused.
pub fn first_answers(run: &std::path::Path) -> anyhow::Result<HashMap<String, QaResult>> {
    let path = run.join("items.jsonl");
    let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let mut out = HashMap::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let item: ItemResult = serde_json::from_str(line).with_context(|| format!("parse {}", path.display()))?;
        for q in item.questions {
            let Some(qa) = q.qa else { continue };
            anyhow::ensure!(qa.first_answer.is_none(), "{} already has second looks: give the run its first answers came from", run.display());
            out.insert(q.id, qa);
        }
    }
    anyhow::ensure!(!out.is_empty(), "{} has no answers", path.display());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_read_from_the_final_answer() {
        assert!(says_not_enough("The trip is not dated.\nAnswer: The information provided is not enough."));
        assert!(says_not_enough("**Answer:** I don’t know."));
        assert!(says_not_enough("I do not know."));
        assert!(!says_not_enough("At first this looked like not enough, but the receipt says it.\nAnswer: 3"));
        assert!(!says_not_enough("Answer: You had not brought enough paint."));
    }

    #[test]
    fn the_second_message_holds_the_first_one_and_the_reply() {
        let m = message("MEMORIES\nQuestion: q", "Answer: The information provided is not enough\n");
        assert!(
            m.starts_with("MEMORIES\nQuestion: q\n") && m.contains("Your reply was:\nAnswer: The information provided is not enough\n\n---\nYou replied") && m.ends_with(REQUEST)
        );
    }

    #[test]
    fn first_answers_come_from_the_items_of_a_run() {
        let dir = std::env::temp_dir().join(format!("memhouse-first-answers-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let item = |first: serde_json::Value| {
            let mut qa = serde_json::json!({ "answer": "Answer: 3", "judgement": "yes", "correct": true });
            if !first.is_null() {
                qa["first_answer"] = first;
            }
            serde_json::json!({ "conv_id": "c", "sessions": 1, "rounds": 1, "ingest_ms": 1.0, "questions": [
                { "id": "q1", "qtype": "t", "abstention": false, "metrics": {}, "recall_ms": 1.0, "top_sessions": [], "qa": qa }] })
        };
        std::fs::write(dir.join("items.jsonl"), format!("{}\n", item(serde_json::Value::Null))).unwrap();
        assert!(first_answers(&dir).unwrap()["q1"].correct);
        std::fs::write(dir.join("items.jsonl"), format!("{}\n", item("Answer: not enough".into()))).unwrap();
        assert!(first_answers(&dir).unwrap_err().to_string().contains("already has second looks"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(first_answers(&dir).is_err());
    }
}
