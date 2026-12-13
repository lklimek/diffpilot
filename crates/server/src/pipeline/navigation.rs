//! Source-only navigation. The caller authorizes the PR/analysis and pins both sides before entering.
mod ctags;
#[cfg(test)]
mod ctags_bench_tests;
mod package;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use analysis::blob::{Blob, Limits};
use analysis::tech::{SymbolDefinition, SymbolLookup, plugin_for};
use contracts::api::navigation::{SymbolCandidate, SymbolQuery, SymbolResponse};
use contracts::common::{LineSide, RepoRef};
use contracts::ids::CommitSha;
use tokio::sync::Semaphore;

use crate::github::mirror::{self, MirrorError};
use crate::pipeline::lines::LinesError;

const MIB: u64 = 1 << 20;
const WAIT: Duration = Duration::from_secs(3);
const MAX_HITS: usize = 12;
const MAX_ENTRIES: usize = 24;
#[cfg(all(test, target_os = "linux"))]
const NAVIGATION_RSS_BUDGET_KIB: usize = 128 * 1024;
static SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(2)));

// Construct one syntax tree at a time; blob reads and cached positions remain concurrent.
static PARSER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
/// A position cache belongs to one application and its declaration discovery backend.
#[derive(Clone, Debug)]
pub(crate) struct Resolver {
    bin: Option<PathBuf>,
    cache: Arc<tokio::sync::Mutex<VecDeque<(Key, Found)>>>,
}

impl Default for Resolver {
    fn default() -> Self {
        Self::new(Some("/usr/bin/ctags-universal".into()))
    }
}

impl Resolver {
    pub(crate) fn new(bin: Option<PathBuf>) -> Self {
        Self {
            bin,
            cache: Default::default(),
        }
    }
}

fn limits(total: u64) -> Limits {
    Limits {
        max_blob_bytes: MIB,
        total_bytes: total,
        timeout: WAIT,
    }
}

pub(crate) type LookupPermit = Arc<tokio::sync::OwnedSemaphorePermit>;

/// Bound preparation and immutable reads. Blocking reads and parsing retain admission on cancellation.
pub(crate) async fn reserve() -> Result<LookupPermit, MirrorError> {
    reserve_after(std::future::ready(()))
        .await
        .map(|(_, permit)| permit)
}

/// Bound the combined wait for a revision election and a lookup slot.
pub(crate) async fn reserve_after<T>(
    turn: impl Future<Output = T>,
) -> Result<(T, LookupPermit), MirrorError> {
    reserve_on(&SLOTS, turn).await
}

/// Share a single deadline for the supplied election and semaphore.
pub(crate) async fn reserve_on<T>(
    slots: &Arc<Semaphore>,
    turn: impl Future<Output = T>,
) -> Result<(T, LookupPermit), MirrorError> {
    tokio::time::timeout(WAIT, async {
        let turn = turn.await;
        let permit = slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| MirrorError::ReadSlotsClosed)?;
        Ok((turn, Arc::new(permit)))
    })
    .await
    .map_err(|_| MirrorError::Timeout {
        operation: "symbol lookup",
        timeout: WAIT,
    })?
}

async fn parse_in_slot<T: Send + 'static>(
    permit: LookupPermit,
    parse: impl FnOnce() -> T + Send + 'static,
) -> Result<T, MirrorError> {
    let parser = tokio::time::timeout(WAIT, PARSER.lock())
        .await
        .map_err(|_| MirrorError::Timeout {
            operation: "Rust parser",
            timeout: WAIT,
        })?;
    mirror::in_read_slot(move || {
        let _hold = (permit, parser);
        parse()
    })
    .await
}

