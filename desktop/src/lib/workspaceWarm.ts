//! How a new copy's build is arriving. When the app makes a copy of a
//! repository it shares the project's existing build and package folders into
//! it on its own thread (warm_start.rs); this reads where that stands and
//! hears when it changes.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useEffect, useState } from "react";

export const WARM_EVENT = "workspace-warm";

export type WarmPhase = "copying" | "done";

export interface WarmState {
  worktreePath: string;
  phase: WarmPhase;
  /** The one plain line, once done; `null` when there was nothing to copy. */
  line: string | null;
  /** Something arrived: the line is a success, not an explanation. */
  copied: boolean;
}

export function workspaceWarmState(worktreePath: string): Promise<WarmState | null> {
  return invoke("workspace_warm_state", { worktreePath });
}

/** PURE: the same folder, however its trailing slash is spelled. */
export function samePlace(a: string, b: string): boolean {
  return a.replace(/\/+$/, "") === b.replace(/\/+$/, "");
}

/** Where this copy's build stands, kept current while it arrives. `null`
 *  for a copy the app didn't make, or one made before it did this. */
export function useWorkspaceWarm(worktreePath: string | null | undefined): WarmState | null {
  const [state, setState] = useState<WarmState | null>(null);
  useEffect(() => {
    setState(null);
    if (!worktreePath) return;
    let live = true;
    // An announcement is newer than whatever the record said when it was read.
    let heard = false;
    const unlisten = listen<WarmState>(WARM_EVENT, (e) => {
      if (!live || !samePlace(e.payload.worktreePath, worktreePath)) return;
      heard = true;
      setState(e.payload);
    }).catch(() => null);
    workspaceWarmState(worktreePath)
      .then((s) => {
        if (live && !heard) setState(s);
      })
      .catch(() => {});
    return () => {
      live = false;
      void unlisten.then((off) => off?.());
    };
  }, [worktreePath]);
  return state;
}
