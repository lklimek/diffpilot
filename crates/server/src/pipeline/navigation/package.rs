//! Bounded target and module evidence for a position at one pinned commit.
use super::ctags::{Discovery, Error as CtagsError};
use super::{Found, LinesError, LookupPermit, MAX_HITS, MIB, WAIT, limits, mirror, parse_in_slot};
use analysis::blob::{self, Blob, Limits};
use analysis::tech::{DeclarationIndex, SymbolLookup};
use contracts::ids::CommitSha;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
enum EvidenceError {
    #[error("symbol processing budget exhausted")]
    Budget,
    #[error("incomplete pinned source evidence")]
    Incomplete,
    #[error(transparent)]
    Git(#[from] blob::BlobError),
}

impl EvidenceError {
    fn discovery(plan: &SymbolLookup) -> Self {
        if plan.processing_exhausted() {
            Self::Budget
        } else {
            Self::Incomplete
        }
    }
}

fn read(
    repo: &Path,
    revision: &CommitSha,
    names: &[String],
    limits: Limits,
) -> Result<Vec<Blob>, EvidenceError> {
    let requests: Vec<_> = names.iter().map(|p| (revision, p.as_str())).collect();
    let until = std::time::Instant::now() + limits.timeout;
    let left = || until.saturating_duration_since(std::time::Instant::now());
    let blobs = blob::read_blobs(repo, &requests, limits)?;
    let parents = names
        .iter()
        .zip(&blobs)
        .filter(|(_, b)| matches!(b, Blob::Missing))
        .filter_map(|(p, _)| p.rsplit_once('/').map(|(d, _)| d));
    blob::pinned_directories(repo, revision, parents, left())?.ok_or(EvidenceError::Incomplete)?;
    let content: Vec<_> = names
        .iter()
        .zip(&blobs)
        .filter_map(|(p, b)| matches!(b, Blob::Content(_)).then_some(p.as_str()))
        .collect();
    let regular = blob::regular_blob_paths(repo, revision, &content, left())?;
    (regular.len() == content.len())
        .then_some(blobs)
        .ok_or(EvidenceError::Incomplete)
}

// The permit remains with any blocking work after cancellation of the HTTP request.
async fn evidence<T: Send + 'static>(
    dir: &Path,
    sha: &CommitSha,
    permit: LookupPermit,
    f: impl FnOnce(&Path, &CommitSha) -> Result<T, EvidenceError> + Send + 'static,
) -> Result<Option<T>, LinesError> {
    let (repo, rev) = (dir.to_owned(), sha.clone());
    match mirror::in_read_slot(move || {
        let _hold = permit;
        f(&repo, &rev)
    })
    .await?
    {
        Ok(value) => Ok(Some(value)),
        Err(EvidenceError::Incomplete) => Ok(None),
        Err(EvidenceError::Budget) => Err(LinesError::SymbolBudget),
        Err(EvidenceError::Git(error)) => {
            Err(mirror::blob_error(error, "read Rust target evidence", WAIT).into())
        }
    }
}

#[derive(Default)]
pub(super) struct Sources {
    pub(super) manifests: Vec<(String, Arc<[u8]>)>,
    pub(super) paths: Vec<String>,
    declarations: DeclarationIndex,
    pub(super) blobs: Vec<Blob>,
}

impl Sources {
    fn documents(&self) -> Option<Vec<(&str, &str)>> {
        self.manifests
            .iter()
            .map(|(p, b)| Some((p.as_str(), std::str::from_utf8(b).ok()?)))
            .collect()
    }

    pub(super) fn resolve(&self, plan: &mut SymbolLookup) -> Option<Found> {
        plan.paths.clone_from(&self.paths);
        let mut complete = true;
        let mut files = self.documents()?;
        for (path, blob) in self.paths.iter().zip(&self.blobs) {
            match blob {
                Blob::Content(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => files.push((path.as_str(), text)),
                    Err(_) => complete = false,
                },
                Blob::Missing => {}
                Blob::TooLarge { .. } | Blob::OverBudget { .. } => complete = false,
            }
        }
        let (mut definitions, parsed) = plan.resolve_indexed_round(files, &self.declarations)?;
        let precise = complete && parsed && definitions.len() == 1;
        definitions.truncate(MAX_HITS);
        Some(Found {
            precise,
            definitions,
        })
    }
}

