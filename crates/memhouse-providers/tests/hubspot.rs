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
    let contact = account.create("contact", json!({ "firstname": "Una" }));
    let company = account.create("company", json!({ "name": "Una GmbH" }));
    let api = Api::bearer(Arc::new(ReqwestClient::new(10).unwrap()), &account.url, &Secret::new(TOKEN));
    let all = HubSpot::new(api.clone(), &[]).unwrap();
    // Two pulls in: the contacts are through, the cursor is at the companies.
    let one = all.pull(None, 10).await.unwrap();
    assert!(one.next_cursor.contains("\"step\":1"), "{}", one.next_cursor);
    // The same cursor read by a provider that pulls companies only.
    let companies = HubSpot::new(api.clone(), &["company".to_string()]).unwrap();
    let (ids, cursor) = drain(&companies, Some(one.next_cursor.clone()), 10).await.unwrap();
    assert_eq!(ids, [company.as_str()]);
    // And by one that pulls everything again: the round starts over, not in the middle.
    let (ids, _) = drain(&all, cursor, 10).await.unwrap();
    assert_eq!(set(&ids), set(&[contact, company]));
    // A cursor of its own selection that names no query is still refused.
    let foreign = one.next_cursor.replace("\"step\":1", "\"step\":9");
    assert!(matches!(all.pull(Some(&foreign), 10).await, Err(ProviderError::Invalid(_))));
}
