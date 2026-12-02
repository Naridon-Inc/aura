import { describe, expect, test } from "bun:test";
import {
  BACKGROUND_FLOOR_MS,
  periodFor,
  pollWhileShown,
  type ActivitySource,
  type AppActivity,
} from "./appActivity";

function fakeSource(start: AppActivity) {
  let now = start;
  const listeners = new Set<(a: AppActivity) => void>();
  const source: ActivitySource = {
    now: () => now,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
  const set = (next: AppActivity) => {
    now = next;
    for (const l of [...listeners]) l(next);
  };
  return { source, set, listeners };
}

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

describe("periodFor", () => {
  test("runs at its own pace while in use", () => {
    expect(periodFor("active", 4_000)).toBe(4_000);
  });

  test("slows to a fifth in the background, never faster than the floor", () => {
    expect(periodFor("background", 4_000)).toBe(BACKGROUND_FLOOR_MS);
    expect(periodFor("background", 30_000)).toBe(150_000);
  });

  test("keeps its pace in the background when asked to", () => {
    expect(periodFor("background", 400, "same")).toBe(400);
  });

  test("never runs while hidden", () => {
    expect(periodFor("hidden", 4_000)).toBeNull();
    expect(periodFor("hidden", 400, "same")).toBeNull();
  });
});

describe("pollWhileShown", () => {
  test("ticks while active and stops when stopped", async () => {
    const { source } = fakeSource("active");
    let ticks = 0;
    const stop = pollWhileShown(() => ticks++, 10, { source });
    await wait(55);
    stop();
    const seen = ticks;
    expect(seen).toBeGreaterThanOrEqual(3);
    await wait(30);
    expect(ticks).toBe(seen);
  });

  test("does not tick while hidden, and catches up at once on return", async () => {
    const { source, set } = fakeSource("hidden");
    let ticks = 0;
    const stop = pollWhileShown(() => ticks++, 20, { source });
    await wait(60);
    expect(ticks).toBe(0);
    set("active");
    await wait(5);
    expect(ticks).toBe(1);
    stop();
  });

  test("the background pace holds a short poll back", async () => {
    const { source, set } = fakeSource("active");
    let ticks = 0;
    const stop = pollWhileShown(() => ticks++, 10, { source, immediate: true });
    await wait(5);
    expect(ticks).toBe(1);
    set("background");
    await wait(50);
    expect(ticks).toBe(1);
    set("active");
    await wait(5);
    expect(ticks).toBe(2);
    stop();
  });

  test("stopping lets go of the activity source", () => {
    const { source, listeners } = fakeSource("active");
    const stop = pollWhileShown(() => {}, 10, { source });
    expect(listeners.size).toBe(1);
    stop();
    expect(listeners.size).toBe(0);
  });

  test("a tick that throws does not end the poll", async () => {
    const { source } = fakeSource("active");
    let ticks = 0;
    const stop = pollWhileShown(
      () => {
        ticks++;
        throw new Error("read failed");
      },
      10,
      { source },
    );
    const quiet = console.error;
    console.error = () => {};
    await wait(45);
    console.error = quiet;
    stop();
    expect(ticks).toBeGreaterThanOrEqual(2);
  });
});
