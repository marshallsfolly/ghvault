//! Talking to whoever runs the program.

use std::{
    io::{IsTerminal, Write},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use vault_core::github::pace::Cancel;
use vault_session::{
    flow::Secret,
    text::size,
    transfer::{Job, Meter, time_left},
};

use crate::Result;

const TICK: Duration = Duration::from_millis(500);

/// Everything the program needs a person for, so that tests can stand in.
pub trait Ask {
    /// Reads a passphrase without showing it.
    fn secret(&mut self, prompt: &str) -> Result<Secret>;
    fn confirm(&mut self, question: &str) -> Result<bool>;
    /// Tells the user something that is not the result itself.
    fn say(&mut self, text: &str);
    /// Shows how a job goes until the result is dropped.
    fn watch(&mut self, job: &Arc<Job>) -> Option<Watch>;
    /// Lets Ctrl+C cancel this from now on.
    fn on_interrupt(&mut self, cancel: &Cancel);
}

/// The real thing. Uses standard error, so that results can be redirected.
#[derive(Default)]
pub struct Terminal {
    interrupt: Option<Arc<Mutex<Cancel>>>,
}

impl Ask for Terminal {
    fn secret(&mut self, prompt: &str) -> Result<Secret> {
        // It asks the terminal itself, even if input is redirected.
        rpassword::prompt_password(prompt)
            .map(Into::into)
            .map_err(|_| {
                "There is no terminal to ask for the passphrase. Use --passphrase-command or \
                 --passphrase-file."
                    .into()
            })
    }

    fn confirm(&mut self, question: &str) -> Result<bool> {
        if !std::io::stdin().is_terminal() {
            return Err("There is no terminal to ask first. Add --yes to go ahead.".into());
        }
        eprint!("{question} [y/N] ");
        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?;
        Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
    }

    fn say(&mut self, text: &str) {
        eprintln!("{text}");
    }

    fn watch(&mut self, job: &Arc<Job>) -> Option<Watch> {
        std::io::stderr()
            .is_terminal()
            .then(|| Watch::start(job.clone()))
    }

    fn on_interrupt(&mut self, cancel: &Cancel) {
        if let Some(current) = &self.interrupt {
            *current.lock().unwrap_or_else(PoisonError::into_inner) = cancel.clone();
            return;
        }
        let current = Arc::new(Mutex::new(cancel.clone()));
        let (shared, again) = (current.clone(), AtomicBool::new(false));
        let handler = move || {
            // The second time means now.
            if again.swap(true, Ordering::Relaxed) {
                std::process::exit(130);
            }
            eprintln!("\nStopping. Press Ctrl+C again to stop at once.");
            shared
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cancel();
        };
        // Without it Ctrl+C ends the program, which loses nothing either.
        if ctrlc::set_handler(handler).is_ok() {
            self.interrupt = Some(current);
        }
    }
}

/// Draws a line of progress until it is dropped.
pub struct Watch {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    fn start(job: Arc<Job>) -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let mut meter = Meter::default();
            while stopped.recv_timeout(TICK) == Err(mpsc::RecvTimeoutError::Timeout) {
                let speed = meter.speed(Instant::now(), job.progress.sent());
                eprint!("\r\x1b[K{}", progress(&job, speed));
                let _ = std::io::stderr().flush();
            }
            eprint!("\r\x1b[K");
        });
        Self {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn progress(job: &Job, speed: Option<u64>) -> String {
    let pace = match speed {
        None => String::new(),
        Some(0) => ", waiting for GitHub".into(),
        Some(speed) => format!(", {}/s", size(speed)),
    };
    // Compacting does not know beforehand how much there is to do.
    if job.size == 0 {
        return format!("{}: {}{pace}", job.title(), size(job.progress.sent()));
    }
    let done = job.done();
    let left = speed.and_then(|speed| time_left(job.left(), speed));
    let left = left.map(|left| format!(", {left}")).unwrap_or_default();
    let moved = (job.size as f64 * done) as u64;
    format!(
        "{}: {}%, {} of {}{pace}{left}",
        job.title(),
        (done * 100.0) as u32,
        size(moved),
        size(job.size)
    )
}
