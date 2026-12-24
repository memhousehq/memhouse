// SPDX-License-Identifier: Apache-2.0
//! Changing the embedding model of a running process (INT-08, TR-MS-04).
//!
//! A database holds the vectors of one model at a time, and `memhouse reembed` switches it from
//! one to the next in a single transaction. A process that has only the old model must then
//! refuse. A process configured with both (`[embedding.next]`) carries a [`Handover`]: a second
//! engine on the same database with the next model. While the database holds the old vectors the
//! first engine answers; once it holds the new ones the second does, for good.
//!
//! The switch can fall between any two steps of a request. What makes that safe is where the
//! database is asked which model it holds: *after* a recall has read. If it is still the old
//! one, the vectors that were compared were the old ones too, since the switch goes one way; if
//! not, the answer is thrown away and the next model gives another, in what the recall's budget has
//! left: with too little it is degraded, like any recall that overruns (PERF-07). A write judged with old
//! vectors is refused by the database itself, as a whole (also when it was judged a duplicate:
//! what is rejected is stored too), and is judged again with the next model.

use crate::engine::Engine;
use crate::traits::{Embedder, Store};
use crate::types::EmbeddingIdentity;
use crate::Config;
use std::sync::Arc;
use tokio::sync::OnceCell;

/// The engine that takes over once the database holds the next model's vectors.
pub struct Handover {
    engine: Engine,
    to: EmbeddingIdentity,
    /// Set once the database was seen to hold the next model's vectors.
    done: OnceCell<()>,
}

impl Engine {
    /// Take over with another embedding model as soon as the database holds its vectors.
    /// `store` is a connection of its own to the same database, opened with the next model's
    /// passage prefix; `cfg` is this engine's configuration with the next `[embedding]`. Everything
    /// else (models, caches, meters, queues' order) is shared. Call it last: what is set on
    /// this engine afterwards does not reach the other.
    pub fn with_next(mut self, store: Arc<dyn Store>, embedder: Arc<dyn Embedder>, cfg: Config) -> anyhow::Result<Engine> {
        anyhow::ensure!(
            embedder.id() != self.embedder.id(),
            "[embedding.next] is the same model as [embedding] ({}): only another model can take over while the server runs; a changed prefix or dimension needs a restart after `memhouse reembed`",
            embedder.id()
        );
        let mut engine = self.clone();
        engine.handover = None;
        store.set_languages(&engine.languages.packs().iter().map(|p| (p.code().to_string(), p.file.text_search.clone())).collect::<Vec<_>>());
        engine.intake = store.intake_queue().unwrap_or_else(|| Arc::new(crate::intake::NoQueue));
        engine.store = store;
        engine.embedder = embedder;
        engine.cfg = Arc::new(cfg);
        let to = crate::reembed::target(&engine);
        self.handover = Some(Arc::new(Handover { engine, to, done: OnceCell::new() }));
        Ok(self)
    }

    /// The engine whose model the database holds, as far as this process has seen: this one, or
    /// the one that took over. Every request and every job starts with it.
    pub fn now(&self) -> &Engine {
        match &self.handover {
            Some(h) if h.done.initialized() => &h.engine,
            _ => self,
        }
    }

    /// Ask the database which model it holds, and return the engine that took over, if one did.
    /// Free for an engine without a next model, and once it was handed over.
    pub async fn handed_over(&self) -> anyhow::Result<Option<&Engine>> {
        let Some(h) = &self.handover else { return Ok(None) };
        if !h.done.initialized() {
            if self.store.current_embedder().await?.as_deref() != Some(h.to.embedder.as_str()) {
                return Ok(None);
            }
            h.done
                .get_or_try_init(|| async {
                    h.engine.store.adopt(&h.to).await?;
                    tracing::info!("the database is now embedded with {}: this process has taken over with it", h.to);
                    crate::metrics::inc("memhouse_embedding_handover_total", &[], 1.0);
                    anyhow::Ok(())
                })
                .await?;
        }
        Ok(Some(&h.engine))
    }

    /// After a failure that the switch may have caused: the engine to do the work again with.
    /// Nothing when the database still holds this engine's model, or cannot say.
    pub(crate) async fn successor(&self) -> Option<&Engine> {
        self.handed_over().await.unwrap_or_else(|e| {
            tracing::warn!("which embedding model the database holds could not be read: {e:#}");
            None
        })
    }
}
