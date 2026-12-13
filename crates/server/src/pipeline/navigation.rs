//! Source-only navigation. The caller authorizes the PR/analysis and pins both sides before entering.
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use analysis::blob::{Blob, Limits};
use analysis::tech::{SymbolDefinition, plugin_for};
use contracts::api::navigation::{SymbolCandidate, SymbolQuery, SymbolResponse};
use contracts::common::{LineSide, RepoRef};
use contracts::ids::CommitSha;
use tokio::sync::Semaphore;

use crate::github::mirror::{self, MirrorError};
use crate::pipeline::lines::{LinesError, Source};

const MIB: u64 = 1 << 20;
const WAIT: Duration = Duration::from_secs(3);
const MAX_HITS: usize = 12;
const MAX_ENTRIES: usize = 24;
static SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(2)));

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    mirror: PathBuf,
    sha: CommitSha,
    path: String,
    line: u32,
    column: u32,
}
#[derive(Clone, Debug, Default)]
struct Found {
    precise: bool,
    definitions: Vec<SymbolDefinition>,
}
static CACHE: Mutex<VecDeque<(Key, Found)>> = Mutex::new(VecDeque::new());

fn limits(total: u64) -> Limits {
    Limits {
        max_blob_bytes: MIB,
        total_bytes: total,
        timeout: WAIT,
    }
}

pub(crate) type LookupPermit = Arc<tokio::sync::OwnedSemaphorePermit>;

/// Bound preparation as well as immutable reads. The blocking parser retains a permit on cancellation.
pub(crate) async fn reserve() -> Result<LookupPermit, MirrorError> {
    Ok(Arc::new(
        tokio::time::timeout(WAIT, SLOTS.clone().acquire_owned())
            .await
            .map_err(|_| MirrorError::Timeout {
                operation: "symbol lookup",
                timeout: WAIT,
            })?
            .map_err(|_| MirrorError::ReadSlotsClosed)?,
    ))
}

async fn resolve(
    dir: &Path,
    sha: &CommitSha,
    position: &SymbolQuery,
    permit: LookupPermit,
) -> Result<Found, MirrorError> {
    let key = Key {
        mirror: dir.to_owned(),
        sha: sha.clone(),
        path: position.path.clone(),
        line: position.line,
        column: position.column,
    };
    if let Some((_, hit)) = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, _)| k == &key)
    {
        return Ok(hit.clone());
    }
    let first =
        mirror::read_blobs(dir, vec![(sha.clone(), position.path.clone())], limits(MIB)).await?;
    let Some(Blob::Content(bytes)) = first.into_iter().next() else {
        return Ok(Found::default());
    };
    let (path, line, column) = (position.path.clone(), position.line, position.column);
    let parsing = permit.clone();
    let plan = mirror::in_read_slot(move || {
        let _hold = parsing;
        plugin_for(&path).symbol_lookup(&path, std::str::from_utf8(&bytes).ok()?, line, column)
    })
    .await?;
    let Some(mut plan) = plan else {
        return Ok(Found::default());
    };
    let paths = std::mem::take(&mut plan.paths);
    let requests = paths.iter().map(|p| (sha.clone(), p.clone())).collect();
    let blobs = if paths.is_empty() {
        vec![]
    } else {
        mirror::read_blobs(dir, requests, limits(2 * MIB)).await?
    };
    let found = mirror::in_read_slot(move || {
        let _hold = permit;
        plan.paths = paths;
        let mut complete = true;
        let mut files = Vec::new();
        for (path, blob) in plan.paths.iter().zip(&blobs) {
            match blob {
                Blob::Content(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => files.push((path.as_str(), text)),
                    Err(_) => complete = false,
                },
                Blob::Missing => {}
                Blob::TooLarge { .. } | Blob::OverBudget { .. } => complete = false,
            }
        }
        let (mut definitions, parsed) = plan.resolve(files);
        complete &= parsed;
        let precise = complete && definitions.len() == 1;
        definitions.truncate(MAX_HITS);
        Found {
            precise,
            definitions,
        }
    })
    .await?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() == MAX_ENTRIES {
        cache.pop_front();
    }
    cache.push_back((key, found.clone()));
    Ok(found)
}

