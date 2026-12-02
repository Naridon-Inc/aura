import { describe, expect, it } from "bun:test";

import { cardFacts } from "./cardFacts";

const facet = { body: "It wants to run a command." };

describe("cardFacts", () => {
  it("names the project a manager chat is asking from", () => {
    expect(cardFacts({ cwd: "/work/billing" }, facet, null, null).subject).toBe("billing");
  });

  it("prefers the agent tab's own project", () => {
    expect(cardFacts({ cwd: "/work/billing/api" }, facet, "Claude", "/work/billing").subject).toBe(
      "Claude · billing",
    );
  });

  it("says nothing about who is asking when it doesn't know", () => {
    expect(cardFacts({}, facet, null, null).subject).toBeNull();
  });

  it("shows Aura's reason, and doesn't offer to remember past it", () => {
    const facts = cardFacts({ reason: "This deletes a migration." }, facet, null, null);
    expect(facts.body).toBe("This deletes a migration.");
    expect(facts.canRemember).toBe(false);
  });

  it("keeps the tool's own rule on remembering", () => {
    expect(cardFacts({}, facet, null, null).canRemember).toBe(true);
    expect(cardFacts({}, { ...facet, alwaysAllowable: false }, null, null).canRemember).toBe(false);
  });
});