impl Resolver {
    async fn resolve(
        &self,
        dir: &Path,
        sha: &CommitSha,
        position: &SymbolQuery,
        permit: LookupPermit,
    ) -> Result<Found, LinesError> {
        let key = Key {
            mirror: dir.to_owned(),
            sha: sha.clone(),
            path: position.path.clone(),
            line: position.line,
            column: position.column,
        };
        {
            let mut cache = self.cache.lock().await;
            if let Some(at) = cache.iter().position(|(existing, _)| existing == &key)
                && let Some(entry) = cache.remove(at)
            {
                let hit = entry.1.clone();
                cache.push_back(entry);
                return Ok(hit);
            }
        }
        let (repo, rev, origin) = (dir.to_owned(), sha.clone(), position.path.clone());
        let read_permit = permit.clone();
        let first = mirror::in_read_slot(move || {
            let _hold = read_permit;
            analysis::blob::read_blobs(&repo, &[(&rev, &origin)], limits(MIB))
        })
        .await?
        .map_err(|error| mirror::blob_error(error, "cat-file", WAIT))?;
        let Some(Blob::Content(bytes)) = first.into_iter().next() else {
            return Ok(Found::default());
        };
        let (path, line, column) = (position.path.clone(), position.line, position.column);
        let plan = parse_in_slot(permit.clone(), move || {
            plugin_for(&path).symbol_lookup(&path, std::str::from_utf8(&bytes).ok()?, line, column)
        })
        .await?;
        let Some(plan) = plan else {
            return Ok(Found::default());
        };
        self.confirm(dir, sha, key, plan, permit).await
    }

    async fn confirm(
        &self,
        dir: &Path,
        sha: &CommitSha,
        key: Key,
        plan: SymbolLookup,
        permit: LookupPermit,
    ) -> Result<Found, LinesError> {
        let found =
            match package::lookup(dir, sha, plan, permit, self.bin.as_deref(), &key.path).await? {
                package::Outcome::Complete(found) => found,
                package::Outcome::Uncached(found) => return Ok(found),
            };
        let mut cache = self.cache.lock().await;
        cache.retain(|(existing, _)| existing != &key);
        if cache.len() == MAX_ENTRIES {
            cache.pop_front();
        }
        cache.push_back((key, found.clone()));
        Ok(found)
    }
}

/// The only revision metadata a Rust hover needs. Missing paths are outside Files, false entries are hidden.
#[derive(Debug, Default)]
pub(crate) struct Visibility {
    head: std::collections::BTreeMap<String, bool>,
    base: std::collections::BTreeMap<String, bool>,
}
impl Visibility {
    fn side(&self, side: LineSide) -> &std::collections::BTreeMap<String, bool> {
        match side {
            LineSide::Head => &self.head,
            LineSide::Base => &self.base,
        }
    }
    fn side_mut(&mut self, side: LineSide) -> &mut std::collections::BTreeMap<String, bool> {
        match side {
            LineSide::Head => &mut self.head,
            LineSide::Base => &mut self.base,
        }
    }
    pub(crate) fn from_diff(
        files: &[analysis::diff::FileDiff],
        prepass: &analysis::prepass::Prepass,
    ) -> Self {
        let mut out = Self::default();
        for file in files {
            for side in [LineSide::Head, LineSide::Base] {
                if let Some(path) = file.path_on(side) {
                    out.side_mut(side).insert(path.to_owned(), true);
                }
            }
        }
        for item in &prepass.not_rendered {
            out.side_mut(item.side).insert(item.file.clone(), false);
        }
        out
    }
}

#[derive(Debug)]
pub(crate) struct Prepared {
    pub(crate) base_sha: CommitSha,
    pub(crate) mirror: PathBuf,
    pub(crate) visibility: Visibility,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Revision {
    Analysis(contracts::ids::AnalysisId, CommitSha, CommitSha),
    Manual {
        tenant: String,
        pr_id: i64,
        repo_github_id: i64,
        base_tip: CommitSha,
        head: CommitSha,
    },
}
type PreparedCell = Arc<tokio::sync::OnceCell<Arc<Prepared>>>;

/// Four immutable, recently used revisions per application. Cached data excludes hunks, blobs and ASTs.
#[derive(Default, Clone, Debug)]
pub(crate) struct Views(Arc<Mutex<VecDeque<(Revision, PreparedCell)>>>);
impl Views {
    fn cell(&self, key: &Revision, insert: bool) -> Option<PreparedCell> {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = entries.iter().position(|(candidate, _)| candidate == key) {
            let entry = entries.remove(at)?;
            let cell = entry.1.clone();
            entries.push_back(entry);
            return Some(cell);
        }
        if !insert {
            return None;
        }
        if entries.len() == 4 {
            let idle = entries
                .iter()
                .position(|(_, cell)| cell.get().is_some() || Arc::strong_count(cell) == 1)?;
            entries.remove(idle);
        }
        let cell = PreparedCell::default();
        entries.push_back((key.clone(), cell.clone()));
        Some(cell)
    }

