//! Which agents may be slowed: the ones the person is not looking at, that
//! they have not asked to keep at full speed, while the Mac is strained.
//! Pure, so every rule here is tested without a process in sight.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::{HashMap, HashSet};

/// The workspaces in front, per window. Each window reports the workspace it
/// shows; the union is "in front". A window that is hidden or behind another
/// app keeps its entry — what the person last had open is still what they
/// come back to.
#[derive(Debug, Default)]
pub struct Focus {
    by_window: HashMap<String, Vec<String>>,
}

impl Focus {
    pub fn set(&mut self, window: &str, roots: Vec<String>) {
        let roots: Vec<String> = roots
            .iter()
            .map(|r| normalize(r).to_string())
            .filter(|r| !r.is_empty())
            .collect();
        self.by_window.insert(window.to_string(), roots);
    }

    pub fn forget(&mut self, window: &str) {
        self.by_window.remove(window);
    }

    /// Nothing is slowed until some window has said what it shows: without
    /// that, every agent would look like a background one.
    pub fn known(&self) -> bool {
        !self.by_window.is_empty()
    }

    /// Whether a session living at `place` is in a workspace on screen.
    ///
    /// A session that knows its workspace matches it exactly. Prefix matching
    /// would be wrong there: worktrees often live inside the repository
    /// (`repo/.claude/worktrees/x`), and focusing the repository must not
    /// count its worktrees' agents as in front. A terminal that only knows
    /// the folder it opened in (`place_is_cwd`) is in front when that folder
    /// is the workspace or inside it.
    pub fn in_front(&self, place: &str, place_is_cwd: bool) -> bool {
        let place = normalize(place);
        if place.is_empty() {
            return false;
        }
        self.by_window.values().flatten().any(|root| {
            root == place
                || (place_is_cwd
                    && place.len() > root.len()
                    && place.starts_with(root.as_str())
                    && place.as_bytes()[root.len()] == b'/')
        })
    }
}

fn normalize(path: &str) -> &str {
    let t = path.trim();
    if t.len() > 1 {
        t.trim_end_matches('/')
    } else {
        t
    }
}

/// "Run at full speed", for one agent or all of them. Kept for this run of
/// the app; an agent's choice goes with it when its terminal closes.
#[derive(Debug, Default)]
pub struct Overrides {
    all: bool,
    keys: HashSet<String>,
}

impl Overrides {
    pub fn set(&mut self, key: Option<&str>, full_speed: bool) {
        match (key, full_speed) {
            (Some(k), true) => {
                self.keys.insert(k.to_string());
            }
            (Some(k), false) => {
                self.keys.remove(k);
            }
            (None, true) => self.all = true,
            // Letting Aura slow agents again undoes every choice at once.
            (None, false) => {
                self.all = false;
                self.keys.clear();
            }
        }
    }

    pub fn all(&self) -> bool {
        self.all
    }

    pub fn full_speed(&self, key: &str) -> bool {
        self.all || self.keys.contains(key)
    }

    /// Drop the choices for agents that are gone.
    pub fn retain(&mut self, live: &HashSet<&str>) {
        self.keys.retain(|k| live.contains(k.as_str()));
    }
}

/// Whether one agent should be slowed right now.
pub fn should_slow(
    strained: bool,
    focus: &Focus,
    overrides: &Overrides,
    key: &str,
    place: &str,
    place_is_cwd: bool,
) -> bool {
    strained
        && focus.known()
        && !overrides.full_speed(key)
        && !focus.in_front(place, place_is_cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn focus(roots: &[&str]) -> Focus {
        let mut f = Focus::default();
        f.set("main", roots.iter().map(|r| r.to_string()).collect());
        f
    }

    #[test]
    fn nothing_is_slowed_before_any_window_reports() {
        let f = Focus::default();
        let o = Overrides::default();
        assert!(!should_slow(true, &f, &o, "a", "/r/app", false));
    }

    #[test]
    fn only_background_agents_are_slowed_and_only_under_strain() {
        let f = focus(&["/r/app"]);
        let o = Overrides::default();
        assert!(!should_slow(true, &f, &o, "a", "/r/app", false), "in front");
        assert!(should_slow(true, &f, &o, "b", "/r/other", false), "behind");
        assert!(!should_slow(false, &f, &o, "b", "/r/other", false), "calm");
    }

    #[test]
    fn a_worktree_inside_the_focused_repo_is_still_behind() {
        let f = focus(&["/r/app"]);
        assert!(!f.in_front("/r/app/.claude/worktrees/x", false));
        // …but a terminal opened in a subfolder of the workspace is in it.
        assert!(f.in_front("/r/app/src", true));
        assert!(!f.in_front("/r/apple", true), "a sibling with a shared prefix");
    }

    #[test]
    fn trailing_slashes_do_not_matter() {
        let f = focus(&["/r/app/"]);
        assert!(f.in_front("/r/app", false));
        assert!(f.in_front("/r/app/", false));
    }

    #[test]
    fn any_window_can_put_a_workspace_in_front() {
        let mut f = focus(&["/r/app"]);
        f.set("popout-1", vec!["/r/other".into()]);
        assert!(f.in_front("/r/other", false));
        f.forget("popout-1");
        assert!(!f.in_front("/r/other", false));
    }

    #[test]
    fn full_speed_for_one_or_for_all() {
        let f = focus(&["/r/app"]);
        let mut o = Overrides::default();
        o.set(Some("b"), true);
        assert!(!should_slow(true, &f, &o, "b", "/r/other", false));
        assert!(should_slow(true, &f, &o, "c", "/r/other", false));
        o.set(None, true);
        assert!(!should_slow(true, &f, &o, "c", "/r/other", false));
        o.set(None, false);
        assert!(should_slow(true, &f, &o, "b", "/r/other", false), "both undone");
    }

    #[test]
    fn choices_for_closed_agents_are_dropped() {
        let mut o = Overrides::default();
        o.set(Some("gone"), true);
        o.set(Some("here"), true);
        o.retain(&HashSet::from(["here"]));
        assert!(!o.full_speed("gone"));
        assert!(o.full_speed("here"));
    }
}