pub(super) async fn prepare_manifests(
    dir: &Path,
    sha: &CommitSha,
    mut plan: SymbolLookup,
    permit: LookupPermit,
) -> Result<Option<(SymbolLookup, Sources)>, LinesError> {
    let mut sources = Sources::default();
    let mut names = plan.manifests();
    if !names.is_empty() {
        let prepared = evidence(dir, sha, permit, move |repo, rev| {
            use EvidenceError::Incomplete;
            let mut limits = Limits {
                max_blob_bytes: 64 * 1024,
                total_bytes: 128 * 1024,
                timeout: WAIT,
            };
            let mut list_slots = 4;
            let mut read_slots = 12;
            for pass in 0..2 {
                read_slots = usize::checked_sub(read_slots, names.len()).ok_or(Incomplete)?;
                let blobs = read(repo, rev, &names, limits)?;
                for (p, b) in names.drain(..).zip(blobs) {
                    match b {
                        Blob::Content(bytes) => {
                            limits.total_bytes -= bytes.len() as u64;
                            sources.manifests.push((p, bytes));
                        }
                        Blob::Missing if pass == 0 => {}
                        _ => plan.mark_workspace_partial(),
                    }
                }
                if pass == 1 {
                    break;
                }
                let docs = sources.documents().ok_or(Incomplete)?;
                let dirs = plan
                    .member_directories(&docs)
                    .ok_or_else(|| EvidenceError::discovery(&plan))?;
                let Some(left) = usize::checked_sub(list_slots, dirs.len()) else {
                    plan.mark_workspace_partial();
                    break;
                };
                list_slots = left;
                let Some(entries) = blob::shallow_entries(repo, rev, &dirs, 4, WAIT)? else {
                    plan.mark_workspace_partial();
                    break;
                };
                names = plan
                    .member_paths(&docs, &entries)
                    .ok_or_else(|| EvidenceError::discovery(&plan))?;
                names.retain(|m| !docs.iter().any(|(p, _)| *p == m));
                if names.len() > read_slots {
                    plan.mark_workspace_partial();
                    break;
                }
                if names.is_empty() {
                    break;
                }
            }
            let docs = sources.documents().ok_or(Incomplete)?;
            let dirs = plan
                .package_directories(&docs)
                .ok_or_else(|| EvidenceError::discovery(&plan))?;
            let entries = blob::shallow_entries(repo, rev, &dirs, list_slots, WAIT)?
                .unwrap_or_else(|| {
                    plan.mark_workspace_partial();
                    Vec::new()
                });
            plan.paths = plan
                .package_paths(&docs, &entries)
                .ok_or_else(|| EvidenceError::discovery(&plan))?;
            Ok((plan, sources))
        })
        .await?;
        let Some(prepared) = prepared else {
            return Ok(None);
        };
        (plan, sources) = prepared;
    }
    Ok(Some((plan, sources)))
}

pub(super) async fn load_blobs(
    dir: &Path,
    sha: &CommitSha,
    paths: Vec<String>,
    remaining: u64,
    permit: LookupPermit,
) -> Result<Option<(Vec<String>, Vec<Blob>)>, LinesError> {
    evidence(dir, sha, permit, move |repo, rev| {
        let blobs = read(repo, rev, &paths, limits(remaining))?;
        Ok((paths, blobs))
    })
    .await
}

pub(super) enum Outcome {
    Complete(Found),
    Uncached(Found),
}

pub(super) async fn lookup(
    dir: &Path,
    sha: &CommitSha,
    plan: SymbolLookup,
    permit: LookupPermit,
    bin: Option<&Path>,
    origin: &str,
) -> Result<Outcome, LinesError> {
    let Some((mut plan, mut sources)) = prepare_manifests(dir, sha, plan, permit.clone()).await?
    else {
        return Ok(Outcome::Uncached(Found::default()));
    };
    let mut remaining = 2 * MIB;
    let mut follow_up = false;
    let mut discovery = Some(Discovery::default());
    loop {
        let paths = std::mem::take(&mut plan.paths);
        if !paths.is_empty() {
            let Some((paths, blobs)) =
                load_blobs(dir, sha, paths, remaining, permit.clone()).await?
            else {
                return Ok(Outcome::Uncached(Found::default()));
            };
            for blob in &blobs {
                if let Blob::Content(bytes) = blob {
                    remaining = remaining.saturating_sub(bytes.len() as u64);
                }
            }
            if let (Some(worker), Some(bin)) = (&mut discovery, bin) {
                match worker
                    .index(bin, &paths, &blobs, &mut sources.declarations)
                    .await
                {
                    Ok(()) => {}
                    Err(CtagsError::Budget) => return Err(LinesError::SymbolBudget),
                    Err(error) => {
                        tracing::warn!(%error, "Rust declaration discovery unavailable");
                        sources.declarations.clear();
                        discovery = None;
                    }
                }
            }
            sources.paths.extend(paths);
            sources.blobs.extend(blobs);
        }
        let parsing = !sources.manifests.is_empty()
            || sources.blobs.iter().any(|b| matches!(b, Blob::Content(_)));
        let collect = move || {
            let result = sources.resolve(&mut plan);
            (result, plan, sources)
        };
        let (result, next, loaded) = if parsing {
            parse_in_slot(permit.clone(), collect).await?
        } else {
            collect()
        };
        let mut result = result.ok_or(LinesError::SymbolBudget)?;
        if follow_up || next.paths.is_empty() || remaining == 0 {
            return if discovery.is_some() {
                Ok(Outcome::Complete(result))
            } else {
                result.definitions.retain(|d| d.path == origin);
                result.precise &= result.definitions.len() == 1;
                Ok(Outcome::Uncached(result))
            };
        }
        plan = next;
        sources = loaded;
        follow_up = true;
    }
}