    pub(crate) fn ready(&self, key: &Revision) -> Option<Arc<Prepared>> {
        self.cell(key, false)?.get().cloned()
    }

    pub(crate) fn publish(&self, key: Revision, value: Arc<Prepared>) {
        if let Some(cell) = self.cell(&key, true) {
            let _ = cell.set(value);
        }
    }

    pub(crate) async fn get(
        &self,
        state: &crate::state::AppState,
        summary: &contracts::api::analyses::AnalysisSummary,
    ) -> Result<Arc<Prepared>, LinesError> {
        let key = Revision::Analysis(
            summary.id,
            summary.pr.base_sha.clone(),
            summary.pr.head_sha.clone(),
        );
        let cell = self.cell(&key, true).unwrap_or_default();
        cell.get_or_try_init(|| async {
            let (mirror, files) = super::pr_diff(state, summary).await?;
            let prepass = super::prepass::ensure_for_read(state, summary, &mirror, &files).await?;
            Ok::<_, LinesError>(Arc::new(Prepared {
                base_sha: summary.pr.base_sha.clone(),
                mirror,
                visibility: Visibility::from_diff(&files, &prepass),
            }))
        })
        .await
        .cloned()
    }
}

/// A dropped HTTP future detaches preparation. Lookup and cache publication stay with the HTTP future.
pub(crate) async fn finish<T: Send + 'static>(
    permit: LookupPermit,
    work: impl Future<Output = T> + Send + 'static,
) -> Result<T, MirrorError> {
    use tracing::instrument::WithSubscriber;
    tokio::spawn(
        async move {
            let _hold = permit;
            work.await
        }
        .with_current_subscriber(),
    )
    .await
    .map_err(MirrorError::Task)
}

fn project_response(
    sha: &CommitSha,
    repository: Option<RepoRef>,
    visibility: &Visibility,
    side: LineSide,
    found: Found,
) -> SymbolResponse {
    let membership = visibility.side(side);
    let candidates: Vec<_> = found
        .definitions
        .into_iter()
        .filter_map(|d| {
            let in_files = match membership.get(&d.path) {
                Some(false) => return None,
                Some(true) => true,
                None => false,
            };
            Some(SymbolCandidate {
                path: d.path,
                line: d.line,
                column: d.column,
                label: d.label,
                signature: d.signature,
                documentation: d.documentation,
                in_files,
            })
        })
        .collect();
    SymbolResponse {
        commit: sha.clone(),
        repository,
        precise: found.precise && candidates.len() == 1,
        candidates,
    }
}

