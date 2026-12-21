import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { expectTrustWording } from "../../__tests__/wording";
import type { CredentialStatus, RepoSettings } from "../../api/generated/types";
import { AppInstallationsCard } from "./AppInstallationsCard";
import { LanguageCard } from "./LanguageCard";
import { dateTimeText } from "../format/time";
import { UsageLimitsSection } from "./UsageLimitsSection";
import { RepoSettingsCard } from "./RepoSettingsCard";

const at = new Date(2026, 10, 17, 8, 5).toISOString();

describe("Last LLM call", () => {
  it("shows the time and outcome of a successful call", () => {
    render(
      <UsageLimitsSection
        now={new Date(at)}
        onReset={vi.fn()}
        lastCall={{ at, status: { state: "working" } }}
      />,
    );
    expect(screen.getByRole("region", { name: "Last LLM call" })).toHaveTextContent(
      "Succeeded · 17 Nov 2026, 08:05",
    );
  });

  it("shows the time and plain error message of a failed call", () => {
    render(
      <UsageLimitsSection
        now={new Date(at)}
        onReset={vi.fn()}
        lastCall={{ at, status: { state: "not_working", message: "Codex usage limit reached." } }}
      />,
    );
    const call = screen.getByRole("region", { name: "Last LLM call" });
    expect(call).toHaveTextContent("Failed · 17 Nov 2026, 08:05");
    expect(call).toHaveTextContent("Codex usage limit reached.");
  });

  it("says when no LLM call has been made", () => {
    render(<UsageLimitsSection now={new Date(at)} onReset={vi.fn()} lastCall={null} />);
    const call = screen.getByRole("region", { name: "Last LLM call" });
    expect(call).toHaveTextContent("No LLM call yet.");
    expectTrustWording(call.textContent ?? "");
  });

  it("shows concrete upstream error diagnostics and drives the Test LLM button states", async () => {
    const onTestLlm = vi.fn();
    const linked = (mode: "chatgpt_plan" | "sub2api") => ({
      telemetry: {
        linked_at: at,
        primary: null,
        secondary: null,
        tokens_today: null,
        tokens_month: null,
        live_containers: [],
      },
      challenge: null,
      mode,
      state: "linked" as const,
      relink_reason: null,
      label: mode === "sub2api" ? "https://api.example/v1" : "alice@example.invalid",
      plan: mode === "chatgpt_plan" ? "plus" : null,
      paused_until: null,
      last_call: null,
    });

    const { rerender } = render(
      <UsageLimitsSection
        now={new Date(at)}
        onReset={vi.fn()}
        codex={{ ...linked("chatgpt_plan"), state: "relink_needed", relink_reason: "terminal" }}
        lastCall={{
          at,
          status: {
            state: "not_working",
            message:
              "The selected model is unavailable for your provider account (HTTP 400, model_unavailable).",
            diagnostic: { code: "model_unavailable", http_status: 400, upstream_code: "model_unavailable" },
          },
        }}
        onTestLlm={onTestLlm}
        testedModelLabel="Sol 6.2"
        modelLabels={{ "gpt-6.2-sol": "Sol 6.2" }}
      />,
    );
    const region = screen.getByRole("region", { name: "Last LLM call" });
    expect(region).toHaveTextContent(
      "The selected model is unavailable for your provider account (HTTP 400, model_unavailable).",
    );
    const button = within(region).getByRole("button", { name: "Test LLM" });
    expect(button).toHaveAttribute("aria-disabled", "true");
    await userEvent.click(button);
    expect(onTestLlm).not.toHaveBeenCalled();

    // Linked in manual/Sub2API mode: enabled and triggers once.
    rerender(
      <UsageLimitsSection
        now={new Date(at)}
        onReset={vi.fn()}
        codex={linked("sub2api")}
        lastCall={null}
        onTestLlm={onTestLlm}
        testedModelLabel="Sol 6.2"
        modelLabels={{ "gpt-6.2-sol": "Sol 6.2" }}
      />,
    );
    const enabled = within(region).getByRole("button", { name: "Test LLM" });
    expect(enabled).not.toHaveAttribute("aria-disabled");
    await userEvent.click(enabled);
    expect(onTestLlm).toHaveBeenCalledTimes(1);

    // Running state prevents duplicate clicks.
    rerender(
      <UsageLimitsSection
        now={new Date(at)}
        onReset={vi.fn()}
        codex={linked("sub2api")}
        lastCall={null}
        onTestLlm={onTestLlm}
        testingLlm
        testedModelLabel="Sol 6.2"
        modelLabels={{ "gpt-6.2-sol": "Sol 6.2" }}
      />,
    );
    const busyBtn = within(region).getByRole("button", { name: "Testing LLM…" });
    expect(busyBtn).toHaveAttribute("aria-disabled", "true");
    await userEvent.click(busyBtn);
    expect(onTestLlm).toHaveBeenCalledTimes(1);
    expect(within(region).getByRole("status")).toHaveTextContent("Testing Sol 6.2…");

    // Actionable failure result.
    rerender(
      <UsageLimitsSection
        now={new Date(at)}
        onReset={vi.fn()}
        codex={linked("chatgpt_plan")}
        lastCall={null}
        onTestLlm={onTestLlm}
        testedModelLabel="Sol 6.2"
        modelLabels={{ "gpt-6.2-sol": "Sol 6.2" }}
        testLlmResult={{
          at,
          mode: "chatgpt_plan",
          model: "gpt-6.2-sol",
          duration_ms: 210,
          status: {
            state: "not_working",
            message:
              "The selected model is unavailable for your provider account (HTTP 400, model_unavailable).",
            diagnostic: { code: "model_unavailable", http_status: 400, upstream_code: "model_unavailable" },
          },
        }}
      />,
    );
    expect(within(region).getByRole("alert")).toHaveTextContent(
      "Test failed · Sol 6.2: The selected model is unavailable for your provider account (HTTP 400, model_unavailable).",
    );
    expectTrustWording(region.textContent ?? "");

    // Actionable success result.
    rerender(
      <UsageLimitsSection
        now={new Date(at)}
        onReset={vi.fn()}
        codex={linked("chatgpt_plan")}
        lastCall={{ at, status: { state: "working" } }}
        onTestLlm={onTestLlm}
        testedModelLabel="Sol 6.2"
        modelLabels={{ "gpt-6.2-sol": "Sol 6.2" }}
        testLlmResult={{
          at,
          mode: "chatgpt_plan",
          model: "gpt-6.2-sol",
          duration_ms: 95,
          status: { state: "working" },
        }}
      />,
    );
    expect(within(region).getByRole("status")).toHaveTextContent("Test succeeded · Sol 6.2 · 95 ms");
    expectTrustWording(region.textContent ?? "");
  });

  it("shows the provider's HTTP 401 diagnostic alongside the relink instruction with its own timestamp", () => {
    const jobAt = "2026-12-18T12:00:05Z";
    const providerAt = "2026-12-18T12:00:02Z";
    const relinkCodex: CredentialStatus = {
      telemetry: {
        link_generation: 1,
        linked_at: "2026-12-18T10:00:00Z",
        primary: null,
        secondary: null,
        tokens_today: null,
        tokens_month: null,
        live_containers: [],
      },
      challenge: null,
      mode: "chatgpt_plan",
      state: "relink_needed",
      relink_reason: "terminal",
      label: "alice@example.invalid",
      plan: "plus",
      paused_until: null,
      last_call: {
        at: providerAt,
        status: {
          state: "not_working",
          message:
            "The LLM provider rejected your credentials (HTTP 401, invalid_credentials). Relink or replace your credentials in Settings.",
          diagnostic: { code: "auth_failed", http_status: 401, upstream_code: "invalid_credentials" },
        },
      },
    };
    render(
      <UsageLimitsSection
        now={new Date(jobAt)}
        onReset={vi.fn()}
        codex={relinkCodex}
        lastCall={{
          at: jobAt,
          status: { state: "not_working", message: "Link your Codex account in Settings" },
        }}
      />,
    );
    const region = screen.getByRole("region", { name: "Last LLM call" });
    expect(region).toHaveTextContent(`Failed · ${dateTimeText(jobAt)}`);
    expect(region).toHaveTextContent("Link your Codex account in Settings");
    expect(region).toHaveTextContent(`Latest provider response · Failed · ${dateTimeText(providerAt)}`);
    expect(region).toHaveTextContent(
      "The LLM provider rejected your credentials (HTTP 401, invalid_credentials).",
    );
    expectTrustWording(region.textContent ?? "");
  });

  it("keeps distinct job and provider failures separate without misattributing timestamps", () => {
    const jobAt = "2026-12-18T12:00:05Z";
    const providerAt = "2026-12-18T12:00:02Z";
    const codex: CredentialStatus = {
      telemetry: {
        link_generation: 1,
        linked_at: "2026-12-18T10:00:00Z",
        primary: null,
        secondary: null,
        tokens_today: null,
        tokens_month: null,
        live_containers: [],
      },
      challenge: null,
      mode: "sub2api",
      state: "linked",
      relink_reason: null,
      label: "https://api.example/v1",
      plan: null,
      paused_until: null,
      last_call: {
        at: providerAt,
        status: {
          state: "not_working",
          message:
            "The selected model is unavailable for your provider account (HTTP 400, model_unavailable).",
          diagnostic: { code: "model_unavailable", http_status: 400, upstream_code: "model_unavailable" },
        },
      },
    };
    render(
      <UsageLimitsSection
        now={new Date(jobAt)}
        onReset={vi.fn()}
        codex={codex}
        lastCall={{
          at: jobAt,
          status: {
            state: "not_working",
            message: "The LLM provider rejected the request or could not answer it.",
          },
        }}
      />,
    );
    const region = screen.getByRole("region", { name: "Last LLM call" });
    expect(region).toHaveTextContent(`Failed · ${dateTimeText(jobAt)}`);
    expect(region).toHaveTextContent("The LLM provider rejected the request or could not answer it.");
    expect(region).toHaveTextContent(`Latest provider response · Failed · ${dateTimeText(providerAt)}`);
    expect(region).toHaveTextContent(
      "The selected model is unavailable for your provider account (HTTP 400, model_unavailable).",
    );
    expectTrustWording(region.textContent ?? "");
  });

  it("treats microsecond stored timestamps and nanosecond gateway timestamps as the same call", () => {
    const storedAt = "2026-12-18T12:00:00.123456Z";
    const gatewayAt = "2026-12-18T12:00:00.123456789Z";
    const codex: CredentialStatus = {
      telemetry: {
        link_generation: 1,
        linked_at: "2026-12-18T10:00:00Z",
        primary: null,
        secondary: null,
        tokens_today: null,
        tokens_month: null,
        live_containers: [],
      },
      challenge: null,
      mode: "chatgpt_plan",
      state: "linked",
      relink_reason: null,
      label: "alice@example.invalid",
      plan: "plus",
      paused_until: null,
      last_call: {
        at: gatewayAt,
        status: {
          state: "not_working",
          message: "The LLM provider rate-limited the request (HTTP 429, rate_limit_exceeded).",
          diagnostic: { code: "rate_limited", http_status: 429, upstream_code: "rate_limit_exceeded" },
        },
      },
    };
    render(
      <UsageLimitsSection
        now={new Date(storedAt)}
        onReset={vi.fn()}
        codex={codex}
        lastCall={{
          at: storedAt,
          status: {
            state: "not_working",
            message: "The LLM provider rejected the request or could not answer it.",
          },
        }}
      />,
    );
    const region = screen.getByRole("region", { name: "Last LLM call" });
    expect(region).toHaveTextContent(
      "The LLM provider rate-limited the request (HTTP 429, rate_limit_exceeded).",
    );
    expect(region).not.toHaveTextContent("Latest provider response");
    expect(region).not.toHaveTextContent("The LLM provider rejected the request or could not answer it.");
    expectTrustWording(region.textContent ?? "");
  });

  it("explains when provider status failed to load instead of claiming it is still loading", async () => {
    const onTestLlm = vi.fn();
    const { rerender } = render(
      <UsageLimitsSection now={new Date(at)} onReset={vi.fn()} lastCall={null} onTestLlm={onTestLlm} />,
    );
    const region = screen.getByRole("region", { name: "Last LLM call" });
    const loadingButton = within(region).getByRole("button", { name: "Test LLM" });
    expect(loadingButton).toHaveAttribute("aria-disabled", "true");
    expect(loadingButton).toHaveAccessibleDescription("Provider status is loading.");

    rerender(
      <UsageLimitsSection
        now={new Date(at)}
        onReset={vi.fn()}
        codexError="the Codex gateway is not configured"
        lastCall={null}
        onTestLlm={onTestLlm}
      />,
    );
    const unavailableButton = within(region).getByRole("button", { name: "Test LLM" });
    expect(unavailableButton).toHaveAttribute("aria-disabled", "true");
    expect(unavailableButton).toHaveAccessibleDescription("Provider status could not be loaded.");
    await userEvent.click(unavailableButton);
    expect(onTestLlm).not.toHaveBeenCalled();
    expectTrustWording(region.textContent ?? "");
  });
});