pub(crate) async fn read(
    source: Source<'_>,
    query: SymbolQuery,
    repository: Option<RepoRef>,
    manual: bool,
    permit: LookupPermit,
) -> Result<SymbolResponse, LinesError> {
    if source.prepass.is_not_rendered(query.side, &query.path) {
        return Err(LinesError::NotRendered);
    }
    if manual
        && !source
            .files
            .iter()
            .any(|f| f.path_on(query.side) == Some(query.path.as_str()))
    {
        return Err(LinesError::FileNotFound);
    }
    let sha = match query.side {
        LineSide::Head => &source.pr.head_sha,
        LineSide::Base => &source.pr.base_sha,
    };
    let found = resolve(source.mirror, sha, &query, permit).await?;
    let candidates = found
        .definitions
        .into_iter()
        .map(|d| {
            let in_files = source
                .files
                .iter()
                .any(|f| f.path_on(query.side) == Some(d.path.as_str()))
                && !source.prepass.is_not_rendered(query.side, &d.path);
            SymbolCandidate {
                path: d.path,
                line: d.line,
                column: d.column,
                label: d.label,
                signature: d.signature,
                documentation: d.documentation,
                in_files,
            }
        })
        .collect();
    Ok(SymbolResponse {
        commit: sha.clone(),
        repository,
        precise: found.precise,
        candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[tokio::test]
    async fn pinned_git_lookups_separate_base_and_head_and_return_exact_out_of_diff_definition() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(dir.path())
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/lib.rs"), "mod user; mod api;").unwrap();
        fs::write(
            dir.path().join("src/user.rs"),
            "use crate::api::target as call;\nfn run(){ call(); }",
        )
        .unwrap();
        let put = |doc: &str| {
            fs::write(dir.path().join("src/api.rs"), doc).unwrap();
            git(&["add", "src"]);
            git(&["commit", "-qm", "fixture"]);
            CommitSha(git(&["rev-parse", "HEAD"]))
        };
        let base = put("/// Previous.\npub fn target(){}");
        let head = put("\n/// Current.\npub fn target(){}");
        for (sha, line, doc, side) in [
            (&base, 2, "Previous.", LineSide::Base),
            (&head, 3, "Current.", LineSide::Head),
            (&base, 2, "Previous.", LineSide::Base),
        ] {
            let q = SymbolQuery {
                path: "src/user.rs".into(),
                side,
                line: 2,
                column: 10,
            };
            let found = resolve(dir.path(), sha, &q, reserve().await.unwrap())
                .await
                .unwrap();
            assert!(found.precise);
            assert_eq!(found.definitions[0].path, "src/api.rs");
            assert_eq!(found.definitions[0].line, line);
            assert_eq!(found.definitions[0].documentation, doc);
        }
    }
}

/// Optional real-revision budget check, run against a read-only mirror of Platform with PR 6036's objects.
#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
#[ignore = "requires DIFFPILOT_NAV_CORPUS with dashpay/platform#6036 Git objects"]
async fn platform_navigation_budget() {
    let dir = PathBuf::from(std::env::var_os("DIFFPILOT_NAV_CORPUS").expect("corpus path"));
    let base = CommitSha("dbbfb45c8874dde6d61a6407883841dea937e5f1".into());
    let head = CommitSha("e0326678387e66922d9221eb894cdb7086f09043".into());
    let query = |line, column| SymbolQuery {
        path: "packages/rs-platform-wallet-ffi/src/persistence.rs".into(),
        side: LineSide::Head,
        line,
        column,
    };
    let read = async |sha: &CommitSha, q: SymbolQuery, expected: u32| {
        let start = std::time::Instant::now();
        let found = resolve(&dir, sha, &q, reserve().await.unwrap())
            .await
            .unwrap();
        assert!(found.precise, "{found:?}");
        assert_eq!(found.definitions[0].line, expected);
        start.elapsed().as_micros()
    };
    let cold = read(&base, query(5223, 28), 5275).await;
    let warm = read(&base, query(5223, 28), 5275).await;
    let (a, b) = tokio::join!(
        read(&base, query(2649, 26), 5559),
        read(&head, query(2649, 26), 5558)
    );
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let peak = status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<usize>()
        .unwrap();
    println!(
        "lookup cold_us={cold} warm_us={warm} concurrent_us=[{a},{b}] process_peak_kib={peak}"
    );
    assert!(
        peak < 64 * 1024,
        "64 MiB navigation process budget exceeded"
    );
}
