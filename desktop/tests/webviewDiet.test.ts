// The web view stops doing work nobody asked for.
//
// Each block pins one way the app used to spend memory or wake the machine
// while it sat there: a poll that re-rendered for an answer it already had, a
// map that kept a closed chat's bookkeeping forever, a set of ids that only
// grew, a store hook that handed out a new object on every render.

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { api, type ManagerSession } from "../src/lib/api";
import {
  getManagerSession,
  managerStoreSizes,
  pollManagerSession,
  snapshotPrint,
  watchManagerSession,
} from "../src/lib/managerStore";
import { editorView, setSidebarTab } from "../src/lib/editorStore";
import { rosterKey } from "../src/lib/hudPublisher";
import { noteSeen, SEEN_CAP } from "../src/lib/seenIds";
import { sameDiffStats, sameFlat } from "../src/lib/pollUnchanged";
import { readSrc } from "./support/code";
import { installFakeTauri, type FakeTauri } from "./support/fakeTauri";

const flush = () => new Promise((r) => setTimeout(r, 5));

function session(id: string, status: string, turns = 1): ManagerSession {
  return {
    id,
    objective: "",
    status,
    projects: [],
    tasks: [],
    ribbon: [],
    chat: Array.from({ length: turns }, (_, i) => ({ role: "user", text: `turn ${i}` })),
  } as unknown as ManagerSession;
}

describe("chat store: the watchdog only says something when something changed", () => {
  let fake: FakeTauri;
  const answers = new Map<string, ManagerSession>();
  const stops: Array<() => void> = [];

  // Other files `mock.module` the api with only the calls they need, and that
  // mock outlives them. Pin the one call this store makes to an answer of our
  // own on whichever api object it holds, and put it back after.
  const apiCalls = api as unknown as Record<string, unknown>;
  const hadStatus = Object.prototype.hasOwnProperty.call(apiCalls, "managerStatus");
  const ownStatus = apiCalls.managerStatus;

  beforeAll(() => {
    fake = installFakeTauri();
    apiCalls.managerStatus = async (sid: string) => {
      const snap = answers.get(sid);
      if (!snap) throw new Error("no such session");
      return structuredClone(snap);
    };
  });
  afterAll(async () => {
    for (const stop of stops) stop();
    await flush();
    if (hadStatus) apiCalls.managerStatus = ownStatus;
    else delete apiCalls.managerStatus;
    fake.uninstall();
  });

  test("an unchanged snapshot reaches nobody; a changed one does", async () => {
    answers.set("diet-a", session("diet-a", "running"));
    let heard = 0;
    const stop = watchManagerSession("diet-a", () => {
      heard += 1;
    });
    stops.push(stop);
    await flush();
    expect(heard).toBe(1);

    // The same answer three times: not one notify.
    for (let i = 0; i < 3; i++) await pollManagerSession("diet-a");
    expect(heard).toBe(1);

    // A new turn: exactly one.
    answers.set("diet-a", session("diet-a", "running", 2));
    await pollManagerSession("diet-a");
    expect(heard).toBe(2);
    expect(getManagerSession("diet-a")?.chat?.length).toBe(2);
  });

  test("a running chat is watched; a finished one is not", async () => {
    const before = managerStoreSizes().watchdogs;
    answers.set("diet-done", session("diet-done", "completed"));
    const stop = watchManagerSession("diet-done", () => {});
    await flush();
    // diet-a (running) still has its one; the finished chat added none.
    expect(managerStoreSizes().watchdogs).toBe(before);
    stop();
    await flush();
  });

  test("an event re-arms rather than stacking a second timer", async () => {
    const before = managerStoreSizes().watchdogs;
    fake.emit("manager:diet-a", session("diet-a", "running", 3));
    fake.emit("manager:diet-a", session("diet-a", "running", 4));
    expect(managerStoreSizes().watchdogs).toBe(before);
    expect(getManagerSession("diet-a")?.chat?.length).toBe(4);
  });

  test("closing a chat lets go of its bookkeeping and its listeners", async () => {
    answers.set("diet-b", session("diet-b", "running"));
    const before = managerStoreSizes();
    const stop = watchManagerSession("diet-b", () => {});
    await flush();
    const open = managerStoreSizes();
    expect(open.lastSeen).toBe(before.lastSeen + 1);
    expect(open.fetched).toBe(before.fetched + 1);
    expect(open.watchdogs).toBe(before.watchdogs + 1);
    expect(fake.listening("manager:diet-b")).toBe(1);

    stop();
    await flush();
    const after = managerStoreSizes();
    expect(after.lastSeen).toBe(before.lastSeen);
    expect(after.fetched).toBe(before.fetched);
    expect(after.quietPolls).toBe(before.quietPolls);
    expect(after.watchdogs).toBe(before.watchdogs);
    expect(after.unlistens).toBe(before.unlistens);
    expect(after.listeners).toBe(before.listeners);
    expect(fake.listening("manager:diet-b")).toBe(0);
    expect(fake.listening("manager-persist-error:diet-b")).toBe(0);
  });

  test("only the last few closed chats keep a snapshot", async () => {
    const ids = Array.from({ length: 20 }, (_, i) => `diet-many-${i}`);
    for (const id of ids) {
      answers.set(id, session(id, "running"));
      const stop = watchManagerSession(id, () => {});
      await flush();
      stop();
    }
    await flush();
    const kept = ids.filter((id) => getManagerSession(id) !== null);
    expect(kept.length).toBeLessThanOrEqual(8);
    // The newest are the ones kept: they repaint at once on reopen.
    expect(kept).toEqual(ids.slice(ids.length - kept.length));
  });
});

