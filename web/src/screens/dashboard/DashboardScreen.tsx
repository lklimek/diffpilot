import { useQuery } from "@tanstack/react-query";
import { rankingUsageQuery, useReviewSession } from "../../api/queries";
import { useEffect, useMemo, useState } from "react";
import { useLocation, useNavigate, useSearchParams } from "react-router";
import { useDashboardTabStatus } from "../../app/tabStatus";
import { ApiError, errorText } from "../../api/client";
import type { PrRef, RepoRef } from "../../api/generated/types";
import { Banner } from "../../components/banner/Banner";
import { RefreshControl } from "../../components/dashboard/refresh-control/RefreshControl";
import { ScanProgress } from "../../components/dashboard/scan-progress/ScanProgress";
import { RefreshError } from "../../components/dashboard/refresh-error/RefreshError";
import { Headline, type ChartUnit } from "../../components/dashboard/headline/Headline";
import { WorkList } from "../../components/dashboard/work-list/WorkList";
import { decodeFilters, encodeFilters, type Filter } from "../../components/dashboard/filter-chips/filters";
import { Mentions } from "../../components/dashboard/mentions/Mentions";
import { EmptyWork } from "../../components/dashboard/work-list/EmptyWork";
import { SidePanel } from "../../components/dashboard/side-panel/SidePanel";
import { ReadyToMerge } from "../../components/dashboard/ready-to-merge/ReadyToMerge";
import { WaitingOnOthers } from "../../components/dashboard/waiting-on-others/WaitingOnOthers";
import { Yesterday } from "../../components/dashboard/yesterday/Yesterday";
import { ThroughputMinis } from "../../components/dashboard/throughput-minis/ThroughputMinis";
import { QueueAge, ageBuckets } from "../../components/dashboard/queue-age/QueueAge";
import { ScanNotes } from "../../components/dashboard/scan-notes/ScanNotes";
import { KeyboardHelp } from "../../components/dashboard/keyboard-help/KeyboardHelp";
import { clockText } from "../../components/format/time";
import { SignInCard } from "../../components/sign-in/SignInCard";
import { StatusMessage } from "../../components/status/StatusMessage";
import { Tooltip } from "../../components/tooltip/Tooltip";
import {
  barPullRequests,
  chartPoints,
  chartProjects,
  dashboardCalendar,
  dailySeries,
  headline,
  historyProject,
  localDay,
  throughputWeeks,
  weeklySeries,
} from "./history";
import { prPath } from "../pr/paths";
import { GITHUB_SYNC_SETTINGS_PATH, LLM_USAGE_PATH, PRS_PATH } from "../shell/paths";
import { ShellActions, useShellSlots } from "../shell/ShellRoute";
import {
  commentsHref,
  railText,
  rankingFeedback,
  refreshHoldingSnapshot,
  reviewHref,
  watchErrorText,
} from "./state";
import { useDashboardPage } from "./useDashboardPage";
import { DashboardExclusions } from "./DashboardExclusions";
import { WorkItemPathLinks } from "./WorkItemPathLinks";

/** Why a snooze failed: the item left the list (404), the server's reason, or a retry hint. */
const snoozeErrorText = (error: unknown) =>
  error instanceof ApiError && error.status === 404
    ? "Could not snooze this item: it is no longer in your list. Refresh to see the current list."
    : `Could not snooze this item. Try again. ${errorText(error)}`;

const repoKey = ({ owner, name }: RepoRef) => `${owner}/${name}`.toLowerCase();

/** My work (plan §F, ADR-016): refresh state, headline and charts, the ranked list and the side panel. */
export function DashboardScreen() {
  const session = useReviewSession();
  return <ReaderDashboard key={session.reader?.sessionScope} session={session} />;
}

