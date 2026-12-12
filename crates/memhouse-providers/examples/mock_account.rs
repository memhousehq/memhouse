// SPDX-License-Identifier: Apache-2.0
//! A mock account on a loopback port, to try `memhouse provider` without a real one:
//!
//! ```text
//! MOCK_TOKEN=local-demo-token cargo run -p memhouse-providers --example mock_account
//! # in another shell, with the URL it printed:
//! export HUBSPOT_TOKEN=local-demo-token
//! memhouse provider add hubspot --token-env HUBSPOT_TOKEN --base-url http://127.0.0.1:<port>
//! memhouse provider sync hubspot
//! ```
//!
//! It serves the same in-memory account in the shape of each of the four APIs. Type `change`
//! (the first contact, user, account and customer change), `delete` (the second of each is
//! deleted) or `quit` on its standard input. Nothing here is a real system or credential.

use memhouse_providers::testing::MockAccount;
use serde_json::json;
use std::io::BufRead;

/// Three people, each as a HubSpot contact, a Zendesk user, a Salesforce account and a
/// Shopify customer, and one ticket of the first person. Their ids by person, in that order.
fn seed(account: &MockAccount) -> Vec<[String; 4]> {
    let people = [("Ana", "Lima"), ("Bea", "Moreau"), ("Cal", "Okafor")];
    let mut ids: Vec<[String; 4]> = vec![];
    for (i, (first, last)) in people.iter().enumerate() {
        let contact = account.create("contact", json!({ "firstname": first, "lastname": last, "lifecyclestage": "lead", "company": "Northwind Tools" }));
        // The user under the contact's id. A ticket has one owner in the mock, served as the
        // contact it is associated with (HubSpot) and as its `requester_id` (Zendesk): with
        // an id of its own the user would not be the requester of the ticket below, and a
        // Zendesk sync would file the ticket under a user the account does not have.
        let user = contact.clone();
        account.create_as("user", &user, json!({ "name": format!("{first} {last}"), "role": "end-user", "time_zone": "Lisbon" }));
        let sf = format!("001{i:015}");
        account.create_as("account", &sf, json!({ "Name": format!("{last} Ltd"), "Industry": "Retail" }));
        let customer =
            account.create("customer", json!({ "first_name": first, "last_name": last, "state": "enabled", "orders_count": 1, "total_spent": "20.00", "currency": "EUR" }));
        ids.push([contact, user, sf, customer]);
    }
    let ticket = account.create("ticket", json!({ "subject": "Export fails", "content": "The export stops at row 2000.", "description": "The export stops at row 2000.", "hs_pipeline_stage": "1", "status": "open" }));
    account.set_owner("ticket", &ticket, &ids[0][0]);
    ids
}

#[tokio::main]
async fn main() {
    let token = std::env::var("MOCK_TOKEN").unwrap_or_else(|_| "local-demo-token".into());
    let account = MockAccount::start(&token).await;
    let ids = seed(&account);
    println!("mock account on {}  (token: the value of MOCK_TOKEN)", account.url);
    println!("commands: change, delete, quit");
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        match line.trim() {
            "change" => {
                account.update("contact", &ids[0][0], json!({ "lifecyclestage": "customer" }));
                account.update("user", &ids[0][1], json!({ "time_zone": "Berlin" }));
                account.update("account", &ids[0][2], json!({ "Industry": "Energy" }));
                account.update("customer", &ids[0][3], json!({ "orders_count": 2, "total_spent": "45.00" }));
                println!("changed the first of each");
            }
            "delete" => {
                for (object, id) in ["contact", "user", "account", "customer"].iter().zip(&ids[1]) {
                    account.delete(object, id);
                }
                println!("deleted the second of each");
            }
            "quit" => break,
            "" => {}
            other => println!("unknown command {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memhouse_conformance::fakes::HashEmbedder;
    use memhouse_core::provider::ProviderConfig;
    use memhouse_core::{Config, Engine, Store};
    use memhouse_providers::sync::{AddProvider, RunOptions, Syncer};
    use memhouse_store_sqlite::SqliteStore;
    use std::collections::HashMap;
    use std::sync::Arc;

    const TOKEN: &str = "example-test-credential-7d21"; // secret-scan: allow (fake fixture)

    #[tokio::test]
    async fn the_ticket_belongs_to_the_first_person_in_hubspot_and_in_zendesk() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&dir.path().join("memhouse.db"), "").unwrap());
        let embedder = Arc::new(HashEmbedder::new(64));
        store.migrate(64, &embedder.id).await.unwrap();
        let mut cfg = Config::default();
        cfg.enrich.enabled = false;
        let engine = Engine::new(store, embedder, None, cfg);
        let account = MockAccount::start(TOKEN).await;
        let ids = seed(&account);
        let syncer = Syncer::new(engine.clone()).unwrap().with_env(HashMap::from([("MOCK".to_string(), TOKEN.to_string())]));
        for (kind, owner) in [("hubspot", format!("hubspot:contact:{}", ids[0][0])), ("zendesk", format!("zendesk:user:{}", ids[0][1]))] {
            let config = ProviderConfig { base_url: Some(account.url.clone()), secret_env: "MOCK".into(), subject_prefix: format!("{kind}:"), ..Default::default() };
            syncer.add(AddProvider { tenant: None, name: kind.into(), kind: kind.into(), config }, "test").await.unwrap();
            let rec = syncer.sync(None, kind, RunOptions::of(&engine.cfg.providers)).await.unwrap();
            assert_eq!(rec.state.status, "ok", "{kind}: {:?}", rec.state.error);
            let map = engine.provider_ids(&engine.cfg.memory.tenant, kind, None, 500).await.unwrap().items;
            let ticket: Vec<&str> = map.iter().filter(|r| r.object == "ticket").map(|r| r.subject.as_str()).collect();
            assert!(!ticket.is_empty() && ticket.iter().all(|s| *s == owner), "{kind}: the ticket is filed under {ticket:?}, not {owner}");
            // And that subject is a person the account has: the same sync wrote its facts.
            assert!(map.iter().any(|r| r.object != "ticket" && r.subject == owner), "{kind}: nobody is {owner}");
        }
    }
}
