import type { PrRef } from "../../api/generated/types";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { useOutletContext, Link, Navigate, useLocation, useNavigate, useParams } from "react-router";
import { skipToken, useQuery } from "@tanstack/react-query";
import { api, ApiError, errorText } from "../../api/client";
import { routes } from "../../api/generated/routes";
import type { AnalysisId, FilesResponse, RelocationState, Tour } from "../../api/generated/types";
import { useDependencies, useFiles, useReviewSession, useTour } from "../../api/queries";
import { buttonClass } from "../../components/button/button";
import { DependencyNotices } from "../../components/deps/DependencyNotices";
import { LineLinkTo } from "../../components/deps/LineLinkTo";
import { Relocations } from "../../components/deps/Relocations";
import { DependencyTree } from "../../components/deps/DependencyTree";
import {
  crateFromHash,
  crateHash,
  crateKey,
  repositoryKey,
  unchangedCrate,
  type DepsLinks,
} from "../../components/deps/model";
import { filesHash } from "../../components/files/model";
import { githubLineUrl } from "../../components/github/links";
import { StatusMessage } from "../../components/status/StatusMessage";
import { Tooltip } from "../../components/tooltip/Tooltip";
import { inApp } from "../../components/inApp";
import { ReviewTopBar } from "../shell/ReviewTopBar";
import { GITHUB_SYNC_SETTINGS_PATH } from "../shell/paths";
import { checksHref } from "../tour/review";
import { analysisPath, analysisProgressPath, commentsPath, githubThreadPath, prPath } from "../pr/paths";

const SHOW_UNCHANGED = "diffpilot.deps.show-unchanged";

function loadShowUnchanged() {
  try {
    return localStorage.getItem(SHOW_UNCHANGED) === "true";
  } catch {
    return false;
  }
}

const openKey = (id: AnalysisId) => `diffpilot.deps.open.${id}`;

function loadOpen(id: AnalysisId): Record<string, boolean> {
  try {
    const stored: unknown = JSON.parse(localStorage.getItem(openKey(id)) ?? "{}");
    return stored && typeof stored === "object" && !Array.isArray(stored)
      ? Object.fromEntries(Object.entries(stored).filter(([, v]) => typeof v === "boolean"))
      : {};
  } catch {
    return {};
  }
}

/** Dependencies (brief 2026-11-20): the crates the pull request changes and what they depend on. */
export function DependenciesScreen() {
  const { analysisId = "" } = useParams();
  const pr = useOutletContext<PrRef>();
  const { reader } = useReviewSession();
  const tour = useTour(analysisId);
  const files = useFiles(analysisId);
  const login = reader?.login ?? null;
  const notFinished = [tour.error, files.error].some(
    (e) => e instanceof ApiError && e.code === "analysis_not_finished",
  );
  const refetchTour = tour.refetch;
  const refetchFiles = files.refetch;
  const fetchReady = useCallback(() => {
    void refetchTour();
    void refetchFiles();
  }, [refetchTour, refetchFiles]);
  if (notFinished) {
    return (
      <PendingDependencies
        scope={reader?.sessionScope}
        analysisId={analysisId}
        pr={pr}
        login={login}
        onReady={fetchReady}
      />
    );
  }
  const failed = [tour, files].find((q) => q.isError && !q.data);
  if (failed) {
    return (
      <Shell login={login}>
        <StatusMessage kind="error">{errorText(failed.error)}</StatusMessage>
        {failed.error instanceof ApiError && failed.error.code === "unauthenticated" ? (
          <a href={routes.authLogin.path}>Sign in again</a>
        ) : (
          <a href="/">My work</a>
        )}
      </Shell>
    );
  }
  if (!tour.data || !files.data) {
    return (
      <Shell login={login}>
        <StatusMessage kind="loading">Loading the dependencies…</StatusMessage>
      </Shell>
    );
  }
  return (
    <DependenciesView
      key={JSON.stringify([analysisId, reader?.sessionScope])}
      analysisId={analysisId}
      tour={tour.data}
      files={files.data}
      login={login}
    />
  );
}