function ReaderDashboard({ session }: { session: ReturnType<typeof useReviewSession> }) {
  const page = useDashboardPage(session);
  const navigate = useNavigate();
  const { pathname, search, hash } = useLocation();
  const [params, setParams] = useSearchParams();
  const filters = decodeFilters(params.get("f"));
  const setFilters = (filters: Filter[]) => {
    const next = new URLSearchParams(params);
    if (filters.length) next.set("f", encodeFilters(filters));
    else next.delete("f");
    // Commit the new filters before another click can read the previous render.
    void setParams(next, { preventScrollReset: true, flushSync: true });
  };
  const go = (href: string) => void navigate(href);
  const [helpOpen, setHelpOpen] = useState(false);
  const [unit, setUnit] = useState<ChartUnit>("day");
  const [chartProject, setChartProject] = useState("");
  // The chart bar whose pull requests are listed, by its first day; it belongs to one unit.
  const [bar, setBar] = useState<{ unit: ChartUnit; day: string } | null>(null);
  const { me, user, view, now } = page;
  const summary = page.summary.data;
  const snapshot = summary?.snapshot ?? null;
  useDashboardTabStatus(summary?.latest_refresh);
  // The shell (layout route) shows My work's count, this page's help and its refresh control.
  const { setCount, setHelp } = useShellSlots();
  const count = snapshot ? (summary?.mentions ?? []).filter((m) => !m.is_bot).length : null;
  const scope = session.reader?.sessionScope;
  useEffect(() => setCount(count, scope), [count, scope, setCount]);
  const signedIn = user !== null;
  useEffect(() => {
    setHelp(signedIn ? () => setHelpOpen(true) : null);
    return () => setHelp(null);
  }, [signedIn, setHelp]);

  const zone = summary?.schedule.time_zone;
  const browserZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  const { day: chartDate } = useMemo(() => dashboardCalendar(zone ?? browserZone), [zone, browserZone]);
  const historyEvents = snapshot?.history;
  const history = useMemo(
    () => historyEvents?.map((event) => ({ ...event, calendarDay: localDay(chartDate(new Date(event.at))) })),
    [historyEvents, chartDate],
  );
  const projects = useMemo(() => chartProjects(history ?? []), [history]);
  const project = projects.find((name) => name.toLowerCase() === chartProject.toLowerCase()) ?? "";
  const chartEvents = useMemo(
    () =>
      project
        ? history?.filter((event) => historyProject(event)?.toLowerCase() === project.toLowerCase())
        : history,
    [history, project],
  );
  const charts = useMemo(() => {
    if (!history || !chartEvents) return null;
    const figures = headline(chartEvents, now, zone);
    const chartDay = chartDate(now);
    return {
      figures,
      yesterday: chartEvents === history ? figures : headline(history, now, zone),
      days: chartPoints(dailySeries(chartEvents, chartDay), "day"),
      weeks: chartPoints(weeklySeries(chartEvents, chartDay), "week"),
      throughput: throughputWeeks(history, chartDay),
    };
  }, [history, chartEvents, now, zone, chartDate]);

  const points = charts && (unit === "day" ? charts.days : charts.weeks);
  const selectedIndex = bar?.unit === unit ? (points?.findIndex((p) => p.day === bar.day) ?? -1) : -1;
  const prHref = useMemo(() => {
    const privateRepos = new Set(
      (page.allItems ?? []).flatMap((item) => (item.private && item.repo ? [repoKey(item.repo)] : [])),
    );
    return (pr: PrRef) => (privateRepos.has(repoKey(pr.repo)) ? undefined : prPath(pr));
  }, [page.allItems]);
  const listed = useMemo(() => {
    if (!snapshot || !chartEvents || !bar) return null;
    const titles = new Map<string, string>();
    for (const item of [
      ...(page.allItems ?? []),
      ...snapshot.awaiting,
      ...snapshot.ready_to_merge,
      ...(snapshot.exclusions?.items ?? []),
      ...(summary?.mentions ?? []),
    ])
      if ((!("kind" in item) || item.kind === "pr") && item.repo && item.number !== null)
        titles.set(`${repoKey(item.repo)}#${item.number}`, item.title);
    return barPullRequests(chartEvents, bar.day, bar.unit, titles, prHref);
  }, [snapshot, chartEvents, bar, page.allItems, summary?.mentions, prHref]);

  const snapshotAt = snapshot?.scanned_at ?? null;
  const stale = view?.stale && snapshotAt ? clockText(snapshotAt, now) : null;
  const actionErrors = [page.refresh.error, page.cancel.error, page.retryRanking.error].filter(
    (error): error is string => error !== null,
  );
  const holder = summary && refreshHoldingSnapshot(summary, page.snapshotRefresh);
  const rankingUsage = useQuery({
    ...rankingUsageQuery(page.scope),
    enabled: holder?.left_provisional_by === "daily",
    refetchInterval: 60_000,
  });
  const ranking = summary && rankingFeedback(summary, page.snapshotRefresh, rankingUsage.data?.resets_at);
  const allItems = page.allItems;
  const retryId = ranking?.retryId;
  const retryRanking = retryId ? () => page.retryRanking.run(retryId) : undefined;
  const scan = view?.scanning;
  const cancelScan = scan ? () => page.cancel.run(scan.id) : undefined;

  const main = view && summary && (
    <div className="grid content-start gap-3.5">
      <div>
        <h1 className="text-[22px] font-bold">My work</h1>
        <p className="text-muted">
          PRs, issues and TODOs that need you, ranked by score. Read-only: this page never writes to GitHub.
        </p>
      </div>
      {actionErrors.map((text) => (
        <Banner key={text} tone="error" title={text} />
      ))}
      {view.failure && (
        <RefreshError
          status={view.failure}
          snapshotAt={snapshotAt}
          onRetry={page.refresh.start}
          retrying={page.refresh.starting}
          now={now}
        />
      )}
      {view.notes.map((note) => (
        <Banner key={note.id} tone={note.tone} title={note.title}>
          {note.text}
        </Banner>
      ))}
      {!snapshot && !view.scanning && (
        <Banner tone="info" title="Nothing scanned yet.">
          Refresh reads the pull requests, issues and TODOs that need you from GitHub and MemCan (about 1–2
          minutes), then the LLM judges new items.
        </Banner>
      )}
      {snapshot && charts && (
        <Headline
          figures={charts.figures}
          zoneLabel={charts.figures.zoneLabel}
          unsupportedZone={charts.figures.unsupportedZone}
          days={charts.days}
          weeks={charts.weeks}
          unit={unit}
          onUnitChange={setUnit}
          selected={selectedIndex >= 0 ? selectedIndex : null}
          onSelect={(i) => setBar(i === null || !points?.[i] ? null : { unit, day: points[i].day })}
          listed={listed}
          projects={projects}
          project={project}
          onProjectChange={setChartProject}
          onNavigate={go}
          staleNote={stale && `From the ${stale} snapshot.`}
        />
      )}
      <Mentions
        items={summary.mentions ?? []}
        coverage={summary.mention_coverage}
        withBots={page.withBots}
        onWithBotsChange={page.setWithBots}
        onHide={(id) => page.hideMention.mutate({ id, scope: page.scope })}
        hidingIds={page.hideMention.pendingIds}
        prHref={prHref}
        onNavigate={go}
        expanded={page.mentionsExpanded}
        onExpandedChange={page.setMentionsExpanded}
        now={now}
      />
      {page.hideMention.isError && (
        <StatusMessage kind="error">
          Could not hide this mention. Try again. {errorText(page.hideMention.error)}{" "}
          <Tooltip tip="Dismiss this error message">
            <button type="button" className="underline" onClick={page.hideMention.dismissError}>
              Dismiss
            </button>
          </Tooltip>
        </StatusMessage>
      )}
      {page.p0Suppression.failures.map(({ key, error }) => {
        const label =
          allItems?.find((item) => item.key === key)?.id ??
          snapshot?.awaiting.find((item) => item.p0_restore_key === key)?.id ??
          snapshot?.exclusions?.items?.find((item) => item.key === key)?.id ??
          key;
        return (
          <StatusMessage key={key} kind="error">
            {label} — Could not update this P0 alarm. {errorText(error)}{" "}
            <Tooltip tip="Dismiss this P0 alarm error message">
              <button
                type="button"
                className="underline"
                aria-label={`Dismiss P0 error for ${label}`}
                onClick={() => page.p0Suppression.dismissError(key)}
              >
                Dismiss
              </button>
            </Tooltip>
          </StatusMessage>
        );
      })}
      {page.snooze.isError && (
        <StatusMessage kind="error">
          {snoozeErrorText(page.snooze.error)}{" "}
          <Tooltip tip="Dismiss this error message">
            <button type="button" className="underline" onClick={page.snooze.dismissError}>
              Dismiss
            </button>
          </Tooltip>
        </StatusMessage>
      )}
      {page.watch.failure && (
        <StatusMessage kind="error">
          {watchErrorText(page.watch.failure.error, page.watch.failure.watching)}{" "}
          <Tooltip tip="Dismiss this error message">
            <button type="button" className="underline" onClick={page.watch.dismissError}>
              Dismiss
            </button>
          </Tooltip>
        </StatusMessage>
      )}
      {page.wake.isError && (
        <StatusMessage kind="error">
          Could not wake this item. Try again. {errorText(page.wake.error)}{" "}
          <Tooltip tip="Dismiss this error message">
            <button type="button" className="underline" onClick={page.wake.dismissError}>
              Dismiss
            </button>
          </Tooltip>
        </StatusMessage>
      )}
      {page.rejudge.error && (
        <StatusMessage kind="error">
          Could not re-judge this item. {errorText(page.rejudge.error)}{" "}
          <Tooltip tip="Dismiss this error message">
            <button type="button" className="min-h-6 underline" onClick={page.rejudge.dismissError}>
              Dismiss
            </button>
          </Tooltip>
        </StatusMessage>
      )}
      {scan && cancelScan && (
        <ScanProgress
          status={scan}
          snapshotAt={snapshotAt}
          onCancel={cancelScan}
          cancelling={page.cancel.pending}
          now={now}
        />
      )}
      {snapshot && !view.empty && page.items.isPending && (
        <StatusMessage kind="loading">Loading the list…</StatusMessage>
      )}
      {snapshot && !view.empty && page.items.isError && (
        <StatusMessage kind="error">{errorText(page.items.error)}</StatusMessage>
      )}
      {snapshot && (view.empty || allItems) && (
        <WorkList
          guideOrigin={pathname + search + hash}
          items={view.empty ? [] : (allItems ?? [])}
          kinds={page.filter}
          onKindsChange={page.setFilter}
          filters={filters}
          onFiltersChange={setFilters}
          statusCounts={summary.status_counts}
          statusDescriptions={ranking?.statusDescriptions}
          exclusions={snapshot.exclusions}
          exclusionList={DashboardExclusions}
          onWake={(key) => page.wake.mutate({ key, scope: page.scope })}
          wakingKeys={page.wake.pendingKeys}
          onRejudge={(key, localize) => page.rejudge.mutate({ key, localize, scope: page.scope })}
          rejudgingKeys={page.rejudge.pendingKeys}
          rankingNotice={page.notice}
          usageHref={LLM_USAGE_PATH}
          snapshotAt={snapshotAt}
          reviewHref={reviewHref}
          prHref={prHref}
          commentsHref={commentsHref}
          rankingPathLinks={WorkItemPathLinks}
          onWatch={(item, watching) =>
            item.repo &&
            item.number !== null &&
            page.watch.mutate({
              key: item.key,
              watching,
              scope: page.scope,
              pr: { repo: item.repo, number: item.number },
            })
          }
          watchingKeys={page.watch.pendingKeys}
          onNavigate={go}
          onHelp={() => setHelpOpen(true)}
          keysEnabled={!helpOpen}
          stale={stale ? { at: stale, note: "It is replaced when a scan finishes." } : null}
          todos={snapshot.todos}
          empty={
            view.empty && (
              <EmptyWork
                checkedAt={snapshot.scanned_at}
                checked={snapshot.checked}
                awaiting={snapshot.awaiting.length}
                hasMentions={(summary.mentions ?? []).length > 0}
                reviewStartHref={PRS_PATH}
                onNavigate={go}
                now={now}
              />
            )
          }
          onSetP0Suppressed={(target, key, suppressed) =>
            page.p0Suppression.mutate({ key, target, suppressed, scope: page.scope })
          }
          p0PendingKeys={page.p0Suppression.pendingKeys}
          onSnooze={(item, days) => page.snooze.mutate({ key: item.key, days, scope: page.scope })}
          snoozingKeys={page.snooze.pendingKeys}
          now={now}
        />
      )}
    </div>
  );

  return (
    <>
      {summary && (
        <ShellActions>
          <RefreshControl
            latest={summary.latest_refresh}
            snapshot={snapshot}
            schedule={summary.schedule}
            snapshotRefresh={page.snapshotRefresh}
            live={summary}
            outdated={summary.status_counts.outdated}
            onRejudgeOutdated={page.refresh.rejudgeOutdated}
            onCancel={cancelScan}
            cancelling={page.cancel.pending}
            rankingNotices={ranking?.notices}
            onRetryRanking={retryRanking}
            retryingRanking={page.retryRanking.pending}
            onRefresh={page.refresh.start}
            starting={page.refresh.starting}
            now={now}
          />
        </ShellActions>
      )}
      {me.isPending && <StatusMessage kind="loading">Loading…</StatusMessage>}
      {me.isError && <StatusMessage kind="error">{errorText(me.error)}</StatusMessage>}
      {me.isSuccess && !user && (
        <div className="max-w-[900px]">
          <SignInCard loginHref="/auth/github/login" />
        </div>
      )}
      {user && page.summary.isPending && <StatusMessage kind="loading">Loading your work…</StatusMessage>}
      {user && page.summary.isError && (
        <StatusMessage kind="error">{errorText(page.summary.error)}</StatusMessage>
      )}
      {main &&
        (snapshot && charts ? (
          <SidePanel main={main} railText={railText(snapshot)}>
            <WaitingOnOthers
              items={snapshot.awaiting}
              onRestoreP0={(target, key) =>
                page.p0Suppression.mutate({ key, target, suppressed: false, scope: page.scope })
              }
              p0PendingKeys={page.p0Suppression.pendingKeys}
              now={now}
              slackNames={page.slackNames}
              prHref={prHref}
              onNavigate={go}
            />
            <ReadyToMerge
              items={snapshot.ready_to_merge}
              pending={snapshot.merge_state_pending}
              plugins={summary?.plugins}
              prHref={prHref}
              onNavigate={go}
            />
            <Yesterday
              label={charts.yesterday.yesterday.label}
              zoneLabel={charts.yesterday.zoneLabel}
              prs={charts.yesterday.yesterdayDetails.prs}
              reviews={charts.yesterday.yesterdayDetails.reviews}
            />
            <ThroughputMinis weeks={charts.throughput} />
            <QueueAge
              yoursWaiting={ageBuckets(
                snapshot.awaiting.map((item) => item.waiting_since),
                now,
              )}
              // TODO(WP11-WEB-S): the contract has no review-request age per item; "waiting on you" stays unknown.
              waitingOnYou={null}
            />
            <ScanNotes
              notes={snapshot.notes}
              unreachable={snapshot.unreachable}
              todos={snapshot.todos}
              settingsHref={GITHUB_SYNC_SETTINGS_PATH}
              onNavigate={go}
              now={now}
            />
          </SidePanel>
        ) : (
          main
        ))}
      <KeyboardHelp open={helpOpen} onClose={() => setHelpOpen(false)} />
    </>
  );
}