describe("snapshotPrint", () => {
  test("same text, same print; any change, a different one; short either way", () => {
    const big = JSON.stringify(session("x", "running", 500));
    expect(snapshotPrint(big)).toBe(snapshotPrint(`${big}`));
    expect(snapshotPrint(big)).not.toBe(snapshotPrint(big.replace("turn 250", "turn 25O")));
    expect(snapshotPrint(big).length).toBeLessThan(40);
  });
});

describe("editor store: one object per change", () => {
  test("reads with nothing in between return the same object", () => {
    expect(editorView()).toBe(editorView());
  });

  test("a change hands out a new object carrying it", () => {
    const before = editorView();
    const next = before.sidebarTab === "code" ? "sessions" : "code";
    setSidebarTab(next);
    const after = editorView();
    expect(after).not.toBe(before);
    expect(after.sidebarTab).toBe(next);
    expect(editorView()).toBe(after);
    // The mutators stay the module's own functions, so effects keyed on one
    // register once.
    expect(after.markAgentAttention).toBe(before.markAgentAttention);
  });

  test("App keys the bell listener on the mutator, not the whole store", async () => {
    const app = await readSrc("App.tsx");
    const at = app.indexOf('"agent-attention"');
    expect(at).toBeGreaterThan(0);
    const tail = app.slice(at, at + 900);
    expect(tail).toContain("}, [editor.markAgentAttention]);");
  });
});

describe("HUD roster key", () => {
  test("two rosters that read the same share a key; any field change breaks it", () => {
    const a = [{ key: "s1", label: "Claude", agentId: "claude", status: "working" as const }];
    const b = a.map((r) => ({ ...r }));
    expect(rosterKey(a)).toBe(rosterKey(b));
    expect(rosterKey(a)).not.toBe(rosterKey([{ ...a[0], status: "idle" as const }]));
    expect(rosterKey(a)).not.toBe(rosterKey([...a, { ...a[0], key: "s2" }]));
  });
});

describe("ids already told about", () => {
  test("hold at most the cap, dropping the oldest", () => {
    const seen = new Set<string>();
    noteSeen(seen, Array.from({ length: SEEN_CAP + 100 }, (_, i) => `p${i}`));
    expect(seen.size).toBe(SEEN_CAP);
    expect(seen.has("p0")).toBe(false);
    expect(seen.has("p99")).toBe(false);
    expect(seen.has("p100")).toBe(true);
    expect(seen.has(`p${SEEN_CAP + 99}`)).toBe(true);
  });

  test("an id still listed is never dropped for being old", () => {
    const seen = new Set<string>();
    noteSeen(seen, ["still-there"], 3);
    for (let i = 0; i < 10; i++) noteSeen(seen, ["still-there", `new${i}`], 3);
    expect(seen.has("still-there")).toBe(true);
    expect(seen.size).toBe(3);
  });

  test("both cloud polls use it", async () => {
    for (const f of ["components/cloudplace/cloudPokes.ts", "components/cloudplace/cloudTeamStore.ts"]) {
      const src = await readSrc(f);
      expect(src).toContain("noteSeen(");
      expect(src).not.toMatch(/\b(seen|announced)\.add\(/);
    }
  });
});

describe("polls keep the answer on screen when it says the same", () => {
  test("diff stats compare by value", () => {
    const a = { changed_files: 2, added: 10, removed: 3 };
    expect(sameDiffStats(a, { ...a })).toBe(true);
    expect(sameDiffStats(a, { ...a, added: 11 })).toBe(false);
    expect(sameDiffStats(null, a)).toBe(false);
    expect(sameDiffStats(null, null)).toBe(true);
  });

  test("a flat read compares by value", () => {
    const ready = { status: "ready", ahead: 1, behind: 0, hasUpstream: true };
    expect(sameFlat(ready, { ...ready })).toBe(true);
    expect(sameFlat(ready, { ...ready, behind: 1 })).toBe(false);
    expect(sameFlat<Record<string, unknown>>({ status: "loading" }, ready)).toBe(false);
  });

  test("the footer and the branch header use them, and the footer reads only what it shows", async () => {
    const app = await readSrc("App.tsx");
    expect(app).toContain("setDiffStats((prev) => (sameDiffStats(prev, stats) ? prev : stats))");
    expect(app).not.toContain("setUsage(");
    expect(app).not.toContain("setIntentsToday(");
    const header = await readSrc("components/git/RepoHeaderControls.tsx");
    expect(header).toContain("sameFlat(prev, next) ? prev : next");
    expect(header).not.toMatch(/\bsetRead\(\{/);
  });
});

describe("agent terminal scrollback", () => {
  test("follows the Settings value instead of a fixed 50,000 lines", async () => {
    const src = await readSrc("components/agent/AgentXtermCanvas.tsx");
    expect(src).toContain("scrollback: tprefs.scrollback");
    expect(src).not.toContain("scrollback: 50000");
  });
});
