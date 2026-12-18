import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useAssessmentSettings, useCodexAccount } from "../../api/assessment-settings";
import { api, errorText } from "../../api/client";
import {
  useAccessTokenActions,
  useAccessTokens,
  rankingUsageQuery,
  useDashboardSettings,
  useMe,
  useSetAskEffort,
  useSetJudgeEffort,
  useSetLlmJobSlots,
  useSetLanguage,
  useSetLlm,
  useSaveDashboardSettings,
  useSettings,
} from "../../api/queries";
import { useNow } from "../../app/now";
import { AccessTokensCard } from "../../components/dashboard/settings-access-tokens/AccessTokensCard";
import { DashboardSettingsCard } from "../../components/dashboard/settings-dashboard/DashboardSettingsCard";
import { MemcanStatusLine } from "../../components/section/MemcanStatusLine";
import { AccountCard } from "../../components/settings/AccountCard";
import { CodexAccountCard } from "../../components/settings/CodexAccountCard";
import { LanguageCard } from "../../components/settings/LanguageCard";
import { LlmSelectionCard, type LlmChoiceChanges } from "../../components/settings/LlmSelectionCard";
import { Section } from "../../components/settings/Section";
import { UsageLimitsSection } from "../../components/settings/UsageLimitsSection";
import { StatusMessage } from "../../components/status/StatusMessage";
import { LLM_USAGE_SECTION } from "../shell/paths";
import { useShellSlots } from "../shell/ShellRoute";

export function AccountPage({ scope }: { scope: number }) {
  const user = useMe().data?.user;
  const { signOut } = useShellSlots();
  const tokens = useAccessTokens(scope);
  const tokenActions = useAccessTokenActions(scope);
  return (
    <>
      {user && (
        <AccountCard
          login={user.login}
          busy={signOut.pending}
          error={signOut.everywhere ? signOut.error : undefined}
          onSignOutEverywhere={() => signOut.leave(true)}
        />
      )}
      {tokens.data ? (
        <AccessTokensCard
          tokens={tokens.data}
          onCreate={tokenActions.create}
          onRevoke={tokenActions.revoke}
        />
      ) : (
        <Section title="Access tokens">
          <StatusMessage kind={tokens.isError ? "error" : "loading"}>
            {tokens.isError ? errorText(tokens.error) : "Loading your access tokens…"}
          </StatusMessage>
        </Section>
      )}
    </>
  );
}

