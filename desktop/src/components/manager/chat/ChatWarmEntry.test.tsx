import { describe, expect, test } from "bun:test";
import { samePlace, type WarmState } from "../../../lib/workspaceWarm";
import { warmEntryFor } from "./ChatWarmEntry";

const state = (over: Partial<WarmState>): WarmState => ({
  worktreePath: "/w",
  phase: "done",
  line: null,
  copied: false,
  ...over,
});

describe("warmEntryFor", () => {
  test("says nothing for a copy the app didn't warm", () => {
    expect(warmEntryFor(null)).toBeNull();
  });

  test("says the build is on its way while it copies", () => {
    const entry = warmEntryFor(state({ phase: "copying" }));
    expect(entry?.detail).toBe("Copying your existing build…");
    expect(entry?.tone).toBe("active");
  });

  test("shows the one line once done", () => {
    const line = "Ready to build: copied your existing build in 2 s";
    expect(warmEntryFor(state({ line, copied: true }))?.detail).toBe(line);
    const cold = "Starting from scratch: this copy is on a different disk from the original";
    expect(warmEntryFor(state({ line: cold }))?.detail).toBe(cold);
  });

  test("says nothing when there was no build to bring", () => {
    expect(warmEntryFor(state({ line: null }))).toBeNull();
  });
});

describe("samePlace", () => {
  test("ignores a trailing slash and nothing else", () => {
    expect(samePlace("/a/b/", "/a/b")).toBe(true);
    expect(samePlace("/a/b", "/a/bc")).toBe(false);
  });
});
