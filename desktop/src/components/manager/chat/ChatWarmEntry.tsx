//! The build line in the first chat of a new copy: the project's existing
//! build being copied in, then "Ready to build", or why this copy starts
//! from scratch. Nothing for a copy with no build to bring.

import { Package, PackageCheck } from "lucide-react";
import { useWorkspaceWarm, type WarmState } from "../../../lib/workspaceWarm";
import { AsciiSpinner } from "../../ui/ascii-spinner";
import type { TimelineEntry } from "../../ui/timeline";

/** PURE: the line for where the copy's build stands, or `null` when there is
 *  nothing to say. */
export function warmEntryFor(state: WarmState | null): TimelineEntry | null {
  if (!state) return null;
  if (state.phase === "copying") {
    return { id: "warm", title: "", marker: <AsciiSpinner />, detail: "Copying your existing build…", tone: "active" };
  }
  if (!state.line) return null;
  return {
    id: "warm",
    title: "",
    marker: state.copied ? <PackageCheck aria-hidden /> : <Package aria-hidden />,
    detail: state.line,
  };
}

export function useWarmEntry(worktreePath: string): TimelineEntry | null {
  return warmEntryFor(useWorkspaceWarm(worktreePath));
}
