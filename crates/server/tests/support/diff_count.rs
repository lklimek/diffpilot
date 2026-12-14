//! Counts actual Git diff reads in the current request and its instrumented workers.
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tracing_subscriber::prelude::*;

#[derive(Clone, Default)]
pub struct DiffReads(Arc<AtomicUsize>);
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for DiffReads {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "diffpilot::pr_diff" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}
impl DiffReads {
    pub fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let count = Self::default();
        let subscriber = tracing_subscriber::registry().with(count.clone());
        (count, tracing::subscriber::set_default(subscriber))
    }
    pub fn count(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}