function PendingDependencies({
  scope,
  analysisId,
  pr,
  login,
  onReady,
}: {
  analysisId: AnalysisId;
  pr: PrRef;
  login: string | null;
  scope: number | undefined;
  onReady: () => void;
}) {
  const { data, error } = useQuery({
    queryKey: ["dependencies-analysis", analysisId, scope],
    queryFn: scope === undefined ? skipToken : () => api.getAnalysis(analysisId, scope),
    refetchInterval: (query) =>
      query.state.data?.review_ready || query.state.data?.finished_at ? false : 3000,
  });
  const ready = data?.review_ready === true || data?.state.state === "finished";
  useEffect(() => {
    if (ready) onReady();
  }, [ready, onReady]);
  const stopped = data?.state.state === "failed" || data?.state.state === "cancelled";
  const state: RelocationState = stopped ? "not_assessed" : "in_progress";
  return (
    <Shell login={login}>
      <h1 className="text-[22px] font-bold">Dependencies</h1>
      {error ? (
        <StatusMessage kind="error">{errorText(error)}</StatusMessage>
      ) : data ? (
        <Relocations
          view={{ state, limits: [], recommendations: [] }}
          paused={data.state.state === "paused"}
          codeLink={() => null}
          threadLink={() => null}
        />
      ) : (
        <StatusMessage kind="loading">Loading the dependencies…</StatusMessage>
      )}
      <Tooltip tip="View the stages and current status of this analysis.">
        <Link to={analysisProgressPath(pr, analysisId)}>Analysis progress</Link>
      </Tooltip>
    </Shell>
  );
}

function Shell({ login, children }: { login: string | null; children: ReactNode }) {
  return (
    <div className="flex min-h-screen flex-col">
      <ReviewTopBar login={login} />
      <main id="main" className="grid gap-3 px-8 py-5">
        {children}
      </main>
    </div>
  );
}