describe("LanguageCard", () => {
  it("shows the language and reports a change", async () => {
    const onChange = vi.fn();
    render(<LanguageCard language="en" busy={false} onChange={onChange} />);
    const select = screen.getByLabelText(/written in/);
    expect(select).toHaveValue("en");
    await userEvent.selectOptions(select, "pl");
    expect(onChange).toHaveBeenCalledWith("pl");
    expect(document.body).toHaveTextContent("The interface stays English.");
  });

  it("offers English, Polish and Russian", async () => {
    const onChange = vi.fn();
    render(<LanguageCard language="pl" busy={false} onChange={onChange} />);
    const select = screen.getByLabelText(/written in/);
    expect(Array.from((select as HTMLSelectElement).options, (o) => [o.value, o.text])).toEqual([
      ["en", "English"],
      ["pl", "Polski"],
      ["ru", "Русский"],
    ]);
    await userEvent.selectOptions(select, "ru");
    expect(onChange).toHaveBeenCalledWith("ru");
  });

  it("is disabled while saving", () => {
    render(<LanguageCard language="pl" busy onChange={() => {}} />);
    expect(screen.getByLabelText(/written in/)).toBeDisabled();
  });
});

describe("AppInstallationsCard", () => {
  it("lists installations with their repository scope", () => {
    render(
      <AppInstallationsCard
        installations={[
          { account: "acme", all_repositories: false },
          { account: "beta", all_repositories: true },
        ]}
        signInHref="/auth/github/login"
      />,
    );
    const region = screen.getByRole("region", { name: "GitHub App" });
    expect(region).toHaveTextContent("acme: selected repositories");
    expect(region).toHaveTextContent("beta: all repositories");
    expect(within(region).getByRole("link", { name: /Manage on GitHub/ })).toHaveAttribute(
      "target",
      "_blank",
    );
  });

  it("not checked: says so without inventing a cause, offers signing in again", () => {
    render(<AppInstallationsCard installations={null} signInHref="/auth/github/login" />);
    const region = screen.getByRole("region", { name: "GitHub App" });
    expect(region).toHaveTextContent("GitHub App installations: not checked. Signing in again may help.");
    expect(region).not.toHaveTextContent("not installed");
    expect(region).not.toHaveTextContent("could not be reached");
    expect(within(region).getByRole("link", { name: "Sign in with GitHub" })).toHaveAttribute(
      "href",
      "/auth/github/login",
    );
  });

  it("not installed anywhere: says what does not work", () => {
    render(<AppInstallationsCard installations={[]} signInHref="/auth/github/login" />);
    expect(screen.getByRole("region", { name: "GitHub App" })).toHaveTextContent(
      "not installed on any account",
    );
  });
});

