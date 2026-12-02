import { useCallback, useEffect, useRef, useState } from "react";
import { CircleStop, Cpu, Gauge, MemoryStick } from "lucide-react";

import { api, type ResourceSnapshot } from "../../lib/api";
import { usePollWhileShown } from "../../lib/appActivity";
import {
  footprintName,
  governorSummary,
  jobStatus,
  usageLabel,
  usageTone,
} from "../../lib/auraUsage";
import { formatMegabytes } from "../../lib/bytes";
import { DiskLowWarning } from "../topbar/DiskLowWarning";
import { Button } from "../ui/button";
import { Popover, PopoverContent, PopoverTrigger } from "../ui/popover";
import "../ui/cloud-patterns.css";
import "../ui/aura-usage.css";

/** How often the readout asks, open and closed. Closed it only keeps the label
 *  fresh; the ask walks the process table, so it stays slow — slower still
 *  while Aura is in the background, and not at all while it is hidden. */
const OPEN_EVERY_MS = 2000;
const CLOSED_EVERY_MS = 10000;

/** Rows of Aura's own processes shown under the jobs. The rest are summed. */
const PROCESS_ROWS = 6;

// The header's "what Aura is using" chip, beside Strict.
//
// It used to be a top-bar pill that nobody could see: it was taken out of the
// layout in a redesign and never put back, and it missed the helpers that were
// actually slowing computers down, because it matched processes by an `aura-`
// prefix the `aura` CLI doesn't have. It then lived in the footer, which is
// not where anyone looks when the Mac goes slow; now it sits with the other
// header pills and reads like them. Behind it: first the background jobs Aura
// is holding to a time and memory limit, each with Stop, then Aura's own
// processes.
//
// When the Mac is strained it also says which background agents Aura slowed
// to keep it responsive, each with "Run at full speed", and — when memory is
// critical — the biggest apps on the Mac, so the person can see where the
// memory went. Those are named, never offered a button: Aura did not start
// them.
export function AuraUsageChip({ root }: { root?: string | null }) {
  const [open, setOpen] = useState(false);
  const [snap, setSnap] = useState<ResourceSnapshot | null>(null);
  const [stopping, setStopping] = useState<number | null>(null);
  const [choosing, setChoosing] = useState(false);

  const refresh = useCallback(async () => {
    try {
      setSnap(await api.resourceSnapshot(root ?? null));
    } catch {
      /* the process table can fail to read for a moment; keep the last one */
    }
  }, [root]);

  // Opening the popover asks at once; so does a change of workspace, whose
  // volume the disk figures describe.
  usePollWhileShown(() => void refresh(), open ? OPEN_EVERY_MS : CLOSED_EVERY_MS, {
    immediate: true,
  });
  const asked = useRef(false);
  useEffect(() => {
    if (asked.current) void refresh();
    asked.current = true;
  }, [refresh]);

  async function stop(id: number) {
    setStopping(id);
    try {
      await api.helperStop(id);
    } catch {
      /* already gone */
    }
    await refresh();
    setStopping(null);
  }

  async function fullSpeed(key: string | null, on: boolean) {
    setChoosing(true);
    try {
      await api.governorFullSpeed(key, on);
    } catch {
      /* the next look shows where things stand */
    }
    await refresh();
    setChoosing(false);
  }

  const helpers = snap?.helpers ?? [];
  const processes = snap?.processes ?? [];
  const shown = processes.slice(0, PROCESS_ROWS);
  const restMb = processes.slice(PROCESS_ROWS).reduce((n, p) => n + p.memory_mb, 0);
  const tone = usageTone(snap);
  const governor = snap?.governor;
  const summary = governorSummary(governor);
  const slowed = governor?.slowed ?? [];
  const biggest = governor?.biggest ?? [];

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <button
          type="button"
          className="ui-usage-chip h-[20px] px-2 flex items-center gap-1.5 text-xs rounded-[6px] border border-line/40 bg-bg-1 text-text-3 hover:bg-state-hover transition-colors"
          title="What Aura is using on this computer"
        >
          <span className="ui-usage-dot" data-tone={tone} aria-hidden />
          {usageLabel(snap)}
        </button>
      </PopoverTrigger>
      <PopoverContent
        side="bottom"
        align="end"
        collisionPadding={12}
        className="ui-cloud-details ui-usage-details"
      >
        <header>
          <strong>What Aura is using</strong>
        </header>
        <dl className="ui-cloud-resource-table">
          <dt>
            <MemoryStick />
            Aura
          </dt>
          <dd>{snap ? formatMegabytes(snap.aura_memory_mb) : "—"}</dd>
          <dt>
            <MemoryStick />
            This computer
          </dt>
          <dd>
            {snap
              ? `${formatMegabytes(snap.used_memory_mb)} of ${formatMegabytes(snap.total_memory_mb)} in use`
              : "—"}
          </dd>
          <dt>
            <Cpu />
            Processor
          </dt>
          <dd>{snap ? `${Math.round(snap.cpu_percent)}% busy` : "—"}</dd>
        </dl>
        <DiskLowWarning snap={snap} />

        {summary && governor && (
          <section>
            <div className="ui-usage-heading">Keeping your Mac responsive</div>
            <p>{summary}</p>
            {slowed.length > 0 && (
              <ul className="ui-usage-list">
                {slowed.map((agent) => (
                  <li key={agent.key}>
                    <span className="ui-usage-name">
                      {agent.name}
                      {agent.place && <span className="ui-usage-place"> · {agent.place}</span>}
                    </span>
                    <Button
                      variant="ghost"
                      size="xs"
                      disabled={choosing}
                      onClick={() => void fullSpeed(agent.key, true)}
                      title={`Stop slowing ${agent.name} in ${agent.place || "this terminal"}`}
                    >
                      <Gauge />
                      Run at full speed
                    </Button>
                  </li>
                ))}
              </ul>
            )}
            {(slowed.length > 0 || governor.all_full_speed) && (
              <div className="ui-usage-actions">
                {governor.all_full_speed ? (
                  <Button
                    variant="ghost"
                    size="xs"
                    disabled={choosing}
                    onClick={() => void fullSpeed(null, false)}
                    title="Let Aura slow background agents again while your Mac is strained"
                  >
                    Let Aura slow them
                  </Button>
                ) : (
                  <Button
                    variant="ghost"
                    size="xs"
                    disabled={choosing}
                    onClick={() => void fullSpeed(null, true)}
                    title="Never slow background agents, even when your Mac is strained"
                  >
                    <Gauge />
                    Run all at full speed
                  </Button>
                )}
              </div>
            )}
          </section>
        )}

        {biggest.length > 0 && (
          <section>
            <div className="ui-usage-heading">Biggest on this Mac</div>
            <ul className="ui-usage-list">
              {biggest.map((app) => (
                <li key={app.name}>
                  <span className="ui-usage-name">{footprintName(app)}</span>
                  <span className="ui-usage-figure">{formatMegabytes(app.memory_mb)}</span>
                </li>
              ))}
            </ul>
            <p className="ui-usage-note">
              Quitting one of these frees the most memory. Aura leaves apps it did not start alone.
            </p>
          </section>
        )}

        <section>
          <div className="ui-usage-heading">Background jobs</div>
          {helpers.length === 0 ? (
            <p>Nothing running in the background.</p>
          ) : (
            <ul className="ui-usage-list">
              {helpers.map((job) => (
                <li key={job.id}>
                  <span className="ui-usage-name">
                    {job.what}
                    {job.place && <span className="ui-usage-place"> · {job.place}</span>}
                  </span>
                  <span className="ui-usage-figure">{jobStatus(job)}</span>
                  <Button
                    variant="ghost"
                    size="xs"
                    disabled={stopping === job.id}
                    onClick={() => void stop(job.id)}
                    title={`Stop the ${job.what.toLowerCase()} Aura is working on`}
                  >
                    <CircleStop />
                    Stop
                  </Button>
                </li>
              ))}
            </ul>
          )}
          <p className="ui-usage-note">
            Each job stops by itself if it runs too long or uses too much memory.
          </p>
        </section>

        <section>
          <div className="ui-usage-heading">Aura on this computer</div>
          {shown.length === 0 ? (
            <p>Nothing to show yet.</p>
          ) : (
            <ul className="ui-usage-list">
              {shown.map((p) => (
                <li key={p.pid}>
                  <span className="ui-usage-name">{p.name}</span>
                  <span className="ui-usage-figure">{formatMegabytes(p.memory_mb)}</span>
                </li>
              ))}
              {restMb > 0 && (
                <li>
                  <span className="ui-usage-name ui-usage-place">
                    {processes.length - PROCESS_ROWS} more
                  </span>
                  <span className="ui-usage-figure">{formatMegabytes(restMb)}</span>
                </li>
              )}
            </ul>
          )}
        </section>
      </PopoverContent>
    </Popover>
  );
}
