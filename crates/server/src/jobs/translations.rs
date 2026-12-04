//! Request-owned payloads for answer-only jobs that share the durable payer queue.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use contracts::ids::JobId;
use serde_json::Value;
use tokio::sync::oneshot;

struct Payload {
    prompt: String,
    output: oneshot::Sender<Value>,
}

#[derive(Default)]
struct Pending {
    payers: Mutex<HashSet<String>>,
    payloads: Mutex<HashMap<JobId, Payload>>,
}

#[derive(Clone, Default)]
pub(crate) struct Translations(Arc<Pending>);

impl fmt::Debug for Translations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Translations").finish_non_exhaustive()
    }
}

impl Translations {
    fn entries(&self) -> MutexGuard<'_, HashMap<JobId, Payload>> {
        self.0
            .payloads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// One in-flight admission per payer, including a commit outliving its browser request.
    pub(crate) fn reserve(&self, payer: &str) -> Option<Admission> {
        let mut payers = self.0.payers.lock().unwrap_or_else(PoisonError::into_inner);
        payers.insert(payer.to_owned()).then(|| Admission {
            payer: payer.to_owned(),
            owner: self.clone(),
        })
    }

    pub(crate) fn prompt(&self, job: JobId) -> Option<String> {
        self.entries().get(&job).map(|p| p.prompt.clone())
    }

    /// Only the first accepted, successful runner attempt delivers an answer.
    pub(crate) fn deliver(&self, job: JobId, output: Value) {
        if let Some(payload) = self.entries().remove(&job) {
            let _ = payload.output.send(output);
        }
    }
}

pub(crate) struct Admission {
    payer: String,
    owner: Translations,
}

impl Admission {
    /// Register before admission so an immediate runner claim can retrieve its prompt.
    pub(crate) fn open(&self, prompt: String) -> (TranslationRequest, oneshot::Receiver<Value>) {
        let job = JobId::new_random();
        let (output, receive) = oneshot::channel();
        self.owner.entries().insert(job, Payload { prompt, output });
        (
            TranslationRequest {
                job,
                owner: self.owner.clone(),
            },
            receive,
        )
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.owner
            .0
            .payers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.payer);
    }
}

/// Dropping the browser request synchronously removes its prompt and reply routing.
pub(crate) struct TranslationRequest {
    pub(crate) job: JobId,
    owner: Translations,
}

impl Drop for TranslationRequest {
    fn drop(&mut self) {
        self.owner.entries().remove(&self.job);
    }
}