const repoSettings: RepoSettings = {
  repo: { owner: "acme", name: "node-client" },
  rules: [
    { kind: "path_glob", pattern: "tests/**", category: "tests" },
    { kind: "line_regex", pattern: "^\\s*//", category: "docs_comments" },
  ],
  related_repos: [{ owner: "acme", name: "node-sdk" }],
  project_profile: { sources: ["repository_file", "memcan"], memcan: "checked" },
};

describe("RepoSettingsCard (read-only)", () => {
  it("shows rules, related repositories and the profile sources", async () => {
    render(<RepoSettingsCard settings={repoSettings} />);
    const region = screen.getByRole("region", { name: /acme\/node-client/ });
    await userEvent.click(screen.getByText("Show the 2 built-in rules"));
    const rows = within(region)
      .getAllByRole("row")
      .slice(1)
      .map((r) => r.textContent);
    expect(rows).toEqual([
      "tests/**path globMatches the file path.Tests",
      "^\\s*//line regexMatches a line with a regular expression.Docs & comments",
    ]);
    for (const name of ["Rule", "Kind", "Section"]) {
      const header = within(region).getByRole("columnheader", { name });
      expect(within(header).getByText(name)).toHaveAccessibleDescription(/.+/);
    }
    expect(within(region).getByText("acme/node-sdk")).toBeVisible();
    // Read-only: no links besides the ? help.
    expect(
      within(region)
        .queryAllByRole("link")
        .filter((link) => !link.textContent?.includes("Help: ")),
    ).toEqual([]);
    expect(region).toHaveTextContent(".claudius/project-profile.md on the base ref");
    expect(region).toHaveTextContent("MemCan");
    expect(region).toHaveTextContent("the repository file wins");
  });

  it("states the absence of related repositories and of a profile", () => {
    render(
      <RepoSettingsCard
        settings={{
          ...repoSettings,
          rules: [],
          related_repos: [],
          project_profile: { sources: [], memcan: "checked" },
        }}
      />,
    );
    const region = screen.getByRole("region", { name: /acme\/node-client/ });
    expect(region).toHaveTextContent("No built-in rules");
    expect(region).toHaveTextContent("None detected");
    expect(region).toHaveTextContent("No project profile");
    expectTrustWording(region.textContent ?? "");
  });
});

