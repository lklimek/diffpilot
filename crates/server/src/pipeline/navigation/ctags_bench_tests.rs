//! Reproducible Platform benchmark and contract harness for the Universal Ctags 6.2.1 hybrid.
//!
//! Reproduction (Linux, Platform PR 6036 corpus + pinned Universal Ctags 6.2.1 binary):
//! - `DIFFPILOT_CTAGS_BIN=/path/to/ctags-universal cargo test -p server --lib pipeline::navigation::ctags_bench_tests::real_ctags_binary_contract_suite -- --ignored --nocapture`
//! - `DIFFPILOT_NAV_CORPUS=/data/tmp/platform-pin-cache cargo test -p server --lib pipeline::navigation::ctags_bench_tests::platform_baseline_benchmark -- --ignored --nocapture`
//! - `DIFFPILOT_NAV_CORPUS=/data/tmp/platform-pin-cache DIFFPILOT_CTAGS_BIN=/path/to/ctags-universal cargo test -p server --lib pipeline::navigation::ctags_bench_tests::platform_ctags_hybrid_benchmark -- --ignored --nocapture`

#[cfg(target_os = "linux")]
use super::NAVIGATION_RSS_BUDGET_KIB;
use super::package::{load_blobs, prepare_manifests};
use super::{
    Found, Key, LinesError, LookupPermit, MAX_HITS, MIB, Resolver, Visibility, finish, limits,
    mirror, parse_in_slot, project_response, reserve,
};
use analysis::blob::Blob;
use analysis::tech::plugin_for;
use contracts::{api::navigation::SymbolQuery, common::LineSide, ids::CommitSha};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(target_os = "linux")]
use std::process::Stdio;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;
#[cfg(target_os = "linux")]
use tokio::io::BufReader;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
#[cfg(target_os = "linux")]
use tokio::process::{Child, ChildStdin, ChildStdout, Command as AsyncCommand};
#[cfg(target_os = "linux")]
use tokio::sync::Notify;
use tokio::sync::oneshot;

const PINNED_VER: &str = "Universal Ctags 6.2.1";
const REQ_FEATURES: &[&str] = &["json", "interactive", "sandbox"];
#[cfg(target_os = "linux")]
const CTAGS_ARGS: &[&str] = &[
    "--options=NONE",
    "--_interactive=sandbox",
    "--languages=Rust",
    "--fields=+neKKSZatpirm",
    "--sort=no",
];
#[cfg(target_os = "linux")]
const PLATFORM_BASE: &str = "dbbfb45c8874dde6d61a6407883841dea937e5f1";
#[cfg(target_os = "linux")]
const PLATFORM_HEAD: &str = "e0326678387e66922d9221eb894cdb7086f09043";
#[cfg(target_os = "linux")]
const CROSS_QUERIES: [(&str, u32, u32); 5] = [
    (
        "packages/rs-platform-wallet-ffi/src/invitation_persistence.rs",
        59,
        54,
    ),
    (
        "packages/rs-platform-wallet-ffi/src/persistence.rs",
        3201,
        36,
    ),
    (
        "packages/rs-platform-wallet-ffi/src/persistence.rs",
        3227,
        36,
    ),
    (
        "packages/rs-platform-wallet-ffi/src/persistence.rs",
        6611,
        24,
    ),
    (
        "packages/rs-platform-wallet-ffi/src/persistence.rs",
        6650,
        24,
    ),
];

