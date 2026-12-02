import { describe, expect, test } from "bun:test";

import { ago, asksFirst, computerName, NAME_MAX, removable, seenLine, projectLabel } from "./teamComputers";

const NOW = Date.parse("2026-11-13T18:00:00Z");
const at = (iso: string | null, online = false, version: string | null = null) => ({
  online,
  version,
  last_heartbeat_at: iso,
});

describe("team computers", () => {
  test("a working computer says so and is never offered for removal", () => {
    const r = at("2026-11-13T17:59:40Z", true, "0.20.11");
    expect(seenLine(r, NOW)).toBe("Online · 0.20.11");
    expect(removable(r)).toBe(false);
    expect(asksFirst(r, NOW)).toBe(false);
  });

  test("a join that never came up says it never connected and goes in one click", () => {
    const r = at(null);
    expect(seenLine(r, NOW)).toBe("Never connected");
    expect(removable(r)).toBe(true);
    expect(asksFirst(r, NOW)).toBe(false);
  });

  test("one quiet for months goes in one click", () => {
    const r = at("2026-08-01T22:00:00Z");
    expect(seenLine(r, NOW)).toBe("Offline · last seen 3 months ago");
    expect(asksFirst(r, NOW)).toBe(false);
  });

  test("one quiet for hours may be rebooting, so it asks first", () => {
    const r = at("2026-11-13T15:00:00Z");
    expect(seenLine(r, NOW)).toBe("Offline · last seen 3 hours ago");
    expect(asksFirst(r, NOW)).toBe(true);
  });

  test("a time that can't be read is treated as never seen", () => {
    expect(seenLine(at("not a date"), NOW)).toBe("Never connected");
  });

  test("ago picks the largest unit that fits", () => {
    expect(ago(5_000)).toBe("just now");
    expect(ago(60_000)).toBe("1 minute ago");
    expect(ago(2 * 86_400_000)).toBe("2 days ago");
    expect(ago(400 * 86_400_000)).toBe("1 year ago");
  });
});

test("a folder-only project shows as its folder, a GitHub one as itself", () => {
  expect(projectLabel("local/mixrank-0ce67d1141e3")).toBe("mixrank");
  expect(projectLabel("local/my-app-0123456789ab")).toBe("my-app");
  expect(projectLabel("MHASK/aura-sovereign")).toBe("MHASK/aura-sovereign");
  expect(projectLabel("local/short-abc")).toBe("local/short-abc");
});

test("a computer's new name is trimmed and kept to one short line", () => {
  expect(computerName("  MixRank box ")).toBe("MixRank box");
  expect(computerName("Sam\u2019s MacBook Pro")).toBe("Sam\u2019s MacBook Pro");
  expect(computerName("   ")).toBeNull();
  expect(computerName("two\nlines")).toBeNull();
  expect(computerName("a".repeat(NAME_MAX))).toBe("a".repeat(NAME_MAX));
  expect(computerName("a".repeat(NAME_MAX + 1))).toBeNull();
  expect(computerName("\u00e9".repeat(NAME_MAX))).toBe("\u00e9".repeat(NAME_MAX));
});
