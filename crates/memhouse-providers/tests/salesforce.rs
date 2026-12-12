// SPDX-License-Identifier: Apache-2.0
//! The Salesforce connector against its mock account, without the sync engine: what a change
//! of the selected object types and a row that becomes visible late ask of the cursor.

use memhouse_core::provider::{Change, ContextProvider, ProviderError, Secret};
use memhouse_providers::http::{Api, ReqwestClient};
use memhouse_providers::salesforce::{Salesforce, MODSTAMP_LAG_MS};
use memhouse_providers::testing::MockAccount;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;

const TOKEN: &str = "salesforce-credential-77a1c0de42";

fn provider(account: &MockAccount, objects: &[&str]) -> Salesforce {
    let api = Api::bearer(Arc::new(ReqwestClient::new(10).unwrap()), &account.url, &Secret::new(TOKEN));
    Salesforce::new(api, &objects.iter().map(|o| o.to_string()).collect::<Vec<_>>()).unwrap()
}

/// Pull until the provider says it is done: the ids handed over, and the cursor at the end.
async fn drain(p: &Salesforce, from: Option<String>, limit: usize) -> Result<(Vec<String>, Option<String>), ProviderError> {
    let (mut ids, mut cursor) = (vec![], from);
    for _ in 0..200 {
        let page = p.pull(cursor.as_deref(), limit).await?;
        ids.extend(page.changes.iter().filter_map(|c| match c {
            Change::Upsert(i) => Some(i.object.id.clone()),
            Change::Delete(_) => None,
        }));
        cursor = Some(page.next_cursor);
        if page.done {
            return Ok((ids, cursor));
        }
    }
    panic!("200 pulls and the provider is not done: the cursor does not move ({cursor:?})");
}

fn set(ids: &[String]) -> BTreeSet<&str> {
    ids.iter().map(String::as_str).collect()
}

#[tokio::test]
async fn a_cursor_of_another_selection_starts_its_round_again_with_the_marks_kept() {
    let account = MockAccount::start(TOKEN).await;
    account.create_as("account", "001000000000000001", json!({ "Name": "Firm" }));
    account.create_as("contact", "003000000000000001", json!({ "FirstName": "Vera", "LastName": "Stahl" }));
    account.create_as("case", "500000000000000001", json!({ "Subject": "Refund", "Status": "New" }));
    let all = provider(&account, &[]);
    // Two pulls in: accounts and contacts are through, the cursor is at the cases.
    let one = all.pull(None, 10).await.unwrap();
    let two = all.pull(Some(&one.next_cursor), 10).await.unwrap();
    assert!(two.next_cursor.contains("\"step\":2"), "{}", two.next_cursor);
    // The same cursor read by a provider that pulls contacts only: with one query in its
    // round, a position of 2 names none.
    let contacts = provider(&account, &["contact"]);
    let (ids, cursor) = drain(&contacts, Some(two.next_cursor.clone()), 10).await.expect("the round starts again");
    assert_eq!(ids, ["003000000000000001"]);
    // And by one that pulls everything again: the round starts over, and reaches the cases.
    let (ids, _) = drain(&all, cursor, 10).await.unwrap();
    assert!(ids.iter().any(|id| id == "500000000000000001"), "{ids:?}");
    // A text that parses as a cursor but names nothing this provider reads is refused, not
    // taken for a start.
    assert!(matches!(all.pull(Some("{}"), 10).await, Err(ProviderError::Invalid(_))));
    // A cursor of its own selection that names no query is still refused.
    let foreign = two.next_cursor.replace("\"step\":2", "\"step\":9");
    assert!(matches!(all.pull(Some(&foreign), 10).await, Err(ProviderError::Invalid(_))));
}

#[tokio::test]
async fn a_row_that_becomes_visible_late_is_still_handed_over() {
    let account = MockAccount::start(TOKEN).await;
    account.create_as("account", "001000000000000001", json!({ "Name": "Slow" }));
    account.create_as("account", "001000000000000002", json!({ "Name": "Fast" }));
    // Stamped before `Fast`, in a transaction that has not committed when the query runs.
    account.index("account", "001000000000000001", false);
    let p = provider(&account, &["account"]);
    let (first, cursor) = drain(&p, None, 10).await.unwrap();
    assert_eq!(first, ["001000000000000002"]);
    account.index("account", "001000000000000001", true);
    let (second, cursor) = drain(&p, cursor, 10).await.unwrap();
    assert!(second.iter().any(|id| id == "001000000000000001"), "handed over once it is visible: {second:?}");
    // The mark does move on: once the newest row is far enough back, an old one is not read again.
    for _ in 0..(MODSTAMP_LAG_MS / 1000 + 1) {
        account.update("account", "001000000000000002", json!({ "Industry": "Retail" }));
    }
    let (_, cursor) = drain(&p, cursor, 10).await.unwrap();
    let (later, _) = drain(&p, cursor, 10).await.unwrap();
    assert_eq!(set(&later), set(&["001000000000000002".to_string()]), "only what lies within the margin is read again");
}

