// SPDX-License-Identifier: Apache-2.0
//! Context providers (roadmap G23; TPL-07, TR-TPL-06, PROF-10, TR-MIG-05).
//!
//! - [`sync`]: the engine that writes what a connector pulled, through the normal pipeline as
//!   the provider's own principal, with the external-id map that makes a change supersede
//!   the old fact and a deletion erase the right subject; and the scheduled job.
//! - [`hubspot`], [`zendesk`], [`salesforce`], [`shopify`]: the connectors, each an
//!   implementation of [`memhouse_core::provider::ContextProvider`] over the HTTP seam.
//! - [`import`]: one-off importers for Mem0 and Zep exports and chat logs, with a report of
//!   what could not be mapped.
//! - [`testing`]: mock accounts on a loopback port, for tests and the conformance kit.
//!
//! A connector only reads its system. It is handed its credential as a
//! [`memhouse_core::provider::Secret`] read from the environment variable its configuration
//! names; nothing here stores, logs or returns a credential.

pub mod http;
pub mod hubspot;
pub mod import;
pub mod salesforce;
pub mod shopify;
pub mod sync;
pub mod testing;
pub mod zendesk;

use http::Api;
use memhouse_core::provider::{ContextProvider, Descriptor, HttpClient, ProviderConfig, Secret};
use std::sync::Arc;

pub use sync::{AddProvider, RunOptions, SyncJob, Syncer};

/// The provider kinds this build knows.
pub const KINDS: [&str; 4] = [hubspot::KIND, zendesk::KIND, salesforce::KIND, shopify::KIND];

/// What a kind is, without building it (no credential needed).
pub fn descriptor(kind: &str) -> Option<Descriptor> {
    match kind {
        hubspot::KIND => Some(hubspot::descriptor()),
        zendesk::KIND => Some(zendesk::descriptor()),
        salesforce::KIND => Some(salesforce::descriptor()),
        shopify::KIND => Some(shopify::descriptor()),
        _ => None,
    }
}

/// The object types a configuration may name: those a provider pulls. Not every type it
/// describes is one (Zendesk's help centre only owns the subject its articles are kept in).
pub fn selectable(d: &Descriptor) -> Vec<&'static str> {
    d.objects.iter().map(|t| t.name).filter(|name| d.kind != zendesk::KIND || zendesk::PULLED.contains(name)).collect()
}

/// The connector of a kind for a configuration, with its credential.
pub fn build(kind: &str, cfg: &ProviderConfig, secret: Secret, http: Arc<dyn HttpClient>) -> anyhow::Result<Arc<dyn ContextProvider>> {
    let d = descriptor(kind).ok_or_else(|| anyhow::anyhow!("unknown provider kind {kind:?} (known: {})", KINDS.join(", ")))?;
    let base = cfg.base_url.as_deref().or(d.default_base_url).ok_or_else(|| anyhow::anyhow!("{kind} needs a base URL"))?;
    // Looked at again where the credential meets the URL, not only when the provider was
    // added: a row stored by an earlier build, or copied in, never sends its credential over
    // plain HTTP to another machine.
    // The URL as the HTTP client parses it is the one requests are built from: the host that
    // was judged is the host the credential goes to.
    let base = memhouse_core::provider::base_url_ok(base).map_err(|why| anyhow::anyhow!(why))?;
    let base = base.as_str();
    Ok(match kind {
        hubspot::KIND => Arc::new(hubspot::HubSpot::new(Api::bearer(http, base, &secret), &cfg.objects)?),
        zendesk::KIND => {
            // An API token goes with the account's address; an OAuth token stands alone.
            let api = match &cfg.account {
                Some(email) => Api::basic(http, base, &format!("{email}/token"), &secret),
                None => Api::bearer(http, base, &secret),
            };
            Arc::new(zendesk::Zendesk::new(api, &cfg.objects)?)
        }
        salesforce::KIND => Arc::new(salesforce::Salesforce::new(Api::bearer(http, base, &secret), &cfg.objects)?),
        shopify::KIND => Arc::new(shopify::Shopify::new(Api::with_header(http, base, "x-shopify-access-token", secret.expose().to_string(), &secret), &cfg.objects)?),
        _ => unreachable!("the kind has a descriptor"),
    })
}
