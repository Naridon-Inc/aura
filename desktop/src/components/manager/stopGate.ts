// Who ends a legacy chat turn that is being stopped.
//
// Stop's reply and the backend's stream events reach the view in no fixed
// order. If both could end the turn, the later one would end whatever was sent
// after the first: a redirected message would lose "Working" and the queue
// would send the next one over it. So only the stream ends a stopped turn. The
// backend says `stopped`, then `done`, once the old turn has unwound and Stop
// can't reach the next one. Its CLI may take a moment longer to exit.

export type TurnEnd = "finished" | "stopped" | "wait";

export function createStopGate() {
  let stopping = false;
  let stopped = false;
  const reset = () => {
    stopping = false;
    stopped = false;
  };
  return {
    /** Whether to ask the backend. False while an earlier Stop is under way. */
    begin(): boolean {
      if (stopping) return false;
      stopping = true;
      return true;
    },
    /** The backend has stopped the turn; the next `done` is that one's. */
    stopped() {
      stopped = true;
    },
    /** Anything else that would show idle while Stop runs leaves that to Stop. */
    stopping: () => stopping,
    done(): TurnEnd {
      if (stopped) {
        reset();
        return "stopped";
      }
      return stopping ? "wait" : "finished";
    },
    reset,
  };
}
