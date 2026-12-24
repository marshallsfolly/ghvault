//! Saves files from a vault to this computer.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    Error, Result,
    batch::Failure,
    github::{client::Client, pace::Cancel},
    index::{File, numbered},
    read,
    vault::{Progress, TransferResult, Vault},
};

/// Tries in a row that get no further.
const TRIES: u32 = 5;

/// A file to fetch and where to put it.
pub struct Wanted {
    pub file: File,
    pub to: PathBuf,
}

/// Turns a path from a vault into one below `folder`.
///
/// Windows gives meaning to characters that are ordinary elsewhere, which would
/// let a name lead out of the folder.
pub fn local_path(folder: &Path, path: &str) -> PathBuf {
    let mut local = folder.to_owned();
    for part in path.split('/') {
        if cfg!(windows) {
            let special = |c: char| c.is_control() || r#"<>:"\|?*"#.contains(c);
            local.push(part.replace(special, "_").trim_end_matches(['.', ' ']));
        } else {
            local.push(part);
        }
    }
    local
}

/// `path`, or the nearest numbered name if something is already there.
pub fn unused(path: &Path) -> PathBuf {
    let taken = |p: &Path| p.symlink_metadata().is_ok();
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return path.to_owned();
    };
    let mut free = path.to_owned();
    for n in 2.. {
        if !taken(&free) {
            break;
        }
        free = path.with_file_name(numbered(&name, n));
    }
    free
}

/// Counts what is written, and tells a full disk from a lost connection.
struct Out<'a> {
    file: fs::File,
    written: u64,
    problem: Option<Error>,
    progress: &'a Progress,
    cancel: &'a Cancel,
}

impl Write for Out<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self
            .cancel
            .check()
            .and_then(|()| Ok(self.file.write(bytes)?));
        match written {
            Ok(n) => {
                self.written += n as u64;
                self.progress.0.fetch_add(n as u64, Ordering::Relaxed);
                Ok(n)
            }
            Err(e) => {
                self.problem = Some(e.clone());
                Err(io::Error::other(e))
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn time(nanos: i64) -> SystemTime {
    let distance = Duration::from_nanos(nanos.unsigned_abs());
    let time = if nanos < 0 {
        UNIX_EPOCH.checked_sub(distance)
    } else {
        UNIX_EPOCH.checked_add(distance)
    };
    time.unwrap_or(UNIX_EPOCH)
}

impl Vault {
    /// Saves files, a few at a time, without replacing anything.
    ///
    /// Each one appears under its own name only once it is complete. A damaged
    /// file is reported and does not stop the others.
    pub fn download(
        &self,
        files: &[Wanted],
        at_once: usize,
        cancel: &Cancel,
        progress: &Progress,
    ) -> TransferResult {
        let client = self.repo.client.cancelled_by(cancel.clone());
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        // Also held while naming a finished file, so that two cannot clash.
        let result = Mutex::new(TransferResult {
            failures: Vec::new(),
            stopped: None,
        });
        let lock = || result.lock().unwrap_or_else(PoisonError::into_inner);

        std::thread::scope(|scope| {
            for _ in 0..at_once.clamp(1, 8).min(files.len()) {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let number = next.fetch_add(1, Ordering::Relaxed);
                        let Some(wanted) = files.get(number) else {
                            break;
                        };
                        let part = wanted.to.with_file_name(format!(".ghvault-{number}.part"));
                        let saved = self
                            .fetch(&client, wanted, &part, cancel, progress)
                            .and_then(|()| {
                                let _naming = lock();
                                Ok(fs::rename(&part, unused(&wanted.to))?)
                            });
                        let Err(e) = saved else { continue };
                        let _ = fs::remove_file(&part);
                        let only_this_file = matches!(
                            e,
                            Error::Corrupt
                                | Error::BadHeader(_)
                                | Error::BadLength
                                | Error::Conflict
                                | Error::Http { status: 404, .. }
                        );
                        if only_this_file {
                            lock().failures.push(Failure {
                                path: wanted.to.display().to_string(),
                                reason: e.to_string(),
                            });
                        } else {
                            stop.store(true, Ordering::Relaxed);
                            lock().stopped.get_or_insert(e);
                        }
                    }
                });
            }
        });
        result.into_inner().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fetches one file, carrying on from where a lost connection left it.
    fn fetch(
        &self,
        client: &Client,
        wanted: &Wanted,
        part: &Path,
        cancel: &Cancel,
        progress: &Progress,
    ) -> Result<()> {
        if let Some(folder) = part.parent() {
            fs::create_dir_all(folder)?;
        }
        let mut out = Out {
            file: fs::File::create(part)?,
            written: 0,
            problem: None,
            progress,
            cancel,
        };
        let (file, size) = (&wanted.file, wanted.file.size);
        let mut tries = 0;
        loop {
            cancel.check()?;
            let start = out.written;
            let read = read::read_range(
                self.store(),
                self.master(),
                self.index(),
                file,
                start..size,
                &mut out,
            );
            let Err(error) = read else { break };
            if let Some(problem) = out.problem.take() {
                return Err(problem);
            }
            let error = match error {
                // Not from writing, so it is the connection.
                Error::Io(why) => Error::Offline(why),
                other => other,
            };
            let may_pass = matches!(
                error,
                Error::Offline(_)
                    | Error::Http {
                        status: 403 | 429 | 500..,
                        ..
                    }
            );
            tries = if out.written > start { 1 } else { tries + 1 };
            if !may_pass || tries == TRIES {
                progress.0.fetch_sub(out.written, Ordering::Relaxed);
                return Err(error);
            }
            client.backoff(tries)?;
        }
        // Not every file system can keep the time, and the contents matter more.
        let _ = out.file.set_modified(time(file.modified));
        Ok(())
    }
}