impl Resolver {
    pub(crate) async fn read(
        &self,
        view: &Prepared,
        pr: &contracts::api::pr::PrSummary,
        query: SymbolQuery,
        repository: Option<RepoRef>,
        manual: bool,
        permit: LookupPermit,
    ) -> Result<SymbolResponse, LinesError> {
        let membership = view.visibility.side(query.side);
        match membership.get(&query.path) {
            Some(false) => return Err(LinesError::NotRendered),
            None if manual => return Err(LinesError::FileNotFound),
            _ => {}
        }
        let sha = match query.side {
            LineSide::Head => &pr.head_sha,
            LineSide::Base => &pr.base_sha,
        };
        let found = self.resolve(&view.mirror, sha, &query, permit).await?;
        Ok(project_response(
            sha,
            repository,
            &view.visibility,
            query.side,
            found,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[test]
    fn visibility_tracks_both_sides_of_renames_and_hidden_destinations() {
        use analysis::diff::{FileDiff, FileStatus};
        use analysis::prepass::{NotRendered, NotRenderedReason, prepass};

        let repo = RepoRef {
            owner: "test".into(),
            name: "fixture".into(),
        };
        let files = [("old.txt", "new.rs"), ("old.rs", "new.txt")].map(|(old, new)| FileDiff {
            old_path: Some(old.into()),
            path: new.into(),
            status: FileStatus::Renamed,
            binary: false,
            hunks: vec![],
        });
        let mut data = prepass(&repo, &files, &[], &|_, _| None).unwrap();
        for path in ["hidden.rs", "hidden.rs.txt"] {
            data.not_rendered.push(NotRendered {
                file: path.into(),
                side: LineSide::Base,
                reason: NotRenderedReason::Generated,
            });
        }
        let visible = Visibility::from_diff(&files, &data);
        assert_eq!(
            visible.head.into_iter().collect::<Vec<_>>(),
            [("new.rs".into(), true), ("new.txt".into(), true)]
        );
        assert_eq!(
            visible.base.into_iter().collect::<Vec<_>>(),
            [
                ("hidden.rs".into(), false),
                ("hidden.rs.txt".into(), false),
                ("old.rs".into(), true),
                ("old.txt".into(), true),
            ]
        );
    }

    #[tokio::test]
    async fn cancellation_keeps_the_permit_until_the_admitted_operation_finishes() {
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = Arc::new(semaphore.clone().acquire_owned().await.unwrap());
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        let request = tokio::spawn(finish(permit, async move {
            started.send(()).unwrap();
            gate.await.unwrap();
        }));
        waiting.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(semaphore.try_acquire().is_err());
        release.send(()).unwrap();
        let _free = tokio::time::timeout(WAIT, semaphore.acquire())
            .await
            .unwrap()
            .unwrap();
    }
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
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            r#"mod user; #[path="api.inc"] mod api;"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("src/user.rs"),
            "use crate::api::target as call;\nfn run(){ call(); }",
        )
        .unwrap();
        let put = |doc: &str| {
            fs::write(dir.path().join("src/api.inc"), doc).unwrap();
            git(&["add", "src", "Cargo.toml"]);
            git(&["commit", "-qm", "fixture"]);
            CommitSha(git(&["rev-parse", "HEAD"]))
        };
        let base = put("/// Previous.\npub fn target(){}");
        let resolver = Resolver::new(None);
        let head = put("\n/// Current.\npub fn target(){}");
        let cold = Key {
            mirror: dir.path().to_owned(),
            sha: base.clone(),
            path: "src/user.rs".into(),
            line: 2,
            column: 10,
        };
        // A plan with no processing time left fails in the real confirmation and cache path.
        let mut exhausted = SymbolLookup::default();
        exhausted.paths.push("src/api.rs".to_owned());
        assert!(matches!(
            resolver
                .confirm(dir.path(), &base, cold, exhausted, reserve().await.unwrap())
                .await,
            Err(LinesError::SymbolBudget)
        ));
        // The identical pinned position below can still reach Git and return an exact result.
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
            let found = resolver
                .resolve(dir.path(), sha, &q, reserve().await.unwrap())
                .await
                .unwrap();
            assert!(found.precise);
            assert_eq!(found.definitions[0].path, "src/api.inc");
            assert_eq!(found.definitions[0].line, line);
            assert_eq!(found.definitions[0].documentation, doc);
        }
        let pr = contracts::api::pr::PrSummary {
            repo: RepoRef {
                owner: "test".into(),
                name: "fixture".into(),
            },
            number: 1,
            title: "Test".into(),
            author: "test".into(),
            html_url: String::new(),
            base_sha: base,
            head_sha: head,
        };
        use analysis::diff::{FileDiff, FileStatus};
        use analysis::prepass::{NotRendered, NotRenderedReason, prepass};
        let files = ["src/user.rs", "src/api.inc"].map(|path| FileDiff {
            path: path.into(),
            old_path: None,
            status: FileStatus::Modified,
            binary: false,
            hunks: vec![],
        });
        let mut prepass = prepass(&pr.repo, &files, &[], &|_, _| None).unwrap();
        prepass.not_rendered.push(NotRendered {
            file: "src/api.inc".into(),
            side: LineSide::Head,
            reason: NotRenderedReason::Generated,
        });
        let mut view = Prepared {
            base_sha: pr.base_sha.clone(),
            mirror: dir.path().to_owned(),
            visibility: Visibility::from_diff(&files, &prepass),
        };
        let query = SymbolQuery {
            path: "src/user.rs".into(),
            side: LineSide::Head,
            line: 2,
            column: 10,
        };
        for manual in [true, false] {
            for side in [LineSide::Head, LineSide::Base] {
                let position = SymbolQuery {
                    side,
                    ..query.clone()
                };
                let response = resolver
                    .read(&view, &pr, position, None, manual, reserve().await.unwrap())
                    .await
                    .unwrap();
                if side == LineSide::Head {
                    assert!(!response.precise && response.candidates.is_empty());
                } else {
                    assert!(response.precise && response.candidates[0].in_files);
                    assert_eq!(response.candidates[0].documentation, "Previous.");
                    assert_eq!(response.candidates[0].path, "src/api.inc");
                }
            }
        }
        view.visibility.head.insert("src/user.rs".into(), false);
        assert!(matches!(
            resolver
                .read(&view, &pr, query, None, true, reserve().await.unwrap())
                .await,
            Err(LinesError::NotRendered)
        ));
    }
}

