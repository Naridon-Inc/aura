// Did a poll bring back anything new?
//
// A poll that hands React a freshly built object re-renders whatever holds it
// even when every field reads the same, and a poll on a timer does that every
// tick. These say when the new answer can be dropped and the old one kept.

import type { DiffStats } from "./api";

export function sameDiffStats(a: DiffStats | null, b: DiffStats | null): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.changed_files === b.changed_files && a.added === b.added && a.removed === b.removed;
}

/** Shallow equality for flat records of plain values. */
export function sameFlat<T extends Record<string, unknown>>(a: T, b: T): boolean {
  if (a === b) return true;
  const ka = Object.keys(a);
  if (ka.length !== Object.keys(b).length) return false;
  return ka.every((k) => Object.is(a[k], b[k]));
}
