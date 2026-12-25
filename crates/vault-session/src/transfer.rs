//! An upload or download under way, shared by the thread doing it and the
//! window showing it.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use vault_core::{
    batch::{Batch, Failure},
    github::pace::Cancel,
    vault::Progress,
};

enum Kind {
    Upload(Arc<Batch>),
    Download,
    Compact,
    Empty,
}

pub struct Job {
    /// What is being moved.
    pub name: String,
    pub cancel: Cancel,
    pub progress: Progress,
    /// Bytes to move, as counted by `progress`.
    total: u64,
    /// Bytes of the user's files.
    pub size: u64,
    kind: Kind,
}

impl Job {
    pub fn upload(name: &str, batch: &Arc<Batch>) -> Self {
        Self {
            name: name.to_owned(),
            cancel: Cancel::default(),
            progress: Progress::default(),
            total: batch.stored_total(),
            size: batch.total(),
            kind: Kind::Upload(batch.clone()),
        }
    }

    pub fn download(name: &str, size: u64) -> Self {
        Self {
            name: name.to_owned(),
            cancel: Cancel::default(),
            progress: Progress::default(),
            total: size,
            size,
            kind: Kind::Download,
        }
    }

    /// `size` is how much has to be moved.
    pub fn compact(size: u64) -> Self {
        Self {
            kind: Kind::Compact,
            ..Self::download("", size)
        }
    }

    /// Moving `size` bytes out of the repository `name`.
    pub fn empty(name: &str, size: u64) -> Self {
        Self {
            kind: Kind::Empty,
            ..Self::download(name, size)
        }
    }

    pub fn title(&self) -> String {
        match self.kind {
            Kind::Upload(_) => format!("Uploading {}", self.name),
            Kind::Download => format!("Downloading {}", self.name),
            Kind::Compact => "Compacting your vault".into(),
            Kind::Empty => format!("Removing {}", self.name),
        }
    }

    /// What happens if it is interrupted.
    pub fn note(&self) -> &'static str {
        match self.kind {
            Kind::Upload(_) => {
                "If this stops, finished assets are kept. Add the same files again to carry on."
            }
            Kind::Download => "",
            Kind::Empty => "Files are deleted from it only after they are stored again.",
            Kind::Compact => "Old assets are deleted only after their contents are stored again.",
        }
    }

    pub fn left(&self) -> u64 {
        self.total.saturating_sub(self.progress.sent())
    }

    /// From 0 to 1.
    pub fn done(&self) -> f64 {
        match self.total {
            0 => 1.0,
            total => (self.progress.sent() as f64 / total as f64).min(1.0),
        }
    }

    /// How much of each new asset has been sent.
    pub fn arriving(&self) -> Option<Vec<f32>> {
        match &self.kind {
            Kind::Upload(batch) => Some(batch.sent().collect()),
            _ => None,
        }
    }
}

/// How a transfer ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub title: String,
    pub note: String,
    pub failures: Vec<Failure>,
    /// Whether it got to the end. Some files may have been left out even so.
    pub complete: bool,
}

/// Works out the speed over the last few seconds.
#[derive(Default)]
pub struct Meter(VecDeque<(Instant, u64)>);

impl Meter {
    const WINDOW: Duration = Duration::from_secs(10);

    /// Records the bytes moved so far. Returns bytes a second once known.
    pub fn speed(&mut self, now: Instant, moved: u64) -> Option<u64> {
        // A failed try takes bytes back, which is not a speed.
        if self.0.back().is_some_and(|(_, last)| moved < *last) {
            self.0.clear();
        }
        self.0.push_back((now, moved));
        while let Some((time, _)) = self.0.get(1)
            && now.duration_since(*time) >= Self::WINDOW
        {
            self.0.pop_front();
        }
        let (start, first) = self.0.front()?;
        let time = now.duration_since(*start);
        (time >= Duration::from_secs(1))
            .then(|| ((moved - first) as f64 / time.as_secs_f64()) as u64)
    }
}

/// Time left, such as `about 3 min left`.
pub fn time_left(bytes: u64, speed: u64) -> Option<String> {
    let seconds = bytes.checked_div(speed)?;
    Some(match seconds.div_ceil(60) {
        0 | 1 => "less than a minute left".into(),
        m @ 2..60 => format!("about {m} min left"),
        m @ 60..2880 => format!("about {} h {} min left", m / 60, m % 60),
        m => format!("about {} days left", m / 1440),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_follows_the_last_few_seconds() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut meter = Meter::default();
        assert_eq!(meter.speed(start, 0), None);
        for s in 1..=20 {
            assert_eq!(meter.speed(at(s), s * 100), Some(100));
        }
        for s in 21..=40 {
            meter.speed(at(s), 2000);
        }
        assert_eq!(meter.speed(at(41), 2000), Some(0));
        assert_eq!(meter.speed(at(42), 500), None, "a try failed");
    }

    #[test]
    fn time_left_reads_naturally() {
        assert_eq!(time_left(100, 0), None);
        for (seconds, text) in [
            (5, "less than a minute left"),
            (61, "about 2 min left"),
            (3 * 3600 + 60, "about 3 h 1 min left"),
            (5 * 86400, "about 5 days left"),
        ] {
            assert_eq!(time_left(seconds * 10, 10).unwrap(), text);
        }
    }
}
