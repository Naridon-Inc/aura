// The words for the footer's "what Aura is using" readout. Kept apart from the
// component so the wording can be tested without rendering anything.

import type { AppFootprint, GovernorStatus, HelperJob, ResourceSnapshot } from "./api";
import { formatMegabytes } from "./bytes";

/** "2 background agents", "1 background agent". */
function agents(n: number): string {
  return `${n} background ${n === 1 ? "agent" : "agents"}`;
}

/** The chip's label. What Aura did for a strained Mac comes first; otherwise
 *  Aura's memory, and how many jobs are running when any are. */
export function usageLabel(snap: ResourceSnapshot | null): string {
  if (!snap) return "Aura";
  const slowed = snap.governor?.slowed.length ?? 0;
  if (slowed > 0) return `Slowed ${agents(slowed)}`;
  if (snap.governor?.memory === "critical") return "Mac low on memory";
  const memory = `Aura ${formatMegabytes(snap.aura_memory_mb)}`;
  const jobs = snap.helpers?.length ?? 0;
  if (jobs === 0) return memory;
  return `${memory} · ${jobs} ${jobs === 1 ? "job" : "jobs"}`;
}

/** How long a job has been going, the way a person would say it. */
export function elapsed(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "";
  if (seconds < 60) return `${Math.floor(seconds)} s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  return `${hours} h ${minutes % 60} min`;
}

/** One job's status line: "waiting" until it gets its turn, then time and memory. */
export function jobStatus(job: HelperJob): string {
  if (job.waiting) return "Waiting its turn";
  const parts = [elapsed(job.seconds)];
  if (job.memory_mb > 0) parts.push(formatMegabytes(job.memory_mb));
  return parts.filter(Boolean).join(" · ");
}

/** How the chip's dot should read: quiet, busy, or heavy on the computer. */
export function usageTone(snap: ResourceSnapshot | null): "quiet" | "busy" | "heavy" {
  if (!snap) return "quiet";
  // A strained Mac is said in words, like Strict's pill; the dot only says
  // Aura is doing something about it. It turns yellow for Aura's own weight.
  if ((snap.governor?.slowed.length ?? 0) > 0) return "busy";
  const share = snap.total_memory_mb > 0 ? snap.aura_memory_mb / snap.total_memory_mb : 0;
  if (share >= 0.25) return "heavy";
  if ((snap.helpers?.length ?? 0) > 0) return "busy";
  return "quiet";
}

/** Why the Mac counts as strained, in a sentence. */
function strainReason(governor: GovernorStatus): string {
  if (governor.memory === "critical") return "Your Mac is very low on memory.";
  if (governor.cause === "memory") return "Your Mac is low on memory.";
  if (governor.cause === "processor") return "Your Mac's processor has been fully busy.";
  return "";
}

/** What the popover says about agents slowed for a strained Mac, or null when
 *  there is nothing to say: the Mac is calm and nothing is slowed. */
export function governorSummary(governor: GovernorStatus | undefined): string | null {
  if (!governor?.available) return null;
  const slowed = governor.slowed.length;
  if (slowed > 0) {
    return `Slowed ${agents(slowed)} to keep your Mac responsive. They keep working, just behind what you are doing, and run at full speed again when you open their workspace or the Mac calms down.`;
  }
  const reason = strainReason(governor);
  if (!reason) {
    return governor.all_full_speed
      ? "Background agents will run at full speed even when your Mac is strained, as you asked."
      : null;
  }
  if (governor.all_full_speed) {
    return `${reason} Background agents are running at full speed, as you asked.`;
  }
  return `${reason} Agents in the workspace you have open always run at full speed.`;
}

/** One line of the biggest-on-this-Mac list: "Claude Code ×12". */
export function footprintName(app: AppFootprint): string {
  return app.agent && app.count > 1 ? `${app.name} ×${app.count}` : app.name;
}
