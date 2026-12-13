import { afterAll, beforeAll, describe, expect, it } from "vitest";
import type { HistoryEvent, HistoryKind } from "../../api/generated/types";
import {
  barPullRequests,
  chartPoints,
  chartProjects,
  dailySeries,
  headline,
  pullRequestUrl,
  throughputWeeks,
  weeklyCounts,
  weeklySeries,
} from "./history";

// Local times only, so the assertions hold in every time zone the tests run in.
const at = (month: number, day: number, hour = 12) => new Date(2026, month - 1, day, hour).toISOString();
const ev = (kind: HistoryKind | string, month: number, day: number, item = "acme/x#1", hour = 12) =>
  ({ kind, at: at(month, day, hour), item_id: item }) as HistoryEvent;

/** Wed 18 Nov 2026, 10:27 local. */
const NOW = new Date(2026, 10, 18, 10, 27);

const EVENTS: HistoryEvent[] = [
  ev("pr_opened", 11, 16, "acme/a#1"),
  ev("pr_merged", 11, 17, "acme/a#2"),
  ev("pr_merged", 11, 17, "acme/a#3"),
  ev("review_given", 11, 17, "acme/b#9"),
  ev("pr_closed_unmerged", 11, 18, "acme/a#4"),
  ev("pr_opened", 11, 14, "acme/a#5"),
  ev("pr_merged", 11, 15, "acme/a#6"),
  // Last week, Mon 9 Nov.
  ev("pr_opened", 11, 9, "acme/a#7"),
  // A kind this client does not know is ignored (tolerant reader).
  ev("issue_closed", 11, 17, "acme/a#8"),
];

describe("headline (pull requests only, closed − opened)", () => {
  it("counts calendar days, this week and month to date", () => {
    const figures = headline(EVENTS, new Date(2026, 10, 18, 13));
    expect(figures.today).toMatchObject({ label: "Wed 18 Nov", closed: 1, opened: 0 });
    expect(figures.yesterday).toMatchObject({ label: "Tue 17 Nov", closed: 2, opened: 0 });
    expect(figures.week).toMatchObject({ closed: 3, opened: 1 });
    expect(figures.month).toMatchObject({ closed: 4, opened: 3 });
  });

  it("uses the configured time zone at midnight and includes weekend events on their calendar day", () => {
    const events: HistoryEvent[] = [
      { at: "2026-10-31T23:30:00Z", kind: "pr_opened", item_id: "acme/a#1" },
      { at: "2026-11-01T02:00:00Z", kind: "pr_merged", item_id: "acme/a#2" },
      { at: "2026-11-01T08:00:00Z", kind: "pr_merged", item_id: "acme/a#3" },
    ];
    const now = new Date("2026-11-01T07:00:00Z");
    expect(headline(events, now, "Europe/Warsaw").today).toMatchObject({ closed: 1, opened: 1 });
    expect(headline(events, now, "America/Los_Angeles").yesterday).toMatchObject({ closed: 1, opened: 1 });
  });
  it("labels Monday and the first of the month as single dates", () => {
    expect(headline([], new Date(2026, 10, 23, 12)).week.label).toBe("Mon 23 Nov");
    expect(headline([], new Date(2026, 11, 1, 12)).month.label).toBe("Tue 1 Dec");
  });

  it("falls back to browser calendar days when the stored zone is unknown", () => {
    const figures = headline(EVENTS, NOW, "Etc/Unknown");
    expect(figures.today).toEqual(headline(EVENTS, NOW).today);
    expect(figures.zoneLabel).toBe(headline(EVENTS, NOW).zoneLabel);
    expect(figures.unsupportedZone).toBe("Etc/Unknown");
  });

  it("uses the same Sunday for the headline and side panel on a Monday in the dashboard zone", () => {
    const date = new Date("2026-11-16T00:30:00Z");
    const events: HistoryEvent[] = [
      { kind: "pr_merged", at: "2026-11-15T17:00:00Z", item_id: "acme/a#1" },
      { kind: "review_given", at: "2026-11-15T18:00:00Z", item_id: "acme/a#2" },
      { kind: "pr_opened", at: "2026-11-15T23:30:00Z", item_id: "acme/a#3" },
    ];
    const figures = headline(events, date, "Europe/Warsaw");
    expect(figures.yesterday).toMatchObject({ label: "Sun 15 Nov", closed: 1, opened: 0 });
    expect(figures.yesterdayDetails).toMatchObject({
      day: "2026-11-15",
      prs: { closed: 1, opened: 0, merged: 1 },
      reviews: 1,
    });
  });
});

