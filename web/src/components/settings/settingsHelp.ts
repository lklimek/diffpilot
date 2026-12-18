import { settingsGuideHref } from "./helpOrigin";

// Help of every Settings option: the `?` tips, the in-app guide at /settings/help and docs/settings.md (generated
// from this map by `settingsHelpMarkdown`; a test keeps the file current). Facts follow the server code.
import type {
  CreateAccessToken,
  DashboardSettings,
  LlmSelection,
  RepositoryRule,
  Settings,
} from "../../api/generated/types";

/** Sections in the order of the Settings page. */
export const HELP_SECTIONS = [
  "Account",
  "LLM & usage",
  "GitHub sync",
  "Repositories",
  "Review loop",
  "MemCan",
] as const;

/** A section of the guide. */
export type HelpSection = (typeof HELP_SECTIONS)[number];

/** Help of one option. */
export interface SettingHelp {
  section: HelpSection;
  /** The option's name as the page shows it. */
  title: string;
  what: string;
  /** When the tool reads it. */
  when: string;
  /** What happens when it is empty, or its default. */
  empty: string;
  /** Limits and validation, if any. */
  limits?: string;
  example: string;
  /** Further paragraphs of the guide (not in the tip). */
  details?: string[];
  /** False for a topic the page has no control for (it appears in the guide only). */
  onPage?: false;
}

/** The built-in release branch patterns (server `BUILTIN_BRANCH_PATTERNS`). */
export const BUILT_IN_BRANCH_TEXT = "main, master, release/*, hotfix/*, vX.Y, vX.Y-dev";

/** The built-in ignored checks (server `text::is_builtin_ignored_check`), as patterns. */
export const BUILT_IN_CHECK_TEXT =
  "*hygiene*, PR title, *semantic-pull-request*, *milestone*, *CodeRabbit*, review, policy*, PastaClaw review";

/** Name of the dashboard group for owners listed when GitHub search refuses an account. */
export const SEARCH_REFUSED_GROUP = "When GitHub search refuses an account";

const RETENTION =
  "up to 30 days from the last time you signed in or saved your LLM language, whichever came later";