describe("RepoSettingsCard profile with MemCan not checked", () => {
  it.each([
    [[], "No .claudius/project-profile.md on the base ref. Project profile in MemCan: not checked."],
    [
      ["repository_file"],
      ".claudius/project-profile.md on the base ref. Project profile in MemCan: not checked.",
    ],
  ] as const)("never implies no MemCan profile exists (sources %j)", (sources, text) => {
    render(
      <RepoSettingsCard
        settings={{ ...repoSettings, project_profile: { sources: [...sources], memcan: "not_checked" } }}
      />,
    );
    const region = screen.getByRole("region", { name: /acme\/node-client/ });
    expect(region).toHaveTextContent(text);
    expect(region).not.toHaveTextContent(/nor a MemCan profile/);
  });
});

it("names lexer, header and binary detectors with their actual checks", () => {
  render(
    <RepoSettingsCard
      settings={{
        repo: { owner: "acme", name: "node" },
        related_repos: [],
        project_profile: { sources: [], memcan: "not_checked" },
        rules: [
          { kind: "lexer", pattern: "Rust comments", category: "docs_comments" },
          { kind: "header", pattern: "@generated", category: "generated_mechanical" },
          { kind: "binary", pattern: "binary", category: "generated_mechanical" },
        ],
      }}
    />,
  );
  expect(screen.getByText("lexer")).toHaveAccessibleDescription(/Rust compiler lexer/);
  expect(screen.getByText("generated-file header")).toHaveAccessibleDescription(/generated-file header/);
  expect(screen.getByText("binary content")).toHaveAccessibleDescription(/Git identifies binary/);
});

it("shows today's and seven-day provider totals separately", () => {
  const usage = {
    input_tokens: 3_400_000,
    cached_input_tokens: 2_900_000,
    output_tokens: 120_000,
    reasoning_output_tokens: null,
    jobs: 23,
  };
  render(
    <UsageLimitsSection
      now={new Date(at)}
      onReset={vi.fn()}
      lastCall={null}
      tokens={{ today: usage, last_7_days: usage, this_month: usage }}
    />,
  );
  expect(screen.getByText("Today: 3.4 M input (2.9 M cached), 120 k output tokens in 23 jobs")).toBeVisible();
  expect(screen.getByText(/^Last 7 days:/)).toHaveAccessibleDescription(/Reported by the provider/);
});

it("rules are initially collapsed", async () => {
  render(<RepoSettingsCard settings={repoSettings} />);
  expect(screen.getByText("Show the 2 built-in rules").closest("details")).not.toHaveAttribute("open");
  await userEvent.click(screen.getByText(`Show the ${repoSettings.rules.length} built-in rules`));
  expect(screen.getByRole("table")).toBeVisible();
});