describe("dailySeries", () => {
  it("lists the last twenty calendar days with net and running total; today is partial", () => {
    const days = dailySeries(EVENTS, NOW);
    expect(days).toHaveLength(20);
    expect(days[0]!.day).toBe("2026-10-30");
    expect(days.at(-1)).toEqual({
      day: "2026-11-18",
      closed: 1,
      opened: 0,
      net: 1,
      running: 1,
      partial: true,
    });
    expect(days.find((d) => d.day === "2026-11-13")).toMatchObject({ closed: 0, opened: 0 });
    expect(days.find((d) => d.day === "2026-11-14")).toMatchObject({ closed: 0, opened: 1 });
    expect(days.find((d) => d.day === "2026-11-15")).toMatchObject({ closed: 1, opened: 0 });
    expect(days.find((d) => d.day === "2026-11-17")).toMatchObject({ closed: 2, net: 2, partial: false });
    let running = 0;
    for (const d of days) {
      running += d.net;
      expect(d.running).toBe(running);
      expect(d.net).toBe(d.closed - d.opened);
    }
  });

  it.each([14, 15])("uses the weekend day Nov %i as today", (day) => {
    const days = dailySeries(EVENTS, new Date(2026, 10, day, 13));
    expect(days.at(-1)).toMatchObject({ day: `2026-11-${day}`, partial: true });
    expect(days.at(-2)).toMatchObject({ day: `2026-11-${day - 1}`, partial: false });
  });
});

describe("weeklySeries", () => {
  it("lists twelve weeks from Monday; the current week is partial", () => {
    const weeks = weeklySeries(EVENTS, NOW);
    expect(weeks).toHaveLength(12);
    expect(weeks[0]!.day).toBe("2026-08-31");
    expect(weeks.at(-1)).toMatchObject({ day: "2026-11-16", closed: 3, opened: 1, net: 2, partial: true });
    expect(weeks.at(-2)).toMatchObject({ day: "2026-11-09", closed: 1, opened: 2, net: -1, partial: false });
    expect(weeks.at(-1)!.running).toBe(1);
  });
});

describe("weeklyCounts", () => {
  it("counts one kind per week for the throughput charts", () => {
    expect(weeklyCounts(EVENTS, ["pr_merged"], NOW, 3)).toEqual([
      { day: "2026-11-02", count: 0, partial: false },
      { day: "2026-11-09", count: 1, partial: false },
      { day: "2026-11-16", count: 2, partial: true },
    ]);
    expect(weeklyCounts(EVENTS, ["review_given"], NOW, 1)).toEqual([
      { day: "2026-11-16", count: 1, partial: true },
    ]);
  });
});

describe("yesterday", () => {
  it("sums pull requests and reviews of the previous calendar day and names the merged ones", () => {
    expect(headline(EVENTS, NOW).yesterdayDetails).toEqual({
      day: "2026-11-17",
      prs: { closed: 2, opened: 0, net: 2, merged: 2 },
      reviews: 1,
      mergedIds: ["acme/a#2", "acme/a#3"],
    });
  });
});