const HELP = {
  sign_out: {
    section: "Account",
    title: "Sign out",
    onPage: false,
    what: "Ends your session in this browser. Other browsers stay signed in.",
    when: "When you press Sign out.",
    empty: "Your unsent comment drafts in this tab are removed. Your GitHub pending review stays on GitHub.",
    example: "Sign out on a shared computer before you leave it.",
    details: [
      `If you have watched pull requests or the nightly scan is on with a saved time zone, the server keeps your GitHub sign-in after your last session ends. The limit is ${RETENTION}. After that, sign in again to resume these checks.`,
      "Personal access tokens keep working after Sign out.",
    ],
  },
  sign_out_everywhere: {
    section: "Account",
    title: "Sign out everywhere",
    what: "Ends every session of yours in every browser, revokes all your personal access tokens and deletes your GitHub sign-in from this server. Nothing changes on GitHub.",
    when: "When you press Sign out everywhere and confirm. The API does the same for POST /auth/logout with everywhere set.",
    empty:
      "The nightly scan and checks for watched pull requests pause until you sign in again. Your unsent comment drafts in this tab are removed.",
    example: "Use it when a token or a browser session may have leaked.",
  },
  llm_model: {
    section: "LLM & usage",
    title: "Model",
    what: "The model used by jobs billed to your selected provider, including analyses, Ask answers, comment assessments and My work ranking.",
    when: "Each job reads your current choice when it enters the queue.",
    empty: "The installation's saved model, or Sol 6.1 if it has no saved selection.",
    limits: "One of the listed models.",
    example: "Pick Astra 6 for a hard pull request, then switch back.",
  },
  llm_effort: {
    section: "LLM & usage",
    title: "Reasoning effort",
    what: "How much the model reasons in analysis and comment assessment jobs billed to your selected provider.",
    when: "Each new analysis and comment assessment job reads it.",
    empty: "The installation's saved effort, or high if it has no saved selection.",
    limits: "Low, medium or high. Higher effort can take longer.",
    example: "Medium is often enough for small pull requests.",
  },
  ask_effort: {
    section: "LLM & usage",
    title: "Ask effort",
    what: "How much the model reasons when it answers a question you ask about a step.",
    when: "Each new answer to one of your Ask questions uses your choice.",
    empty: "The installation's saved Ask effort, or medium if it has no saved selection.",
    limits: "Low, medium or high. Lower effort answers sooner.",
    example: "Low for quick questions such as where a value is set.",
  },
  judge_effort: {
    section: "LLM & usage",
    title: "Dashboard ranking effort",
    what: "How much the model reasons when it ranks the items of My work.",
    when: "Each new ranking job for your dashboard uses your choice.",
    empty: "The installation's saved ranking effort, or low if it has no saved selection.",
    limits: "Low, medium or high.",
    example: "Medium if the ranking reasons look too thin.",
  },
  llm_job_slots: {
    section: "LLM & usage",
    title: "Concurrent LLM jobs",
    what: "How many jobs can run at once with your selected provider.",
    when: "Each claim checks your current limit. Active jobs finish normally when you lower it.",
    empty: "One slot until you change it.",
    limits:
      "A whole number from 1 to 65,535. Your jobs for the same pull request run one at a time, and the server's worker limit also applies.",
    example: "Use three slots to review three different pull requests at once when the server has capacity.",
  },
  llm_status: {
    section: "LLM & usage",
    title: "LLM status",
    what: "The outcome of the most recent LLM call and its time, the latest provider response when available, and the tokens the provider reported for your use.",
    when: "Updated by jobs and by the explicit Test LLM button. Test LLM sends one small, potentially billable call with your saved model and active provider; opening Settings never probes the provider.",
    empty: "No LLM call yet until a job or Test LLM runs.",
    example:
      "After a failed call a sanitized error summary and timestamp appear below the status (for example HTTP 400, model_unavailable).",
  },
  token_usage: {
    section: "LLM & usage",
    title: "Token usage",
    what: "The tokens the provider reported for jobs linked to analyses in your tenant, grouped by completion time.",
    when: "Today starts at midnight in the server's time zone. Last 7 days includes today and the previous six calendar days. This month starts at midnight on the first day of the current calendar month.",
    empty: "No totals appear for a window without usage reports.",
    example:
      "In the standard UTC deployment, Today starts at 00:00 UTC, Last 7 days starts at 00:00 UTC six days ago, and This month starts at 00:00 UTC on the first of the month.",
    onPage: false,
  },
  memcan_status: {
    section: "MemCan",
    title: "Memory",
    what: "Whether MemCan, the memory service, is configured and reachable. Analyses read project knowledge from it and My work reads TODOs from it.",
    when: "Shown as it was last checked. Read-only.",
    empty: "Without MemCan, analyses run without it and My work shows no TODOs.",
    example: "Not configured: the server has no MemCan address.",
  },
  language: {
    section: "LLM & usage",
    title: "Language of LLM texts",
    what: "The language of explanations, questions and assessments the LLM writes for you.",
    when: "An analysis and its Ask answers keep the language chosen when the analysis started. After a language change, My work can keep provisional points for a pull request assessed in another language. Click Needs assessment on each such pull request to get the text in your language. Refresh and re-judge outdated skips these pull requests. Use it to update items marked outdated, or click an individual outdated badge.",
    empty: "English.",
    limits: "English, Polski or Русский.",
    example: "Polski, then analyse the pull request again to get its texts in Polish.",
  },
  comment_assessment: {
    section: "Review loop",
    title: "Comment assessment",
    what: "Assesses pull request comments using prompt_v4 and shows your remaining daily pass quota.",
    when: "Each manual, automatic, continued or Assess again comment assessment pass runs prompt_v4 and uses one of your 80 daily UTC passes. Automatic retries of an already admitted job keep its slot.",
    empty: "80 daily passes per UTC day; the count resets at 00:00 UTC.",
    limits:
      "New passes always use prompt_v4. The read-only assessment report shows your latest pass for a pull request, including when that pass used a legacy method or paired comparison.",
    example: "Check remaining passes before requesting assessments across several pull requests.",
  },
  notify_when_done: {
    section: "Review loop",
    title: "Browser notifications",
    what: "A browser notification when an Ask answer of yours arrives, a flow is analysed, or an analysis is ready to review, finishes or fails. It names the pull request and the flow or step, never the answer text; a click opens it.",
    when: "While a diffpilot tab showing that review or its progress is open and you are in another tab or window. A tab you are looking at does not notify. Several open tabs notify once.",
    empty:
      "Off. The browser asks for permission the first time you enable notifications. Each browser keeps its own choice.",
    limits:
      "Needs https (or localhost) and the browser's permission. Closed tabs do not notify. Mobile browsers show none.",
    example: "Ask a question, switch to your editor, and get a notification when the answer is ready.",
  },
  app_installations: {
    section: "GitHub sync",
    title: "GitHub App",
    what: "The installations of the diffpilot GitHub App your GitHub sign-in can see. Comments go into your pending review only where the App is installed.",
    when: "Read when Settings opens. Read-only; install or change the App on GitHub.",
    empty: "No installation: pull requests can be analysed, but comments must be written on GitHub.",
    example: "Install the App on dashpay to comment on dashpay/platform from here.",
    details: [
      "The card shows the URL to enter in the GitHub App when the operator configures it. My work receives live GitHub updates for tracked repositories with an active App installation and a configured webhook secret. Your tenant tracks repositories through its repository rules, owners listed under When GitHub search refuses an account, active watches, analyses and My work snapshots. Use Refresh to recover missed facts or wait for the nightly scan. Existing judgements can become outdated when their facts change.",
    ],
  },
  repository_settings: {
    section: "Repositories",
    title: "Repository settings",
    what: "Read-only facts about one repository: the built-in rules that put tests, docs and generated files under Not analysed, the related repositories and where the project profile comes from.",
    when: "Shown for repositories that have an analysed pull request.",
    empty: "Analysis rules appear after the first analysis of that repository.",
    example: "dashpay/platform: related repositories found in Cargo.toml and Cargo.lock.",
  },
  controlled_owners: {
    section: "GitHub sync",
    title: "Controlled organisations",
    what: 'GitHub organisations or users whose repositories are yours. The Dependencies view marks their repositories and crates "yours", lists their crates among a changed crate\'s dependencies, and the PR-context agent looks up issues and pull requests in them.',
    when: "Every time a Dependencies view or a PR context prompt is built; a change applies at once, without analysing again.",
    empty: "Only the pull request's own owner is controlled; it always is.",
    limits:
      "Up to 50 GitHub logins (letters, digits and -, up to 39 characters), one list for the whole installation.",
    example: "dashpay: a pull request in dashpay/dash-evo-tool shows dashpay/platform crates as yours.",
  },
  linked_logins: {
    section: "GitHub sync",
    title: "Linked logins",
    what: "Other GitHub accounts of yours. Their pull requests, review requests, assigned and mentioning issues count as yours, and their approvals and ownership count as yours. A linked account can use the maintainer-decision v1 marker to leave a proposal for you to confirm.",
    when: "Every refresh searches them together with your own login.",
    empty: "Only your own login is scanned; it is always scanned.",
    limits: "Up to 5 GitHub logins (letters, digits, - or _, up to 39); not your own login.",
    example:
      "A bot account that opens pull requests you take care of (e.g. Claudius-Maginificent): put it here so its pull requests count as yours, and keep it in Known bots so its reviews count as a bot's. Do not put it into Excluded authors.",
    details: [
      "In the item's thread, the linked account writes the proposed decision in plain text and puts the matching marker on a line of its own outside quotes and code. For example, a proposal to reject uses `<!-- maintainer-decision v1 kind=reject -->`. Diffpilot checks the account's numeric GitHub ID and shows an eligible proposal in Needs you for you to confirm.",
    ],
  },
  repo: {
    section: "Repositories",
    title: "Repository",
    what: "A repository you work in, as owner/name. The row holds that repository's short name, issue watch, ownership policy and release branches; the repository name is also read as a MemCan project for TODOs.",
    when: "Every refresh. Your pull requests and issues are found by search even without a row.",
    empty: "No rows: only search results, without short names, watched issues or policies.",
    limits: "Up to 50 rows, each repository once.",
    example: "dashpay/platform.",
  },
  alias: {
    section: "Repositories",
    title: "Short name",
    what: "The prefix of the repository's item ids on My work and of the tab title of its reviews.",
    when: "Whenever an item or a review of the repository is shown.",
    empty: "The repository name: platform#1187 instead of PLAT-1187.",
    limits:
      "Capital letters, digits and -, starting with a letter or digit, up to 12; unique among the rows.",
    example: "DET for dashpay/dash-evo-tool: items show as DET-512, the review tab as DET#512.",
  },
  watch_issues: {
    section: "Repositories",
    title: "Watch issues",
    what: "Also lists every open issue of the repository, not only the issues assigned to you or mentioning you.",
    when: "Every refresh searches the open issues of the watched repositories.",
    empty: "Off: only issues assigned to you or mentioning you.",
    example: "On for a small repository where you triage all issues.",
  },
  ownership_policy: {
    section: "Repositories",
    title: "Ownership policy",
    what: "Optional. A JSON file listing the paths you own in this repository, in the format of dashpay/stale_prs_are_bad. In a repository with a policy, a pull request of others stays in Needs you only when it changes a fair amount of code in your paths; pull requests directed at you always stay.",
    when: "Every refresh reads the file for the repository's pull requests.",
    empty: "Leave both fields empty when the repository has no such file: every open pull request counts.",
    limits:
      "Both fields or neither. The repository as owner/name; the path relative, ending with .json, without .., % or \\.",
    example: "Repository dashpay/stale_prs_are_bad, path policies/platform.json.",
    details: [
      "Format: the JSON files of https://github.com/dashpay/stale_prs_are_bad (folder policies/). The tool reads only areas: a list of objects with paths, owners and reviewers. The paths of every area that names you or a linked login as owner or reviewer are yours; a path matches every file that starts with it.",
      "What counts: a pull request whose changes in your paths are only comments or docs, or only a few code lines (fewer than 12 distinct code lines, or fewer than 8 in any one file), is left out of Needs you, unless it is directed at you: your own (or a linked login's), assigned to you, or with your review requested directly. A review requested only from one of your teams does not count as directed. Excluded authors are left out whatever the policy says.",
      "If the file cannot be read, What the scan missed names it. Pull requests directed at you stay as usual. Other qualifying pull requests stay in the list with ownership unverified. The LLM does not decide which pull requests belong in Needs you.",
      "Worked examples: dashpay/platform uses dashpay/stale_prs_are_bad with policies/platform.json; dashpay/tenderdash uses policies/tenderdash.json; dashpay/dash-evo-tool uses policies/dash-evo-tool.json. A repository without a policy file: leave both fields empty.",
    ],
  },
  branch_patterns: {
    section: "Repositories",
    title: "Release branches",
    what: "Names of the repository's release and long-lived branches. A pull request based on such a branch is not treated as stacked on another pull request, one that targets such a branch (other than the default branch) counts as targeting a release line, and Ready to merge lists your pull requests into such a branch as into the default branch.",
    when: "Every ranking of the repository's pull requests, and Ready to merge.",
    empty: `Leave empty for the built-ins: ${BUILT_IN_BRANCH_TEXT}. Your list replaces the built-ins; it does not add to them.`,
    limits:
      "Up to 10 patterns, separated by spaces or commas; letters, digits, . _ / - and *. X.Y stands for a version of two or more numbers (1.8, 5.1, 2.0.1); * matches any text.",
    example: "vX.Y-dev matches v1.8-dev and v5.1-dev; release/* matches release/2.1; v*-dev works too.",
  },
  ignored_checks: {
    section: "Repositories",
    title: "Ignored checks",
    what: "Names of the repository's checks and commit statuses that are gates rather than build, test or lint results (approval, policy and review-bot checks). They never make CI failing or running; a check of them that has not passed is named in the tip of CI passing.",
    when: "Every refresh of the repository's pull requests: CI passing, Ready to merge (a PR GitHub calls unstable counts as clean when only ignored, skipped or neutral checks have not passed) and Waiting on others (CI green).",
    empty: `Leave empty for the built-ins: ${BUILT_IN_CHECK_TEXT}. Your list replaces the built-ins; it does not add to them. Among the built-ins, policy* stands for policy alone or followed by a space or sign (policy / reconcile).`,
    limits:
      "Up to 20 names, separated by commas; each 1 to 100 characters. A name matches the whole check name without regard to case; * matches any text. The check's own name counts, without its workflow.",
    example: "*hygiene*, PR title, PastaClaw review, docs-preview",
  },
  enumerate_owners: {
    section: "GitHub sync",
    title: SEARCH_REFUSED_GROUP,
    what: "Optional. Organisations or users whose open pull requests and issues are listed directly when GitHub search will not answer for one of your accounts. GitHub search refuses some logins, typically bot or restricted accounts.",
    when: "Only in a refresh where search refuses one of your logins. The scan then lists the open pull requests and issues of every repository of these owners and keeps those involving the refused login, and the charts count the refused login's pull requests in these owners' repositories and in your repository rows, whoever merged them. Its reviews and its pull requests elsewhere come from its last 300 public events only.",
    empty: "Nothing is listed; the refused account's work is missing from My work.",
    limits: "Up to 5 owners. Each costs extra GitHub requests per refresh, so keep the list short.",
    example: "dashpay.",
    details: [
      "How you find out: after a refresh, What the scan missed names the accounts search refused and how far back their history is complete.",
    ],
  },
  lookback_days: {
    section: "GitHub sync",
    title: "Look-back days",
    what: "How many days an issue counts as new.",
    when: "Every refresh: an issue opened at most this many days before the scan shows the tag new, with its opening date in the tip. It does not change the ranking.",
    empty: "7 days.",
    limits: "A whole number from 1 to 30.",
    example: "14 if you look at My work once a week.",
  },
  ready_label: {
    section: "GitHub sync",
    title: "Ready for a human label",
    what: "The label that marks a pull request ready for a human review.",
    when: "Every ranking: a pull request with this label ranks higher. One of yours with it needs a human: it is never listed under Ready to merge, and while nothing is your move (no conflicts, CI green with ignored checks left out, no change request, no unresolved thread, no comment awaiting your reply, no review asked of you) it is listed under Waiting on others only, not in Needs you, even when it is approved or you could merge it.",
    empty: "ready-for-human.",
    limits: "1 to 50 characters; compared without regard to case.",
    example: "needs-review.",
  },
  skip_authors: {
    section: "GitHub sync",
    title: "Excluded authors",
    what: "Banned authors. Pull requests and issues written by these accounts are never shown in Needs you — also when a review is requested from you or they are assigned to you. Being listed does not make an account a bot.",
    when: "Only on My work (the scan and the ranking); never in pull request analyses, flows or Ask.",
    empty: "dependabot, dependabot[bot].",
    limits: "Up to 20 GitHub logins, optionally ending in [bot].",
    example: "Add renovate[bot] to hide Renovate's pull requests.",
  },
  known_bots: {
    section: "GitHub sync",
    title: "Known bots",
    what: "Accounts treated as bots: their review requests and comments do not count as a person waiting for you, they are not listed among reviewers you wait on, and their reviews count as bot reviews. GitHub Apps (…[bot]) are always bots and need not be listed. Nothing else is built in.",
    when: "Only on My work (the scan and the ranking); never in pull request analyses, flows or Ask.",
    empty:
      "thepastaclaw, Claudius-Maginificent and DCG-Claude. An empty list leaves only GitHub Apps as bots.",
    limits: "Up to 20 GitHub logins, optionally ending in [bot]. Your own and linked logins may be listed.",
    example:
      "Add a review bot that runs under a normal user account, so its review requests do not wait on you.",
  },
  include_todos: {
    section: "MemCan",
    title: "Show my MemCan TODOs",
    what: "Lists your open MemCan TODOs on My work next to pull requests and issues.",
    when: "Every refresh reads them from the MemCan projects below. Switching it off hides them at once.",
    empty: "On. Without MemCan on the server there are no TODOs and the switch is off.",
    example: "Off if you keep your TODOs elsewhere.",
    details: [
      "When MemCan cannot be reached, the TODO rows of the earlier scan stay and each says not refreshed.",
    ],
  },
  memcan_extra_projects: {
    section: "MemCan",
    title: "Extra MemCan projects",
    what: "MemCan projects whose TODOs are read besides the projects named after your repository rows.",
    when: "Every refresh with TODOs on.",
    empty: "Only the repository rows' names are read (dashpay/platform gives platform).",
    limits: "Up to 10 names (letters, digits, . _ or -, up to 100).",
    example: "home-infra.",
  },
  schedule_enabled: {
    section: "GitHub sync",
    title: "Run nightly scan",
    what: "Runs once a night and can judge items without a usable assessment. Updates in between come from GitHub events and Refresh.",
    when: "At the local time below, with your GitHub sign-in.",
    empty: "On. It needs a time zone; without one it does not run.",
    example: "On, 06:00: My work is ready when you start.",
    details: [
      `With the nightly scan on and a time zone saved, the server keeps your GitHub sign-in after your last session ends for ${RETENTION}. My work tells you when you need to sign in again.`,
    ],
  },
  schedule_time: {
    section: "GitHub sync",
    title: "Time of day",
    what: "The local time of the nightly scan.",
    when: "Every day in your time zone.",
    empty: "06:00.",
    limits: "HH:MM in steps of 15 minutes.",
    example: "07:30.",
  },
  time_zone: {
    section: "GitHub sync",
    title: "Time zone",
    what: "Your time zone for the nightly scan, the day of the daily ranking limit and the history charts.",
    when: "Your first visit to My work stores your browser's zone when none is stored.",
    empty: "Not set yet: the nightly scan does not run.",
    limits: "A time zone name such as Europe/Warsaw.",
    example: "Europe/Warsaw.",
  },
  slack_names: {
    section: "GitHub sync",
    title: "Slack names",
    what: "Your table of GitHub logins and the name to write for each in Slack. Copy for Slack in Waiting on others (the Slack icon of a row, and Copy for Slack next to Copy list) writes the Slack name instead of @login; Copy list and the plain copy icon keep @login.",
    when: "Only when you copy for Slack on My work. Nothing is sent to Slack: the text goes to your clipboard.",
    empty: "No rows: Copy for Slack writes @login for every login, like Copy list.",
    limits:
      "Up to 100 rows. Each GitHub login once (any case); the Slack name is copied as you type it, 1 to 80 characters without control characters.",
    example: "jun-park → @jun.park.",
  },
  ranking_limits: {
    section: "LLM & usage",
    title: "Ranking limits",
    what: "Each user can send up to 120 items for judgement per day. A scan also caps sends at 48 items per refresh. Re-judging one item or ranking new items from GitHub events outside a scan uses the daily limit.",
    when: "Items count when sent, including re-judgements. Reused judgements cost nothing. A failed or cancelled batch that reports no input or output tokens is refunded.",
    empty:
      "The daily count starts again at midnight in your configured time zone (UTC by default). Use Reset my limits and confirm to clear your own daily count immediately. A running ranking continues and the per-refresh cap still applies.",
    example:
      "A first refresh with 150 items can judge up to 48. The remaining items can stay provisional until a later refresh has room.",
    onPage: false,
  },
  access_tokens: {
    section: "Account",
    title: "Access tokens",
    what: "Personal access tokens let agents use diffpilot over HTTP. The read scope gives the agent read-only access to your data. Add review_loop_execute to claim decisions and report their effects, or review_loop_submit to add comments and annotations in DiffPilot.",
    when: "When an agent sends Authorization: Bearer srp_… with a request.",
    empty: "No tokens: agents cannot read your data.",
    limits:
      "Name of 1 to 60 characters; lifetime of 30, 90 (default) or 365 days; at most 10 live tokens. The secret is shown once.",
    example: "A token named laptop-agent for 90 days. The agent API: docs/contracts/agent-api.md.",
    details: ["Revoking a token stops it at once. Sign out everywhere revokes every token."],
  },
} satisfies Record<string, SettingHelp>;

