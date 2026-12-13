//! GraphQL alias batches: lookups `a0`, `a1`, … in one query with `rateLimit`; a batch failing with a 5xx, a
//! non-JSON answer or a timeout is retried once as two halves (S11-2: oversized batches answer an HTML page or
//! 504).

use futures::future::try_join_all;
use serde_json::Value;

use super::access::{Evidence, Field};
use super::client::{QueryData, TokenSource, WorkClient, WorkError};

/// Pull requests per detail batch (S11-2: ≈1.1 points each, 5–8 s and ~0.6 MB per batch of 10).
pub const PR_BATCH: usize = 10;
/// GitHub fails batches of 30 and more pull requests; never send more than this many.
pub const MAX_PR_BATCH: usize = 20;
const _: () = assert!(PR_BATCH <= MAX_PR_BATCH);

/// A JSON string literal, valid GraphQL string syntax (JSON escapes are a subset of GraphQL's).
pub(crate) fn literal(text: &str) -> String {
    Value::from(text).to_string()
}

/// The query of `lookups`, each a top-level field without alias (`repository(…) { … }`), aliased `a<i>`.
pub(crate) fn query(fragments: &str, lookups: &[impl AsRef<str>]) -> String {
    let mut document = String::from("query {");
    for (index, lookup) in lookups.iter().enumerate() {
        document.push_str(&format!(" a{index}: {}", lookup.as_ref()));
    }
    document.push_str(" rateLimit { cost remaining resetAt } }");
    document.push_str(fragments);
    document
}

/// Projected alias results in request order and the keys whose batch and half both failed.
pub(crate) struct Answers<K, V = (K, Value)> {
    pub(crate) resolved: Vec<V>,
    pub(crate) failed: Vec<K>,
}

/// A physical lookup can establish absence, return a complete value, or return partial data.
pub(super) enum Lookup {
    Absent(Value),
    Value { value: Value, complete: bool },
}

impl Lookup {
    pub(super) fn value_and_completeness(self) -> (Value, bool) {
        match self {
            Self::Value { value, complete } => (value, complete),
            Self::Absent(value) => (value, false),
        }
    }
}

impl QueryData {
    pub(super) fn scoped_to(&self, aliases: &[impl AsRef<str>]) -> bool {
        self.errors.iter().all(|error| {
            error.field() == "rateLimit" || aliases.iter().any(|a| a.as_ref() == error.field())
        })
    }

    /// A null repository, PR or issue can prove absence unless a child error caused the null.
    /// A confirmed closed issue also counts as absent.
    pub(super) fn take_lookup(&mut self, alias: &str, scoped: bool, field: &str) -> Lookup {
        let value = self.fields.remove(alias);
        let evidence = self.item_evidence(alias, value.as_ref(), Some(field), scoped);
        let value = value.unwrap_or(Value::Null);
        match evidence {
            Evidence::Denied(_) => Lookup::Absent(value),
            _ => Lookup::Value {
                value,
                complete: evidence == Evidence::Complete,
            },
        }
    }
}

impl<T: TokenSource> WorkClient<T> {
    /// Runs one lookup per key in batches of `size`, batches concurrently (the client limits calls in flight).
    /// Errors that end the refresh are returned; others leave the batch's keys in `failed`.
    pub(crate) async fn batched<K: Clone>(
        &self,
        keys: &[K],
        size: usize,
        fragments: &str,
        lookup: impl Fn(&K) -> Field,
    ) -> Result<Answers<K>, WorkError> {
        self.batched_observing(keys, size, fragments, lookup, |key, result| {
            let (Lookup::Value { value, .. } | Lookup::Absent(value)) = result;
            (key.clone(), value)
        })
        .await
    }

    /// Consumes each raw alias at receipt. The batch collects the observer's return value.
    pub(super) async fn batched_observing<K: Clone, V>(
        &self,
        keys: &[K],
        size: usize,
        fragments: &str,
        lookup: impl Fn(&K) -> Field,
        observe: impl Fn(&K, Lookup) -> V,
    ) -> Result<Answers<K, V>, WorkError> {
        let lookup = &lookup;
        let parts = try_join_all(
            keys.chunks(size.max(1))
                .map(|chunk| self.batch(chunk, fragments, lookup, &observe)),
        )
        .await?;
        let mut answers = Answers {
            resolved: Vec::new(),
            failed: Vec::new(),
        };
        for part in parts {
            answers.resolved.extend(part.resolved);
            answers.failed.extend(part.failed);
        }
        Ok(answers)
    }

    async fn batch<K: Clone, V>(
        &self,
        chunk: &[K],
        fragments: &str,
        lookup: &impl Fn(&K) -> Field,
        observe: &impl Fn(&K, Lookup) -> V,
    ) -> Result<Answers<K, V>, WorkError> {
        match self.once(chunk, fragments, lookup, observe).await {
            Ok(answers) => Ok(answers),
            Err(error) if error.ends_refresh() => Err(error),
            Err(error) if error.splits_batch() && chunk.len() > 1 => {
                tracing::debug!(
                    size = chunk.len(),
                    ?error,
                    "a GitHub GraphQL batch failed; retrying it once as two halves"
                );
                let (first, second) = chunk.split_at(chunk.len() / 2);
                let mut answers = Answers {
                    resolved: Vec::new(),
                    failed: Vec::new(),
                };
                for half in [first, second] {
                    match self.once(half, fragments, lookup, observe).await {
                        Ok(part) => {
                            answers.resolved.extend(part.resolved);
                        }
                        Err(error) if error.ends_refresh() => return Err(error),
                        Err(error) => {
                            tracing::warn!(
                                size = half.len(),
                                ?error,
                                "half of a GitHub GraphQL batch failed again; its lookups are left out"
                            );
                            answers.failed.extend_from_slice(half);
                        }
                    }
                }
                Ok(answers)
            }
            Err(error) => {
                tracing::warn!(
                    size = chunk.len(),
                    ?error,
                    "a GitHub GraphQL batch failed; its lookups are left out"
                );
                Ok(Answers {
                    resolved: Vec::new(),
                    failed: chunk.to_vec(),
                })
            }
        }
    }

    async fn once<K: Clone, V>(
        &self,
        chunk: &[K],
        fragments: &str,
        lookup: &impl Fn(&K) -> Field,
        observe: &impl Fn(&K, Lookup) -> V,
    ) -> Result<Answers<K, V>, WorkError> {
        let lookups: Vec<Field> = chunk.iter().map(lookup).collect();
        // Q2 expands fewer than 200 connections per PR (threads, linked issues and the other top-level
        // connections). Allow two points per PR before sending, then account for GitHub's reported cost.
        let details = fragments == super::details::PULL_FRAGMENT;
        let estimate = if details { 2 * chunk.len() as u64 } else { 1 };
        self.project(fragments, &lookups, estimate, |mut data| {
            let aliases: Vec<_> = (0..chunk.len()).map(|i| format!("a{i}")).collect();
            let scoped = data.scoped_to(&aliases);
            let resolved = chunk
                .iter()
                .zip(aliases)
                .zip(&lookups)
                .map(|((key, alias), field)| {
                    observe(key, data.take_lookup(&alias, scoped, field.item_field()))
                })
                .collect();
            Answers {
                resolved,
                failed: Vec::new(),
            }
        })
        .await
    }
}