describe("chart labels", () => {
  it("names days and weeks; Mondays (days) and every second week are on the axis, the last always", () => {
    const days = chartPoints(dailySeries(EVENTS, NOW), "day");
    expect(days.at(-1)).toMatchObject({ label: "18 Nov", full: "Wed 18 Nov", tick: true, partial: true });
    expect(days.find((d) => d.day === "2026-11-16")).toMatchObject({ full: "Mon 16 Nov", tick: true });
    expect(days.find((d) => d.day === "2026-11-17")!.tick).toBe(false);
    const weeks = chartPoints(weeklySeries(EVENTS, NOW), "week");
    expect(weeks.map((w) => w.tick)).toEqual([
      false,
      true,
      false,
      true,
      false,
      true,
      false,
      true,
      false,
      true,
      false,
      true,
    ]);
    expect(weeks.at(-1)).toMatchObject({ label: "16 Nov", full: "Week of 16 Nov" });
  });

  it("throughput weeks: merged pull requests and reviews given", () => {
    expect(throughputWeeks(EVENTS, NOW, 2)).toEqual([
      { label: "9 Nov", merged: 1, reviews: 0, partial: false },
      { label: "16 Nov", merged: 2, reviews: 1, partial: true },
    ]);
  });
});

describe("barPullRequests (the pull requests behind one bar)", () => {
  const titles = new Map([["acme/a#2", "fix: retry"]]);

  it("lists a calendar day's opened and closed pull requests in time order", () => {
    const events = [
      ev("pr_merged", 11, 17, "acme/a#3", 15),
      ev("pr_merged", 11, 17, "acme/a#2", 9),
      ev("review_given", 11, 17, "acme/b#9"),
      ev("issue_closed", 11, 17, "acme/a#8"),
      ev("pr_opened", 11, 16, "acme/a#1"),
    ];
    expect(barPullRequests(events, "2026-11-17", "day", titles)).toEqual({
      opened: [],
      closed: [
        {
          id: "acme/a#2",
          title: "fix: retry",
          url: "https://github.com/acme/a/pull/2",
          href: "/pr/acme/a/2",
          outcome: "merged",
        },
        {
          id: "acme/a#3",
          title: null,
          url: "https://github.com/acme/a/pull/3",
          href: "/pr/acme/a/3",
          outcome: "merged",
        },
      ],
    });
  });

  it("separates Friday, Saturday and Sunday in daily lists and includes the weekend in its Monday week", () => {
    expect(barPullRequests(EVENTS, "2026-11-13", "day", titles)).toEqual({ opened: [], closed: [] });
    const saturday = barPullRequests(EVENTS, "2026-11-14", "day", titles);
    expect(saturday.opened.map((pr) => pr.id)).toEqual(["acme/a#5"]);
    expect(saturday.closed).toEqual([]);
    const sunday = barPullRequests(EVENTS, "2026-11-15", "day", titles);
    expect(sunday.opened).toEqual([]);
    expect(sunday.closed.map((pr) => pr.id)).toEqual(["acme/a#6"]);
    const week = barPullRequests(EVENTS, "2026-11-09", "week", titles);
    expect(week.opened.map((pr) => pr.id)).toEqual(["acme/a#7", "acme/a#5"]);
    expect(week.closed.map((pr) => pr.id)).toEqual(["acme/a#6"]);
  });

  it("lists a week (Monday to Sunday) and marks a pull request closed without merge", () => {
    const week = barPullRequests(EVENTS, "2026-11-16", "week", titles);
    expect(week.opened.map((pr) => pr.id)).toEqual(["acme/a#1"]);
    expect(week.closed.map((pr) => [pr.id, pr.outcome])).toEqual([
      ["acme/a#2", "merged"],
      ["acme/a#3", "merged"],
      ["acme/a#4", "closed_unmerged"],
    ]);
    // The same buckets as the chart's bars.
    const bars = weeklySeries(EVENTS, NOW);
    for (const bar of bars) {
      const listed = barPullRequests(EVENTS, bar.day, "week", titles);
      expect([listed.closed.length, listed.opened.length]).toEqual([bar.closed, bar.opened]);
    }
    for (const bar of dailySeries(EVENTS, NOW)) {
      const listed = barPullRequests(EVENTS, bar.day, "day", titles);
      expect([listed.closed.length, listed.opened.length]).toEqual([bar.closed, bar.opened]);
    }
  });

  it("a pull request opened and merged in one bar is in both lists; opened ones carry no outcome", () => {
    const listed = barPullRequests(
      [ev("pr_opened", 11, 18, "acme/a#9", 9), ev("pr_merged", 11, 18, "acme/a#9", 11)],
      "2026-11-18",
      "day",
      new Map(),
    );
    expect(listed.opened).toEqual([
      { id: "acme/a#9", title: null, url: "https://github.com/acme/a/pull/9", href: "/pr/acme/a/9" },
    ]);
    expect(listed.closed.map((pr) => pr.id)).toEqual(["acme/a#9"]);
  });
});