/** An option with help. */
export type HelpTopic = keyof typeof HELP;

/** Help of every option. */
export const SETTINGS_HELP: Record<HelpTopic, SettingHelp> = HELP;

/** Topics in guide order (section, then map order). */
export const HELP_TOPICS: HelpTopic[] = HELP_SECTIONS.flatMap((section) =>
  (Object.keys(HELP) as HelpTopic[]).filter((topic) => HELP[topic].section === section),
);

/** Where each field of the settings contracts is explained; a new field without help breaks the type check. */
export const CONTRACT_HELP: {
  settings: Record<keyof Settings, HelpTopic>;
  llmSelection: Record<keyof LlmSelection, HelpTopic>;
  dashboard: Record<keyof DashboardSettings, HelpTopic>;
  repository: Record<keyof RepositoryRule, HelpTopic>;
  accessToken: Record<keyof CreateAccessToken, HelpTopic>;
} = {
  settings: {
    llm_selection: "llm_model",
    llm_job_slots: "llm_job_slots",
    llm_usage: "llm_status",
    llm_status: "llm_status",
    memcan_status: "memcan_status",
    language: "language",
    app_installations: "app_installations",
    repos: "repository_settings",
    controlled_owners: "controlled_owners",
  },
  llmSelection: {
    models: "llm_model",
    efforts: "llm_effort",
    current: "llm_model",
    judge_effort: "judge_effort",
    ask_effort: "ask_effort",
    changed_by: "llm_model",
    changed_at: "llm_model",
  },
  dashboard: {
    linked_logins: "linked_logins",
    repositories: "repo",
    enumerate_owners: "enumerate_owners",
    lookback_days: "lookback_days",
    ready_label: "ready_label",
    skip_authors: "skip_authors",
    known_bots: "known_bots",
    include_todos: "include_todos",
    memcan_extra_projects: "memcan_extra_projects",
    schedule_enabled: "schedule_enabled",
    schedule_time: "schedule_time",
    time_zone: "time_zone",
    slack_names: "slack_names",
  },
  repository: {
    repo: "repo",
    alias: "alias",
    watch_issues: "watch_issues",
    ownership_policy: "ownership_policy",
    branch_patterns: "branch_patterns",
    ignored_checks: "ignored_checks",
  },
  accessToken: { name: "access_tokens", scopes: "access_tokens", expires_in_days: "access_tokens" },
};

