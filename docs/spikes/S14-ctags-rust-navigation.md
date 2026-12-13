# S14: Universal Ctags hybrid for deterministic Rust hover and navigation

Date 2026-12-11. Question: should DiffPilot adopt a pinned Universal Ctags subprocess for repository-wide declaration discovery while a thin custom layer retains Rust module, import, type, and call disambiguation?

**Verdict: Conditional GO (scoped hybrid).** Use Universal Ctags 6.2.1 in seccomp-sandboxed interactive JSONL mode (`--options=NONE --_interactive=sandbox`) to replace bounded Cargo workspace crawling and cross-file tree-sitter scanning (`targets.rs`, `layout.rs`, `package.rs`), while retaining a thin custom `tree-sitter-rust` layer for call-site analysis, local/import/receiver/visibility/`cfg` verification, and candidate Rustdoc extraction. Do **not** treat Ctags as a precision oracle (`precise=true` still requires custom proof), and do **not** expect Ctags alone to reduce the +32 MiB RSS spike from parsing a 656 KB origin file with `tree-sitter-rust`; the accepted integrated navigation aggregate RSS ceiling is **128 MiB (`131,072 KiB`)**, which accommodates both the measured baseline and Ctags-hybrid runs (~70–83 MiB).

## 1. Universal Ctags 6.2.1 verification

| Property | Verified value |
|---|---|
| Upstream & maintenance | `universal-ctags/ctags`, active; latest stable `v6.2.1` (Oct 2025; Ubuntu 26.04 package `universal-ctags=6.2.1-1`, compiled 2025-11-20) |
| License | GPL-2.0-or-later. Invoked across a process boundary (same model as `git` in `deploy/server/Dockerfile`); Ubuntu package copyright and `packages.txt` source pin satisfy existing server image notice rules (`deploy/notices/README.md`) |
| Pinned deployment | `apt-get install -y --no-install-recommends universal-ctags=6.2.1-1` in `deploy/server/Dockerfile` (Ubuntu 26.04 base digest already pinned); `.deb` SHA-256 `7dadace3d0f8aae11cd3b6ef54f183898eec0f529591dc9f3a7f7e0887b500a9`; runtime deps `libc6`, `libjansson4`, `libseccomp2`, `libxml2-16`, `libyaml-0-2` |
| Compiled features | `+json`, `+interactive`, `+sandbox`, `+regex`, `+wildcards`, `+iconv`, `+yaml`, `+optscript` |
| Deterministic controls | `--options=NONE` (ignores repo `.ctags`, `.ctags.d`, `$HOME`, and env vars), `--languages=Rust`, `--fields=+neKKSZatpirm`, `--sort=no` |
| Pinned-revision safety | `--_interactive=sandbox` applies a Linux `libseccomp` BPF filter blocking `open`/filesystem syscalls; accepts inline pinned Git blobs on `stdin` (`{"command":"generate-tags","filename":"...","size":N}\n<bytes>`) and streams JSONL tags on `stdout` — zero working tree checkout |
| Rust kinds emitted | `C` constant, `M` macro, `P` method, `c` implementation, `e` enumerator, `f` function, `g` enum, `i` interface (trait), `m` field, `n` module, `s` struct, `t` typedef, `v` variable |
| Rust-specific fields/roles | None (`--list-fields=Rust` and `--list-roles=Rust` are empty); uses general JSON fields `name`, `path`, `line`, `pattern`, `kind`, `scope`, `scopeKind`, `signature`, `roles` |

## 2. Measured evidence on Platform PR 6036

Corpus: `/data/tmp/platform-pin-cache` (`BASE=dbbfb45c8874dde6d61a6407883841dea937e5f1`, `HEAD=e0326678387e66922d9221eb894cdb7086f09043`; 53 Cargo workspace members, 7,806 `.rs` files at `HEAD`, 139 `.rs` files in `packages/rs-platform-wallet-ffi`, 77 locally cached = 2.49 MiB including 656 KB `persistence.rs`).

### Baseline: current custom resolver (`6262f4e8`)