#[tokio::test]
async fn a_long_reading_keeps_its_mark_behind_the_moment_it_reached_recent_rows() {
    // The account's clock starts here, and each change moves it a second.
    const ACCOUNT_START_MS: i64 = 1_790_812_800_000;
    let account = MockAccount::start(TOKEN).await;
    let id = |n: usize| format!("001{n:015}");
    for n in 1..=5 {
        account.create_as("account", &id(n), json!({ "Name": format!("Firm {n}") }));
    }
    // Stamped first of all, in a transaction that has not committed yet.
    account.index("account", &id(1), false);
    let now = Arc::new(std::sync::atomic::AtomicI64::new(ACCOUNT_START_MS + 10_000));
    let clock = now.clone();
    let p = provider(&account, &["account"]).with_clock(move || clock.load(std::sync::atomic::Ordering::SeqCst));
    // The first page is read seconds after its rows were stamped.
    let one = p.pull(None, 2).await.unwrap();
    assert_eq!(one.changes.len(), 2);
    // Pulled again a moment later, the same page gives the same cursor.
    now.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(p.pull(None, 2).await.unwrap(), one);
    // The reading goes on for long (a rate limit, a large account), and rows keep changing.
    for _ in 0..70 {
        account.update("account", &id(5), json!({ "Industry": "Retail" }));
    }
    now.fetch_add(80_000, std::sync::atomic::Ordering::SeqCst);
    let (_, cursor) = drain(&p, Some(one.next_cursor), 2).await.unwrap();
    // The first row's transaction commits. Its stamp is a minute and more before the newest
    // row seen, but within the margin of the moment the reading first reached recent rows.
    account.index("account", &id(1), true);
    let (later, _) = drain(&p, cursor, 2).await.unwrap();
    assert!(later.contains(&id(1)), "handed over once it is visible: {later:?}");
}

#[tokio::test]
async fn an_answer_in_batches_is_read_to_its_end() {
    let account = MockAccount::start(TOKEN).await;
    let id = |n: usize| format!("001{n:015}");
    for n in 1..=5 {
        account.create_as("account", &id(n), json!({ "Name": format!("Firm {n}") }));
    }
    // Two rows an answer, whatever the query asks for.
    account.query_batch(2);
    let p = provider(&account, &["account"]);
    let one = p.pull(None, 10).await.unwrap();
    assert!(!one.done && one.changes.len() == 2, "fewer rows than asked for, and more to come: {one:?}");
    let (rest, _) = drain(&p, Some(one.next_cursor), 10).await.unwrap();
    assert_eq!(rest[..3], [id(3), id(4), id(5)], "the reading goes on after the batch, not back before it");
}

#[tokio::test]
async fn a_change_of_the_selection_keeps_the_margin_of_the_reading_it_interrupts() {
    const ACCOUNT_START_MS: i64 = 1_790_812_800_000;
    let account = MockAccount::start(TOKEN).await;
    let id = |n: usize| format!("001{n:015}");
    for n in 1..=4 {
        account.create_as("account", &id(n), json!({ "Name": format!("Firm {n}") }));
    }
    // Stamped first of all, in a transaction that has not committed yet.
    account.index("account", &id(1), false);
    let now = Arc::new(std::sync::atomic::AtomicI64::new(ACCOUNT_START_MS + 10_000));
    let clock = now.clone();
    let accounts = provider(&account, &["account"]).with_clock(move || clock.load(std::sync::atomic::Ordering::SeqCst));
    // The reading reaches recent rows on its first page and is not through.
    let one = accounts.pull(None, 2).await.unwrap();
    assert!(!one.done && one.next_cursor.contains("recent"), "{}", one.next_cursor);
    // Long after, with rows changed meanwhile, contacts are added to the selection.
    for _ in 0..70 {
        account.update("account", &id(4), json!({ "Industry": "Retail" }));
    }
    now.fetch_add(80_000, std::sync::atomic::Ordering::SeqCst);
    let clock = now.clone();
    let both = provider(&account, &["account", "contact"]).with_clock(move || clock.load(std::sync::atomic::Ordering::SeqCst));
    let (_, cursor) = drain(&both, Some(one.next_cursor), 2).await.unwrap();
    // The first row's transaction commits: it is within the margin of the reading that was
    // interrupted, though more than a minute before the newest row seen since.
    account.index("account", &id(1), true);
    let (later, _) = drain(&both, cursor, 2).await.unwrap();
    assert!(later.contains(&id(1)), "handed over once it is visible: {later:?}");
}