/** The in-app guide's address of `topic`. */
export const helpHref = (topic: HelpTopic, from?: string) => `${settingsGuideHref(from)}#${topic}`;

/** One line of the tip and the guide: label and text. */
export function helpLines(help: SettingHelp): [string, string][] {
  return [
    ["What", help.what],
    ["When used", help.when],
    ["Empty or default", help.empty],
    ...(help.limits ? [["Limits", help.limits] as [string, string]] : []),
    ["Example", help.example],
  ];
}

/** `text` as Markdown text: `*` and `\` stay literal. */
const markdownText = (text: string) => text.replace(/[\\*]/g, "\\$&");

/** docs/settings.md: the guide as Markdown. */
export function settingsHelpMarkdown(): string {
  const out = [
    "# Settings guide",
    "",
    "<!-- Generated from web/src/components/settings/settingsHelp.ts; the in-app guide at /settings/help shows",
    "the same text. Update: UPDATE_GENERATED=1 npx vitest run src/components/settings/settingsHelp.test.ts -->",
    "",
    "The guide follows the Settings pages. Find what each setting does, when diffpilot uses it, and what happens when it is empty. The `?` next to a setting opens its entry.",
  ];
  for (const section of HELP_SECTIONS) {
    out.push("", `## ${section}`);
    for (const topic of HELP_TOPICS.filter((t) => SETTINGS_HELP[t].section === section)) {
      const help = SETTINGS_HELP[topic];
      out.push("", `### ${help.title}`, "");
      for (const [label, text] of helpLines(help)) out.push(`- **${label}:** ${markdownText(text)}`);
      for (const paragraph of help.details ?? []) out.push("", markdownText(paragraph));
    }
  }
  return `${out.join("\n")}\n`;
}
