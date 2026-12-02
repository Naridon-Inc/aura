import { describe, expect, it } from "bun:test";

import { createStopGate } from "./stopGate";

describe("stopGate", () => {
  it("leaves an ordinary turn end alone", () => {
    expect(createStopGate().done()).toBe("finished");
  });

  it("holds a natural end until Stop has finished, so a redirect isn't stopped with it", () => {
    const gate = createStopGate();
    expect(gate.begin()).toBe(true);
    expect(gate.done()).toBe("wait");
    gate.stopped();
    expect(gate.done()).toBe("stopped");
  });

  it("asks the backend once however often Stop is pressed", () => {
    const gate = createStopGate();
    expect(gate.begin()).toBe(true);
    expect(gate.begin()).toBe(false);
  });

  it("knows a cancel that didn't start in this view", () => {
    const gate = createStopGate();
    gate.stopped();
    expect(gate.done()).toBe("stopped");
  });

  it("lets the next turn finish normally", () => {
    const gate = createStopGate();
    gate.begin();
    gate.stopped();
    gate.done();
    expect(gate.done()).toBe("finished");
    expect(gate.begin()).toBe(true);
  });

  it("is usable again after a Stop that failed", () => {
    const gate = createStopGate();
    gate.begin();
    gate.reset();
    expect(gate.done()).toBe("finished");
  });
});