| Scenario | Wall time | Result | Process `VmRSS` / `VmHWM` |
|---|---:|---|---|
| Initial test process | — | — | `17,192 KiB` (16.8 MiB) |
| Cold same-file `persistence.rs:5223:28` (`build_core_address_entry_ffi`) | 107.3 ms (608.9 ms w/ promisor) | `L5275`, `precise=true` | `49,328 KiB` (48.2 MiB, **+32.1 MiB**) |
| Warm same-file `persistence.rs:5223:28` | 26 µs | `L5275`, `precise=true` | unchanged |
| Concurrent base+head `persistence.rs:2649:26` (`build_address_pools_from_derived`) | `[191.8 ms, 106.0 ms]` | BASE `L5559`, HEAD `L5558`, `precise=true` | `63,788 KiB` (62.3 MiB, **+14.5 MiB**) |
| Cross-file `invitation_persistence.rs:59:54` (`crate::asset_lock_persistence::outpoint_to_bytes`) | included in run | `asset_lock_persistence.rs:147`, doc ok, `precise=false` | `69,184 KiB` (**67.6 MiB — within 128 MiB ceiling**) |
| Cross-file `persistence.rs:3201:36`, `3227:36`, `6611:24`, `6650:24` (`outpoint_to_bytes`) | 383.6–407.9 ms each | `asset_lock_persistence.rs:147:7`, doc ok, `precise=false` | `69,904` → `71,944 KiB` (**70.3 MiB — within 128 MiB ceiling**) |

### Universal Ctags 6.2.1 (`--options=NONE --_interactive=sandbox --languages=Rust --fields=+neKKSZatpirm --sort=no`)

| Workload | Files / Bytes | Tags (fn+method) | Wall time | Ctags `VmRSS` / `VmHWM` (`/proc/<pid>/status`) |
|---|---:|---:|---:|---|
| Startup | 0 | 0 | — | `5,572 KiB` / `5,572 KiB` (5.4 MiB) |
| Single file `persistence.rs` | 1 / 656 KB | 807 (331) | 18.6 ms | `5,884 KiB` / `7,476 KiB` (7.3 MiB) |
| Key 3 files (BASE & HEAD) | 3 / 670 KB | — | 15.2 ms each | `7,476 KiB` (7.3 MiB) |
| `rs-platform-wallet-ffi` local subset | 77 / 2.49 MiB | 3,756 (1,588) | 33.9 ms | `5,884 KiB` / `7,476 KiB` (7.3 MiB) |
| Scaled full-repo (timing) | 7,800 / 198.8 MiB | 294,918 (125,814) | 2,409.9 ms | — (timed run) |
| Scaled full-repo (RSS probe) | 7,900 / ~250 MiB | — | — | `5,812 KiB` / **`7,476 KiB` (7.3 MiB, O(1))** |

All target definitions matched exact lines and Rustdoc via lightweight window extraction (0 target-side tree-sitter parses): `build_core_address_entry_ffi` (`persistence.rs:5275`), `build_address_pools_from_derived` (`persistence.rs:5559` BASE / `5558` HEAD), and `outpoint_to_bytes` (`asset_lock_persistence.rs:147`, Rustdoc containing `"4-byte little-endian vout"`).

**RSS separation and budget impact:** The accepted integrated Rust-navigation aggregate RSS ceiling is **128 MiB (`131,072 KiB`)** across the server process and any active Ctags child. Ctags runs in a bounded **7.3 MiB** subprocess with zero memory growth across 7,900 files. A compact in-memory callable index `(path_id: u32, line: u32, kind: u8, scope_id: Option<u32>)` plus interned strings costs **< 100 KiB** per package (~4–6 MiB for all 7,806 Platform files, or ~0 MiB resident if backed by a per-commit SQLite/disk cache). The server process's main RSS jump (**+32.1 MiB** cold, **62.3 MiB** after concurrent base+head) comes from `tree-sitter-rust` parsing the 656 KB origin file `persistence.rs`. Measured end-to-end Platform runs (~70–72 MiB baseline; ~81–83 MiB Ctags-hybrid aggregate including the ~5.7 MiB Ctags child) pass under the 128 MiB ceiling with headroom. Removing the extra **+5.3–8.0 MiB** of cross-file tree-sitter parses (`lib.rs`, `asset_lock_persistence.rs`, and the double parse of `persistence.rs` in `resolve_targets`) or window-scoping origin parsing remains an optional optimization rather than a gate blocker.

