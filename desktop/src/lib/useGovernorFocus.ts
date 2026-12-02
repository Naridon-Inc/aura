// Tells the Mac governor which workspaces this window shows.
//
// When the Mac is strained, Aura slows the agents it started in workspaces
// nobody is looking at (`mac_governor` in the backend). The agents in the
// workspace a window has open, and in the tab it has in front, are never
// slowed — and any that were come back the moment that workspace is opened,
// which is why this is said on every change rather than polled.

import { useEffect } from "react";

import { api } from "./api";

/** The distinct, non-empty roots, in order. */
export function focusRoots(roots: ReadonlyArray<string | null | undefined>): string[] {
  const out: string[] = [];
  for (const root of roots) {
    const r = root?.trim();
    if (r && !out.includes(r)) out.push(r);
  }
  return out;
}

/** Report `roots` as what this window shows, whenever they change. */
export function useGovernorFocus(roots: ReadonlyArray<string | null | undefined>): void {
  const key = focusRoots(roots).join("\n");
  useEffect(() => {
    const shown = key ? key.split("\n") : [];
    api.governorSetFocus(shown).catch(() => {
      // An older backend has no governor; nothing is slowed there.
    });
  }, [key]);
}