#[derive(Debug, thiserror::Error)]
enum CtagsError {
    #[error("ctags io: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported ctags version: {0}")]
    Version(String),
    #[error("missing ctags feature: {0}")]
    Feature(&'static str),
    #[error("ctags budget exhausted: {0}")]
    Budget(&'static str),
    #[error("ctags protocol error: {0}")]
    Protocol(String),
}
impl From<CtagsError> for LinesError {
    fn from(_: CtagsError) -> Self {
        LinesError::SymbolBudget
    }
}

#[derive(Clone, Debug)]
struct CtagsBudget {
    max_input_bytes: usize,
    max_output_bytes: usize,
    max_tags: usize,
    max_files: usize,
    wall_time: Duration,
}
impl Default for CtagsBudget {
    fn default() -> Self {
        Self {
            max_input_bytes: 2 * MIB as usize,
            max_output_bytes: 2 * MIB as usize,
            max_tags: 50_000,
            max_files: 96,
            wall_time: Duration::from_secs(2),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct CompactIndex {
    paths: Vec<String>,
    tags: Vec<(u32, String)>,
    input_bytes: usize,
    output_bytes: usize,
}
impl CompactIndex {
    fn files_with_name(&self, name: &str) -> BTreeSet<String> {
        let bare = name.strip_prefix("r#").unwrap_or(name);
        self.tags
            .iter()
            .filter(|(_, n)| n == bare)
            .filter_map(|(i, _)| self.paths.get(*i as usize).cloned())
            .collect()
    }
    #[cfg(target_os = "linux")]
    fn heap_bytes(&self) -> usize {
        self.paths
            .iter()
            .map(|p| p.capacity() + size_of::<String>())
            .sum::<usize>()
            + self
                .tags
                .iter()
                .map(|(_, n)| size_of::<(u32, String)>() + n.capacity())
                .sum::<usize>()
    }
}

type IndexKey = (PathBuf, CommitSha, Vec<String>);

#[derive(Default)]
struct HybridCache {
    indexes: Mutex<HashMap<IndexKey, Arc<CompactIndex>>>,
    results: Mutex<Vec<(Key, Found)>>,
}
impl HybridCache {
    fn get_result(&self, key: &Key) -> Option<Found> {
        self.results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }
    fn put_result(&self, key: Key, val: Found) {
        let mut r = self.results.lock().unwrap_or_else(|e| e.into_inner());
        r.retain(|(k, _)| k != &key);
        if r.len() == 24 {
            r.remove(0);
        }
        r.push((key, val));
    }
    fn counts(&self) -> (usize, usize) {
        (
            self.indexes.lock().unwrap_or_else(|e| e.into_inner()).len(),
            self.results.lock().unwrap_or_else(|e| e.into_inner()).len(),
        )
    }
}

fn parse_version_and_features(out: &str) -> Result<(String, Vec<String>), CtagsError> {
    let ver = out
        .lines()
        .find(|l| l.starts_with("Universal Ctags "))
        .unwrap_or_default()
        .trim();
    let exact_ver = ver
        .strip_prefix(PINNED_VER)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', ',', '(']));
    if !exact_ver {
        return Err(CtagsError::Version(
            if ver.is_empty() { out.trim() } else { ver }.into(),
        ));
    }
    let feats: Vec<String> = out
        .lines()
        .find_map(|l| {
            l.contains("Optional compiled features:")
                .then(|| l.split_once(':'))?
        })
        .map(|(_, r)| {
            r.split(',')
                .filter_map(|s| s.trim().strip_prefix('+').map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    for &req in REQ_FEATURES {
        if !feats.iter().any(|f| f == req) {
            return Err(CtagsError::Feature(req));
        }
    }
    Ok((ver.into(), feats))
}

#[cfg(target_os = "linux")]
fn verify_ctags_binary(path: &Path) -> Result<(String, String, Vec<String>), CtagsError> {
    use std::io::Read as _;
    // Stream through an 8 KiB stack buffer so hashing does not inflate benchmark heap/RSS.
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let sha256 = hex::encode(hasher.finalize());
    let out = Command::new(path)
        .args(["--options=NONE", "--version"])
        .output()?;
    if !out.status.success() {
        return Err(CtagsError::Protocol(format!(
            "--version exited {}",
            out.status
        )));
    }
    let (ver, feats) = parse_version_and_features(&String::from_utf8_lossy(&out.stdout))?;
    Ok((ver, sha256, feats))
}

async fn read_json_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    deadline: tokio::time::Instant,
    max_bytes: usize,
) -> Result<(usize, serde_json::Value), CtagsError> {
    if tokio::time::Instant::now() >= deadline {
        return Err(CtagsError::Budget("wall_time"));
    }
    buf.clear();
    let limit = max_bytes.saturating_add(1) as u64;
    let n = tokio::time::timeout_at(deadline, reader.take(limit).read_until(b'\n', buf))
        .await
        .map_err(|_| CtagsError::Budget("wall_time"))??;
    if n == 0 {
        return Err(CtagsError::Protocol("unexpected eof".into()));
    }
    if n > max_bytes {
        return Err(CtagsError::Budget("max_output_bytes"));
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(CtagsError::Budget("wall_time"));
    }
    let v = serde_json::from_slice(buf).map_err(|e| CtagsError::Protocol(e.to_string()))?;
    Ok((n, v))
}

#[cfg(target_os = "linux")]
struct LiveCtags {
    child: Child,
    pid: u32,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pids: Option<Arc<Mutex<Vec<u32>>>>,
}
#[cfg(target_os = "linux")]
impl LiveCtags {
    async fn spawn(
        bin: &Path,
        args: &[&str],
        deadline: tokio::time::Instant,
        max_handshake_bytes: usize,
        pids: Option<Arc<Mutex<Vec<u32>>>>,
        on_spawn: Option<&Notify>,
    ) -> Result<Self, CtagsError> {
        if tokio::time::Instant::now() >= deadline {
            return Err(CtagsError::Budget("wall_time"));
        }
        let mut child = AsyncCommand::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| CtagsError::Protocol("missing child pid".into()))?;
        if let Some(p) = &pids {
            p.lock().unwrap_or_else(|e| e.into_inner()).push(pid);
        }
        if let Some(notify) = on_spawn {
            notify.notify_one();
        }
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CtagsError::Protocol("no stdin".into()))?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| CtagsError::Protocol("no stdout".into()))?,
        );
        let mut live = Self {
            child,
            pid,
            stdin,
            stdout,
            pids,
        };
        let mut buf = Vec::new();
        let mut seen = 0usize;
        let res = loop {
            let rem = max_handshake_bytes.saturating_sub(seen);
            match read_json_line(&mut live.stdout, &mut buf, deadline, rem).await {
                Ok((n, v)) => {
                    seen += n;
                    match v["_type"].as_str() {
                        Some("program") => {
                            let ver = v["version"].as_str().unwrap_or("");
                            break if ver == "6.2.1" {
                                Ok(())
                            } else {
                                Err(CtagsError::Version(ver.into()))
                            };
                        }
                        Some("error") if v["warning"].as_bool() == Some(true) => {}
                        other => {
                            break Err(CtagsError::Protocol(format!(
                                "unexpected handshake: {other:?}"
                            )));
                        }
                    }
                }
                Err(e) => break Err(e),
            }
        };
        match res {
            Ok(()) => Ok(live),
            Err(e) => {
                live.terminate().await;
                Err(e)
            }
        }
    }

    async fn terminate(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        self.deregister_pid();
    }

    fn deregister_pid(&self) {
        if let Some(p) = &self.pids {
            p.lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|&id| id != self.pid);
        }
    }
}
#[cfg(target_os = "linux")]
impl Drop for LiveCtags {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        self.deregister_pid();
    }
}

enum Tagger {
    #[cfg(target_os = "linux")]
    Real {
        bin: PathBuf,
        args: Vec<String>,
        pids: Option<Arc<Mutex<Vec<u32>>>>,
        on_spawn: Option<Arc<Notify>>,
        worker: tokio::sync::Mutex<Option<Box<LiveCtags>>>,
    },
    Fail(CtagsError),
    Gate {
        entered: Mutex<Option<oneshot::Sender<()>>>,
        release: tokio::sync::Mutex<Option<oneshot::Receiver<Result<CompactIndex, CtagsError>>>>,
    },
    MockTargetOnly,
    Record {
        batches: Mutex<Vec<Vec<String>>>,
    },
}
impl Tagger {
    #[cfg(target_os = "linux")]
    fn real(bin: PathBuf, pids: Option<Arc<Mutex<Vec<u32>>>>) -> Self {
        Self::Real {
            bin,
            args: CTAGS_ARGS.iter().map(|s| (*s).to_owned()).collect(),
            pids,
            on_spawn: None,
            worker: tokio::sync::Mutex::new(None),
        }
    }

    async fn index(
        &self,
        blobs: &[(String, Arc<[u8]>)],
        budget: &CtagsBudget,
        deadline: tokio::time::Instant,
    ) -> Result<CompactIndex, CtagsError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Real {
                bin,
                args,
                pids,
                on_spawn,
                worker,
            } => {
                let mut g = tokio::time::timeout_at(deadline, worker.lock())
                    .await
                    .map_err(|_| CtagsError::Budget("wall_time"))?;
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let mut live = match g.take() {
                    Some(w) => w,
                    None => Box::new(
                        LiveCtags::spawn(
                            bin,
                            &arg_refs,
                            deadline,
                            budget.max_output_bytes.clamp(1, 64 * 1024),
                            pids.clone(),
                            on_spawn.as_deref(),
                        )
                        .await?,
                    ),
                };
                let res =
                    run_ctags_batch(&mut live.stdin, &mut live.stdout, blobs, budget, deadline)
                        .await;
                if res.is_ok() {
                    *g = Some(live);
                } else {
                    live.terminate().await;
                }
                res
            }
            Self::Fail(CtagsError::Budget(k)) => Err(CtagsError::Budget(k)),
            Self::Fail(CtagsError::Protocol(m)) => Err(CtagsError::Protocol(m.clone())),
            Self::Fail(CtagsError::Version(v)) => Err(CtagsError::Version(v.clone())),
            Self::Fail(CtagsError::Feature(f)) => Err(CtagsError::Feature(f)),
            Self::Fail(CtagsError::Io(_)) => Err(CtagsError::Protocol("io".into())),
            Self::Gate { entered, release } => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(CtagsError::Budget("wall_time"));
                }
                if let Some(tx) = entered.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = tx.send(());
                }
                let rx = tokio::time::timeout_at(deadline, release.lock())
                    .await
                    .map_err(|_| CtagsError::Budget("wall_time"))?
                    .take();
                match rx {
                    Some(rx) => tokio::time::timeout_at(deadline, rx)
                        .await
                        .map_err(|_| CtagsError::Budget("wall_time"))?
                        .unwrap_or(Err(CtagsError::Budget("wall_time"))),
                    None => Err(CtagsError::Budget("wall_time")),
                }
            }
            Self::MockTargetOnly => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(CtagsError::Budget("wall_time"));
                }
                let mut tags = Vec::new();
                let input_bytes = blobs.iter().map(|(_, b)| b.len()).sum();
                for (i, (p, _)) in blobs.iter().enumerate() {
                    if p == "src/api.inc" {
                        tags.push((i as u32, "target".into()));
                        tags.push((i as u32, "match".into()));
                    } else if p == "src/decoy.rs" {
                        tags.push((i as u32, "call_raw".into()));
                        tags.push((i as u32, "target".into()));
                    } else if p == "src/methods.rs" {
                        tags.push((i as u32, "bar".into()));
                    }
                }
                Ok(CompactIndex {
                    paths: blobs.iter().map(|(p, _)| p.clone()).collect(),
                    output_bytes: tags.len() * 32,
                    tags,
                    input_bytes,
                })
            }
            Self::Record { batches } => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(CtagsError::Budget("wall_time"));
                }
                if blobs.len() > budget.max_files {
                    return Err(CtagsError::Budget("max_files"));
                }
                let input_bytes: usize = blobs.iter().map(|(_, b)| b.len()).sum();
                if input_bytes > budget.max_input_bytes {
                    return Err(CtagsError::Budget("max_input_bytes"));
                }
                let paths: Vec<String> = blobs.iter().map(|(p, _)| p.clone()).collect();
                batches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(paths.clone());
                let tags: Vec<(u32, String)> = paths
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (i as u32, format!("tag_{p}")))
                    .collect();
                if tags.len() > budget.max_tags {
                    return Err(CtagsError::Budget("max_tags"));
                }
                let output_bytes = tags.len() * 32;
                if output_bytes > budget.max_output_bytes {
                    return Err(CtagsError::Budget("max_output_bytes"));
                }
                Ok(CompactIndex {
                    paths,
                    tags,
                    input_bytes,
                    output_bytes,
                })
            }
        }
    }
}

async fn run_ctags_batch<W: AsyncWrite + Unpin, R: AsyncBufRead + Unpin>(
    writer: &mut W,
    reader: &mut R,
    blobs: &[(String, Arc<[u8]>)],
    budget: &CtagsBudget,
    deadline: tokio::time::Instant,
) -> Result<CompactIndex, CtagsError> {
    if blobs.len() > budget.max_files {
        return Err(CtagsError::Budget("max_files"));
    }
    let (mut index, mut buf) = (CompactIndex::default(), Vec::new());
    for (path, bytes) in blobs {
        if tokio::time::Instant::now() >= deadline {
            return Err(CtagsError::Budget("wall_time"));
        }
        index.input_bytes += bytes.len();
        if index.input_bytes > budget.max_input_bytes {
            return Err(CtagsError::Budget("max_input_bytes"));
        }
        let path_idx = index.paths.len() as u32;
        index.paths.push(path.clone());
        let vname = if path.ends_with(".rs") {
            path.clone()
        } else {
            format!("{path}.rs")
        };
        let req =
            serde_json::json!({"command": "generate-tags", "filename": vname, "size": bytes.len()});
        let mut req_line =
            serde_json::to_vec(&req).map_err(|e| CtagsError::Protocol(e.to_string()))?;
        req_line.push(b'\n');
        tokio::time::timeout_at(deadline, async {
            writer.write_all(&req_line).await?;
            writer.write_all(bytes).await?;
            writer.flush().await
        })
        .await
        .map_err(|_| CtagsError::Budget("wall_time"))??;
        loop {
            let rem_out = budget.max_output_bytes.saturating_sub(index.output_bytes);
            let (n, v) = read_json_line(reader, &mut buf, deadline, rem_out).await?;
            index.output_bytes += n;
            match v["_type"].as_str() {
                Some("completed") if v["command"].as_str() == Some("generate-tags") => break,
                Some("tag") => {
                    let name = v["name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            CtagsError::Protocol("malformed tag: missing name".into())
                        })?;
                    if index.tags.len() >= budget.max_tags {
                        return Err(CtagsError::Budget("max_tags"));
                    }
                    index.tags.push((path_idx, name.into()));
                }
                Some("error") if v["warning"].as_bool() == Some(true) => {}
                other => {
                    return Err(CtagsError::Protocol(format!(
                        "unexpected batch frame: {other:?}"
                    )));
                }
            }
        }
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(CtagsError::Budget("wall_time"));
    }
    Ok(index)
}

