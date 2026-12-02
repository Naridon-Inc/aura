import { describe, expect, test } from "bun:test";

import type { GovernorStatus, ResourceSnapshot } from "./api";
import {
  elapsed,
  footprintName,
  governorSummary,
  jobStatus,
  usageLabel,
  usageTone,
} from "./auraUsage";

function snap(over: Partial<ResourceSnapshot> = {}): ResourceSnapshot {
  return {
    cpu_percent: 10,
    used_memory_mb: 8000,
    total_memory_mb: 16000,
    app_share_percent: 2,
    aura_memory_mb: 900,
    processes: [],
    disk_free_bytes: 0,
    disk_total_bytes: 0,
    copies_root: "",
    ...over,
  };
}

const job = { id: 1, what: "Change note", place: "aura", seconds: 34, memory_mb: 820, waiting: false };

describe("Aura usage readout", () => {
  test("the label says Aura's memory, and jobs only when there are some", () => {
    expect(usageLabel(null)).toBe("Aura");
    expect(usageLabel(snap())).toBe("Aura 900 MB");
    expect(usageLabel(snap({ helpers: [] }))).toBe("Aura 900 MB");
    expect(usageLabel(snap({ helpers: [job] }))).toBe("Aura 900 MB · 1 job");
    expect(usageLabel(snap({ helpers: [job, { ...job, id: 2 }] }))).toBe("Aura 900 MB · 2 jobs");
  });

  test("time reads the way a person says it", () => {
    expect(elapsed(4)).toBe("4 s");
    expect(elapsed(125)).toBe("2 min");
    expect(elapsed(3 * 3600 + 7 * 60)).toBe("3 h 7 min");
  });

  test("a waiting job says so instead of a time", () => {
    expect(jobStatus({ ...job, waiting: true })).toBe("Waiting its turn");
    expect(jobStatus(job)).toBe("34 s · 820 MB");
    expect(jobStatus({ ...job, memory_mb: 0 })).toBe("34 s");
  });

  test("the dot warns when Aura holds a quarter of the computer's memory", () => {
    expect(usageTone(snap())).toBe("quiet");
    expect(usageTone(snap({ helpers: [job] }))).toBe("busy");
    expect(usageTone(snap({ aura_memory_mb: 4000 }))).toBe("heavy");
  });
});

function governor(over: Partial<GovernorStatus> = {}): GovernorStatus {
  return {
    available: true,
    memory: "normal",
    cause: null,
    slowed: [],
    all_full_speed: false,
    biggest: [],
    ...over,
  };
}

const claude = { key: "s1", name: "Claude Code", place: "recipe-box" };

describe("Slowed background agents", () => {
  test("the chip says what Aura did, in place of its memory", () => {
    expect(usageLabel(snap({ governor: governor() }))).toBe("Aura 900 MB");
    const one = governor({ cause: "memory", memory: "warn", slowed: [claude] });
    expect(usageLabel(snap({ governor: one }))).toBe("Slowed 1 background agent");
    const two = governor({ cause: "memory", slowed: [claude, { ...claude, key: "s2" }] });
    expect(usageLabel(snap({ governor: two }))).toBe("Slowed 2 background agents");
  });

  test("critical memory is named even with nothing slowed", () => {
    const g = governor({ memory: "critical", cause: "memory" });
    expect(usageLabel(snap({ governor: g }))).toBe("Mac low on memory");
    // Words carry it; the dot stays as Aura's own use has it.
    expect(usageTone(snap({ governor: g }))).toBe("quiet");
    expect(usageTone(snap({ governor: governor({ cause: "memory", slowed: [claude] }) }))).toBe(
      "busy",
    );
  });

  test("the popover explains, and says nothing while the Mac is calm", () => {
    expect(governorSummary(undefined)).toBeNull();
    expect(governorSummary(governor())).toBeNull();
    expect(governorSummary(governor({ all_full_speed: true }))).toStartWith(
      "Background agents will run at full speed",
    );
    expect(governorSummary(governor({ available: false, cause: "memory" }))).toBeNull();
    expect(governorSummary(governor({ cause: "processor", slowed: [claude] }))).toStartWith(
      "Slowed 1 background agent to keep your Mac responsive.",
    );
    expect(governorSummary(governor({ cause: "memory", all_full_speed: true }))).toBe(
      "Your Mac is low on memory. Background agents are running at full speed, as you asked.",
    );
    expect(governorSummary(governor({ cause: "processor" }))).toStartWith(
      "Your Mac's processor has been fully busy.",
    );
  });

  test("agents are counted in the biggest list; app helpers are not", () => {
    expect(footprintName({ name: "Claude Code", count: 12, memory_mb: 6000, agent: true })).toBe(
      "Claude Code ×12",
    );
    expect(footprintName({ name: "Claude Code", count: 1, memory_mb: 600, agent: true })).toBe(
      "Claude Code",
    );
    expect(footprintName({ name: "Google Chrome", count: 40, memory_mb: 15000, agent: false })).toBe(
      "Google Chrome",
    );
  });
});
