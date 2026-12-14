// SPDX-License-Identifier: Apache-2.0
//! The provider conformance kit (G23) on each of the four connectors, each against its mock
//! account on a loopback port. No network beyond the machine, no real credential.

use async_trait::async_trait;
use memhouse_conformance::{run_provider_kit, ProviderFixture, SettlingFixture};
use memhouse_core::provider::{ContextProvider, ProviderConfig, Secret};
use memhouse_providers::http::ReqwestClient;
use memhouse_providers::testing::MockAccount;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const TOKEN: &str = "kit-credential-7d1e4b9c02";

struct Fixture {
    kind: &'static str,
    object: &'static str,
    account: MockAccount,
    made: AtomicUsize,
}

impl Fixture {
    async fn new(kind: &'static str, object: &'static str) -> Fixture {
        Fixture { kind, object, account: MockAccount::start(TOKEN).await, made: AtomicUsize::new(0) }
    }

    fn props(&self, n: usize, changed: bool) -> Value {
        match self.kind {
            "hubspot" => json!({ "firstname": format!("Kit{n}"), "lastname": "Person", "lifecyclestage": if changed { "customer" } else { "lead" } }),
            "zendesk" => json!({ "name": format!("Kit{n} Person"), "role": "end-user", "time_zone": if changed { "Lisbon" } else { "Tokyo" } }),
            "salesforce" => json!({ "Name": format!("Kit{n} Ltd"), "Industry": if changed { "Energy" } else { "Retail" } }),
            _ => {
                json!({ "first_name": format!("Kit{n}"), "last_name": "Person", "state": "enabled", "orders_count": if changed { 2 } else { 1 }, "total_spent": "10.00", "currency": "EUR" })
            }
        }
    }
}

#[async_trait]
impl ProviderFixture for Fixture {
    fn provider(&self) -> Arc<dyn ContextProvider> {
        self.provider_with(TOKEN)
    }

    fn provider_with(&self, credential: &str) -> Arc<dyn ContextProvider> {
        let cfg = ProviderConfig { base_url: Some(self.account.url.clone()), secret_env: "KIT_TOKEN".into(), subject_prefix: format!("{}:", self.kind), ..Default::default() };
        memhouse_providers::build(self.kind, &cfg, Secret::new(credential), Arc::new(ReqwestClient::new(10).unwrap())).unwrap()
    }

    fn credential(&self) -> String {
        TOKEN.into()
    }

    fn object(&self) -> &'static str {
        self.object
    }

    async fn create(&self, n: usize) -> Vec<String> {
        (0..n)
            .map(|_| {
                let i = self.made.fetch_add(1, Ordering::Relaxed);
                if self.kind == "salesforce" {
                    let id = format!("001{i:015}");
                    self.account.create_as(self.object, &id, self.props(i, false));
                    id
                } else {
                    self.account.create(self.object, self.props(i, false))
                }
            })
            .collect()
    }

    async fn change(&self, id: &str) {
        self.account.update(self.object, id, self.props(0, true));
    }

    async fn delete(&self, id: &str) {
        self.account.delete(self.object, id);
    }

    async fn throttle(&self, requests: usize, retry_after_secs: u64) {
        self.account.throttle(requests, retry_after_secs);
    }

    async fn fail(&self, requests: usize) {
        self.account.fail(requests);
    }

    fn settling(&self) -> Option<&dyn SettlingFixture> {
        // Zendesk tickets settle commitments (TR-TPL-05); the other connectors declare no
        // settling object type.
        (self.kind == "zendesk").then_some(self as &dyn SettlingFixture)
    }
}

/// A Zendesk ticket in the mock account, moved between its statuses.
#[async_trait]
impl SettlingFixture for Fixture {
    fn object(&self) -> &'static str {
        "ticket"
    }

    async fn create(&self) -> String {
        let requester = self.account.create("user", json!({ "name": "Ticket Owner", "role": "end-user" }));
        let id = self.account.create("ticket", json!({ "subject": "Kit ticket", "description": "It does not start.", "status": "open", "priority": "normal" }));
        self.account.set_owner("ticket", &id, &requester);
        id
    }

    async fn touch(&self, id: &str) {
        self.account.update("ticket", id, json!({ "status": "pending", "priority": "high" }));
    }

    async fn fulfil(&self, id: &str) {
        self.account.update("ticket", id, json!({ "status": "solved" }));
    }

    async fn reopen(&self, id: &str) {
        self.account.update("ticket", id, json!({ "status": "open" }));
    }
}

async fn kit(kind: &'static str, object: &'static str) {
    let report = run_provider_kit(&Fixture::new(kind, object).await).await;
    println!("{}", report.summary());
    report.assert_passed();
    // Twelve for every provider; one more for one that declares settling objects.
    assert_eq!(report.checks.len(), if kind == "zendesk" { 13 } else { 12 }, "every check of the kit ran");
}

#[tokio::test]
async fn hubspot_passes_the_provider_kit() {
    kit("hubspot", "contact").await;
}

#[tokio::test]
async fn zendesk_passes_the_provider_kit() {
    kit("zendesk", "user").await;
}

#[tokio::test]
async fn salesforce_passes_the_provider_kit() {
    kit("salesforce", "account").await;
}

#[tokio::test]
async fn shopify_passes_the_provider_kit() {
    kit("shopify", "customer").await;
}