/// Optional real-revision budget check, run against a read-only mirror of Platform with PR 6036's objects.
#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
#[ignore = "requires DIFFPILOT_NAV_CORPUS with dashpay/platform#6036 Git objects"]
async fn platform_navigation_budget() {
    let resolver = Resolver::new(None);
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
        let found = resolver
            .resolve(&dir, sha, &q, reserve().await.unwrap())
            .await
            .unwrap();
        assert!(found.precise, "{found:?}");
        assert_eq!(found.definitions[0].line, expected);
        start.elapsed().as_micros()
    };
    let memory = || {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let kib = |key: &str| {
            status
                .lines()
                .find(|line| line.starts_with(key))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<usize>()
                .unwrap()
        };
        (kib("VmRSS:"), kib("VmHWM:"))
    };
    let initial = memory();
    let cold = read(&base, query(5223, 28), 5275).await;
    let after_cold = memory();
    let warm = read(&base, query(5223, 28), 5275).await;
    let (a, b) = tokio::join!(
        read(&base, query(2649, 26), 5559),
        read(&head, query(2649, 26), 5558)
    );
    let after_pair = memory();
    let cross_file = SymbolQuery {
        path: "packages/rs-platform-wallet-ffi/src/invitation_persistence.rs".into(),
        side: LineSide::Head,
        line: 59,
        column: 54,
    };
    let found = resolver
        .resolve(&dir, &head, &cross_file, reserve().await.unwrap())
        .await
        .unwrap();
    assert!(!found.precise, "{found:?}");
    let [target] = found.definitions.as_slice() else {
        panic!("{found:?}")
    };
    assert_eq!(
        target.path,
        "packages/rs-platform-wallet-ffi/src/asset_lock_persistence.rs"
    );
    assert_eq!(target.line, 147);
    assert!(target.documentation.contains("4-byte little-endian vout"));
    let peak = memory().1;
    let budget_pass = peak < NAVIGATION_RSS_BUDGET_KIB;
    println!(
        "lookup cold_us={cold} warm_us={warm} concurrent_us=[{a},{b}] process_rss_hwm_kib initial={initial:?} after_cold={after_cold:?} after_pair={after_pair:?} peak_hwm_kib={peak} budget_128mib_pass={budget_pass}"
    );
    assert!(
        budget_pass,
        "128 MiB navigation process budget exceeded: peak={peak} KiB, budget={NAVIGATION_RSS_BUDGET_KIB} KiB"
    );
}
