import { useId } from "react";
import { Link, useLocation, useNavigate, useOutletContext, useParams } from "react-router";
import { errorText } from "../../api/client";
import { useReviewSession, useResolvePr } from "../../api/queries";
import { usePrPage, useReadComments, useWatchPr } from "../../api/review-loop";
import { useNow } from "../../app/now";
import { usePrTabSubject } from "../../app/tabStatus";
import { prGithubUrl } from "../../components/github/links";
import type { PrRef } from "../../api/generated/types";
import { AppNav } from "../../components/app-shell/AppNav";
import { CollapsibleSection } from "../../components/collapsible/CollapsibleSection";
import { ProcessCommentsCard } from "../../components/comments/ProcessCommentsCard";
import { OpenExternal } from "../../components/dashboard/common/OpenExternal";
import { StatusPopover } from "../../components/status/StatusPopover";
import { SignInCard } from "../../components/sign-in/SignInCard";
import { StatusMessage } from "../../components/status/StatusMessage";
import { reviewLocationState } from "../review/locationState";
import { ReviewTopBar } from "../shell/ReviewTopBar";
import { APP_NAV_HREFS, MY_WORK_PATH } from "../shell/paths";
import { PrWork } from "./PrWork";
import { PrReviewPanel } from "./PrReviewPanel";
import { commentsPath, prOfParams } from "./paths";
import { PrAnalysisTable } from "./PrAnalysisTable";

/** V0 PR page (plan §3.1): header, "Review the code" and "Process PR comments". */
export function PrScreen() {
  const session = useReviewSession();
  return <ReaderPrScreen key={session.reader?.sessionScope} session={session} />;
}

function ReaderPrScreen({ session }: { session: ReturnType<typeof useReviewSession> }) {
  const params = useParams();
  const admittedPr = useOutletContext<PrRef | null>();
  const pr = admittedPr ?? prOfParams(params);
  const { reader, me } = session;
  const scope = reader?.sessionScope;
  const page = usePrPage(pr, scope);
  const location = useLocation();
  const progressId =
    params.analysisId ?? reviewLocationState(location.state, reader?.login, reader?.streamReader)?.progressId;
  usePrTabSubject(pr);
  const login = reader?.login ?? null;
  const check = useResolvePr(prGithubUrl(pr), scope);
  const warningId = useId();
  const sizeWarning = check.data?.size_warning ?? undefined;
  const sizeWarningId = sizeWarning ? warningId : undefined;
  const watch = useWatchPr(pr);
  const read = useReadComments(pr);
  const navigate = useNavigate();
  const now = new Date(useNow());
  const data = page.data;
  const display = `${pr.repo.owner}/${pr.repo.name} #${pr.number}`;
  const key = (section: string) => `${login ?? "anonymous"}:pr-page:${section}`;
  return (
    <div className="flex min-h-screen flex-col">
      <ReviewTopBar
        pr={{
          repo: pr.repo,
          number: pr.number,
          title: data?.title ?? "",
          html_url: prGithubUrl(pr),
          head_sha: data?.head ?? "",
        }}
        ci={data?.ci ?? undefined}
        checksHref={data ? `${data.url}/checks` : undefined}
        login={login}
      />
      <div className="flex flex-1">
        <AppNav
          current={null}
          hrefs={APP_NAV_HREFS}
          myWorkCount={null}
          onNavigate={(href) => void navigate(href)}
        />
        <main
          id="main"
          tabIndex={-1}
          className="mx-auto grid w-full min-w-0 flex-1 max-w-[1600px] content-start gap-3 px-3 py-4 sm:px-5"
        >
          {me.isSuccess && !me.data.user && <SignInCard loginHref="/auth/github/login" />}
          {me.isError && <StatusMessage kind="error">{errorText(me.error)}</StatusMessage>}
          {page.isPending && (me.isPending || !!me.data?.user) && (
            <StatusMessage kind="loading">Loading the pull request…</StatusMessage>
          )}
          {page.isError && (
            <>
              <StatusMessage kind="error">{errorText(page.error)}</StatusMessage>
              <Link to={MY_WORK_PATH}>My work</Link>
            </>
          )}
          {data && scope !== undefined && (
            <>
              <div className="flex flex-wrap items-start gap-3">
                <div className="min-w-0 flex-1">
                  <h1 className="m-0 text-xl font-bold">
                    {display} <span className="font-normal text-muted">{data.title}</span>{" "}
                    <OpenExternal href={data.url} label={`Open ${display} on GitHub`} />
                  </h1>
                  <p className="m-0 text-xs text-muted">
                    by {data.author}
                    {data.base && (
                      <>
                        {" "}
                        · base <code>{data.base}</code>
                      </>
                    )}
                    {data.stack_parent && ` (stacked on #${data.stack_parent.number})`}
                    {(data.draft || data.state) && ` · ${data.draft ? "draft" : data.state.toLowerCase()}`} ·
                    head <code>{data.head.slice(0, 7)}</code>
                  </p>
                </div>
                <StatusPopover
                  badge={data.badge}
                  rounds={data.comments.rounds}
                  notes={data.plugin_notes}
                  read={data.comments.read}
                  ci={data.ci}
                  now={now}
                  itemId={display}
                  busy={read.isPending}
                  onRead={() => read.mutate(scope)}
                />
              </div>
              {read.isError && <StatusMessage kind="error">{errorText(read.error)}</StatusMessage>}
              {watch.isError && <StatusMessage kind="error">{errorText(watch.error)}</StatusMessage>}
              <PrAnalysisTable
                page={data}
                fallback={check.data?.analysis ?? data.analysis}
                sizeWarning={sizeWarning}
                sizeWarningId={sizeWarningId}
              />
              <div className="grid items-start gap-3.5 lg:grid-cols-2">
                <CollapsibleSection
                  title="Review the code"
                  level={2}
                  storageKey={key("review")}
                  className="rounded-lg border border-border bg-surface px-4 pb-3.5"
                >
                  <PrReviewPanel
                    key={display}
                    scope={scope}
                    check={check}
                    pr={pr}
                    language={me.data?.user?.language}
                    progressId={progressId}
                    previous={data.analysis}
                    displayedHead={data.head}
                    sizeWarningId={sizeWarningId}
                  />
                </CollapsibleSection>
                <ProcessCommentsCard
                  summary={data.comments}
                  watch={data.watch}
                  watchBusy={watch.isPending}
                  onWatchChange={(on) => watch.mutate({ watch: on, scope })}
                  now={now}
                  questionsHref={commentsPath(pr)}
                  tableHref={commentsPath(pr, "table")}
                  onNavigate={(href) => void navigate(href)}
                  storageKey={key("comments")}
                />
              </div>
              {login && !page.isError && <PrWork key={display} scope={scope} pr={data.pr} now={now} />}
            </>
          )}
        </main>
      </div>
    </div>
  );
}