#[derive(Clone, Debug, Default)]
struct LookupStats {
    reads: usize,
    bytes: usize,
    ctags_tx_files: usize,
    ctags_tx_in: usize,
    ctags_tx_out: usize,
    ctags_tx_tags: usize,
    ctags_cached_files: usize,
    ctags_cached_in: usize,
    ctags_cached_out: usize,
    ctags_cached_tags: usize,
    ctags_cache_hits: usize,
    ctags_cache_misses: usize,
    result_hit: bool,
}

struct HybridCtx {
    tagger: Arc<Tagger>,
    cache: Arc<HybridCache>,
    budget: CtagsBudget,
}

async fn hybrid_resolve(
    dir: &Path,
    sha: &CommitSha,
    pos: &SymbolQuery,
    permit: LookupPermit,
    ctx: &HybridCtx,
) -> Result<(Found, LookupStats), LinesError> {
    let key = Key {
        mirror: dir.to_owned(),
        sha: sha.clone(),
        path: pos.path.clone(),
        line: pos.line,
        column: pos.column,
    };
    if let Some(hit) = ctx.cache.get_result(&key) {
        return Ok((
            hit,
            LookupStats {
                result_hit: true,
                ..Default::default()
            },
        ));
    }
    let mut st = LookupStats::default();
    let first = mirror::read_blobs(dir, vec![(sha.clone(), pos.path.clone())], limits(MIB)).await?;
    let Some(Blob::Content(origin)) = first.into_iter().next() else {
        return Ok((Found::default(), st));
    };
    (st.reads, st.bytes) = (1, origin.len());
    let (path, line, col) = (pos.path.clone(), pos.line, pos.column);
    let Some(mut plan) = parse_in_slot(permit.clone(), move || {
        plugin_for(&path).symbol_lookup(&path, std::str::from_utf8(&origin).ok()?, line, col)
    })
    .await?
    else {
        return Ok((Found::default(), st));
    };
    if plan.manifests().is_empty() && plan.paths.is_empty() {
        let (mut definitions, parsed) = plan.resolve_round([]).ok_or(LinesError::SymbolBudget)?;
        let precise = parsed && definitions.len() == 1;
        definitions.truncate(MAX_HITS);
        let found = Found {
            precise,
            definitions,
        };
        ctx.cache.put_result(key, found.clone());
        return Ok((found, st));
    }
    let Some((mut plan, mut sources)) = prepare_manifests(dir, sha, plan, permit.clone()).await?
    else {
        return Ok((Found::default(), st));
    };
    st.reads += sources.manifests.len();
    st.bytes += sources
        .manifests
        .iter()
        .map(|(_, b)| b.len())
        .sum::<usize>();
    let deadline = tokio::time::Instant::now() + ctx.budget.wall_time;
    let mut rem_budget = ctx.budget.clone();
    let mut indexed_paths: BTreeSet<String> = BTreeSet::new();
    let mut pending_indexes: Vec<(IndexKey, Arc<CompactIndex>)> = Vec::new();
    let (mut remaining, mut follow_up) = (2 * MIB, false);
    loop {
        let paths = std::mem::take(&mut plan.paths);
        if !paths.is_empty() {
            let Some((paths, blobs)) =
                load_blobs(dir, sha, paths, remaining, permit.clone()).await?
            else {
                return Ok((Found::default(), st));
            };
            for b in &blobs {
                if let Blob::Content(bytes) = b {
                    st.reads += 1;
                    st.bytes += bytes.len();
                    remaining = remaining.saturating_sub(bytes.len() as u64);
                }
            }
            sources.paths.extend(paths);
            sources.blobs.extend(blobs);
        }
        // Only send newly admitted blobs to Ctags; never resend round-1 blobs on follow-up.
        let new_admitted: Vec<_> = sources
            .paths
            .iter()
            .zip(&sources.blobs)
            .filter_map(|(p, b)| match b {
                Blob::Content(bytes) if !indexed_paths.contains(p) => {
                    Some((p.clone(), bytes.clone()))
                }
                _ => None,
            })
            .collect();
        if !new_admitted.is_empty() {
            let ikey = (
                dir.to_owned(),
                sha.clone(),
                new_admitted.iter().map(|(p, _)| p.clone()).collect(),
            );
            let cached = ctx
                .cache
                .indexes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&ikey)
                .cloned();
            if let Some(hit) = cached {
                st.ctags_cache_hits += 1;
                st.ctags_cached_files += hit.paths.len();
                st.ctags_cached_in += hit.input_bytes;
                st.ctags_cached_out += hit.output_bytes;
                st.ctags_cached_tags += hit.tags.len();
            } else {
                st.ctags_cache_misses += 1;
                let idx = Arc::new(
                    ctx.tagger
                        .index(&new_admitted, &rem_budget, deadline)
                        .await?,
                );
                rem_budget.max_files = rem_budget.max_files.saturating_sub(idx.paths.len());
                rem_budget.max_input_bytes =
                    rem_budget.max_input_bytes.saturating_sub(idx.input_bytes);
                rem_budget.max_output_bytes =
                    rem_budget.max_output_bytes.saturating_sub(idx.output_bytes);
                rem_budget.max_tags = rem_budget.max_tags.saturating_sub(idx.tags.len());
                st.ctags_tx_files += idx.paths.len();
                st.ctags_tx_in += idx.input_bytes;
                st.ctags_tx_out += idx.output_bytes;
                st.ctags_tx_tags += idx.tags.len();
                pending_indexes.push((ikey, idx));
            }
            for (p, _) in &new_admitted {
                indexed_paths.insert(p.clone());
            }
        }
        // Keep all admitted topology, target roots, aliases, macros, and nominal types intact
        // for the authoritative proof; Ctags index stays discovery-only.
        let (result, next, loaded) = parse_in_slot(permit.clone(), move || {
            let out = sources.resolve(&mut plan);
            (out, plan, sources)
        })
        .await?;
        let result = result.ok_or(LinesError::SymbolBudget)?;
        if follow_up || next.paths.is_empty() || remaining == 0 {
            if !pending_indexes.is_empty() {
                let mut map = ctx.cache.indexes.lock().unwrap_or_else(|e| e.into_inner());
                for (k, v) in pending_indexes {
                    map.insert(k, v);
                }
            }
            ctx.cache.put_result(key, result.clone());
            return Ok((result, st));
        }
        (plan, sources, follow_up) = (next, loaded, true);
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct RssSummary {
    samples: usize,
    self_peak_rss_kib: usize,
    self_hwm_kib: usize,
    child_peak_rss_kib: usize,
    child_hwm_kib: usize,
    aggregate_peak_rss_kib: usize,
    final_self_rss_kib: usize,
    final_child_rss_kib: usize,
}
#[cfg(target_os = "linux")]
struct RssSamplerGuard {
    running: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<RssSummary>>,
}
#[cfg(target_os = "linux")]
impl RssSamplerGuard {
    fn finish(mut self) -> RssSummary {
        self.running.store(false, Ordering::Relaxed);
        self.handle
            .take()
            .expect("sampler handle")
            .join()
            .expect("sampler thread")
    }
}
#[cfg(target_os = "linux")]
impl Drop for RssSamplerGuard {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
#[cfg(target_os = "linux")]
fn proc_rss_hwm(path: &str) -> Option<(usize, usize)> {
    let s = std::fs::read_to_string(path).ok()?;
    let kib = |k: &str| {
        s.lines()
            .find(|l| l.starts_with(k))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    Some((kib("VmRSS:")?, kib("VmHWM:")?))
}
#[cfg(target_os = "linux")]
fn start_rss_sampler(pids: Arc<Mutex<Vec<u32>>>) -> RssSamplerGuard {
    let running = Arc::new(AtomicBool::new(true));
    let flag = running.clone();
    let handle = std::thread::spawn(move || {
        let mut s = RssSummary::default();
        let sample = |s: &mut RssSummary| {
            let Some((sr, sh)) = proc_rss_hwm("/proc/self/status") else {
                return;
            };
            let mut child_sum = 0;
            let mut child_hwm_sum = 0;
            for pid in pids.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                if let Some((r, h)) = proc_rss_hwm(&format!("/proc/{pid}/status")) {
                    child_sum += r;
                    child_hwm_sum += h;
                }
            }
            s.samples += 1;
            s.self_peak_rss_kib = s.self_peak_rss_kib.max(sr);
            s.self_hwm_kib = s.self_hwm_kib.max(sh);
            s.child_peak_rss_kib = s.child_peak_rss_kib.max(child_sum);
            s.child_hwm_kib = s.child_hwm_kib.max(child_hwm_sum);
            s.aggregate_peak_rss_kib = s.aggregate_peak_rss_kib.max(sr + child_sum);
            (s.final_self_rss_kib, s.final_child_rss_kib) = (sr, child_sum);
        };
        while flag.load(Ordering::Relaxed) {
            sample(&mut s);
            std::thread::sleep(Duration::from_millis(2));
        }
        sample(&mut s);
        s
    });
    RssSamplerGuard {
        running,
        handle: Some(handle),
    }
}

fn init_git_repo(files: &[(&str, &str)]) -> (tempfile::TempDir, CommitSha) {
    let dir = tempfile::tempdir().unwrap();
    for (rel, body) in files {
        let full = dir.path().join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, body).unwrap();
    }
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(dir.path())
            .args([
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e.invalid",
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
    git(&["add", "."]);
    git(&["commit", "-qm", "fixture"]);
    let sha = CommitSha(git(&["rev-parse", "HEAD"]));
    (dir, sha)
}

fn fixture_repo() -> (tempfile::TempDir, CommitSha) {
    init_git_repo(&[
        (
            "Cargo.toml",
            "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'",
        ),
        (
            "src/lib.rs",
            "mod user;\n#[path = \"api.inc\"] mod api;\nmod gated;\nmod decoy;\nmod priv_mod;",
        ),
        (
            "src/user.rs",
            "use crate::api::{target, r#match as call_raw};\nuse crate::gated::gated_fn;\nuse crate::priv_mod::Secret;\nstruct S;\nimpl S { fn inherent(&self) {} }\nfn run(s: &S, sec: &Secret) {\n    target();\n    call_raw();\n    crate::api::r#match();\n    gated_fn();\n    s.inherent();\n    sec.hidden_method();\n    unrelated_only();\n}\n",
        ),
        (
            "src/api.inc",
            "/// Real inc doc.\npub fn target() {}\n/// Raw doc.\npub fn r#match() {}",
        ),
        (
            "src/gated.rs",
            "#[cfg(any())]\npub fn gated_fn() {}\n/// Active.\npub fn gated_fn() {}",
        ),
        ("src/decoy.rs", "pub fn call_raw() {}\npub fn target() {}"),
        (
            "src/priv_mod.rs",
            "pub struct Secret;\nimpl Secret { fn hidden_method(&self) {} }",
        ),
        (
            "other_crate/Cargo.toml",
            "[package]\nname='other'\nversion='1.0.0'\nedition='2024'",
        ),
        (
            "other_crate/src/lib.rs",
            "pub fn target() {}\npub fn unrelated_only() {}",
        ),
    ])
}

async fn assert_proof_contract(dir: &Path, sha: &CommitSha, ctx: &HybridCtx) {
    let q = |line, column| SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line,
        column,
    };
    let (first, first_st) = hybrid_resolve(dir, sha, &q(7, 4), reserve().await.unwrap(), ctx)
        .await
        .unwrap();
    assert!(first.precise && first.definitions.len() == 1, "{first:?}");
    assert_eq!(
        (
            first.definitions[0].path.as_str(),
            first.definitions[0].line,
            first.definitions[0].documentation.as_str(),
        ),
        ("src/api.inc", 2, "Real inc doc.")
    );
    assert!(
        first_st.reads > 0
            && first_st.bytes > 0
            && first_st.ctags_cache_misses > 0
            && first_st.ctags_tx_files > 0
            && first_st.ctags_tx_in > 0
            && first_st.ctags_tx_out > 0
            && first_st.ctags_tx_tags > 0,
        "expected real cold Ctags work: {first_st:?}"
    );
    assert!(ctx.cache.counts().0 > 0, "expected cached CompactIndex");
    assert!(
        ctx.cache
            .indexes
            .lock()
            .unwrap()
            .values()
            .any(|idx| idx.files_with_name("target").contains("src/api.inc")),
        "expected CompactIndex to map target -> src/api.inc"
    );

    for (line, col, path, def_line, doc) in [
        (8, 6, "src/api.inc", 4, "Raw doc."),
        (9, 17, "src/api.inc", 4, "Raw doc."),
        (10, 6, "src/gated.rs", 4, "Active."),
        (11, 6, "src/user.rs", 5, ""),
    ] {
        let (f, st) = hybrid_resolve(dir, sha, &q(line, col), reserve().await.unwrap(), ctx)
            .await
            .unwrap();
        assert!(f.precise && f.definitions.len() == 1, "line={line} {f:?}");
        let d = &f.definitions[0];
        assert_eq!(
            (d.path.as_str(), d.line, d.documentation.as_str()),
            (path, def_line, doc)
        );
        if path == "src/api.inc" {
            assert!(
                st.ctags_cache_hits > 0
                    && st.ctags_cached_files > 0
                    && st.ctags_cached_in > 0
                    && st.ctags_cached_out > 0
                    && st.ctags_cached_tags > 0
                    && st.ctags_tx_in == 0
                    && st.ctags_tx_out == 0,
                "warm index hit must report cached size without pipe transfer: line={line} {st:?}"
            );
        }
    }
    // Inaccessible private inherent method in another module must not resolve.
    let (priv_hit, _) = hybrid_resolve(dir, sha, &q(12, 10), reserve().await.unwrap(), ctx)
        .await
        .unwrap();
    assert!(
        !priv_hit.precise && priv_hit.definitions.is_empty(),
        "{priv_hit:?}"
    );
    // Unrelated workspace-external crate symbol must not resolve.
    let (unrel, _) = hybrid_resolve(dir, sha, &q(13, 4), reserve().await.unwrap(), ctx)
        .await
        .unwrap();
    assert!(!unrel.precise && unrel.definitions.is_empty(), "{unrel:?}");

    // Warm result cache hit + production project_response visibility filtering.
    let (cached, st) = hybrid_resolve(dir, sha, &q(7, 4), reserve().await.unwrap(), ctx)
        .await
        .unwrap();
    assert!(st.result_hit && st.reads == 0 && st.ctags_tx_in == 0);
    assert_eq!(cached.definitions.len(), 1);

    let mut vis_in = Visibility::default();
    vis_in.set(LineSide::Head, "src/api.inc", true);
    let resp_in = project_response(sha, None, &vis_in, LineSide::Head, cached.clone());
    assert!(resp_in.precise && resp_in.candidates.len() == 1 && resp_in.candidates[0].in_files);

    let vis_out = Visibility::default();
    let resp_out = project_response(sha, None, &vis_out, LineSide::Head, cached.clone());
    assert!(resp_out.precise && resp_out.candidates.len() == 1 && !resp_out.candidates[0].in_files);

    let mut vis_hidden = Visibility::default();
    vis_hidden.set(LineSide::Head, "src/api.inc", false);
    let resp_hidden = project_response(sha, None, &vis_hidden, LineSide::Head, cached);
    assert!(!resp_hidden.precise && resp_hidden.candidates.is_empty());
}

#[test]
fn ctags_binary_verification_rejects_wrong_version_and_missing_features() {
    let (v, f) = parse_version_and_features(
        "Universal Ctags 6.2.1\n  Optional compiled features: +json, +interactive, +sandbox\n",
    )
    .unwrap();
    assert!(v.starts_with(PINNED_VER) && REQ_FEATURES.iter().all(|r| f.iter().any(|g| g == r)));
    assert!(
        parse_version_and_features(
            "Universal Ctags 6.2.1(v6.2.1), Copyright (C) 2015\n  Optional compiled features: +json, +interactive, +sandbox\n"
        )
        .is_ok()
    );
    assert!(matches!(
        parse_version_and_features(
            "Universal Ctags 6.1.0\n  Optional compiled features: +json, +interactive, +sandbox\n"
        ),
        Err(CtagsError::Version(_))
    ));
    assert!(matches!(
        parse_version_and_features(
            "Universal Ctags 6.2.10\n  Optional compiled features: +json, +interactive, +sandbox\n"
        ),
        Err(CtagsError::Version(_))
    ));
    assert!(matches!(
        parse_version_and_features(
            "Universal Ctags 6.2.1\n  Optional compiled features: +json, +interactive\n"
        ),
        Err(CtagsError::Feature("sandbox"))
    ));
}

#[tokio::test]
async fn protocol_errors_and_malformed_frames_fail_closed() {
    let blobs = vec![("a.rs".into(), Arc::<[u8]>::from(&b"fn a() {}"[..]))];
    let budget = CtagsBudget::default();
    let deadline = tokio::time::Instant::now() + budget.wall_time;

    // Warning frames are tolerated when followed by a valid generate-tags completion.
    let warn_ok = "{\"_type\":\"error\",\"warning\":true,\"message\":\"benign\"}\n{\"_type\":\"tag\",\"name\":\"a\",\"line\":1}\n{\"_type\":\"completed\",\"command\":\"generate-tags\"}\n";
    let ok = run_ctags_batch(
        &mut Vec::new(),
        &mut std::io::Cursor::new(warn_ok.as_bytes()),
        &blobs,
        &budget,
        deadline,
    )
    .await
    .unwrap();
    assert_eq!(ok.tags, vec![(0, "a".into())]);

    // Non-warning errors, malformed tags, mismatched/incomplete completions, and EOF fail closed.
    for frame in [
        "{\"_type\":\"error\",\"warning\":false,\"message\":\"fatal\"}\n{\"_type\":\"completed\",\"command\":\"generate-tags\"}\n",
        "{\"_type\":\"error\",\"message\":\"fatal\"}\n{\"_type\":\"completed\",\"command\":\"generate-tags\"}\n",
        "{\"_type\":\"tag\",\"line\":1}\n{\"_type\":\"completed\",\"command\":\"generate-tags\"}\n",
        "{\"_type\":\"tag\",\"name\":\"\",\"line\":1}\n{\"_type\":\"completed\",\"command\":\"generate-tags\"}\n",
        "{\"_type\":\"completed\"}\n",
        "{\"_type\":\"completed\",\"command\":\"other\"}\n",
        "{\"_type\":\"unknown\"}\n{\"_type\":\"completed\",\"command\":\"generate-tags\"}\n",
        "{\"_type\":\"tag\",\"name\":\"a\",\"line\":1}\n",
    ] {
        let err = run_ctags_batch(
            &mut Vec::new(),
            &mut std::io::Cursor::new(frame.as_bytes()),
            &blobs,
            &budget,
            deadline,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, CtagsError::Protocol(_)),
            "frame={frame:?} err={err:?}"
        );
    }

    // Protocol failure must not poison cache and healthy retry succeeds.
    let (dir, sha) = fixture_repo();
    let q = SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line: 7,
        column: 4,
    };
    let cache = Arc::new(HybridCache::default());
    let bad = HybridCtx {
        tagger: Arc::new(Tagger::Fail(CtagsError::Protocol("fatal".into()))),
        cache: cache.clone(),
        budget: CtagsBudget::default(),
    };
    assert!(matches!(
        hybrid_resolve(dir.path(), &sha, &q, reserve().await.unwrap(), &bad).await,
        Err(LinesError::SymbolBudget)
    ));
    assert_eq!(cache.counts(), (0, 0));
    let healthy = HybridCtx {
        tagger: Arc::new(Tagger::MockTargetOnly),
        cache,
        budget: CtagsBudget::default(),
    };
    assert_proof_contract(dir.path(), &sha, &healthy).await;
}

