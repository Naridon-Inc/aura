// Whether the person is using this window, and polls that follow it.
//
// Three states. "active": the window is shown and is the one in use.
// "background": shown, but another app or window is in front. "hidden": closed
// to the menu bar, minimised, or covered — WebKit reports all three as a
// hidden document.
//
// A poll that keeps its pace while nobody is looking is most of what an idle
// app costs: every tick wakes the page, crosses into Rust, and often starts a
// `git` or `gh` process. So a poll here runs at its own pace while active, at
// a fifth of it (never more often than every 30 s) in the background, and not
// at all while hidden. Coming back to the window runs any poll that fell due
// in the meantime at once, so nothing reads stale on return.

import { useEffect, useRef, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";

export type AppActivity = "active" | "background" | "hidden";

/** How much slower a poll runs while the window is shown but not in use. */
export const BACKGROUND_FACTOR = 5;
/** The fastest a slowed poll runs. */
export const BACKGROUND_FLOOR_MS = 30_000;

export type PollOptions = {
  /** "slow" (the default) slows the poll in the background; "same" keeps its
   *  pace — for work that follows layout the person can still see. */
  background?: "slow" | "same";
  /** Run the first tick at once rather than one period from now. */
  immediate?: boolean;
  /** Where the activity comes from; the window's own by default. */
  source?: ActivitySource;
};

export type ActivitySource = {
  now(): AppActivity;
  subscribe(listener: (activity: AppActivity) => void): () => void;
};

/** How long a poll waits between ticks in this state; null for not at all. */
export function periodFor(
  activity: AppActivity,
  activeMs: number,
  background: "slow" | "same" = "slow",
): number | null {
  if (activity === "hidden") return null;
  if (activity === "background" && background === "slow") {
    return Math.max(activeMs * BACKGROUND_FACTOR, BACKGROUND_FLOOR_MS);
  }
  return activeMs;
}

// ─── The window's own activity ───────────────────────────────────────────

// The window's focus, not the page's. Clicking into a native terminal moves
// keyboard focus out of the webview — the page sees a blur — while the window
// is very much still in use, so DOM focus would slow every poll exactly when
// the person is busiest. Assumed in use until the window says otherwise.
let windowFocused = true;
let wired = false;
const listeners = new Set<(activity: AppActivity) => void>();
let last: AppActivity = "active";

function documentHidden(): boolean {
  return typeof document !== "undefined" && document.visibilityState === "hidden";
}

function currentActivity(): AppActivity {
  if (documentHidden()) return "hidden";
  return windowFocused ? "active" : "background";
}

function announce(): void {
  const now = currentActivity();
  if (now === last) return;
  last = now;
  for (const listener of [...listeners]) listener(now);
}

function wire(): void {
  if (wired || typeof window === "undefined" || typeof document === "undefined") return;
  wired = true;
  last = currentActivity();
  document.addEventListener("visibilitychange", announce);
  try {
    const win = getCurrentWindow();
    win
      .isFocused()
      .then((focused) => {
        windowFocused = focused;
        announce();
      })
      .catch(() => {});
    win
      .onFocusChanged(({ payload }) => {
        windowFocused = payload;
        announce();
      })
      .catch(() => {});
  } catch {
    // Not inside the app (a test, a plain browser): visibility alone decides.
  }
}

/** The window's activity, as polls see it. */
export const windowActivity: ActivitySource = {
  now() {
    wire();
    return currentActivity();
  },
  subscribe(listener) {
    wire();
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  },
};

// ─── Polls ───────────────────────────────────────────────────────────────

/**
 * Run `tick` every `activeMs` while the window is in use, slower in the
 * background, never while hidden. Returns the stop function.
 *
 * Each wait is measured from the last tick, so a change of state does not
 * restart the clock: going from background to active runs a tick that is
 * already due at the faster pace straight away, and one that is not yet due
 * when it falls due.
 */
export function pollWhileShown(
  tick: () => void,
  activeMs: number,
  options: PollOptions = {},
): () => void {
  const source = options.source ?? windowActivity;
  const background = options.background ?? "slow";
  let lastRun = options.immediate ? 0 : Date.now();
  let timer: ReturnType<typeof setTimeout> | null = null;
  let stopped = false;

  const arm = (): void => {
    if (timer !== null) clearTimeout(timer);
    timer = null;
    if (stopped) return;
    const period = periodFor(source.now(), activeMs, background);
    if (period === null) return;
    timer = setTimeout(run, Math.max(0, lastRun + period - Date.now()));
  };

  const run = (): void => {
    timer = null;
    lastRun = Date.now();
    try {
      tick();
    } catch (e) {
      // One failed read must not end the poll.
      console.error("poll tick failed", e);
    }
    arm();
  };

  const unsubscribe = source.subscribe(arm);
  arm();
  return () => {
    stopped = true;
    unsubscribe();
    if (timer !== null) clearTimeout(timer);
    timer = null;
  };
}

/** `pollWhileShown` for a component: always calls the latest `tick`, and a
 *  null period stops polling. */
export function usePollWhileShown(
  tick: () => void,
  activeMs: number | null,
  options: Omit<PollOptions, "source"> = {},
): void {
  const latest = useRef(tick);
  latest.current = tick;
  const { background = "slow", immediate = false } = options;
  useEffect(() => {
    if (activeMs === null) return;
    return pollWhileShown(() => latest.current(), activeMs, { background, immediate });
  }, [activeMs, background, immediate]);
}

/** The window's activity, re-rendering when it changes. */
export function useAppActivity(): AppActivity {
  const [activity, setActivity] = useState<AppActivity>(() => windowActivity.now());
  useEffect(() => {
    setActivity(windowActivity.now());
    return windowActivity.subscribe(setActivity);
  }, []);
  return activity;
}
