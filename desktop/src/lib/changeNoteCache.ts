// Shared per-(repo, commit) cache for deterministic change-note reports.
//
// Several surfaces want the same `aura change-note <sha> --json` payload: the
// Changes tab's per-file `ChangeNoteCard`, the Summary tab's symbol chips
// (`useChangesetSymbols`), the Time Machine, a commit's meaning strip and a
// pull request's story. Routing them through one cache means a given commit is
// shelled to the engine at most once, no matter how many files or tabs read it.
//
// A change note can be a whole-repo graph walk, and the Changes and Time
// Machine views ask for one per commit all at once. Started side by side, a
// long history meant that many walks at the same moment, which is how the app
// slowed a whole Mac down. So this cache also paces them:
//
// * One runs at a time. The rest wait here, where waiting costs nothing.
// * The newest ask goes next: what you just opened answers before a backlog
//   from the screen you were on.
// * Leaving a screen lets go of its asks (pass an AbortSignal). An ask nobody
//   holds any more leaves the queue, or, if already running, is stopped in
//   the backend (`aura_change_note_cancel`).

import { api } from "./api";
import type { ChangeNoteReport } from "./api";

/** How many change notes may run in the backend at once. The backend allows
 *  one heavy helper at a time anyway; holding the rest here means none of them
 *  spends its time limit waiting there. */
const MAX_RUNNING = 1;

type Backend = {
  fetch: (repoRoot: string, commit: string) => Promise<ChangeNoteReport>;
  cancel: (repoRoot: string, commit: string) => Promise<unknown>;
};

type Slot = {
  key: string;
  repoRoot: string;
  commit: string;
  /** Asks still waiting on this report. One without a signal never lets go. */
  holders: number;
  started: boolean;
  settled: boolean;
  promise: Promise<ChangeNoteReport>;
  resolve: (r: ChangeNoteReport) => void;
  reject: (e: unknown) => void;
};

function abortError(): Error {
  const e = new Error("The screen that asked for this closed.");
  e.name = "AbortError";
  return e;
}

/** A change-note cache over `backend`. The app uses the one below; tests make
 *  their own with a fake backend. */
export function createChangeNoteCache(backend: Backend) {
  const slots = new Map<string, Slot>();
  const waiting: Slot[] = [];
  let running = 0;

  function pump() {
    while (running < MAX_RUNNING && waiting.length > 0) {
      const slot = waiting.pop()!;
      if (slot.holders <= 0 || slot.settled) continue;
      start(slot);
    }
  }

  function start(slot: Slot) {
    slot.started = true;
    running += 1;
    backend
      .fetch(slot.repoRoot, slot.commit)
      .then(
        (report) => {
          slot.settled = true;
          slot.resolve(report);
        },
        (err) => {
          slot.settled = true;
          // Failures are not kept: the next ask retries.
          if (slots.get(slot.key) === slot) slots.delete(slot.key);
          slot.reject(err);
        },
      )
      .finally(() => {
        running -= 1;
        pump();
      });
  }

  function release(slot: Slot) {
    slot.holders -= 1;
    if (slot.holders > 0 || slot.settled) return;
    if (slots.get(slot.key) === slot) slots.delete(slot.key);
    if (slot.started) {
      void backend.cancel(slot.repoRoot, slot.commit).catch(() => {});
    } else {
      const at = waiting.indexOf(slot);
      if (at >= 0) waiting.splice(at, 1);
    }
    slot.settled = true;
    slot.reject(abortError());
  }

  /** Fetch (or reuse) the full change-note report for a commit, or for a
   *  `base...head` range. Pass the effect's AbortSignal so leaving the screen
   *  lets go of the ask. Rejections are evicted so the next caller retries
   *  instead of inheriting a dead promise. */
  function fetchReport(
    repoRoot: string,
    commit: string,
    signal?: AbortSignal,
  ): Promise<ChangeNoteReport> {
    if (signal?.aborted) return Promise.reject(abortError());
    const key = `${repoRoot}@${commit}`;
    let slot = slots.get(key);
    if (!slot) {
      let resolve!: (r: ChangeNoteReport) => void;
      let reject!: (e: unknown) => void;
      const promise = new Promise<ChangeNoteReport>((res, rej) => {
        resolve = res;
        reject = rej;
      });
      // Every caller attaches its own handler; this only keeps an ask that
      // was let go of from surfacing as an unhandled rejection.
      promise.catch(() => {});
      slot = { key, repoRoot, commit, holders: 0, started: false, settled: false, promise, resolve, reject };
      slots.set(key, slot);
      waiting.push(slot);
    } else if (!slot.started && !slot.settled) {
      // Asked again while waiting: it is the newest ask now, so it goes next.
      const at = waiting.indexOf(slot);
      if (at >= 0) waiting.splice(at, 1);
      waiting.push(slot);
    }
    slot.holders += 1;
    if (signal) {
      const held = slot;
      signal.addEventListener("abort", () => release(held), { once: true });
    }
    pump();
    return slot.promise;
  }

  return { fetchReport };
}

const appCache = createChangeNoteCache({
  fetch: (repoRoot, commit) => api.auraChangeNote(repoRoot, commit),
  cancel: (repoRoot, commit) => api.auraChangeNoteCancel(repoRoot, commit),
});

export const fetchChangeNoteReport = appCache.fetchReport;

/** The resolved range spec for a pull request, or null when this machine can't
 *  see both ends of it. Cached per (repo, base, head) — including the misses,
 *  so a PR whose branches aren't fetched doesn't re-probe git on every render. */
const rangeCache = new Map<string, Promise<string | null>>();

/** The `base...head` spec this repo can resolve for a pull request, so the PR
 *  can be read as ONE change instead of a pile of commits. Null when neither
 *  end is on this machine — a fork PR that was never fetched simply isn't
 *  describable from here, and the caller shows the diff without a story rather
 *  than one built from a range that doesn't exist.
 *
 *  The spelling hunt happens in the backend on rev-parse alone, which matters:
 *  a change-note is a full AST diff plus a call-graph walk, so guessing by
 *  running one per candidate would cost minutes to learn what git answers in
 *  milliseconds. Cached per (repo, base, head) — misses included, so a PR
 *  that can't be resolved doesn't re-probe on every render. */
export function resolvePrRange(
  repoRoot: string,
  baseRef: string,
  headRef: string,
): Promise<string | null> {
  const key = `${repoRoot}@${baseRef}...${headRef}`;
  let p = rangeCache.get(key);
  if (!p) {
    p = api.resolvePrRange(repoRoot, baseRef, headRef).catch(() => null);
    rangeCache.set(key, p);
  }
  return p;
}
