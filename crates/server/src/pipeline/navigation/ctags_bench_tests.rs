//! Reproducible Platform benchmark and contract harness for the Universal Ctags 6.2.1 hybrid.
//!
//! Reproduction (Linux, Platform PR 6036 corpus + pinned Universal Ctags 6.2.1 binary):
//! - `DIFFPILOT_CTAGS_BIN=/path/to/ctags-universal cargo test -p server --lib pipeline::navigation::ctags_bench_tests::real_ctags_binary_contract_suite -- --ignored --nocapture`
//! - `DIFFPILOT_NAV_CORPUS=/data/tmp/platform-pin-cache cargo test -p server --lib pipeline::navigation::ctags_bench_tests::platform_baseline_benchmark -- --ignored --nocapture`
//! - `DIFFPILOT_NAV_CORPUS=/data/tmp/platform-pin-cache DIFFPILOT_CTAGS_BIN=/path/to/ctags-universal cargo test -p server --lib pipeline::navigation::ctags_bench_tests::platform_ctags_hybrid_benchmark -- --ignored --nocapture`

use super::package::{load_blobs, prepare_manifests};
use super::{
    Found, Key, LinesError, LookupPermit, MAX_HITS, MIB, Visibility, finish, limits, mirror,
    parse_in_slot, reserve, resolve,
};
use analysis::blob::Blob;
use analysis::tech::plugin_for;
use contracts::{api::navigation::SymbolQuery, common::LineSide, ids::CommitSha};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

const PINNED_VER: &str = "Universal Ctags 6.2.1";
const REQ_FEATURES: &[&str] = &["json", "interactive", "sandbox"];
const CTAGS_ARGS: &[&str] = &[
    "--options=NONE",
    "--_interactive=sandbox",
    "--languages=Rust",
    "--fields=+neKKSZatpirm",
    "--sort=no",
];
const PLATFORM_BASE: &str = "dbbfb45c8874dde6d61a6407883841dea937e5f1";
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
    if !ver.starts_with(PINNED_VER) {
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
    let sha256 = hex::encode(Sha256::digest(std::fs::read(path)?));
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

fn read_json_line(
    reader: &mut impl BufRead,
    line: &mut String,
    start: Instant,
    wall: Duration,
) -> Result<(usize, serde_json::Value), CtagsError> {
    if start.elapsed() >= wall {
        return Err(CtagsError::Budget("wall_time"));
    }
    line.clear();
    let n = reader.read_line(line)?;
    if n == 0 {
        return Err(CtagsError::Protocol("unexpected eof".into()));
    }
    let v = serde_json::from_str(line).map_err(|e| CtagsError::Protocol(e.to_string()))?;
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
    fn spawn(
        bin: &Path,
        wall: Duration,
        pids: Option<Arc<Mutex<Vec<u32>>>>,
    ) -> Result<Self, CtagsError> {
        let mut child = Command::new(bin)
            .args(CTAGS_ARGS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let pid = child.id();
        if let Some(p) = &pids {
            p.lock().unwrap_or_else(|e| e.into_inner()).push(pid);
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
        let (start, mut line) = (Instant::now(), String::new());
        loop {
            let (_, v) = read_json_line(&mut live.stdout, &mut line, start, wall)?;
            match v["_type"].as_str() {
                Some("program") => {
                    let ver = v["version"].as_str().unwrap_or("");
                    return if ver == "6.2.1" {
                        Ok(live)
                    } else {
                        Err(CtagsError::Version(ver.into()))
                    };
                }
                Some("error") if v["warning"].as_bool() == Some(true) => {}
                other => {
                    return Err(CtagsError::Protocol(format!(
                        "unexpected handshake: {other:?}"
                    )));
                }
            }
        }
    }
}
#[cfg(target_os = "linux")]
impl Drop for LiveCtags {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(p) = &self.pids {
            p.lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|&id| id != self.pid);
        }
    }
}

enum Tagger {
    #[cfg(target_os = "linux")]
    Real {
        bin: PathBuf,
        pids: Option<Arc<Mutex<Vec<u32>>>>,
        worker: Mutex<Option<LiveCtags>>,
    },
    Fail,
    SlowFail,
    MockTargetOnly,
}
impl Tagger {
    fn index(
        &self,
        blobs: &[(String, Arc<[u8]>)],
        budget: &CtagsBudget,
    ) -> Result<CompactIndex, CtagsError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Real { bin, pids, worker } => {
                let start = Instant::now();
                let mut g = worker.lock().unwrap_or_else(|e| e.into_inner());
                let mut live = match g.take() {
                    Some(w) => w,
                    None => LiveCtags::spawn(bin, budget.wall_time, pids.clone())?,
                };
                let res = run_ctags_batch(&mut live.stdin, &mut live.stdout, blobs, budget, start);
                if res.is_ok() {
                    *g = Some(live);
                }
                res
            }
            Self::Fail => Err(CtagsError::Budget("max_input_bytes")),
            Self::SlowFail => {
                std::thread::sleep(Duration::from_millis(60));
                Err(CtagsError::Budget("wall_time"))
            }
            Self::MockTargetOnly => Ok(CompactIndex {
                paths: blobs.iter().map(|(p, _)| p.clone()).collect(),
                tags: blobs
                    .iter()
                    .enumerate()
                    .filter(|(_, (p, _))| p == "src/api.inc")
                    .map(|(i, _)| (i as u32, "target".into()))
                    .collect(),
                ..Default::default()
            }),
        }
    }
}

