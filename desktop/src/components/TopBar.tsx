// The window's chrome vocabulary — the controls that live in the macOS title
// bar strip (`titleBarStyle: "Overlay"` in tauri.conf.json hides the native
// title and lets us paint into it), plus the drag behaviour any strip that
// starts at y=0 has to carry.

import { forwardRef, useRef, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { beginWindowDrag } from "../lib/windowDrag";
import { Tooltip, TooltipTrigger, TooltipContent } from "./ui/tooltip";
import { MENU_PANEL, MENU_ROW } from "./ui/menuSurface";
import { requestUpdateCheck } from "../lib/updateToast";
import { useDismiss } from "../lib/useDismiss";
// AURA-1298
// AURA-1294
// end AURA-1294

/**
 * Move the window from a mousedown on a chrome strip.
 *
 * Any strip painted at y=0 needs this: `data-tauri-drag-region` alone misses
 * some click targets in Tauri 2 (event-bubbled clicks inside flex containers),
 * so every such strip carries the attribute AND this handler, and one of the
 * two always works. Exported because the tab strip is now one of those strips
 * — it starts at the top of the window, so its empty half is where a person
 * reaches to move the window, exactly as the band above it used to be.
 *
 * Pass `undefined` instead while the window is fullscreen: it can neither be
 * dragged nor zoomed there, and a live handler just fires no-op native calls.
 */
export function startWindowDrag(e: React.MouseEvent) {
  // Only the primary button drags. Skip drag when the mousedown was
  // really aimed at a clickable child (button / input / link) — those
  // need to fire their own handlers, not move the window.
  if (e.button !== 0) return;
  const target = e.target as HTMLElement;
  if (target.closest("button, input, a, [role=button]")) return;
  if (e.detail === 2) {
    getCurrentWindow().toggleMaximize().catch(() => {});
    return;
  }
  beginWindowDrag();
}

export function MoreMenu({
  placement = "down",
}: {





  /** "up" anchors the panel above the trigger — for the bottom StatusBar. */
  placement?: "up" | "down";
}) {
  const [open, setOpen] = useState(false);
  const wrapRef = useRef<HTMLDivElement>(null);

  useDismiss(open, () => setOpen(false), wrapRef);

  const items: Array<{
    label: string;
    hint: string;
    handler?: () => void;
  }> = [
    {
      label: "Check for Updates",
      hint: "Look for a newer Aura release",
      // The answer shows in the update toast, bottom right — the one update
      // surface — so the menu can close.
      handler: requestUpdateCheck,
    },
  ];

  return (
    <div ref={wrapRef} className="relative">
      <Tooltip>
        <TooltipTrigger asChild>
          <ChromeBtn
            title="More tools"
            active={open}
            onClick={() => setOpen((v) => !v)}
            tooltip
          >
            <svg width="13" height="13" viewBox="0 0 16 16" fill="currentColor">
              <circle cx="3.5" cy="8" r="1.4" />
              <circle cx="8" cy="8" r="1.4" />
              <circle cx="12.5" cy="8" r="1.4" />
            </svg>
          </ChromeBtn>
        </TooltipTrigger>
        <TooltipContent side={placement === "up" ? "top" : "bottom"}>
          More tools
        </TooltipContent>
      </Tooltip>
      {open && (
        <div
          className={`${MENU_PANEL} absolute right-0 ${
            placement === "up" ? "bottom-[26px]" : "top-[26px]"
          }`}
          style={{ minWidth: 260 }}
        >
          {items.map((it) => (
            <button
              key={it.label}
              type="button"
              onClick={() => {
                setOpen(false);
                it.handler?.();
              }}
              disabled={!it.handler}
              className={`${MENU_ROW} flex-col !items-start gap-0.5`}
            >
              <span className="font-medium">{it.label}</span>
              <span className="text-xs text-text-4 leading-tight">
                {it.hint}
              </span>
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

// Compact 20px tile so the whole row fits inside the 30px topbar with
// the macOS traffic lights aligned to the same vertical centerline.
//
// forwardRef + prop spread so a styled <Tooltip><TooltipTrigger asChild>
// can inject its open/close handlers and ref onto the underlying button.
// `title` doubles as the accessible label (aria-label). When the button is
// wrapped in a styled Tooltip, the caller passes `tooltip` so the native
// `title=` is dropped (no duplicate browser tooltip) while the aria-label
// keeps the button named. Callers that don't wrap it keep the native
// `title` exactly as before — no behaviour change for them.
export const ChromeBtn = forwardRef<
  HTMLButtonElement,
  {
    children: React.ReactNode;
    title: string;
    active?: boolean;
    onClick?: () => void;
    /** Set when the button is wrapped in a styled Tooltip — suppresses
     *  the native `title=` so the two tooltips don't stack. */
    tooltip?: boolean;
  } & Omit<React.ButtonHTMLAttributes<HTMLButtonElement>, "title">
>(function ChromeBtn(
  { children, title, active, onClick, tooltip, className, ...rest },
  ref,
) {
  return (
    <button
      ref={ref}
      aria-label={title}
      title={tooltip ? undefined : title}
      onClick={onClick}
      className={`w-[20px] h-[20px] rounded flex items-center justify-center transition-colors ${
        active
          ? "bg-bg-card text-text-1"
          : "hover:bg-state-hover hover:text-text-1"
      }${className ? ` ${className}` : ""}`}
      {...rest}
    >
      {children}
    </button>
  );
});
