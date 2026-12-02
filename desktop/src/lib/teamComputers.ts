// The computers on your organization's board, as a list a person can tidy.
//
// A board collects dead rows: a join that never finished, a box that was
// rebuilt and joined again under the same name, a laptop test from months ago.
// Each one is a row nobody can use, and five rows called "aura-runner" make
// the one that works hard to find. This decides what each row says and which
// may be taken off.
//
// A computer that is online is never offered for removal here: it is working,
// and the way to take a working one off is `aura leave` on it, which also stops
// its service. One that went quiet in the last week asks once before it goes,
// since it may just be rebooting and a removed computer has to join again.

import type { CloudRunner } from "./api";

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** Quiet for less than this, a computer may only be restarting. */
export const RECENT = 7 * DAY;

function plural(n: number, unit: string): string {
  return `${n} ${unit}${n === 1 ? "" : "s"} ago`;
}

/** How long ago, in the largest unit that fits. */
export function ago(ms: number): string {
  if (ms < MINUTE) return "just now";
  if (ms < HOUR) return plural(Math.floor(ms / MINUTE), "minute");
  if (ms < DAY) return plural(Math.floor(ms / HOUR), "hour");
  if (ms < 30 * DAY) return plural(Math.floor(ms / DAY), "day");
  if (ms < 365 * DAY) return plural(Math.floor(ms / (30 * DAY)), "month");
  return plural(Math.floor(ms / (365 * DAY)), "year");
}

function seenAt(r: Pick<CloudRunner, "last_heartbeat_at">): number | null {
  const t = r.last_heartbeat_at ? Date.parse(r.last_heartbeat_at) : NaN;
  return Number.isFinite(t) ? t : null;
}

/** The one line under a computer's name. */
export function seenLine(r: Pick<CloudRunner, "online" | "version" | "last_heartbeat_at">, now: number): string {
  if (r.online) return r.version ? `Online · ${r.version}` : "Online";
  const t = seenAt(r);
  if (t === null) return "Never connected";
  return `Offline · last seen ${ago(Math.max(0, now - t))}`;
}

/** Whether the row may be taken off from this list. */
export function removable(r: Pick<CloudRunner, "online">): boolean {
  return !r.online;
}

/** Whether removing it asks once first: it was alive within the last week. */
export function asksFirst(r: Pick<CloudRunner, "online" | "last_heartbeat_at">, now: number): boolean {
  if (r.online) return false;
  const t = seenAt(r);
  return t !== null && now - t < RECENT;
}

/** A project as a person knows it. A project that is only a folder on
 *  someone's laptop is named `local/<folder>-<id>` on the board; it shows as
 *  the folder. */
export function projectLabel(fullName: string): string {
  const local = /^local\/(.+)-[0-9a-f]{12}$/.exec(fullName);
  return local ? local[1] : fullName;
}

/** The longest name a computer may carry, in characters (the board's limit). */
export const NAME_MAX = 60;

/** A name the board will keep: trimmed, 1 to {@link NAME_MAX} characters, on
 *  one line. `null` when there is nothing the board would take. */
export function computerName(raw: string): string | null {
  const name = raw.trim();
  const chars = [...name].length;
  if (chars < 1 || chars > NAME_MAX) return null;
  // eslint-disable-next-line no-control-regex
  return /[\u0000-\u001f\u007f-\u009f]/.test(name) ? null : name;
}
