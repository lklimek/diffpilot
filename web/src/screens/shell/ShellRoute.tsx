import { useCallback, useMemo, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { Navigate, Outlet, useLocation, useOutletContext } from "react-router";
import { useReviewSession } from "../../api/queries";
import type { AppSection } from "../../components/app-shell/AppNav";
import { ALL_CARRY_OVERS_PATH } from "../pr/paths";
import { MY_WORK_PATH, PRS_PATH, SETTINGS_HELP_PATH, SETTINGS_PAGES, SETTINGS_PATH } from "./paths";
import { ShellLayout } from "./ShellLayout";
import { useSessionSignOut } from "./useSessionSignOut";
import { ShellUserMenu } from "./ShellUserMenu";
import { DashboardScreen } from "../dashboard/DashboardScreen";

/** What a page inside the shell may set: My work's count (kept while other pages show), help, top-bar actions. */
export interface ShellSlots {
  /** Where a page renders its top-bar actions (`createPortal`); null until the bar is mounted. */
  actions: HTMLElement | null;
  setCount: (count: number | null, scope: number | undefined) => void;
  /** The page's keyboard help; null removes the shortcut from the user menu. */
  setHelp: (help: (() => void) | null) => void;
  signOut: ReturnType<typeof useSessionSignOut>;
}

const PAGES: Record<string, { section: AppSection; crumb: string }> = {
  [MY_WORK_PATH]: { section: "my-work", crumb: "My work" },
  [PRS_PATH]: { section: "prs", crumb: "Pull requests" },
  [SETTINGS_PATH]: { section: "settings", crumb: "Settings" },
  [SETTINGS_HELP_PATH]: { section: "settings", crumb: "Settings guide" },
  [ALL_CARRY_OVERS_PATH]: { section: "prs", crumb: "Carry-overs" },
};

/** Layout route of `/`, `/prs` and `/settings` (plan §F.2): the shell stays while its pages change. */
export function ShellRoute() {
  const { pathname } = useLocation();
  const { reader } = useReviewSession();
  // The router matches `/prs/` as `/prs`.
  const path = pathname.replace(/(.)\/+$/, "$1");
  const settingsPage = SETTINGS_PAGES.find(({ href }) => href === path);
  const page = settingsPage
    ? { section: "settings" as const, crumb: settingsPage.label }
    : (PAGES[path] ?? PAGES[MY_WORK_PATH]!);
  const [actions, setActions] = useState<HTMLElement | null>(null);
  const [count, setBadge] = useState<{ value: number; scope: number } | null>(null);
  const setCount = useCallback(
    (value: number | null, scope: number | undefined) =>
      setBadge(value !== null && scope !== undefined ? { value, scope } : null),
    [],
  );
  const [help, setHelp] = useState<{ open: () => void } | null>(null);
  const setPageHelp = useCallback((open: (() => void) | null) => setHelp(open ? { open } : null), []);
  const signOut = useSessionSignOut(reader?.login ?? null);
  const slots = useMemo<ShellSlots>(
    () => ({ actions, setCount, setHelp: setPageHelp, signOut }),
    [actions, setCount, setPageHelp, signOut],
  );
  return (
    <ShellLayout
      current={page.section}
      crumb={page.crumb}
      settingsPages={SETTINGS_PAGES.map(({ id, label, href }) => ({
        icon: id,
        label,
        href,
        active: id === settingsPage?.id,
      }))}
      userMenu={
        reader && (
          <ShellUserMenu
            key={reader.sessionScope}
            login={reader.login}
            onHelp={help?.open}
            signOut={signOut}
          />
        )
      }
      myWorkCount={count && count.scope === reader?.sessionScope ? count.value : null}
      actions={<span ref={setActions} className="contents" />}
    >
      <Outlet context={slots} />
    </ShellLayout>
  );
}

/** The shell's slots for the page shown in it. */
export const useShellSlots = () => useOutletContext<ShellSlots>();

/** Top-bar actions of the page, rendered into the shell's bar. */
export function ShellActions({ children }: { children: ReactNode }) {
  const { actions } = useShellSlots();
  return actions ? createPortal(children, actions) : null;
}

/**
 * `/`: My work, with fallbacks for old PR deep links and OAuth errors.
 */
export function StartRoute() {
  const { search } = useLocation();
  const query = new URLSearchParams(search);
  if (query.has("pr")) return <Navigate to={{ pathname: "/review", search }} replace />;
  if (query.has("login_error")) return <Navigate to={{ pathname: PRS_PATH, search }} replace />;
  return <DashboardScreen />;
}
