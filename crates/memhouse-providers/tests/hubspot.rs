// SPDX-License-Identifier: Apache-2.0
//! The HubSpot connector against its mock account, without the sync engine: what the search
//! API's limits ask of the cursor (a window of 10,000 results per query, an index that trails
//! the account). The account enforces a small window here, so a handful of objects is enough.

use memhouse_core::provider::{Change, ContextProvider, ProviderError, Secret};
use memhouse_providers::http::{Api, ReqwestClient};
use memhouse_providers::hubspot::{HubSpot, SEARCH_LAG_MS};
use memhouse_providers::testing::MockAccount;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;

const TOKEN: &str = "hubspot-credential-51c0d2e9aa";

fn contacts(account: &MockAccount, window: usize) -> HubSpot {
    let api = Api::bearer(Arc::new(ReqwestClient::new(10).unwrap()), &account.url, &Secret::new(TOKEN));
    HubSpot::new(api, &["contact".to_string()]).unwrap().with_search_window(window)
}

/// Pull until the provider says it is done: the ids handed over, and the cursor at the end.
async fn drain(p: &HubSpot, from: Option<String>, limit: usize) -> Result<(Vec<String>, Option<String>), ProviderError> {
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
async fn more_objects_of_one_timestamp_than_the_search_window_holds_are_all_handed_over() {
    let account = MockAccount::start(TOKEN).await;
    account.search_window(6);
    let early = account.create("contact", json!({ "firstname": "Early" }));
    // A bulk change: fifteen contacts with the same last-modified time, in a window of six.
    account.hold_clock(true);
    let bulk: Vec<String> = (0..15).map(|i| account.create("contact", json!({ "firstname": format!("Bulk{i}") }))).collect();
    account.hold_clock(false);
    // Far enough after it that the bulk is not read again for the index's sake.
    for _ in 0..(SEARCH_LAG_MS / 1000 + 1) {
        account.update("contact", &early, json!({ "jobtitle": "Tester" }));
    }
    let late = account.create("contact", json!({ "firstname": "Late" }));

    let p = contacts(&account, 6);
    let (ids, cursor) = drain(&p, None, 2).await.expect("no pull is refused for paging past the window");
    let all: Vec<String> = bulk.iter().cloned().chain([early.clone(), late.clone()]).collect();
    assert_eq!(set(&ids), set(&all), "every contact was handed over");
    // The watermark is past the bulk: the next round does not walk through it again.
    let before = account.requests();
    let (again, _) = drain(&p, cursor, 2).await.unwrap();
    assert!(set(&again).is_subset(&set(&[early, late])), "{again:?}");
    assert!(account.requests() - before <= 4, "{} requests for an idle round", account.requests() - before);
}

#[tokio::test]
async fn an_object_the_search_index_shows_late_is_still_handed_over() {
    let account = MockAccount::start(TOKEN).await;
    let slow = account.create("contact", json!({ "firstname": "Slow" }));
    let fast = account.create("contact", json!({ "firstname": "Fast" }));
    // Changed before `fast`, but not in the index when the search runs.
    account.index("contact", &slow, false);
    let p = contacts(&account, 10_000);
    let (first, cursor) = drain(&p, None, 10).await.unwrap();
    assert_eq!(first, [fast.as_str()]);
    // The index catches up. Nothing about the object changes: its timestamp is still older
    // than that of the newest object the first search saw.
    account.index("contact", &slow, true);
    let (second, cursor) = drain(&p, cursor, 10).await.unwrap();
    assert!(second.contains(&slow), "handed over once the index has it: {second:?}");
    // The watermark does move on: once the newest change is far enough back, an old object
    // is not asked for again.
    for _ in 0..(SEARCH_LAG_MS / 1000 + 1) {
        account.update("contact", &fast, json!({ "jobtitle": "Runner" }));
    }
    let (_, cursor) = drain(&p, cursor, 10).await.unwrap();
    let (later, _) = drain(&p, cursor, 10).await.unwrap();
    assert_eq!(later, [fast], "only what lies within the lag is read again");
}

#[tokio::test]
async fn a_cursor_of_another_selection_starts_its_round_again_with_the_watermarks_kept() {
    let account = MockAccount::start(TOKEN).await;
    // One contact changed long before the other: far outside what a watermark leaves to be
    // read again.
    let old = account.create("contact", json!({ "firstname": "Olga" }));
    let company = account.create("company", json!({ "name": "Una GmbH" }));
    for _ in 0..(SEARCH_LAG_MS / 1000 + 5) {
        account.update("company", &company, json!({ "industry": "Retail" }));
    }
    let recent = account.create("contact", json!({ "firstname": "Una" }));
    let api = Api::bearer(Arc::new(ReqwestClient::new(10).unwrap()), &account.url, &Secret::new(TOKEN));
    let all = HubSpot::new(api.clone(), &[]).unwrap();
    // One pull in: the contacts are through, the cursor is at the companies.
    let one = all.pull(None, 10).await.unwrap();
    assert_eq!(one.changes.len(), 2);
    assert!(one.next_cursor.contains("\"step\":1"), "{}", one.next_cursor);
    // The same cursor read by a provider that pulls companies only.
    let companies = HubSpot::new(api.clone(), &["company".to_string()]).unwrap();
    let (ids, cursor) = drain(&companies, Some(one.next_cursor.clone()), 10).await.unwrap();
    assert_eq!(ids, [company.as_str()]);
    // And by one that pulls everything again: the round starts over, not in the middle, and
    // from the contacts' watermark, not from the beginning: the contact changed long ago was
    // handed over before and is not asked for again.
    let (ids, _) = drain(&all, cursor, 10).await.unwrap();
    assert_eq!(set(&ids), set(&[recent, company]), "not {old}: the contacts' watermark was kept");
    // A cursor of its own selection that names no query is still refused.
    let foreign = one.next_cursor.replace("\"step\":1", "\"step\":9");
    assert!(matches!(all.pull(Some(&foreign), 10).await, Err(ProviderError::Invalid(_))));
}

#[tokio::test]
async fn a_saved_offset_is_continued_with_any_page_size() {
    let account = MockAccount::start(TOKEN).await;
    account.search_window(6);
    let ids: Vec<String> = (0..9).map(|i| account.create("contact", json!({ "firstname": format!("P{i}") }))).collect();
    // A fixed clock, an hour after the account's changes: none of them is recent, so what is
    // tested is the offset alone (a window that ends within recent changes ends the round).
    let p = contacts(&account, 6).with_clock(|| ACCOUNT_START_MS + 3_600_000);
    // Three pulls of one contact each leave the offset at 3 of a window of 6.
    let (mut got, mut cursor) = (vec![], None::<String>);
    for _ in 0..3 {
        let page = p.pull(cursor.as_deref(), 1).await.unwrap();
        got.extend(page.changes.iter().filter_map(|c| if let Change::Upsert(i) = c { Some(i.object.id.clone()) } else { None }));
        cursor = Some(page.next_cursor);
    }
    assert!(cursor.as_deref().is_some_and(|c| c.contains("\"after\":\"3\"")), "{cursor:?}");
    // The next run asks for pages of four: 3 + 4 is past the window, and the account refuses
    // such a search. The request is cut to what the window holds.
    let (rest, _) = drain(&p, cursor, 4).await.expect("the saved offset does not need the page size it was saved with");
    got.extend(rest);
    assert_eq!(set(&got), set(&ids));
    // An offset this provider cannot have saved is not sent at all.
    assert!(matches!(p.pull(Some(r#"{"step":0,"after":"6","kinds":["contact"]}"#), 2).await, Err(ProviderError::Invalid(_))));
}

/// The account's clock starts here (`MockAccount::start`), and each change moves it a second.
const ACCOUNT_START_MS: i64 = 1_790_812_800_000;

#[tokio::test]
async fn a_restart_at_the_search_window_does_not_pass_an_object_the_index_shows_late() {
    let account = MockAccount::start(TOKEN).await;
    account.search_window(6);
    let slow = account.create("contact", json!({ "firstname": "Slow" }));
    let others: Vec<String> = (0..8).map(|i| account.create("contact", json!({ "firstname": format!("N{i}") }))).collect();
    // Changed first of all, and not in the index yet. All nine changes are seconds old.
    account.index("contact", &slow, false);
    let now = Arc::new(std::sync::atomic::AtomicI64::new(ACCOUNT_START_MS + 15_000));
    let clock = now.clone();
    let p = contacts(&account, 6).with_clock(move || clock.load(std::sync::atomic::Ordering::SeqCst));
    // The window ends within changes of the last minute. Starting the query again from the
    // newest change seen would put the watermark after the object that is not shown yet;
    // instead the query ends for this round with its watermark behind them.
    let (first, cursor) = drain(&p, None, 2).await.unwrap();
    assert!(!first.contains(&slow) && first.len() >= 6, "{first:?}");
    assert!(cursor.as_deref().is_some_and(|c| !c.contains("\"recent\"")), "the round ended, and with it the query: {cursor:?}");
    // The index catches up, and two minutes pass: nothing here is recent any more.
    account.index("contact", &slow, true);
    now.fetch_add(120_000, std::sync::atomic::Ordering::SeqCst);
    let (second, cursor) = drain(&p, cursor, 2).await.unwrap();
    let all: Vec<String> = others.iter().cloned().chain([slow.clone()]).collect();
    assert!(second.contains(&slow), "handed over once the index has it: {second:?}");
    assert_eq!(set(&first).union(&set(&second)).copied().collect::<BTreeSet<_>>(), set(&all), "and the window was got past: every contact was handed over");
    // Old changes are passed for good: an idle round asks for the last minute of them only.
    let (third, _) = drain(&p, cursor, 2).await.unwrap();
    assert!(!third.contains(&slow), "{third:?}");
}

#[tokio::test]
async fn a_set_of_one_timestamp_is_not_passed_while_the_index_may_be_missing_some_of_it() {
    let account = MockAccount::start(TOKEN).await;
    account.search_window(6);
    // A bulk change: fifteen contacts with one last-modified time, in a window of six, and
    // one of them is not in the index when the first round reads.
    account.hold_clock(true);
    let bulk: Vec<String> = (0..15).map(|i| account.create("contact", json!({ "firstname": format!("Bulk{i}") }))).collect();
    account.hold_clock(false);
    let slow = &bulk[9];
    account.index("contact", slow, false);
    let now = Arc::new(std::sync::atomic::AtomicI64::new(ACCOUNT_START_MS + 15_000));
    let clock = now.clone();
    let p = contacts(&account, 6).with_clock(move || clock.load(std::sync::atomic::Ordering::SeqCst));
    // The bulk change is seconds old: reading it by id now and going on after its timestamp
    // would pass the contact that is not shown yet. The round ends before that.
    let (first, cursor) = drain(&p, None, 2).await.unwrap();
    assert!(!first.contains(slow), "{first:?}");
    account.index("contact", slow, true);
    // Still within the minute: the same again, and no pull is refused or loops.
    now.fetch_add(20_000, std::sync::atomic::Ordering::SeqCst);
    let (_, cursor) = drain(&p, cursor, 2).await.unwrap();
    // Two minutes on, the timestamp is read by id, all of it.
    now.fetch_add(120_000, std::sync::atomic::Ordering::SeqCst);
    let (later, cursor) = drain(&p, cursor, 2).await.unwrap();
    assert_eq!(set(&later), set(&bulk), "every contact of the bulk change, the late one among them");
    // And it is passed: the next round does not walk through it again.
    let before = account.requests();
    let (idle, _) = drain(&p, cursor, 2).await.unwrap();
    assert!(idle.is_empty() && account.requests() - before <= 2, "{idle:?} after {} requests", account.requests() - before);
}

#[tokio::test]
async fn a_recent_page_pulled_again_gives_the_same_changes_and_the_same_cursor_until_it_leaves_the_margin() {
    let account = MockAccount::start(TOKEN).await;
    let ids: Vec<String> = (0..5).map(|i| account.create("contact", json!({ "firstname": format!("R{i}") }))).collect();
    let now = Arc::new(std::sync::atomic::AtomicI64::new(ACCOUNT_START_MS + 15_000));
    let clock = now.clone();
    let p = contacts(&account, 10_000).with_clock(move || clock.load(std::sync::atomic::Ordering::SeqCst));
    // A page of changes that are seconds old (the newest at the account's start + 2 s), with
    // more to come after it.
    let one = p.pull(None, 2).await.unwrap();
    assert!(one.next_cursor.contains("\"recent\""), "the page reaches into the last minute: {}", one.next_cursor);
    // While its newest change is within the margin, the same pull gives the same page and the
    // same cursor, however the clock moved: a moment later, and 20 seconds later.
    now.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(p.pull(None, 2).await.unwrap(), one);
    now.fetch_add(20_000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(p.pull(None, 2).await.unwrap(), one);
    // And the page after it, from the same cursor.
    let two = p.pull(Some(&one.next_cursor), 2).await.unwrap();
    now.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(p.pull(Some(&one.next_cursor), 2).await.unwrap(), two);

    // Across the margin (the account's start + 62 s: the page's newest change is now a minute
    // old). What holds here is less, and this is all of it: the same changes, and a cursor
    // that differs only in no longer saying that the page was recent. Whether a page is
    // recent is a question to the clock, and the watermark's margin needs the answer of the
    // pull that read the page; so this one cursor is not the same on both sides.
    now.store(ACCOUNT_START_MS + 62_000, std::sync::atomic::Ordering::SeqCst);
    let late = p.pull(None, 2).await.unwrap();
    assert_eq!(late.changes, one.changes, "the same page");
    let field = |cursor: &str| serde_json::from_str::<serde_json::Value>(cursor).unwrap();
    let (mut before, after) = (field(&one.next_cursor), field(&late.next_cursor));
    assert!(after.get("recent").is_none() && before.as_object_mut().unwrap().remove("recent").is_some());
    assert_eq!(before, after, "nothing else in the cursor differs");
    // Both cursors go on to the same objects: nothing is lost or handed over twice by which
    // of them a sync happened to store.
    let (from_before, _) = drain(&p, Some(one.next_cursor.clone()), 2).await.unwrap();
    let (from_after, _) = drain(&p, Some(late.next_cursor.clone()), 2).await.unwrap();
    assert_eq!(from_before, from_after);
    assert_eq!(set(&from_after), set(&ids[2..]));
    // On the far side the cursor is stable again.
    now.fetch_add(30_000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(p.pull(None, 2).await.unwrap(), late);
}
