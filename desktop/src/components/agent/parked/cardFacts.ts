// What a permission card says beyond the tool itself: who is asking, where,
// and why, when Aura has a reason of its own. Kept out of the component so it
// can be tested without rendering one.

import type { PermissionPrompt } from "../../../lib/api";

export function cardFacts(
  prompt: Pick<PermissionPrompt, "cwd" | "reason">,
  facet: { body: string; alwaysAllowable?: boolean },
  agent: string | null,
  repoRoot: string | null | undefined,
): { subject: string | null; body: string; canRemember: boolean } {
  // A manager chat has no agent tab to look the project up in, so the folder
  // the agent reported stands in.
  const project = (repoRoot || prompt.cwd)?.split("/").filter(Boolean).pop();
  return {
    subject: [agent, project].filter(Boolean).join(" · ") || null,
    body: prompt.reason || facet.body,
    canRemember: !prompt.reason && facet.alwaysAllowable !== false,
  };
}
