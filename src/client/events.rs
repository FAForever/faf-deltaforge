//! What another program (a FAF client) needs to follow an install: its events and the kind of a failure.
//! The JSON form of [`Event`] is the output of `install --json`, a contract with those programs: add
//! fields and events, but do not rename or remove any.
use serde::Serialize;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::resolver::Stats;
use crate::legacy::retail::GameFiles;
use crate::repo::transport::Unreachable;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// A new step has begun.
    Phase { phase: Phase },
    /// Building the version's files. `download_bytes_total` is what the missing files are expected to
    /// need; it can shrink or grow a little on the way.
    Progress { files: usize, files_total: usize, download_bytes: u64, download_bytes_total: u64 },
    /// The version is installed; `tree` is its directory, with `mounts.json`.
    Done { channel: String, version: u32, tree: String, download_bytes: u64, seconds: f64 },
    Error { kind: ErrorKind, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// comparing the original game with the last scan; the first time it is read completely
    CheckGame,
    FetchManifest,
    BuildFiles,
    /// linking the version's tree and cleaning up
    Finish,
}

/// Failures a client can react to; everything else is `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Other,
    /// the repository could not be reached: try again later
    Network,
    /// the original game is missing, damaged or changed: the player has to repair it
    GameFiles,
    DiskFull,
}

impl ErrorKind {
    pub fn of(e: &anyhow::Error) -> ErrorKind {
        let disk_full = |c: &(dyn std::error::Error + 'static)| c.downcast_ref::<std::io::Error>().is_some_and(|i| i.kind() == std::io::ErrorKind::StorageFull);
        if e.chain().any(disk_full) {
            ErrorKind::DiskFull
        } else if e.is::<Unreachable>() {
            ErrorKind::Network
        } else if e.is::<GameFiles>() {
            ErrorKind::GameFiles
        } else {
            ErrorKind::Other
        }
    }

    /// Exit code of the command line (2 is taken by wrong arguments).
    pub fn exit_code(self) -> u8 {
        match self {
            ErrorKind::Other => 1,
            ErrorKind::Network => 3,
            ErrorKind::GameFiles => 4,
            ErrorKind::DiskFull => 5,
        }
    }
}

/// Receives the events of an install, possibly from several threads but never two at a time.
pub type Listener<'a> = &'a (dyn Fn(Event) + Sync);

/// Counts finished files and reports them, at most every [`Progress::EVERY`] and always the last one.
pub(super) struct Progress<'a> {
    listener: Listener<'a>,
    stats: &'a Stats,
    files_total: usize,
    expected: u64,
    /// finished files, time of the last report
    state: Mutex<(usize, Instant)>,
}

impl<'a> Progress<'a> {
    const EVERY: Duration = Duration::from_millis(100);

    pub fn start(listener: Listener<'a>, stats: &'a Stats, files_total: usize, expected: u64) -> Progress<'a> {
        let p = Progress { listener, stats, files_total, expected, state: Mutex::new((0, Instant::now())) };
        p.report(0);
        p
    }

    pub fn file_done(&self) {
        let mut s = self.state.lock().unwrap();
        s.0 += 1;
        if s.0 == self.files_total || s.1.elapsed() >= Self::EVERY {
            s.1 = Instant::now();
            self.report(s.0);
        }
    }

    fn report(&self, files: usize) {
        let done = self.stats.download_bytes.load(Relaxed);
        // everything is there after the last file, whatever was expected
        let total = if files == self.files_total { done } else { self.expected.max(done) };
        (self.listener)(Event::Progress { files, files_total: self.files_total, download_bytes: done, download_bytes_total: total });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn error_kinds_survive_added_context() {
        let kind = |e: anyhow::Error| ErrorKind::of(&Err::<(), _>(e).context("while installing").unwrap_err());
        assert_eq!(kind(Unreachable("x".into()).into()), ErrorKind::Network);
        assert_eq!(kind(GameFiles("x".into()).into()), ErrorKind::GameFiles);
        assert_eq!(kind(std::io::Error::from(std::io::ErrorKind::StorageFull).into()), ErrorKind::DiskFull);
        assert_eq!(kind(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into()), ErrorKind::Other);
    }
}
