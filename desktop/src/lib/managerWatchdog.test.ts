import { describe, expect, test } from "bun:test";
import { watchdogWait } from "./managerStore";

describe("watchdogWait", () => {
  test("asks every 2s while answers keep changing", () => {
    expect(watchdogWait(0)).toBe(2000);
  });

  test("doubles with each unchanged answer, up to 30s", () => {
    expect(watchdogWait(1)).toBe(4000);
    expect(watchdogWait(3)).toBe(16000);
    expect(watchdogWait(4)).toBe(30000);
    expect(watchdogWait(40)).toBe(30000);
  });
});
