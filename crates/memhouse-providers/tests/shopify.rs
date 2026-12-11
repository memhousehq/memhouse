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
