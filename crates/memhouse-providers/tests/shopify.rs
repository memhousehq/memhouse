// SPDX-License-Identifier: Apache-2.0
//! The Shopify connector against its mock account, without the sync engine: a customer the
//! listing of changes returns late.

use memhouse_core::provider::{Change, ContextProvider, ProviderError, Secret};
use memhouse_providers::http::{Api, ReqwestClient};
use memhouse_providers::shopify::{Shopify, UPDATED_LAG_SECS};
use memhouse_providers::testing::MockAccount;
use serde_json::json;
use std::sync::Arc;

const TOKEN: &str = "shopify-credential-0d9e8f7a6b";

/// Pull until the provider says it is done: the ids handed over, and the cursor at the end.
async fn drain(p: &Shopify, from: Option<String>) -> Result<(Vec<String>, Option<String>), ProviderError> {
    let (mut ids, mut cursor) = (vec![], from);
    for _ in 0..200 {
        let page = p.pull(cursor.as_deref(), 10).await?;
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

#[tokio::test]
async fn a_customer_the_listing_returns_late_is_still_handed_over() {
    let account = MockAccount::start(TOKEN).await;
    let customer = |name: &str| json!({ "first_name": name, "last_name": "Person", "state": "enabled", "orders_count": 1, "total_spent": "10.00", "currency": "EUR" });
    let slow = account.create("customer", customer("Slow"));
    let fast = account.create("customer", customer("Fast"));
    // Changed before `fast`, and not returned by the listing when it is read.
    account.index("customer", &slow, false);
    let secret = Secret::new(TOKEN);
    let api = Api::with_header(Arc::new(ReqwestClient::new(10).unwrap()), &account.url, "x-shopify-access-token", TOKEN.to_string(), &secret);
    let p = Shopify::new(api, &[]).unwrap();
    let (first, cursor) = drain(&p, None).await.unwrap();
    assert_eq!(first, [fast.as_str()]);
    account.index("customer", &slow, true);
    let (second, cursor) = drain(&p, cursor).await.unwrap();
    assert!(second.contains(&slow), "handed over once the listing has it: {second:?}");
    // `since` does move on: once the newest change is far enough back, an old customer is
    // not asked for again.
    for _ in 0..(UPDATED_LAG_SECS + 1) {
        account.update("customer", &fast, json!({ "orders_count": 2 }));
    }
    let (_, cursor) = drain(&p, cursor).await.unwrap();
    let (later, _) = drain(&p, cursor).await.unwrap();
    assert_eq!(later, [fast.as_str()], "only what lies within the margin is read again");
}

#[tokio::test]
async fn a_long_listing_keeps_since_behind_the_moment_it_reached_recent_changes() {
    // The account's clock starts here, and each change moves it a second.
    const ACCOUNT_START_MS: i64 = 1_790_812_800_000;
    let account = MockAccount::start(TOKEN).await;
    let customer = |name: &str| json!({ "first_name": name, "last_name": "Person", "state": "enabled", "orders_count": 1, "total_spent": "10.00", "currency": "EUR" });
    let ids: Vec<String> = (0..5).map(|i| account.create("customer", customer(&format!("C{i}")))).collect();
    // Changed first of all, and not returned by the listing yet.
    account.index("customer", &ids[0], false);
    let now = Arc::new(std::sync::atomic::AtomicI64::new(ACCOUNT_START_MS + 10_000));
    let clock = now.clone();
    let secret = Secret::new(TOKEN);
    let api = Api::with_header(Arc::new(ReqwestClient::new(10).unwrap()), &account.url, "x-shopify-access-token", TOKEN.to_string(), &secret);
    let p = Shopify::new(api, &[]).unwrap().with_clock(move || clock.load(std::sync::atomic::Ordering::SeqCst));
    // The first page is read seconds after its customers changed.
    let one = p.pull(None, 2).await.unwrap();
    assert!(!one.done && one.changes.len() == 2);
    // Pulled again a moment later, the same page gives the same cursor.
    now.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(p.pull(None, 2).await.unwrap(), one);
    // The listing goes on for long, and customers keep changing.
    for _ in 0..70 {
        account.update("customer", &ids[4], json!({ "orders_count": 2 }));
    }
    now.fetch_add(80_000, std::sync::atomic::Ordering::SeqCst);
    let mut cursor = one.next_cursor;
    for _ in 0..50 {
        let page = p.pull(Some(&cursor), 2).await.unwrap();
        cursor = page.next_cursor;
        if page.done {
            break;
        }
    }
    // The first customer is returned now. Its change is a minute and more before the newest
    // one seen, but within the margin of the moment the listing first reached recent changes.
    account.index("customer", &ids[0], true);
    let (later, _) = drain(&p, Some(cursor)).await.unwrap();
    assert!(later.contains(&ids[0]), "handed over once the listing has it: {later:?}");
}

#[tokio::test]
async fn the_listing_by_id_is_read_until_a_page_comes_back_empty() {
    let account = MockAccount::start(TOKEN).await;
    let ids: Vec<String> = (0..5).map(|n| account.create("customer", json!({ "first_name": format!("C{n}") }))).collect();
    // Two ids a page, though 250 are asked for: a short page is not the last one.
    account.id_page(2);
    let secret = Secret::new(TOKEN);
    let api = Api::with_header(Arc::new(ReqwestClient::new(10).unwrap()), &account.url, "x-shopify-access-token", TOKEN.to_string(), &secret);
    let p = Shopify::new(api, &[]).unwrap();
    let (mut listed, mut cursor, mut pages) = (vec![], None::<String>, 0);
    loop {
        let page = p.snapshot("customer", cursor.as_deref()).await.unwrap();
        pages += 1;
        listed.extend(page.ids);
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
        assert!(pages < 20, "the listing does not end");
    }
    assert_eq!(listed, ids, "every customer is listed: one left out would be taken for deleted");
}

#[tokio::test]
async fn the_paging_token_goes_back_as_the_link_header_gave_it() {
    let account = MockAccount::start(TOKEN).await;
    for n in 0..5 {
        account.create("customer", json!({ "first_name": format!("C{n}") }));
    }
    let secret = Secret::new(TOKEN);
    let api = Api::with_header(Arc::new(ReqwestClient::new(10).unwrap()), &account.url, "x-shopify-access-token", TOKEN.to_string(), &secret);
    let p = Shopify::new(api, &[]).unwrap();
    let one = p.pull(None, 2).await.unwrap();
    let two = p.pull(Some(&one.next_cursor), 2).await.unwrap();
    assert_eq!((one.changes.len(), two.changes.len()), (2, 2));
    assert_ne!(one.changes, two.changes, "the second page continues the first");
    // The account's token has an escape in it (`%3A`). The request carries it as it was given:
    // escaped once more it would be `%253A`, another token.
    let sent = account.queries();
    let paged: Vec<&String> = sent.iter().filter(|q| q.contains("page_info=")).collect();
    assert!(!paged.is_empty() && paged.iter().all(|q| q.contains("page_info=2%3A") && !q.contains("%25")), "{sent:?}");
}