#[tokio::test]
async fn proof_preserves_topology_secondary_targets_aliases_and_nominal_types() {
    let (dir, sha) = init_git_repo(&[
        (
            "Cargo.toml",
            "[package]\nname='proof'\nversion='1.0.0'\nedition='2024'",
        ),
        (
            "src/lib.rs",
            "mod a;\nmod types;\nmod methods;\nmod decoy;\nmod user;",
        ),
        (
            "src/bin/tool.rs",
            "#[path = \"../user.rs\"] mod user;\n#[path = \"../alt_api.rs\"] mod a;\nmod types;\nmod methods;\nmod decoy;\nfn main() {}",
        ),
        (
            "src/alt_api.rs",
            "pub mod api { pub fn target() {} pub fn r#match() {} }",
        ),
        ("src/a.rs", "#[path = \"real.inc\"] pub mod api;"),
        (
            "src/real.inc",
            "/// Real target.\npub fn target() {}\n/// Raw match.\npub fn r#match() {}",
        ),
        ("src/types.rs", "pub struct Foo;"),
        (
            "src/methods.rs",
            "use crate::types::Foo;\nimpl Foo { pub fn bar() {} }",
        ),
        ("src/decoy.rs", "pub fn call_raw() {}\npub fn target() {}"),
        (
            "src/user.rs",
            "use crate::a::api::{target, r#match as call_raw};\nuse crate::types::Foo;\nfn run() {\n    target();\n    call_raw();\n    Foo::bar();\n}\n",
        ),
    ]);
    let ctx = HybridCtx {
        tagger: Arc::new(Tagger::MockTargetOnly),
        cache: Arc::new(HybridCache::default()),
        budget: CtagsBudget::default(),
    };
    for (line, col) in [(4, 4), (5, 6), (6, 9)] {
        let q = SymbolQuery {
            path: "src/user.rs".into(),
            side: LineSide::Head,
            line,
            column: col,
        };
        let base = Resolver::new(None)
            .resolve(dir.path(), &sha, &q, reserve().await.unwrap())
            .await
            .unwrap();
        let (hyb, _) = hybrid_resolve(dir.path(), &sha, &q, reserve().await.unwrap(), &ctx)
            .await
            .unwrap();
        assert_eq!(
            hyb.precise, base.precise,
            "line={line} hyb={hyb:?} base={base:?}"
        );
        assert_eq!(
            hyb.definitions
                .iter()
                .map(|d| (&d.path, d.line))
                .collect::<Vec<_>>(),
            base.definitions
                .iter()
                .map(|d| (&d.path, d.line))
                .collect::<Vec<_>>(),
            "line={line}"
        );
    }
}