## 3. Correctness and ambiguity matrix

| Case | Current custom resolver | Universal Ctags 6.2.1 alone | Recommended hybrid |
|---|---|---|---|
| `#[cfg(...)]` / `#[cfg_attr]` | Evaluates `cfg(any())` inactive and tracks `Gate::Possible` | Emits all gated items unconditionally (incl. `#[cfg(any())]`) | Ctags discovers candidates; custom window check applies `Gate` on candidate lines |
| Macros / generated items | No macro expansion; flags opaque macros in `attach()` | Tags `macro_rules!` and proc-macro-annotated items (`#[tokio::main]`, `#[async_trait]`); misses macro-generated fns | Same as current; no false positives from generated code |
| Re-exports (`pub use`, `as`, `*`) | Partial within bounded module tree | Not emitted at all | Custom layer resolves origin `use` aliases; Ctags finds underlying defs across workspace (`precise=false` if re-export chain unproven) |
| `Self` | Resolves `Self` via enclosing `impl_item` type | Not resolved (`signature` keeps literal `Self`) | Custom origin parser resolves `Self` to owner type before querying Ctags index |
| Trait vs inherent methods | Distinguishes `impl T for S`, `impl S`, blanket arity, receiver form | **Identical** `scope: "S", scopeKind: "implementation"` for inherent & trait impls; blanket `impl<T: A> B for T` emits `scope: "T"` | Ctags filters by `(name, kind=method)`; custom window check on candidate impl header distinguishes inherent vs trait vs blanket |
| Type / import aliases | Resolves `use a::b as c;` and tracks `Nominal` | Emits `typedef` for `type A = B`; ignores `use ... as` | Custom origin parser maps import alias -> target name before Ctags lookup |
| Raw & Unicode identifiers | Handles `r#ident` and NFC Unicode | **Drops `r#match`/`r#type` completely**; handles Unicode (`café`) | Custom origin fallback scans local/adjacent files when target name is a raw identifier |
| `const unsafe fn` quirk | Parses accurately | **Spurious** `{"name":"unsafe","kind":"constant"}` alongside real `function` tag | Filter Ctags index to callable/type kinds and verify candidate line with custom window check |
| Incomplete / >12-member workspaces | Hard-caps at 12 members; Platform (53 members) degrades to `precise=false` and misses cross-crate defs | Indexes any package or whole repo regardless of workspace size | Package-first Ctags index + optional repo-wide index finds cross-crate defs (`precise=false` when provenance incomplete) |
| Partial / malformed files | Tree-sitter error nodes suppress malformed calls | Recovers past syntax errors and tags surrounding functions | Custom origin call check stays conservative; Ctags still indexes valid declarations in partially broken target files |
| Rustdoc & byte column | Full AST extraction (`///`, `/** */`, `#[doc = "..."]`) + exact byte column | **Neither** Rustdoc nor byte column (1-based line only) | Custom bounded-window extractor around Ctags `line` reads exact byte column, signature, and Rustdoc |
| Pinned-revision safety | Reads immutable blobs via `git cat-file`, verifies regular blobs / no symlink traversal | `--_interactive=sandbox` + `--options=NONE` + `stdin` blobs; zero FS access | Preserves 100% pinned-commit isolation with seccomp defense-in-depth |

## 4. Proposed module, deployment, and failure contracts

- **Module boundaries:**
  - `crates/server/src/pipeline/navigation/ctags.rs` (new, infra): manages a bounded pool (1 worker, idle timeout 30 s, hard per-request timeout 2 s) of `ctags-universal --options=NONE --_interactive=sandbox --languages=Rust --fields=+neKKSZatpirm --sort=no`, fed exclusively from `analysis::blob` pinned reads (`git ls-tree` + `git cat-file --batch`, regular blobs only, `<= 1 MiB` per file). Startup handshake skips `"_type":"error","warning":true` lines (e.g. Cargo/TOML parser notice) until `"_type":"program"`. Caches compact per-`(mirror, sha, scope)` declaration indexes (LRU, bounded memory/disk).
  - `crates/analysis/src/tech/rust/navigation.rs` (domain, slimmed): parses only the origin file (once!) to produce a `CallSite { name, raw_ident, kind, owner, module_hint, receiver, caller_module, local_hits }`, plus a pure `verify_candidate(window_src, base_line, &CallSite) -> Option<SymbolDefinition>` that extracts byte column, signature, Rustdoc, `cfg`, visibility, and inherent/trait status from a ±40-line slice around each Ctags hit.