fn run_ctags_batch<W: Write, R: BufRead>(
    writer: &mut W,
    reader: &mut R,
    blobs: &[(String, Arc<[u8]>)],
    budget: &CtagsBudget,
    start: Instant,
) -> Result<CompactIndex, CtagsError> {
    if blobs.len() > budget.max_files {
        return Err(CtagsError::Budget("max_files"));
    }
    let (mut index, mut line) = (CompactIndex::default(), String::new());
    for (path, bytes) in blobs {
        if start.elapsed() >= budget.wall_time {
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
        writeln!(writer, "{req}")?;
        writer.write_all(bytes)?;
        writer.flush()?;
        loop {
            let (n, v) = read_json_line(reader, &mut line, start, budget.wall_time)?;
            index.output_bytes += n;
            if index.output_bytes > budget.max_output_bytes {
                return Err(CtagsError::Budget("max_output_bytes"));
            }
            match v["_type"].as_str() {
                Some("completed") => break,
                Some("tag") => {
                    if index.tags.len() >= budget.max_tags {
                        return Err(CtagsError::Budget("max_tags"));
                    }
                    if let Some(name) = v["name"].as_str() {
                        index.tags.push((path_idx, name.into()));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(index)
}

#[derive(Clone, Debug, Default)]
struct LookupStats {
    reads: usize,
    bytes: usize,
    ctags_files: usize,
    ctags_in: usize,
    ctags_out: usize,
    ctags_tags: usize,
    ctags_hit: bool,
    result_hit: bool,
}

struct HybridCtx {
    tagger: Arc<Tagger>,
    cache: Arc<HybridCache>,
    budget: CtagsBudget,
}

fn identifier_at(text: &str, line: u32, column: u32) -> Option<String> {
    let s = text.lines().nth(line.saturating_sub(1) as usize)?;
    let b = s.as_bytes();
    let is_id = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'#';
    let (mut lo, mut hi) = (
        (column as usize).min(b.len()),
        (column as usize).min(b.len()),
    );
    while lo > 0 && is_id(b[lo - 1]) {
        lo -= 1;
    }
    while hi < b.len() && is_id(b[hi]) {
        hi += 1;
    }
    (lo < hi).then(|| s[lo..hi].into())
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
    let token = std::str::from_utf8(&origin)
        .ok()
        .and_then(|s| identifier_at(s, pos.line, pos.column));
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
        let admitted: Vec<_> = sources
            .paths
            .iter()
            .zip(&sources.blobs)
            .filter_map(|(p, b)| match b {
                Blob::Content(bytes) => Some((p.clone(), bytes.clone())),
                _ => None,
            })
            .collect();
        let index = if !admitted.is_empty() {
            let ikey = (
                dir.to_owned(),
                sha.clone(),
                admitted.iter().map(|(p, _)| p.clone()).collect(),
            );
            let cached = ctx
                .cache
                .indexes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&ikey)
                .cloned();
            let arc = if let Some(hit) = cached {
                st.ctags_hit = true;
                hit
            } else {
                let (t, b, p) = (ctx.tagger.clone(), ctx.budget.clone(), permit.clone());
                let idx = Arc::new(
                    mirror::in_read_slot(move || {
                        let _h = p;
                        t.index(&admitted, &b)
                    })
                    .await??,
                );
                ctx.cache
                    .indexes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(ikey, idx.clone());
                idx
            };
            (st.ctags_files, st.ctags_in, st.ctags_out, st.ctags_tags) = (
                arc.paths.len(),
                arc.input_bytes,
                arc.output_bytes,
                arc.tags.len(),
            );
            Some(arc)
        } else {
            None
        };
        // Discovery only: narrow non-root admitted files on Ctags match; proof stays in resolve_filtered.
        let hits: BTreeSet<String> = match (&index, &token) {
            (Some(idx), Some(tok)) if !tok.starts_with("r#") => idx.files_with_name(tok),
            _ => BTreeSet::new(),
        };
        let (result, next, loaded) = parse_in_slot(permit.clone(), move || {
            let out = sources.resolve_filtered(&mut plan, |p| {
                hits.is_empty()
                    || matches!(
                        p.rsplit('/').next().unwrap_or(p),
                        "lib.rs" | "main.rs" | "mod.rs"
                    )
                    || hits.contains(p)
            });
            (out, plan, sources)
        })
        .await?;
        let result = result.ok_or(LinesError::SymbolBudget)?;
        if follow_up || next.paths.is_empty() || remaining == 0 {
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
fn start_rss_sampler(
    pids: Arc<Mutex<Vec<u32>>>,
) -> (Arc<AtomicBool>, std::thread::JoinHandle<RssSummary>) {
    let running = Arc::new(AtomicBool::new(true));
    let flag = running.clone();
    let handle = std::thread::spawn(move || {
        let mut s = RssSummary::default();
        let sample = |s: &mut RssSummary| {
            let Some((sr, sh)) = proc_rss_hwm("/proc/self/status") else {
                return;
            };
            let mut child_sum = 0;
            for pid in pids.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                if let Some((r, h)) = proc_rss_hwm(&format!("/proc/{pid}/status")) {
                    child_sum += r;
                    s.child_peak_rss_kib = s.child_peak_rss_kib.max(r);
                    s.child_hwm_kib = s.child_hwm_kib.max(h);
                }
            }
            s.samples += 1;
            s.self_peak_rss_kib = s.self_peak_rss_kib.max(sr);
            s.self_hwm_kib = s.self_hwm_kib.max(sh);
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
    (running, handle)
}

fn fixture_repo() -> (tempfile::TempDir, CommitSha) {
    let dir = tempfile::tempdir().unwrap();
    for (rel, body) in [
        (
            "Cargo.toml",
            "[package]\nname='fixture'\nversion='1.0.0'\nedition='2024'",
        ),
        (
            "src/lib.rs",
            "mod user;\n#[path = \"api.inc\"] mod api;\nmod gated;",
        ),
        (
            "src/user.rs",
            "use crate::api::{target, r#match as call_raw};\nuse crate::gated::gated_fn;\nstruct S;\nimpl S { fn inherent(&self) {} }\nfn run(s: &S) {\n    target();\n    call_raw();\n    gated_fn();\n    s.inherent();\n    unrelated_only();\n}\n",
        ),
        (
            "src/api.inc",
            "/// Real inc doc.\npub fn target() {}\n/// Raw doc.\npub fn r#match() {}",
        ),
        (
            "src/gated.rs",
            "#[cfg(any())]\npub fn gated_fn() {}\n/// Active.\npub fn gated_fn() {}",
        ),
        (
            "other_crate/Cargo.toml",
            "[package]\nname='other'\nversion='1.0.0'\nedition='2024'",
        ),
        (
            "other_crate/src/lib.rs",
            "pub fn target() {}\npub fn unrelated_only() {}",
        ),
    ] {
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

async fn assert_proof_contract(dir: &Path, sha: &CommitSha, ctx: &HybridCtx) {
    let q = |line, column| SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line,
        column,
    };
    for (line, col, path, def_line, doc) in [
        (6, 4, "src/api.inc", 2, "Real inc doc."),
        (7, 6, "src/api.inc", 4, "Raw doc."),
        (8, 6, "src/gated.rs", 4, "Active."),
        (9, 6, "src/user.rs", 4, ""),
    ] {
        let (f, _) = hybrid_resolve(dir, sha, &q(line, col), reserve().await.unwrap(), ctx)
            .await
            .unwrap();
        assert!(f.precise && f.definitions.len() == 1, "line={line} {f:?}");
        let d = &f.definitions[0];
        assert_eq!(
            (d.path.as_str(), d.line, d.documentation.as_str()),
            (path, def_line, doc)
        );
    }
    let (unrel, _) = hybrid_resolve(dir, sha, &q(10, 4), reserve().await.unwrap(), ctx)
        .await
        .unwrap();
    assert!(!unrel.precise && unrel.definitions.is_empty());
    let (cached, st) = hybrid_resolve(dir, sha, &q(6, 4), reserve().await.unwrap(), ctx)
        .await
        .unwrap();
    assert!(st.result_hit);
    assert_eq!(cached.definitions.len(), 1);
    let mut hidden = Visibility::default();
    hidden.head.insert("src/api.inc".into(), false);
    let visible: Vec<_> = cached
        .definitions
        .iter()
        .filter(|d| hidden.side(LineSide::Head).get(&d.path) != Some(&false))
        .collect();
    assert!(visible.is_empty());
}

#[test]
fn ctags_binary_verification_rejects_wrong_version_and_missing_features() {
    let (v, f) = parse_version_and_features(
        "Universal Ctags 6.2.1\n  Optional compiled features: +json, +interactive, +sandbox\n",
    )
    .unwrap();
    assert!(v.starts_with(PINNED_VER) && REQ_FEATURES.iter().all(|r| f.iter().any(|g| g == r)));
    assert!(matches!(
        parse_version_and_features(
            "Universal Ctags 6.1.0\n  Optional compiled features: +json, +interactive, +sandbox\n"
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
async fn budget_and_cancellation_do_not_poison_cache_and_retry_succeeds() {
    let blobs = vec![
        ("a.rs".into(), Arc::<[u8]>::from(&b"fn a() {}"[..])),
        ("b.rs".into(), Arc::<[u8]>::from(&b"fn b() {}"[..])),
    ];
    let out = "{\"_type\":\"tag\",\"name\":\"a\",\"line\":1}\n{\"_type\":\"tag\",\"name\":\"b\",\"line\":1}\n{\"_type\":\"completed\"}\n";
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
            Instant::now(),
        )
        .unwrap_err();
        assert!(matches!(err, CtagsError::Budget(r) if r == want), "{err:?}");
    }
    let (dir, sha) = fixture_repo();
    let q = SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line: 6,
        column: 4,
    };
    let cache = Arc::new(HybridCache::default());
    let fail = HybridCtx {
        tagger: Arc::new(Tagger::Fail),
        cache: cache.clone(),
        budget: CtagsBudget::default(),
    };
    assert!(matches!(
        hybrid_resolve(dir.path(), &sha, &q, reserve().await.unwrap(), &fail).await,
        Err(LinesError::SymbolBudget)
    ));
    assert_eq!(cache.counts(), (0, 0));

    let (d, s, qc, cc) = (dir.path().to_owned(), sha.clone(), q.clone(), cache.clone());
    let h = tokio::spawn(finish(reserve().await.unwrap(), async move {
        let slow = HybridCtx {
            tagger: Arc::new(Tagger::SlowFail),
            cache: cc,
            budget: CtagsBudget::default(),
        };
        hybrid_resolve(&d, &s, &qc, reserve().await.unwrap(), &slow).await
    }));
    tokio::time::sleep(Duration::from_millis(10)).await;
    h.abort();
    assert!(h.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(cache.counts(), (0, 0));

    let ok = HybridCtx {
        tagger: Arc::new(Tagger::MockTargetOnly),
        cache,
        budget: CtagsBudget::default(),
    };
    assert_proof_contract(dir.path(), &sha, &ok).await;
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
    let tagger = Arc::new(Tagger::Real {
        bin,
        pids: None,
        worker: Mutex::new(None),
    });
    let q = SymbolQuery {
        path: "src/user.rs".into(),
        side: LineSide::Head,
        line: 6,
        column: 4,
    };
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
    assert_proof_contract(
        dir.path(),
        &sha,
        &HybridCtx {
            tagger,
            cache,
            budget: CtagsBudget::default(),
        },
    )
    .await;
    println!("real_ctags_binary_contract_suite=PASS");
}

#[cfg(target_os = "linux")]
async fn run_platform_workload(dir: &Path, hybrid: Option<&HybridCtx>) {
    let (base, head) = (
        CommitSha(PLATFORM_BASE.into()),
        CommitSha(PLATFORM_HEAD.into()),
    );
    let tag = if hybrid.is_some() {
        "HYBRID"
    } else {
        "BASELINE"
    };
    let pq = |line, column| SymbolQuery {
        path: "packages/rs-platform-wallet-ffi/src/persistence.rs".into(),
        side: LineSide::Head,
        line,
        column,
    };
    let exec = async |sha: &CommitSha, q: SymbolQuery| {
        let t = Instant::now();
        let (found, st) = match hybrid {
            Some(ctx) => hybrid_resolve(dir, sha, &q, reserve().await.unwrap(), ctx)
                .await
                .unwrap(),
            None => (
                resolve(dir, sha, &q, reserve().await.unwrap())
                    .await
                    .unwrap(),
                LookupStats::default(),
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
        "{tag}_SAME_FILE cold_us={cold_us} warm_us={warm_us} concurrent_us=[{b_us},{h_us}] cold={cs:?} warm={ws:?} base={bs:?} head={hs:?} rss_hwm=({initial:?},{after_cold:?},{after_pair:?})"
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
            "{tag}_CROSS_FILE query={path}:{line}:{col} us={us} precise={} target={}:{}:{} doc_ok=true stats={st:?} rss_hwm={mem:?}",
            found.precise, t.path, t.line, t.column
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires DIFFPILOT_NAV_CORPUS with dashpay/platform#6036 Git objects"]
async fn platform_baseline_benchmark() {
    let dir = PathBuf::from(std::env::var_os("DIFFPILOT_NAV_CORPUS").expect("corpus path"));
    let (flag, handle) = start_rss_sampler(Arc::new(Mutex::new(Vec::new())));
    println!(
        "BASELINE_CONFIG corpus={} base={PLATFORM_BASE} head={PLATFORM_HEAD}",
        dir.display()
    );
    run_platform_workload(&dir, None).await;
    flag.store(false, Ordering::Relaxed);
    let s = handle.join().unwrap();
    let cache_len = super::CACHE.lock().unwrap_or_else(|e| e.into_inner()).len();
    println!(
        "BASELINE_RSS_SUMMARY {s:?} cache_entries={cache_len} budget_64mib_pass={}",
        s.aggregate_peak_rss_kib < 64 * 1024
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
    let (flag, handle) = start_rss_sampler(pids.clone());
    let ctx = HybridCtx {
        tagger: Arc::new(Tagger::Real {
            bin: bin.clone(),
            pids: Some(pids),
            worker: Mutex::new(None),
        }),
        cache: Arc::new(HybridCache::default()),
        budget: CtagsBudget::default(),
    };
    println!(
        "HYBRID_CONFIG corpus={} base={PLATFORM_BASE} head={PLATFORM_HEAD} ctags_bin={} version={ver:?} sha256={sha256} features={feats:?} args={CTAGS_ARGS:?} budget={:?}",
        dir.display(),
        bin.display(),
        ctx.budget
    );
    run_platform_workload(&dir, Some(&ctx)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    flag.store(false, Ordering::Relaxed);
    let s = handle.join().unwrap();
    let idxs = ctx.cache.indexes.lock().unwrap_or_else(|e| e.into_inner());
    let heap: usize = idxs.values().map(|i| i.heap_bytes()).sum();
    let res_len = ctx
        .cache
        .results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len();
    println!(
        "HYBRID_RSS_SUMMARY {s:?} final_aggregate_rss_kib={} index_cache_entries={} index_heap_bytes={heap} result_cache_entries={res_len} budget_64mib_pass={}",
        s.final_self_rss_kib + s.final_child_rss_kib,
        idxs.len(),
        s.aggregate_peak_rss_kib < 64 * 1024
    );
}
