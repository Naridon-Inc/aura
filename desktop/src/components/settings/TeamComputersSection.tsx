// Every computer on the organization's board: what it is called, which project
// each answers, and Remove on the dead ones.
//
// The rules for what a row says and which may go are in `lib/teamComputers`;
// this only lists, renames, files, asks and removes. Each registration is its
// own row, even when several share a name, because the dead copies of
// "aura-runner" are exactly the rows someone came here to clear.
//
// Filing a computer under a project sends that project's new workspaces to it
// instead of the org's Aura computer, and it then answers that project alone.
//
// A computer joins under its machine's own name (`c02`, "Sam's MacBook Pro").
// Clicking the name lets the team call it what they call it.

import { useCallback, useEffect, useRef, useState } from "react";
import { api, type CloudRepo, type CloudRunner } from "../../lib/api";
import { asksFirst, computerName, NAME_MAX, projectLabel, removable, seenLine } from "../../lib/teamComputers";
import { Button } from "../ui/button";
import { Input } from "../ui/input";
import { escapeTaker, Select, type SelectOption } from "../ui/select";
import { SettingsRow, SettingsSection } from "../ui/settings-row";
import { ErrorNote } from "../ui/state";

const EVERY = "";

function said(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** The picker's choices for one computer: every project, then each one. A
 *  project the list doesn't carry (another org's, or one since removed) still
 *  shows, so the picker never claims a computer answers everything. */
function choices(repos: CloudRepo[], filed: string | null | undefined): SelectOption[] {
  const out: SelectOption[] = [{ value: EVERY, label: "Every project" }];
  for (const r of repos) out.push({ value: r.id, label: projectLabel(r.full_name) });
  if (filed && !repos.some((r) => r.id === filed)) out.push({ value: filed, label: "Another project" });
  return out;
}

/** A computer's name; click it to call the computer something else. Enter or
 *  clicking away keeps the new name, Escape keeps the old one. */
function NameField({ name, busy, onRename }: { name: string; busy: boolean; onRename: (next: string) => void }) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(name);
  const settled = useRef(false);

  const finish = useCallback(
    (keep: boolean) => {
      if (settled.current) return;
      settled.current = true;
      setEditing(false);
      const next = keep ? computerName(draft) : null;
      if (next && next !== name) onRename(next);
    },
    [draft, name, onRename],
  );

  // Escape belongs to the name while it is being edited, not to whatever
  // dialog or page the list sits in.
  useEffect(() => {
    if (!editing) return;
    const take = escapeTaker(() => finish(false));
    window.addEventListener("keydown", take, true);
    return () => window.removeEventListener("keydown", take, true);
  }, [editing, finish]);

  if (!editing) {
    return (
      <button
        type="button"
        title="Rename"
        aria-label={`Rename ${name}`}
        disabled={busy}
        onClick={() => {
          settled.current = false;
          setDraft(name);
          setEditing(true);
        }}
        style={{
          background: "none",
          border: 0,
          padding: 0,
          font: "inherit",
          color: "inherit",
          textAlign: "left",
          cursor: busy ? "default" : "text",
        }}
      >
        {name}
      </button>
    );
  }
  return (
    <Input
      size="small"
      autoFocus
      aria-label={`New name for ${name}`}
      value={draft}
      maxLength={NAME_MAX * 2}
      invalid={computerName(draft) === null}
      onChange={(e) => setDraft(e.target.value)}
      onFocus={(e) => e.currentTarget.select()}
      onKeyDown={(e) => {
        if (e.key !== "Enter" || e.nativeEvent.isComposing) return;
        e.preventDefault();
        finish(true);
      }}
      onBlur={() => finish(true)}
    />
  );
}

export function TeamComputersSection({ refresh = 0 }: { refresh?: number }) {
  const [rows, setRows] = useState<CloudRunner[] | null>(null);
  const [repos, setRepos] = useState<CloudRepo[]>([]);
  const [problem, setProblem] = useState<string | null>(null);
  const [asking, setAsking] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);

  const load = useCallback(() => {
    api.cloudRunners().then(
      (got) => {
        setRows(got);
        setProblem(null);
      },
      (e) => setProblem(said(e)),
    );
    api.cloudRepos().then(setRepos, () => setRepos([]));
  }, []);
  useEffect(load, [load, refresh]);

  const remove = async (r: CloudRunner) => {
    if (asksFirst(r, Date.now()) && asking !== r.id) {
      setAsking(r.id);
      return;
    }
    setBusy(r.id);
    try {
      await api.cloudRunnerRemove(r.id);
      setRows((now) => (now ?? []).filter((x) => x.id !== r.id));
      setProblem(null);
    } catch (e) {
      setProblem(said(e));
    } finally {
      setBusy(null);
      setAsking(null);
    }
  };

  const file = async (r: CloudRunner, value: string) => {
    const repo = value === EVERY ? null : value;
    if (repo === (r.repo_id ?? null)) return;
    setBusy(r.id);
    try {
      await api.cloudRunnerFile(r.id, repo);
      setRows((now) => (now ?? []).map((x) => (x.id === r.id ? { ...x, repo_id: repo } : x)));
      setProblem(null);
    } catch (e) {
      setProblem(said(e));
    } finally {
      setBusy(null);
    }
  };

  const rename = async (r: CloudRunner, name: string) => {
    setBusy(r.id);
    try {
      await api.cloudRunnerRename(r.id, name);
      setRows((now) => (now ?? []).map((x) => (x.id === r.id ? { ...x, name } : x)));
      setProblem(null);
    } catch (e) {
      setProblem(said(e));
    } finally {
      setBusy(null);
    }
  };

  if (!rows?.length && !problem) return null;
  const now = Date.now();
  return (
    <SettingsSection
      title="Your team's computers"
      description="Everything on your organization's board. Click a name to rename it. Pick a project to send its new workspaces to that computer. To take off one that's online, run aura leave on it."
    >
      {problem && <ErrorNote>{problem}</ErrorNote>}
      {(rows ?? []).map((r) => (
        <SettingsRow
          key={r.id}
          title={<NameField name={r.name} busy={busy === r.id} onRename={(next) => void rename(r, next)} />}
          description={asking === r.id ? "It may only be restarting. Removed, it has to join again." : seenLine(r, now)}
          control={
            <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
              {(repos.length > 0 || r.repo_id) && (
                <Select
                  aria-label={`Project ${r.name} answers`}
                  value={r.repo_id ?? EVERY}
                  options={choices(repos, r.repo_id)}
                  disabled={busy === r.id}
                  align="end"
                  onChange={(v) => void file(r, v)}
                />
              )}
              {removable(r) && (
                <Button size="sm" variant="outline" disabled={busy === r.id} onClick={() => void remove(r)}>
                  {asking === r.id ? "Remove anyway" : "Remove"}
                </Button>
              )}
            </div>
          }
        />
      ))}
    </SettingsSection>
  );
}