export function LlmPage({
  onDirtyChange,
  scope,
}: {
  scope: number;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const client = useQueryClient();
  const settings = useSettings();
  const dashboard = useDashboardSettings();
  const assessment = useAssessmentSettings(scope);
  const now = new Date(useNow());
  const codex = useCodexAccount(now.getTime(), scope);
  const codexError = codex.link.error ?? codex.unlink.error ?? codex.status.error;
  const ranking = useQuery(rankingUsageQuery(scope));
  const setLlm = useSetLlm();
  const setAskEffort = useSetAskEffort();
  const setJudgeEffort = useSetJudgeEffort();
  const setLanguage = useSetLanguage();
  const setSlots = useSetLlmJobSlots();
  const sessionScope = settings.sessionScope;
  const languageMutationIsCurrent = setLanguage.variables?.sessionScope === sessionScope;
  const save = async (sessionScope: number, { model, ask, ranking, slots }: LlmChoiceChanges) => {
    if (model) {
      await setLlm.mutateAsync({ value: model, sessionScope });
      codex.testLlm.reset();
    }
    if (ask) await setAskEffort.mutateAsync({ value: ask, sessionScope });
    if (ranking) await setJudgeEffort.mutateAsync({ value: ranking, sessionScope });
    if (slots !== undefined) await setSlots.mutateAsync({ value: slots, sessionScope });
  };
  const selection = settings.data?.llm_selection;
  const modelLabels = selection
    ? Object.fromEntries(selection.models.map((option) => [option.id, option.label]))
    : undefined;
  const testedModelLabel = selection
    ? (modelLabels?.[selection.current.model] ?? selection.current.model)
    : undefined;
  return (
    <>
      <div id={LLM_USAGE_SECTION} className="scroll-mt-14">
        <UsageLimitsSection
          ranking={ranking.data}
          rankingError={ranking.isError ? errorText(ranking.error) : undefined}
          rankingZone={dashboard.data?.settings.time_zone ?? undefined}
          onReset={async () => {
            const usage = await api.resetRankingUsage(scope);
            await client.cancelQueries({ queryKey: rankingUsageQuery(scope).queryKey });
            client.setQueryData(rankingUsageQuery(scope).queryKey, usage);
          }}
          quota={assessment.data?.quota}
          quotaError={assessment.isError ? errorText(assessment.error) : undefined}
          tokens={settings.data && (settings.data.llm_usage ?? null)}
          tokensError={!settings.data && settings.isError ? errorText(settings.error) : undefined}
          codex={codex.status.data}
          codexError={!codex.status.data && codex.status.isError ? errorText(codex.status.error) : undefined}
          now={now}
          lastCall={settings.data?.llm_status}
          onTestLlm={() => codex.testLlm.mutate()}
          testingLlm={codex.testLlm.isPending}
          testLlmResult={codex.testLlm.data}
          testLlmError={codex.testLlm.error ? errorText(codex.testLlm.error) : undefined}
          testedModelLabel={testedModelLabel}
          modelLabels={modelLabels}
        />
      </div>
      <CodexAccountCard
        key={`provider-${scope}`}
        onConnect={(value) => codex.connect(value, codex.status.data?.telemetry.link_generation ?? 0)}
        status={codex.status.data}
        challenge={codex.challenge}
        now={now}
        busy={codex.savingKey || codex.link.isPending || codex.unlink.isPending}
        error={codexError ? errorText(codexError) : undefined}
        onLink={() => {
          codex.unlink.reset();
          codex.testLlm.reset();
          codex.link.mutate();
        }}
        onUnlink={() => codex.unlink.mutate(codex.status.data?.telemetry.link_generation ?? 0)}
      />
      {settings.data?.llm_selection && sessionScope !== undefined && (
        <LlmSelectionCard
          key={sessionScope}
          selection={settings.data.llm_selection}
          jobSlots={settings.data.llm_job_slots}
          onSave={(changes) => save(sessionScope, changes)}
          onDirtyChange={onDirtyChange}
        />
      )}
      {settings.data && sessionScope !== undefined && (
        <LanguageCard
          language={settings.data.language}
          busy={languageMutationIsCurrent && setLanguage.isPending}
          onChange={(language) => setLanguage.mutate({ language, sessionScope })}
          error={languageMutationIsCurrent && setLanguage.isError ? errorText(setLanguage.error) : undefined}
        />
      )}
    </>
  );
}

export function MemcanPage({
  onDirtyChange,
  scope,
}: {
  scope: number;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const settings = useSettings();
  const dashboard = useDashboardSettings();
  const save = useSaveDashboardSettings("memcan", scope);
  return (
    <>
      <Section title="MemCan status">
        {!settings.data ? (
          <StatusMessage kind={settings.isError ? "error" : "loading"}>
            {settings.isError ? errorText(settings.error) : "Loading MemCan status…"}
          </StatusMessage>
        ) : (
          <p>
            <MemcanStatusLine status={settings.data.memcan_status} />
          </p>
        )}
        <p>diffpilot uses MemCan to read TODOs and project profiles.</p>
      </Section>
      {dashboard.data ? (
        <DashboardSettingsCard
          view={dashboard.data}
          page="memcan"
          onSave={save}
          onDirtyChange={onDirtyChange}
        />
      ) : (
        <StatusMessage kind={dashboard.isError ? "error" : "loading"}>
          {dashboard.isError ? errorText(dashboard.error) : "Loading TODO sources…"}
        </StatusMessage>
      )}
    </>
  );
}