function DependenciesView({
  analysisId,
  tour,
  files,
  login,
}: {
  analysisId: AnalysisId;
  tour: Tour;
  files: FilesResponse;
  login: string | null;
}) {
  const navigate = useNavigate();
  const deps = useDependencies(analysisId);
  const mainRef = useRef<HTMLElement>(null);
  const [open, setOpen] = useState(() => loadOpen(analysisId));
  const [showUnchanged, setShowUnchanged] = useState(loadShowUnchanged);
  const location = useLocation();
  const target = crateFromHash(location.hash);
  const [inspectTree, setInspectTree] = useState(false);
  const showTree = inspectTree || target !== null;
  const unchanged =
    deps.data?.repositories.reduce((total, repo) => total + repo.crates.filter(unchangedCrate).length, 0) ??
    0;
  const mapReady = deps.data?.status === "available";
  useEffect(() => {
    if (!target || !mapReady) return;
    const crate = Array.from(mainRef.current?.querySelectorAll<HTMLButtonElement>("[data-crate]") ?? []).find(
      (item) => item.dataset.crate === target,
    );
    crate?.focus();
  }, [target, mapReady]);
  const pr = tour.analysis.pr;
  const base = analysisPath(pr, analysisId);
  const toggle = (key: string, value: boolean) => {
    const next = { ...open, [key]: value };
    setOpen(next);
    if (
      !value &&
      target &&
      deps.data?.repositories.some((repo, index) => {
        const rk = repositoryKey(repo, index);
        return rk === key && repo.crates.some((crate) => crateKey(rk, crate) === target);
      })
    ) {
      void navigate({ ...location, hash: "" }, { replace: true });
    }
    try {
      localStorage.setItem(openKey(analysisId), JSON.stringify(next));
    } catch {
      /* Storage unavailable: the levels stay as toggled on this page. */
    }
  };
  // A file of the pull request that the Files view renders opens there; any other file on GitHub at the analysed
  // commit (generated, too large or binary files show no lines in the Files view).
  const links: DepsLinks = {
    line: (t) =>
      files.files.some(
        (f) => (t.side === "base" ? (f.old_path ?? f.path) : f.path) === t.file && f.not_rendered === null,
      )
        ? { href: `${base}/files${filesHash(t)}`, external: false }
        : {
            href: githubLineUrl(
              pr,
              { path: t.file, side: t.side, start: t.line, end: t.end ?? t.line },
              false,
            ),
            external: true,
          },
    crate: (key) => `${location.pathname}${location.search}${crateHash(key)}`,
    flow: (id) => `${base}#${encodeURIComponent(id)}`,
    settings: GITHUB_SYNC_SETTINGS_PATH,
    onNavigate: (href) => void navigate(href),
  };
  let body: ReactNode;
  if (deps.isError && deps.error instanceof ApiError && deps.error.code === "analysis_not_finished") {
    return (
      <Navigate
        to={{ pathname: analysisProgressPath(pr, analysisId), search: location.search, hash: location.hash }}
        replace
      />
    );
  } else if (deps.isError) {
    body = (
      <>
        <StatusMessage kind="error">
          The dependencies could not be read: {errorText(deps.error)}
        </StatusMessage>
        <Tooltip tip="Reads the dependencies again.">
          <button
            type="button"
            aria-disabled={deps.isFetching || undefined}
            className={`${buttonClass("plain")} w-fit`}
            onClick={() => !deps.isFetching && void deps.refetch()}
          >
            Retry
          </button>
        </Tooltip>
      </>
    );
  } else if (!deps.data) {
    body = <StatusMessage kind="loading">Loading the dependencies…</StatusMessage>;
  } else {
    body = (
      <>
        <Relocations
          view={deps.data.relocations}
          paused={tour.analysis.state.state === "paused"}
          codeLink={(line) => <LineLinkTo target={line} links={links} />}
          threadLink={(id) => {
            const href = githubThreadPath(pr, id, analysisId);
            return (
              <a
                key={id}
                href={href}
                className="w-fit"
                onClick={(event) => inApp(event, () => void navigate(href))}
              >
                Review discussion
              </a>
            );
          }}
        />
        <Tooltip
          tip={
            showTree
              ? "Collapse the repository and crate details."
              : "Browse repositories, crates, and dependencies."
          }
        >
          <button
            type="button"
            className={`${buttonClass("plain")} min-h-6 w-fit`}
            aria-expanded={showTree}
            onClick={() => {
              if (target) void navigate({ ...location, hash: "" }, { replace: true });
              setInspectTree(!showTree);
            }}
          >
            {showTree ? "Hide dependency tree" : "Inspect dependency tree"}
          </button>
        </Tooltip>
        {showTree && <DependencyNotices view={deps.data} prOwner={pr.repo.owner} links={links} />}
        {showTree && deps.data.status === "available" && (
          <>
            {unchanged > 0 && (
              <label className="flex min-h-6 w-fit cursor-pointer items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  checked={showUnchanged}
                  onChange={(event) => {
                    const value = event.target.checked;
                    setShowUnchanged(value);
                    try {
                      localStorage.setItem(SHOW_UNCHANGED, String(value));
                    } catch {
                      /* The setting still works on this page. */
                    }
                  }}
                />
                Show unchanged dependencies ({unchanged})
              </label>
            )}
            <DependencyTree
              view={deps.data}
              open={open}
              onToggle={toggle}
              links={links}
              showUnchanged={showUnchanged}
              targetCrate={target}
            />
          </>
        )}
      </>
    );
  }
  return (
    <div className="flex min-h-screen flex-col">
      <a
        href="#main"
        onClick={(event) => {
          event.preventDefault();
          mainRef.current?.focus();
        }}
        className="absolute -left-[999px] z-[100] bg-surface px-2.5 py-1.5 focus:top-2 focus:left-2"
      >
        Skip to content
      </a>
      <ReviewTopBar
        pr={pr}
        ci={tour.pr_context.facts.ci}
        checksHref={checksHref(pr)}
        language={tour.analysis.language}
        login={login}
        view={{
          current: "deps",
          flowsHref: base,
          filesHref: `${base}/files`,
          depsHref: `${base}/deps`,
          commentsHref: commentsPath(pr),
          prPageHref: prPath(pr),
          onNavigate: (href) => void navigate(href),
        }}
      />
      <main
        ref={mainRef}
        id="main"
        tabIndex={-1}
        className="grid max-w-[1400px] content-start gap-3 px-8 py-5"
      >
        <h1 className="text-[22px] font-bold">Dependencies</h1>
        {body}
      </main>
    </div>
  );
}