#[tokio::test]
async fn real_io_deadline_bounded_read_and_followup_budgets() {
    let blobs = vec![("a.rs".into(), Arc::<[u8]>::from(&b"fn a() {}"[..]))];

    // 1. Mid-read blocking I/O hits wall_time deadline.
    let (mut req_w, _req_r) = tokio::io::duplex(256);
    let (_resp_w, resp_r) = tokio::io::duplex(256);
    let mut reader = tokio::io::BufReader::new(resp_r);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(40);
    let err = run_ctags_batch(
        &mut req_w,
        &mut reader,
        &blobs,
        &CtagsBudget::default(),
        deadline,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CtagsError::Budget("wall_time")), "{err:?}");

    // 2. Oversized single line without newline is rejected before JSON decode.
    let (mut req_w, _req_r) = tokio::io::duplex(256);
    let (mut resp_w, resp_r) = tokio::io::duplex(4096);
    let writer_task = tokio::spawn(async move {
        let _ = resp_w.write_all(&vec![b'x'; 2048]).await;
    });
    let mut reader = tokio::io::BufReader::new(resp_r);
    let tight_out = CtagsBudget {
        max_output_bytes: 64,
        ..Default::default()
    };
    let err = run_ctags_batch(
        &mut req_w,
        &mut reader,
        &blobs,
        &tight_out,
        tokio::time::Instant::now() + Duration::from_secs(1),
    )
    .await
    .unwrap_err();
    writer_task.await.unwrap();
    assert!(
        matches!(err, CtagsError::Budget("max_output_bytes")),
        "{err:?}"
    );

    // 3. Follow-up round carries budgets and never resends round-1 blobs.
    let (dir, sha) = init_git_repo(&[
        (
            "Cargo.toml",
            "[package]\nname='tworound'\nversion='1.0.0'\nedition='2024'",
        ),
        ("src/lib.rs", "mod mid;\nmod user;"),
        ("src/mid.rs", "#[path = \"deep.inc\"] pub mod api;"),
        (
            "src/deep.inc",
            "/// Deep target.\npub fn deep_target() {}\n",
        ),
        (
            "src/user.rs",
            "use crate::mid::api::deep_target;\nfn run() { deep_target(); }\n",
        ),
    ]);
    let q = SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line: 2,
        column: 12,
    };
    // Total input across round 1 (lib.rs + mid.rs) and round 2 (deep.inc) is ~100 bytes;
    // a 70-byte total budget allows round 1 but must fail when round 2 crosses it.
    let tight_cache = Arc::new(HybridCache::default());
    let tight_rec = Arc::new(Tagger::Record {
        batches: Mutex::new(Vec::new()),
    });
    let tight_ctx = HybridCtx {
        tagger: tight_rec,
        cache: tight_cache.clone(),
        budget: CtagsBudget {
            max_input_bytes: 70,
            ..Default::default()
        },
    };
    assert!(matches!(
        hybrid_resolve(dir.path(), &sha, &q, reserve().await.unwrap(), &tight_ctx).await,
        Err(LinesError::SymbolBudget)
    ));
    assert_eq!(tight_cache.counts(), (0, 0));

    // With full budget, round 2 only sends src/deep.inc (no duplicate round-1 blobs).
    let ok_cache = Arc::new(HybridCache::default());
    let ok_rec = Arc::new(Tagger::Record {
        batches: Mutex::new(Vec::new()),
    });
    let ok_ctx = HybridCtx {
        tagger: ok_rec.clone(),
        cache: ok_cache,
        budget: CtagsBudget::default(),
    };
    let (found, st) = hybrid_resolve(dir.path(), &sha, &q, reserve().await.unwrap(), &ok_ctx)
        .await
        .unwrap();
    assert!(found.precise && found.definitions[0].path == "src/deep.inc");
    let Tagger::Record { batches } = ok_rec.as_ref() else {
        unreachable!();
    };
    let recorded = batches.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2, "expected 2 rounds: {recorded:?}");
    let r1: BTreeSet<_> = recorded[0].iter().collect();
    let r2: BTreeSet<_> = recorded[1].iter().collect();
    assert!(
        r1.is_disjoint(&r2),
        "round 2 resent round-1 blobs: {recorded:?}"
    );
    assert!(r2.contains(&"src/deep.inc".to_owned()));
    assert_eq!(st.ctags_tx_files, recorded[0].len() + recorded[1].len());
    assert_eq!(st.ctags_cache_misses, 2);

    // 4. Cross-platform Tagger::index paths enforce the shared deadline.
    let expired = tokio::time::Instant::now();
    let rec_expired = Tagger::Record {
        batches: Mutex::new(Vec::new()),
    };
    let err = rec_expired
        .index(&blobs, &CtagsBudget::default(), expired)
        .await
        .unwrap_err();
    assert!(matches!(err, CtagsError::Budget("wall_time")), "{err:?}");
    let Tagger::Record { batches } = &rec_expired else {
        unreachable!();
    };
    assert!(
        batches.lock().unwrap().is_empty(),
        "expired deadline must reject before recording batches"
    );
    let err = Tagger::MockTargetOnly
        .index(&blobs, &CtagsBudget::default(), expired)
        .await
        .unwrap_err();
    assert!(matches!(err, CtagsError::Budget("wall_time")), "{err:?}");

    tokio::time::pause();
    let default_budget = CtagsBudget::default();

    let (expired_entered_tx, mut expired_entered_rx) = oneshot::channel();
    let (_expired_release_tx, expired_release_rx) = oneshot::channel();
    let expired_gate = Tagger::Gate {
        entered: Mutex::new(Some(expired_entered_tx)),
        release: tokio::sync::Mutex::new(Some(expired_release_rx)),
    };
    let expired_start = tokio::time::Instant::now();
    let err = expired_gate
        .index(&blobs, &default_budget, expired_start)
        .await
        .unwrap_err();
    assert!(matches!(err, CtagsError::Budget("wall_time")), "{err:?}");
    assert!(
        matches!(
            expired_entered_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ),
        "expired deadline must reject before signaling gate entry"
    );
    assert_eq!(expired_start.elapsed(), Duration::ZERO);

    let (entered_tx, mut entered_rx) = oneshot::channel();
    let (_release_tx, release_rx) = oneshot::channel();
    let gate = Tagger::Gate {
        entered: Mutex::new(Some(entered_tx)),
        release: tokio::sync::Mutex::new(Some(release_rx)),
    };
    let gate_start = tokio::time::Instant::now();
    let gate_deadline = gate_start + Duration::from_millis(20);
    let err = gate
        .index(&blobs, &default_budget, gate_deadline)
        .await
        .unwrap_err();
    assert!(matches!(err, CtagsError::Budget("wall_time")), "{err:?}");
    assert_eq!(
        entered_rx.try_recv(),
        Ok(()),
        "unexpired deadline must enter gate before timing out on release"
    );
    assert!(
        gate_start.elapsed() >= Duration::from_millis(20),
        "gate must wait until deadline expires before returning wall_time"
    );
    tokio::time::resume();

    let zero_cache = Arc::new(HybridCache::default());
    let zero_rec = Arc::new(Tagger::Record {
        batches: Mutex::new(Vec::new()),
    });
    let zero_ctx = HybridCtx {
        tagger: zero_rec.clone(),
        cache: zero_cache.clone(),
        budget: CtagsBudget {
            wall_time: Duration::ZERO,
            ..Default::default()
        },
    };
    assert!(matches!(
        hybrid_resolve(dir.path(), &sha, &q, reserve().await.unwrap(), &zero_ctx).await,
        Err(LinesError::SymbolBudget)
    ));
    let Tagger::Record { batches } = zero_rec.as_ref() else {
        unreachable!();
    };
    assert!(batches.lock().unwrap().is_empty());
    assert_eq!(zero_cache.counts(), (0, 0));
}

