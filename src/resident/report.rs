//! What a child tells the resident, over a pipe of its own.
//!
//! A child says two kinds of things. First, how its command ended
//! ([`Report::Done`], or [`Report::NotRun`] when it never started), which the
//! resident passes on to the waiting client at once. Then what it learned on
//! the way — a zone answer, a symbol outline — which the resident keeps for
//! the next child. The learning is queued while the command runs and sent
//! only after the client has been answered, so warming the resident never
//! delays an edit.
//!
//! Each report is one JSON line.

use std::io::{self, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{FromRawFd, RawFd};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::outlines::Symbol;
use super::zones::{Answer, ZoneRequest};

/// A line longer than this is dropped, by the child before sending and by the
/// resident when reading. The largest outline this repository produces is a
/// few megabytes.
pub(super) const MAX_LINE: usize = 8 << 20;

#[derive(Serialize, Deserialize, Debug)]
pub(super) enum Report {
    /// The command finished and exited with `code`.
    Done { code: i32 },
    /// The command could not be started here; the client runs it itself.
    NotRun,
    /// A zone answer the resident already had was used again.
    ZoneAsked { key: String },
    /// A zone answer the child fetched.
    ZoneLearned { request: ZoneRequest, answer: Answer },
    /// An outline the resident already had was used again.
    OutlineUsed { key: String },
    /// An outline the child parsed.
    Outlined {
        key: String,
        #[serde(with = "shared_symbols")]
        symbols: Arc<Vec<Symbol>>,
    },
    /// An edit queued checks for this repository; run them.
    ChecksWanted { repo: std::path::PathBuf },
}

struct Channel {
    fd: RawFd,
    queued: Vec<Report>,
}

static CHANNEL: Mutex<Option<Channel>> = Mutex::new(None);

/// Start reporting on `fd`. Called once, in a child, before its command runs.
pub(super) fn open(fd: RawFd) {
    if let Ok(mut channel) = CHANNEL.lock() {
        *channel = Some(Channel { fd, queued: Vec::new() });
    }
}

/// True inside a child of the resident: the only place warm state exists and
/// anything learned has somewhere to go.
pub(super) fn is_open() -> bool {
    CHANNEL.lock().map(|c| c.is_some()).unwrap_or(false)
}

/// Keep `report` to send once the client has its answer. Does nothing outside
/// a child of the resident.
pub(super) fn queue(report: Report) {
    if let Ok(mut channel) = CHANNEL.lock() {
        if let Some(channel) = channel.as_mut() {
            channel.queued.push(report);
        }
    }
}

/// Send `report` now, ahead of anything queued.
pub(super) fn send_now(report: &Report) -> io::Result<()> {
    let fd = CHANNEL.lock().ok().and_then(|c| c.as_ref().map(|c| c.fd));
    match fd {
        Some(fd) => write_line(fd, report),
        None => Ok(()),
    }
}

/// Send everything queued and close the channel. Safe to call twice.
pub(super) fn flush_and_close() {
    let channel = CHANNEL.lock().ok().and_then(|mut c| c.take());
    if let Some(channel) = channel {
        for report in &channel.queued {
            if write_line(channel.fd, report).is_err() {
                break;
            }
        }
        // SAFETY: the channel owned this descriptor and has just been taken.
        unsafe {
            libc::close(channel.fd);
        }
    }
}

fn write_line(fd: RawFd, report: &Report) -> io::Result<()> {
    let mut line = serde_json::to_vec(report)?;
    if line.len() >= MAX_LINE {
        return Ok(());
    }
    line.push(b'\n');
    // SAFETY: the descriptor stays open; ManuallyDrop keeps File from closing it.
    let mut out = ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    out.write_all(&line)
}

/// Splits what arrives from a child into reports, however the bytes are cut.
#[derive(Default)]
pub(super) struct LineReader {
    partial: Vec<u8>,
    /// Inside a line that was too long; skip to its end.
    skipping: bool,
}

impl LineReader {
    pub(super) fn feed(&mut self, mut bytes: &[u8]) -> Vec<Report> {
        let mut reports = Vec::new();
        while !bytes.is_empty() {
            match bytes.iter().position(|b| *b == b'\n') {
                Some(end) => {
                    if !self.skipping {
                        self.partial.extend_from_slice(&bytes[..end]);
                        if let Ok(report) = serde_json::from_slice(&self.partial) {
                            reports.push(report);
                        }
                    }
                    self.partial.clear();
                    self.skipping = false;
                    bytes = &bytes[end + 1..];
                }
                None => {
                    if !self.skipping {
                        self.partial.extend_from_slice(bytes);
                        if self.partial.len() > MAX_LINE {
                            self.partial = Vec::new();
                            self.skipping = true;
                        }
                    }
                    bytes = &[];
                }
            }
        }
        reports
    }
}

/// An outline is shared between the cache and the command using it, so it is
/// sent without copying and arrives as a fresh shared value.
mod shared_symbols {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Symbol;

    pub(super) fn serialize<S: Serializer>(symbols: &Arc<Vec<Symbol>>, s: S) -> Result<S::Ok, S::Error> {
        symbols.as_slice().serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<Vec<Symbol>>, D::Error> {
        Vec::<Symbol>::deserialize(d).map(Arc::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(report: &Report) -> Vec<u8> {
        let mut l = serde_json::to_vec(report).unwrap();
        l.push(b'\n');
        l
    }

    #[test]
    fn reports_are_found_however_the_bytes_are_cut() {
        let mut bytes = line(&Report::Done { code: 2 });
        bytes.extend(line(&Report::ZoneAsked { key: "k".into() }));
        bytes.extend(line(&Report::NotRun));
        for cut in 1..bytes.len() {
            let mut reader = LineReader::default();
            let mut got = reader.feed(&bytes[..cut]);
            got.extend(reader.feed(&bytes[cut..]));
            assert_eq!(got.len(), 3, "cut at {cut}");
            assert!(matches!(got[0], Report::Done { code: 2 }));
            assert!(matches!(got[2], Report::NotRun));
        }
    }

    #[test]
    fn a_line_past_the_limit_is_skipped_and_the_next_still_read() {
        let mut reader = LineReader::default();
        let huge = vec![b'x'; MAX_LINE + 10];
        assert!(reader.feed(&huge).is_empty());
        let mut rest = b"tail-of-the-long-line\n".to_vec();
        rest.extend(line(&Report::Done { code: 0 }));
        let got = reader.feed(&rest);
        assert_eq!(got.len(), 1);
        assert!(matches!(got[0], Report::Done { code: 0 }));
    }

    #[test]
    fn nothing_is_queued_outside_a_child() {
        assert!(!is_open());
        queue(Report::NotRun);
        assert!(send_now(&Report::NotRun).is_ok());
    }
}
