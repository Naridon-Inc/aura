import { describe, expect, test } from "bun:test";

import type { ChangeNoteReport } from "./api";
import { createChangeNoteCache } from "./changeNoteCache";

/** A backend whose change notes finish only when the test says so. */
function fakeBackend() {
  const started: string[] = [];
  const cancelled: string[] = [];
  const finish = new Map<string, (r: ChangeNoteReport) => void>();
  const fail = new Map<string, (e: unknown) => void>();
  return {
    started,
    cancelled,
    done(commit: string) {
      finish.get(commit)?.({ files: [], commit_message: commit } as unknown as ChangeNoteReport);
    },
    backend: {
      fetch: (_root: string, commit: string) =>
        new Promise<ChangeNoteReport>((resolve, reject) => {
          started.push(commit);
          finish.set(commit, resolve);
          fail.set(commit, reject);
        }),
      cancel: async (_root: string, commit: string) => {
        cancelled.push(commit);
        fail.get(commit)?.(new Error("Stopped."));
        return true;
      },
    },
  };
}

const tick = () => new Promise((r) => setTimeout(r, 0));

describe("change-note cache", () => {
  test("runs one at a time, newest ask first", async () => {
    const f = fakeBackend();
    const cache = createChangeNoteCache(f.backend);
    void cache.fetchReport("/r", "a");
    void cache.fetchReport("/r", "b");
    void cache.fetchReport("/r", "c");
    expect(f.started).toEqual(["a"]);
    f.done("a");
    await tick();
    expect(f.started).toEqual(["a", "c"]);
    f.done("c");
    await tick();
    expect(f.started).toEqual(["a", "c", "b"]);
  });

  test("the same commit asked twice runs once", async () => {
    const f = fakeBackend();
    const cache = createChangeNoteCache(f.backend);
    const one = cache.fetchReport("/r", "a");
    const two = cache.fetchReport("/r", "a");
    expect(one).toBe(two);
    f.done("a");
    await one;
    await cache.fetchReport("/r", "a");
    expect(f.started).toEqual(["a"]);
  });

  test("leaving a screen drops what it was still waiting for", async () => {
    const f = fakeBackend();
    const cache = createChangeNoteCache(f.backend);
    void cache.fetchReport("/r", "a");
    const leave = new AbortController();
    const waiting = cache.fetchReport("/r", "b", leave.signal);
    leave.abort();
    await expect(waiting).rejects.toThrow();
    f.done("a");
    await tick();
    expect(f.started).toEqual(["a"]);
    expect(f.cancelled).toEqual([]);
  });

  test("leaving a screen stops a running change note nobody else wants", async () => {
    const f = fakeBackend();
    const cache = createChangeNoteCache(f.backend);
    const leave = new AbortController();
    const running = cache.fetchReport("/r", "a", leave.signal);
    leave.abort();
    await expect(running).rejects.toThrow();
    expect(f.cancelled).toEqual(["a"]);
    // The next screen to ask starts it fresh instead of inheriting the stop.
    void cache.fetchReport("/r", "a");
    await tick();
    expect(f.started).toEqual(["a", "a"]);
  });

  test("a change note another screen still wants keeps running", async () => {
    const f = fakeBackend();
    const cache = createChangeNoteCache(f.backend);
    const leave = new AbortController();
    void cache.fetchReport("/r", "a", leave.signal);
    const kept = cache.fetchReport("/r", "a");
    leave.abort();
    expect(f.cancelled).toEqual([]);
    f.done("a");
    await expect(kept).resolves.toBeTruthy();
  });

  test("a failed change note is asked again next time", async () => {
    const f = fakeBackend();
    const cache = createChangeNoteCache({
      ...f.backend,
      fetch: (root, commit) => {
        f.started.push(commit);
        return Promise.reject(new Error("Aura stopped this after 90 seconds."));
      },
    });
    await expect(cache.fetchReport("/r", "a")).rejects.toThrow("90 seconds");
    await expect(cache.fetchReport("/r", "a")).rejects.toThrow();
    expect(f.started).toEqual(["a", "a"]);
  });
});
