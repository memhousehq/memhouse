// SPDX-License-Identifier: Apache-2.0
//! MemHouse core: the memory engine shared by every profile, transport and adapter.

pub mod access;
pub mod admin;
pub mod caller;
pub mod classify;
pub mod commitment;
pub mod config;
pub mod consolidation;
pub mod economics;
pub mod engine;
pub mod enrich;
pub mod error;
pub mod eval;
pub mod explain;
pub mod format;
pub mod gate;
pub mod governance;
pub mod handover;
pub mod harness;
pub mod identity;
pub mod intake;
pub mod lang;
pub mod langcheck;
pub mod metrics;
pub mod migrate;
pub mod pack;
pub mod policy;
pub mod preference;
pub mod promote;
pub mod provider;
pub mod query;
pub mod reembed;
pub mod sharing;
pub mod staleness;
pub mod template_install;
pub mod template_pkg;
pub mod templates;
pub mod terms;
pub mod traits;
pub mod types;
pub mod working;

pub use config::Config;
pub use engine::Engine;
pub use traits::{ChatModel, Classifier, EmbedKind, Embedder, IntakeQueue, PiiDetector, Reranker, Store};
pub use types::*;
