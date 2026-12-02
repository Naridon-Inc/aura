// A stand-in for the Tauri bridge, for tests that drive a store end to end.
//
// `@tauri-apps/api` reaches the app through two globals on `window`: one that
// carries every `invoke`, and one that holds event listeners. Faking those —
// rather than `mock.module`, which leaks into every test file run after this
// one — answers commands from the test's own table and lets it emit events.

type Answer = (args: Record<string, unknown>) => unknown;

export type FakeTauri = {
  /** Answer `cmd` with `fn` from now on. */
  answer(cmd: string, fn: Answer): void;
  /** How many times `cmd` was invoked. */
  calls(cmd: string): number;
  /** Deliver `payload` to everything listening on `event`. */
  emit(event: string, payload: unknown): void;
  /** How many listeners `event` has right now. */
  listening(event: string): number;
  uninstall(): void;
};

type Win = {
  __TAURI_INTERNALS__?: unknown;
  __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown;
};

export function installFakeTauri(): FakeTauri {
  const g = globalThis as unknown as { window?: Win };
  const hadWindow = g.window !== undefined;
  const win: Win = g.window ?? {};
  const before = {
    internals: win.__TAURI_INTERNALS__,
    events: win.__TAURI_EVENT_PLUGIN_INTERNALS__,
  };
  const answers = new Map<string, Answer>();
  const counts = new Map<string, number>();
  const callbacks = new Map<number, (msg: unknown) => void>();
  const byEvent = new Map<string, Map<number, number>>(); // event -> eventId -> callback id
  let nextId = 1;

  win.__TAURI_INTERNALS__ = {
    transformCallback(cb: (msg: unknown) => void) {
      const id = nextId++;
      callbacks.set(id, cb);
      return id;
    },
    async invoke(cmd: string, args: Record<string, unknown> = {}) {
      counts.set(cmd, (counts.get(cmd) ?? 0) + 1);
      if (cmd === "plugin:event|listen") {
        const event = String(args.event);
        const eventId = nextId++;
        const ids = byEvent.get(event) ?? new Map<number, number>();
        ids.set(eventId, Number(args.handler));
        byEvent.set(event, ids);
        return eventId;
      }
      if (cmd === "plugin:event|unlisten") return null;
      const fn = answers.get(cmd);
      if (!fn) throw new Error(`no answer for ${cmd}`);
      return fn(args);
    },
  };
  win.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener(event: string, eventId: number) {
      byEvent.get(event)?.delete(eventId);
    },
  };
  if (!hadWindow) g.window = win;

  return {
    answer(cmd, fn) {
      answers.set(cmd, fn);
    },
    calls(cmd) {
      return counts.get(cmd) ?? 0;
    },
    emit(event, payload) {
      for (const [eventId, cb] of byEvent.get(event) ?? []) {
        callbacks.get(cb)?.({ event, id: eventId, payload });
      }
    },
    listening(event) {
      return byEvent.get(event)?.size ?? 0;
    },
    uninstall() {
      win.__TAURI_INTERNALS__ = before.internals;
      win.__TAURI_EVENT_PLUGIN_INTERNALS__ = before.events;
      if (!hadWindow) delete g.window;
    },
  };
}

/** Let pending promise callbacks run. */
export async function settle(rounds = 10): Promise<void> {
  for (let i = 0; i < rounds; i++) await Promise.resolve();
}
