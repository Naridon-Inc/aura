// The ids a poll has already told the person about.
//
// A set of them only ever grew: every poke and mention id seen since launch,
// for the life of the window. Holding the newest few hundred is enough,
// provided an id the server is still listing stays among them — so each poll
// moves the ids it saw to the newest end, and only ids no poll has mentioned
// for a long while fall off the old end.

export const SEEN_CAP = 500;

/** Mark `ids` as seen, newest last, and keep at most `cap` of them. */
export function noteSeen(seen: Set<string>, ids: Iterable<string>, cap = SEEN_CAP): void {
  for (const id of ids) {
    seen.delete(id);
    seen.add(id);
  }
  for (const oldest of seen) {
    if (seen.size <= cap) break;
    seen.delete(oldest);
  }
}
