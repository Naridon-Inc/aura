//! Check as you go: after every edit, say what it broke.
//!
//! Two checks, both told to the agent through its PostToolUse hook:
//!
//! - **Callers** (`structural`, on by default): the edited file's
//!   definitions before and after are compared, and the callers a removed,
//!   renamed, re-shaped or hidden definition left behind are named. No
//!   build; a word search and a parse, inside the hook's own time.
//! - **Tests** (`tests`, off by default): the tests that exercise what
//!   changed run in the background with the repository's own runner, and
//!   what they found reaches the agent on its next tool call.
//!
//! Both are set per repository in `.aura/settings.toml` under `[checks]`.

pub mod callers;
pub mod commands;
pub mod exec;
pub mod hook;
pub mod ident;
pub mod reach;
pub mod results;
pub mod runner;
pub mod say;
pub mod select;
pub mod store;
pub mod structural;
pub mod syntax;
pub mod tell;

mod cli;

pub use cli::{run, ChecksCommand};