it("lists chart repositories once per owner and name, ignoring review-only repositories", () => {
  expect(
    chartProjects([
      ...EVENTS,
      ev("pr_opened", 11, 18, "ACME/A#15"),
      ev("pr_opened", 11, 18, "other/a#3"),
    ]).map((project) => project.toLowerCase()),
  ).toEqual(["acme/a", "other/a"]);
});

it("keeps the managed-user repository and both chart destinations", () => {
  const events = [ev("pr_opened", 11, 18, "mona-cat_octo/private-fork#7")];
  expect(chartProjects(events)).toEqual(["mona-cat_octo/private-fork"]);
  const { opened } = barPullRequests(events, "2026-11-18", "day", new Map());
  expect(opened[0]).toMatchObject({
    href: "/pr/mona-cat_octo/private-fork/7",
    url: "https://github.com/mona-cat_octo/private-fork/pull/7",
  });
});

describe("pullRequestUrl", () => {
  it("builds the GitHub link of `owner/name#number`, and nothing from anything else", () => {
    expect(pullRequestUrl("dashpay/rust-dashcore#1234")).toBe(
      "https://github.com/dashpay/rust-dashcore/pull/1234",
    );
    expect(pullRequestUrl("a-b/c_d-e.f#7")).toBe("https://github.com/a-b/c_d-e.f/pull/7");
    for (const bad of [
      "acme#1",
      "acme/a#",
      "acme/a#1x",
      "../x/y#1",
      "../x#1",
      "acme/..#1",
      "acme/a/b#1",
      "javascript:x/y#1",
      "a/b#1?x",
    ])
      expect(pullRequestUrl(bad)).toBeNull();
  });
});

describe("bucketing across the end of summer time (Europe/Warsaw, Sun 25 Oct 2026)", () => {
  // Node applies a changed TZ at once; the first assertion proves it did, so the case cannot pass vacuously.
  const zone = process.env.TZ;
  beforeAll(() => {
    process.env.TZ = "Europe/Warsaw";
  });
  afterAll(() => {
    if (zone === undefined) delete process.env.TZ;
    else process.env.TZ = zone;
  });
  const utc = (kind: HistoryKind, iso: string, item: string) =>
    ({ kind, at: iso, item_id: item }) as HistoryEvent;

  it("counts by local day and week on the 25-hour Sunday and the Monday after it", () => {
    expect(new Date("2026-10-24T12:00:00Z").getTimezoneOffset()).toBe(-120);
    expect(new Date("2026-10-26T12:00:00Z").getTimezoneOffset()).toBe(-60);
    const events = [
      // Sun 25 Oct 23:30 CET, after the clocks went back.
      utc("pr_merged", "2026-10-25T22:30:00Z", "acme/a#1"),
      // Mon 26 Oct 00:30 CET (still Sunday in UTC): Monday, in the week of 26 Oct.
      utc("pr_opened", "2026-10-25T23:30:00Z", "acme/a#2"),
      // Sun 25 Oct 02:30 CEST, before the clocks went back.
      utc("pr_merged", "2026-10-25T00:30:00Z", "acme/a#3"),
    ];
    const now = new Date("2026-10-27T09:00:00Z");
    const days = dailySeries(events, now, 3);
    expect(days.map((d) => [d.day, d.closed, d.opened])).toEqual([
      ["2026-10-25", 2, 0],
      ["2026-10-26", 0, 1],
      ["2026-10-27", 0, 0],
    ]);
    const weeks = weeklySeries(events, now, 2);
    expect(weeks.map((w) => [w.day, w.closed, w.opened])).toEqual([
      ["2026-10-19", 2, 0],
      ["2026-10-26", 0, 1],
    ]);
    expect(weeklyCounts(events, ["pr_merged"], now, 2).map((w) => w.count)).toEqual([2, 0]);
  });
});