#[tokio::test]
async fn budget_and_cancellation_do_not_poison_cache_and_retry_succeeds() {
    let blobs = vec![
        ("a.rs".into(), Arc::<[u8]>::from(&b"fn a() {}"[..])),
        ("b.rs".into(), Arc::<[u8]>::from(&b"fn b() {}"[..])),
    ];
    let out = "{\"_type\":\"tag\",\"name\":\"a\",\"line\":1}\n{\"_type\":\"tag\",\"name\":\"b\",\"line\":1}\n{\"_type\":\"completed\",\"command\":\"generate-tags\"}\n";
    let b = |max_files, max_input_bytes, max_output_bytes, max_tags, ms| CtagsBudget {
        max_files,
        max_input_bytes,
        max_output_bytes,
        max_tags,
        wall_time: Duration::from_millis(ms),
    };
    for (budget, want) in [
        (b(1, 99, 999, 9, 999), "max_files"),
        (b(9, 4, 999, 9, 999), "max_input_bytes"),
        (b(9, 99, 10, 9, 999), "max_output_bytes"),
        (b(9, 99, 999, 1, 999), "max_tags"),
        (b(9, 99, 999, 9, 0), "wall_time"),
    ] {
        let err = run_ctags_batch(
            &mut Vec::new(),
            &mut std::io::Cursor::new(out.as_bytes()),
            &blobs,
            &budget,
            tokio::time::Instant::now() + budget.wall_time,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CtagsError::Budget(r) if r == want), "{err:?}");
    }
    let (dir, sha) = fixture_repo();
    let q = SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line: 7,
        column: 4,
    };
    let cache = Arc::new(HybridCache::default());
    let fail = HybridCtx {
        tagger: Arc::new(Tagger::Fail(CtagsError::Budget("max_input_bytes"))),
        cache: cache.clone(),
        budget: CtagsBudget::default(),
    };
    assert!(matches!(
        hybrid_resolve(dir.path(), &sha, &q, reserve().await.unwrap(), &fail).await,
        Err(LinesError::SymbolBudget)
    ));
    assert_eq!(cache.counts(), (0, 0));

    // (a) Direct cancellation mid-index: gate would return Ok, abort prevents caching.
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let gate_ok = Arc::new(Tagger::Gate {
        entered: Mutex::new(Some(entered_tx)),
        release: tokio::sync::Mutex::new(Some(release_rx)),
    });
    let (d, s, qc, cc) = (dir.path().to_owned(), sha.clone(), q.clone(), cache.clone());
    let permit = reserve().await.unwrap();
    let direct = tokio::spawn(async move {
        let ctx = HybridCtx {
            tagger: gate_ok,
            cache: cc,
            budget: CtagsBudget::default(),
        };
        hybrid_resolve(&d, &s, &qc, permit, &ctx).await
    });
    entered_rx.await.unwrap();
    direct.abort();
    assert!(direct.await.unwrap_err().is_cancelled());
    let _ = release_tx.send(Ok(CompactIndex::default()));
    assert_eq!(cache.counts(), (0, 0));

    // (b) Aborting outer `finish` waiter with a single cloned permit: permit stays held until
    // detached work completes, cache remains empty, and retry succeeds.
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let (exited_tx, exited_rx) = oneshot::channel();
    let gate_err = Arc::new(Tagger::Gate {
        entered: Mutex::new(Some(entered_tx)),
        release: tokio::sync::Mutex::new(Some(release_rx)),
    });
    let (d, s, qc, cc) = (dir.path().to_owned(), sha.clone(), q.clone(), cache.clone());
    let permit = reserve().await.unwrap();
    let observer = permit.clone();
    let outer = tokio::spawn(finish(permit.clone(), async move {
        let ctx = HybridCtx {
            tagger: gate_err,
            cache: cc,
            budget: CtagsBudget::default(),
        };
        let res = hybrid_resolve(&d, &s, &qc, permit, &ctx).await;
        let _ = exited_tx.send(res.is_err());
    }));
    entered_rx.await.unwrap();
    outer.abort();
    assert!(outer.await.unwrap_err().is_cancelled());
    assert!(Arc::strong_count(&observer) > 1);
    release_tx
        .send(Err(CtagsError::Budget("wall_time")))
        .unwrap();
    assert!(exited_rx.await.unwrap());
    drop(observer);
    assert_eq!(cache.counts(), (0, 0));

    let ok = HybridCtx {
        tagger: Arc::new(Tagger::MockTargetOnly),
        cache,
        budget: CtagsBudget::default(),
    };
    assert_proof_contract(dir.path(), &sha, &ok).await;
}