- **Deployment contract:** Add pinned `universal-ctags=6.2.1-1` to `deploy/server/Dockerfile` runtime stage (Ubuntu 26.04). Startup self-check verifies `ctags-universal --options=NONE --list-features` includes `json` and `sandbox`.
- **Failure contract:** If `ctags-universal` is absent, crashes, times out, or returns malformed JSONL, log a `warn` once, kill the child, and degrade cleanly to same-file resolution (`precise=false` or empty candidates) — never panic, never block HTTP handlers, never fall back to host filesystem paths.

## 5. Deletions/simplifications vs retained custom logic

- **Delete or drastically simplify (~1,235 LOC):**
  - `crates/analysis/src/tech/rust/navigation/targets.rs` (735 LOC): delete workspace member/glob/exclusion crawling (`workspace`, `packages`, `package_roots`, `attach`, `ModulePaths`). Replace with a tiny (~80 LOC) enclosing-package prefix resolver (`Cargo.toml` nearest ancestor) for package-first scoping.
  - `crates/analysis/src/tech/rust/navigation/layout.rs` (263 LOC): delete Cargo target auto-discovery (`targets`, `directories`, `auto`); keep only `relative_to` / module path normalization (~60 LOC).
  - `crates/server/src/pipeline/navigation/package.rs` (237 LOC): replace multi-round manifest/blob loop with Ctags index lookup + single batched `git cat-file` read of the ≤12 candidate files' windows.
  - `crates/analysis/src/tech/rust/navigation.rs`: remove `resolve_targets` double-parse of the origin file and whole-file `matches_in` scanning of unrelated files (~300 LOC removed).
- **Retain (thin custom layer, ~1,100–1,300 LOC):**
  - Origin call-site identification, local binding shadowing, `use`/alias resolution, `Self` resolution, receiver type inference (`receiver.rs`), visibility (`visibility.rs`), blanket arity (`generics.rs`), `#[cfg]` gating, and Rustdoc + byte-column extraction on verified candidate windows.
  - `crates/server/src/pipeline/navigation.rs` admission control (`SLOTS`, `CACHE`, `Views`, `Visibility`, `in_files` mapping) and `crates/contracts/src/api/navigation.rs` (unchanged HTTP API).

## 6. Risks and rejected alternatives

- **Key risks:** (1) Origin 656 KB tree-sitter parse still consumes ~32 MiB RSS (concurrent base+head pair reaches 62.3 MiB before Ctags; full baseline/hybrid runs reach ~70–83 MiB aggregate); this fits within the accepted 128 MiB aggregate RSS ceiling, though large-file origin parsing remains the primary memory driver to monitor if concurrency or file-size limits increase. (2) Ctags Rust parser drops `r#ident` and conflates trait/inherent impls — mitigated by custom candidate-window verification and raw-ident fallback. (3) Linux-only `libseccomp` sandbox — acceptable because DiffPilot server images target `linux/amd64` only (`docs/deployment.md`).
- **Rejected alternatives:**
  - *Extend custom Cargo/tree-sitter crawler:* Already 4,035 production LOC, fails on 53-member workspaces, takes ~400 ms per cross-file lookup, and still incurs cross-file tree-sitter parse overhead on top of origin parsing.
  - *`rust-analyzer` / `scip-rust`:* Violates no-build and < 128 MiB RSS requirements (requires Cargo metadata/proc-macros and multi-GB RAM on Platform).
  - *`tree-sitter` repo-wide indexing:* Parsing 7,806 files in-process allocates tens of MiB per large file and is ~6x slower than Ctags on `persistence.rs` (107 ms vs 18.6 ms).
  - *`ripgrep` / regex-only symbol search:* No scope/kind/signature structure, high false-positive rate in comments/strings/macros, requires re-implementing a Rust declaration scanner.