#[cfg(target_os = "linux")]
async fn assert_stalling_child_cleaned_up(script: &str) {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("ready.fifo");
    let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(status.success(), "mkfifo failed: {status}");
    let rx = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(&fifo)
        .unwrap();
    let mut fifo_reader = BufReader::new(rx);

    let pids = Arc::new(Mutex::new(Vec::new()));
    let on_spawn = Arc::new(Notify::new());
    let tagger = Tagger::Real {
        bin: PathBuf::from("/bin/sh"),
        args: vec![
            "-c".into(),
            script.into(),
            "_".into(),
            fifo.to_str().unwrap().into(),
        ],
        pids: Some(pids.clone()),
        on_spawn: Some(on_spawn.clone()),
        worker: tokio::sync::Mutex::new(None),
    };
    let blobs = vec![("a.rs".into(), Arc::<[u8]>::from(&b"fn a() {}"[..]))];
    let budget = CtagsBudget {
        wall_time: Duration::from_millis(250),
        ..Default::default()
    };
    let deadline = tokio::time::Instant::now() + budget.wall_time;
    let index_fut = tagger.index(&blobs, &budget, deadline);
    tokio::pin!(index_fut);

    let observed_pid: u32 = tokio::select! {
        res = &mut index_fut => {
            panic!("index returned before stalling child was observed: {res:?}");
        }
        pid = async {
            let mut line = String::new();
            let ((), read_res) = tokio::join!(
                on_spawn.notified(),
                fifo_reader.read_line(&mut line),
            );
            read_res.unwrap();
            line.trim().parse::<u32>().expect("numeric child pid from fifo")
        } => pid,
    };

    assert!(observed_pid > 0);
    assert_eq!(
        *pids.lock().unwrap(),
        vec![observed_pid],
        "stalling child pid must be registered while live"
    );
    let proc_dir = PathBuf::from(format!("/proc/{observed_pid}"));
    assert!(
        proc_dir.exists(),
        "stalling child {proc_dir:?} must exist while live"
    );

    let err = index_fut.await.unwrap_err();
    assert!(matches!(err, CtagsError::Budget("wall_time")), "{err:?}");
    assert!(
        pids.lock().unwrap().is_empty(),
        "stalling child pid {observed_pid} must be deregistered"
    );
    assert!(
        !proc_dir.exists(),
        "stalling child {proc_dir:?} must be terminated and reaped"
    );
    let Tagger::Real { worker, .. } = &tagger else {
        unreachable!();
    };
    assert!(
        worker.lock().await.is_none(),
        "terminated worker must not remain cached"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stalling_child_times_out_terminates_reaps_and_deregisters() {
    // 1. Handshake stall before emitting the program frame (terminates inside LiveCtags::spawn).
    assert_stalling_child_cleaned_up("printf '%s\\n' \"$$\" > \"$1\"; exec sleep 30").await;

    // 2. Mid-batch stall after a valid handshake and generate-tags request (terminates inside Tagger::Real::index).
    assert_stalling_child_cleaned_up(
        "printf '{\"_type\":\"program\",\"version\":\"6.2.1\"}\\n'; IFS= read -r _req; printf '%s\\n' \"$$\" > \"$1\"; exec sleep 30",
    )
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires DIFFPILOT_CTAGS_BIN pointing to pinned Universal Ctags 6.2.1"]
async fn real_ctags_binary_contract_suite() {
    let bin = PathBuf::from(std::env::var_os("DIFFPILOT_CTAGS_BIN").expect("ctags bin"));
    let (ver, sha256, feats) = verify_ctags_binary(&bin).expect("verify pinned ctags 6.2.1");
    let bin_s = bin.display();
    println!(
        "ctags_binary path={bin_s} version={ver:?} sha256={sha256} features={feats:?} args={CTAGS_ARGS:?}"
    );
    let (dir, sha) = fixture_repo();
    let cache = Arc::new(HybridCache::default());
    let tagger = Arc::new(Tagger::real(bin.clone(), None));
    let q = SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line: 7,
        column: 4,
    };
    // Fail on the same position first. A healthy request must repeat discovery and proof.
    let mut resolver = Resolver::new(Some(dir.path().join("missing")));
    let unavailable = resolver
        .resolve(dir.path(), &sha, &q, reserve().await.unwrap())
        .await
        .unwrap();
    assert!(unavailable.definitions.is_empty());
    resolver.bin = Some(bin.clone());
    for (line, column, expected) in [
        (7, 4, Some(("src/api.inc", 2, "Real inc doc."))),
        (8, 6, Some(("src/api.inc", 4, "Raw doc."))),
        (9, 17, Some(("src/api.inc", 4, "Raw doc."))),
        (10, 6, Some(("src/gated.rs", 4, "Active."))),
        (11, 6, Some(("src/user.rs", 5, ""))),
        (12, 10, None),
        (13, 4, None),
    ] {
        let query = SymbolQuery {
            line,
            column,
            ..q.clone()
        };
        let found = resolver
            .resolve(dir.path(), &sha, &query, reserve().await.unwrap())
            .await
            .unwrap();
        let targets: Vec<_> = found
            .definitions
            .iter()
            .map(|d| (d.path.as_str(), d.line, d.documentation.as_str()))
            .collect();
        assert_eq!(found.precise, expected.is_some(), "{line}");
        assert_eq!(targets, expected.into_iter().collect::<Vec<_>>(), "{line}");
    }
    let tight = HybridCtx {
        tagger: tagger.clone(),
        cache: cache.clone(),
        budget: CtagsBudget {
            max_input_bytes: 1,
            ..Default::default()
        },
    };
    assert!(matches!(
        hybrid_resolve(dir.path(), &sha, &q, reserve().await.unwrap(), &tight).await,
        Err(LinesError::SymbolBudget)
    ));
    assert_eq!(cache.counts(), (0, 0));
    let ctx = HybridCtx {
        tagger,
        cache: cache.clone(),
        budget: CtagsBudget::default(),
    };
    assert_proof_contract(dir.path(), &sha, &ctx).await;

    // Prove real Ctags actually indexed the nonstandard .inc file via virtual .rs naming,
    // and confirm raw-identifier resolution succeeds even when Ctags 6.2.1 omits `r#match`.
    let indexes = cache.indexes.lock().unwrap();
    assert!(!indexes.is_empty());
    let has_target = indexes
        .values()
        .any(|idx| idx.files_with_name("target").contains("src/api.inc"));
    assert!(has_target, "real Ctags must index target in src/api.inc");
    println!("real_ctags_binary_contract_suite=PASS");
}

#[cfg(target_os = "linux")]
fn fmt_stats(st: Option<&LookupStats>) -> String {
    match st {
        Some(s) => format!("{s:?}"),
        None => "unavailable".into(),
    }
}

#[cfg(target_os = "linux")]
enum PlatformResolver<'a> {
    Server(&'a Resolver),
    Hybrid(&'a HybridCtx),
}

#[cfg(target_os = "linux")]
async fn run_platform_workload(dir: &Path, tag: &str, resolver: PlatformResolver<'_>) {
    let (base, head) = (
        CommitSha(PLATFORM_BASE.into()),
        CommitSha(PLATFORM_HEAD.into()),
    );
    let pq = |line, column| SymbolQuery {
        path: "packages/rs-platform-wallet-ffi/src/persistence.rs".into(),
        side: LineSide::Head,
        line,
        column,
    };
    let exec = async |sha: &CommitSha, q: SymbolQuery| {
        let t = Instant::now();
        let (found, st) = match resolver {
            PlatformResolver::Hybrid(ctx) => {
                let (f, s) = hybrid_resolve(dir, sha, &q, reserve().await.unwrap(), ctx)
                    .await
                    .unwrap();
                (f, Some(s))
            }
            PlatformResolver::Server(resolver) => (
                resolver
                    .resolve(dir, sha, &q, reserve().await.unwrap())
                    .await
                    .unwrap(),
                None,
            ),
        };
        (t.elapsed().as_micros(), found, st)
    };
    let initial = proc_rss_hwm("/proc/self/status").unwrap();
    let (cold_us, f, cs) = exec(&base, pq(5223, 28)).await;
    assert!(f.precise && f.definitions[0].line == 5275);
    let after_cold = proc_rss_hwm("/proc/self/status").unwrap();
    let (warm_us, f, ws) = exec(&base, pq(5223, 28)).await;
    assert!(f.precise && f.definitions[0].line == 5275);
    let ((b_us, fb, bs), (h_us, fh, hs)) =
        tokio::join!(exec(&base, pq(2649, 26)), exec(&head, pq(2649, 26)));
    assert!(
        fb.precise
            && fb.definitions[0].line == 5559
            && fh.precise
            && fh.definitions[0].line == 5558
    );
    let after_pair = proc_rss_hwm("/proc/self/status").unwrap();
    println!(
        "{tag}_SAME_FILE cold_us={cold_us} warm_us={warm_us} concurrent_us=[{b_us},{h_us}] cold={} warm={} base={} head={} rss_hwm=({initial:?},{after_cold:?},{after_pair:?})",
        fmt_stats(cs.as_ref()),
        fmt_stats(ws.as_ref()),
        fmt_stats(bs.as_ref()),
        fmt_stats(hs.as_ref()),
    );

    // Overlapping cross-file base/head pair while Ctags is active.
    let ((cb_us, cfb, cbs), (ch_us, cfh, chs)) =
        tokio::join!(exec(&base, pq(3201, 36)), exec(&head, pq(3201, 36)));
    for (side_name, found) in [("base", &cfb), ("head", &cfh)] {
        assert!(!found.precise, "{side_name}: {found:?}");
        let [t] = found.definitions.as_slice() else {
            panic!("{side_name}: {found:?}");
        };
        assert_eq!(
            (t.path.as_str(), t.line),
            (
                "packages/rs-platform-wallet-ffi/src/asset_lock_persistence.rs",
                147
            )
        );
        assert!(t.documentation.contains("4-byte little-endian vout"));
    }
    let after_cross_pair = proc_rss_hwm("/proc/self/status").unwrap();
    println!(
        "{tag}_CROSS_FILE_CONCURRENT query=packages/rs-platform-wallet-ffi/src/persistence.rs:3201:36 concurrent_us=[{cb_us},{ch_us}] base={} head={} rss_hwm={after_cross_pair:?}",
        fmt_stats(cbs.as_ref()),
        fmt_stats(chs.as_ref()),
    );

    for (path, line, col) in CROSS_QUERIES {
        let (us, found, st) = exec(
            &head,
            SymbolQuery {
                path: path.into(),
                side: LineSide::Head,
                line,
                column: col,
            },
        )
        .await;
        assert!(!found.precise, "{found:?}");
        let [t] = found.definitions.as_slice() else {
            panic!("{found:?}");
        };
        assert_eq!(
            (t.path.as_str(), t.line),
            (
                "packages/rs-platform-wallet-ffi/src/asset_lock_persistence.rs",
                147
            )
        );
        assert!(t.documentation.contains("4-byte little-endian vout"));
        let mem = proc_rss_hwm("/proc/self/status").unwrap();
        println!(
            "{tag}_CROSS_FILE query={path}:{line}:{col} us={us} precise={} target={}:{}:{} doc_ok=true stats={} rss_hwm={mem:?}",
            found.precise,
            t.path,
            t.line,
            t.column,
            fmt_stats(st.as_ref()),
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires DIFFPILOT_NAV_CORPUS with dashpay/platform#6036 Git objects"]
async fn platform_baseline_benchmark() {
    let dir = PathBuf::from(std::env::var_os("DIFFPILOT_NAV_CORPUS").expect("corpus path"));
    let sampler = start_rss_sampler(Arc::new(Mutex::new(Vec::new())));
    println!(
        "BASELINE_CONFIG corpus={} base={PLATFORM_BASE} head={PLATFORM_HEAD}",
        dir.display()
    );
    let resolver = Resolver::new(None);
    run_platform_workload(&dir, "BASELINE", PlatformResolver::Server(&resolver)).await;
    let s = sampler.finish();
    let cache_len = resolver.cache.lock().await.len();
    let budget_pass = s.aggregate_peak_rss_kib < NAVIGATION_RSS_BUDGET_KIB;
    println!(
        "BASELINE_RSS_SUMMARY {s:?} cache_entries={cache_len} budget_128mib_pass={budget_pass}"
    );
    assert!(
        budget_pass,
        "128 MiB navigation aggregate RSS budget exceeded: aggregate_peak_rss_kib={} limit={NAVIGATION_RSS_BUDGET_KIB}",
        s.aggregate_peak_rss_kib
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires DIFFPILOT_NAV_CORPUS and DIFFPILOT_CTAGS_BIN"]
async fn platform_ctags_hybrid_benchmark() {
    let dir = PathBuf::from(std::env::var_os("DIFFPILOT_NAV_CORPUS").expect("corpus path"));
    let bin = PathBuf::from(std::env::var_os("DIFFPILOT_CTAGS_BIN").expect("ctags bin"));
    let (ver, sha256, feats) = verify_ctags_binary(&bin).expect("verify pinned ctags 6.2.1");
    let pids = Arc::new(Mutex::new(Vec::new()));
    let sampler = start_rss_sampler(pids.clone());
    let ctx = HybridCtx {
        tagger: Arc::new(Tagger::real(bin.clone(), Some(pids))),
        cache: Arc::new(HybridCache::default()),
        budget: CtagsBudget::default(),
    };
    println!(
        "HYBRID_CONFIG corpus={} base={PLATFORM_BASE} head={PLATFORM_HEAD} ctags_bin={} version={ver:?} sha256={sha256} features={feats:?} args={CTAGS_ARGS:?} budget={:?}",
        dir.display(),
        bin.display(),
        ctx.budget
    );
    run_platform_workload(&dir, "HYBRID", PlatformResolver::Hybrid(&ctx)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let s = sampler.finish();
    let idxs = ctx.cache.indexes.lock().unwrap_or_else(|e| e.into_inner());
    let heap: usize = idxs.values().map(|i| i.heap_bytes()).sum();
    let res_len = ctx
        .cache
        .results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len();
    let budget_pass = s.aggregate_peak_rss_kib < NAVIGATION_RSS_BUDGET_KIB;
    println!(
        "HYBRID_RSS_SUMMARY {s:?} final_aggregate_rss_kib={} index_cache_entries={} index_heap_bytes={heap} result_cache_entries={res_len} budget_128mib_pass={budget_pass}",
        s.final_self_rss_kib + s.final_child_rss_kib,
        idxs.len(),
    );
    assert!(
        budget_pass,
        "128 MiB navigation aggregate RSS budget exceeded: aggregate_peak_rss_kib={} limit={NAVIGATION_RSS_BUDGET_KIB}",
        s.aggregate_peak_rss_kib
    );
}

#[tokio::test]
async fn unavailable_ctags_does_not_publish_cross_file_results() {
    let (dir, sha) = fixture_repo();
    let position = SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line: 7,
        column: 4,
    };
    let resolver = Resolver::new(Some(dir.path().join("missing")));
    let found = resolver
        .resolve(dir.path(), &sha, &position, reserve().await.unwrap())
        .await
        .unwrap();
    assert!(found.definitions.is_empty());
    assert!(resolver.cache.lock().await.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires DIFFPILOT_NAV_CORPUS and DIFFPILOT_CTAGS_BIN"]
async fn platform_production_ctags_benchmark() {
    let dir = PathBuf::from(std::env::var_os("DIFFPILOT_NAV_CORPUS").unwrap());
    let sampler = start_rss_sampler(super::ctags::ACTIVE_PIDS.clone());
    let resolver = Resolver::new(Some(
        std::env::var_os("DIFFPILOT_CTAGS_BIN")
            .expect("ctags bin")
            .into(),
    ));
    run_platform_workload(&dir, "PRODUCTION", PlatformResolver::Server(&resolver)).await;
    let summary = sampler.finish();
    println!("PRODUCTION_RSS {summary:?}");
    assert!(summary.child_peak_rss_kib > 0);
    assert!(summary.aggregate_peak_rss_kib < NAVIGATION_RSS_BUDGET_KIB);
}

#[tokio::test]
async fn disconnect_while_waiting_to_publish_leaves_the_position_uncached() {
    let (dir, sha) = fixture_repo();
    let resolver = Resolver::new(None);
    let position = SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line: 11,
        column: 6,
    };
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let permit = Arc::new(slots.clone().acquire_owned().await.unwrap());
    let mut request = Box::pin(resolver.resolve(dir.path(), &sha, &position, permit));
    // Let the cold read pass its cache probe, then hold publication until the caller disconnects.
    let parser = super::PARSER.lock().await;
    assert!(futures::poll!(&mut request).is_pending());
    let cache = resolver.cache.lock().await;
    drop(parser);
    tokio::select! {
        biased;
        result = &mut request => panic!("unexpected early result {result:?}"),
        permit = tokio::time::timeout(super::WAIT, slots.acquire()) => {
            let _finished = permit.unwrap().unwrap(); // Package lookup handed back the last permit.
        }
    }
    drop(request);
    assert!(cache.is_empty());
    drop(cache);
    assert!(
        resolver
            .resolve(dir.path(), &sha, &position, reserve().await.unwrap())
            .await
            .unwrap()
            .precise
    );
    assert_eq!(resolver.cache.lock().await.len(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn disconnect_during_cold_origin_read_holds_admission_until_git_finishes() {
    let (dir, sha) = fixture_repo();
    // The first cat-file process waits for EOF while reading this repository-local include.
    let fifo = dir.path().join(".git/pause");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(dir.path())
            .args(["config", "--local", "include.path", "pause"])
            .status()
            .unwrap()
            .success()
    );
    let resolver = Resolver::new(None);
    let position = SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line: 7,
        column: 4,
    };
    let slots = Arc::new(tokio::sync::Semaphore::new(2));
    let _other = slots.acquire().await.unwrap();
    let permit = Arc::new(slots.clone().acquire_owned().await.unwrap());
    let mut request = Box::pin(resolver.resolve(dir.path(), &sha, &position, permit));
    let writer = tokio::select! {
        result = &mut request => panic!("origin read finished before opening the FIFO: {result:?}"),
        writer = tokio::time::timeout(super::WAIT, async {
            loop {
                if let Ok(writer) = tokio::net::unix::pipe::OpenOptions::new().open_sender(&fifo) {
                    break writer;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }) => writer.expect("git opened the FIFO for reading"),
    };
    std::fs::remove_file(fifo).unwrap();
    drop(request);
    assert!(
        slots.try_acquire().is_err(),
        "cancelled Git read still occupies its lookup slot"
    );
    drop(writer);
    let (_, retry) = super::reserve_on(&slots, std::future::ready(()))
        .await
        .unwrap();
    assert!(resolver.cache.lock().await.is_empty());
    let found = resolver
        .resolve(dir.path(), &sha, &position, retry)
        .await
        .unwrap();
    assert!(found.precise);
    assert_eq!(found.definitions[0].path, "src/api.inc");
}
