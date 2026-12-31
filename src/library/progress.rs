//! How far a scan is, what it does now, and how long it still takes.

use super::types::{ScanProgress, ScanSong};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The remaining time follows from the pace of the last minutes: a folder on
/// a slow share or of large files must not spoil it for the whole scan.
const PACE: Duration = Duration::from_secs(300);
const SAMPLE_EVERY: Duration = Duration::from_secs(3);
/// Less than this is no pace yet.
const PACE_MIN: Duration = Duration::from_secs(6);

pub struct Progress {
    began: Instant,
    started: u64,
    /// Music files the last complete scan found.
    known: Option<u64>,
    found: u64,
    counted: bool,
    to_read: u64,
    read: u64,
    unreadable: u64,
    folder: String,
    reading: Vec<String>,
    song: Option<ScanSong>,
    /// When how many files were dealt with.
    samples: VecDeque<(Instant, u64)>,
}

impl Progress {
    pub fn new(now: Instant, started: u64, known: Option<u64>) -> Progress {
        Progress {
            began: now, started, known, found: 0, counted: false, to_read: 0, read: 0, unreadable: 0,
            folder: String::new(), reading: vec![], song: None, samples: VecDeque::from([(now, 0)]),
        }
    }

    pub fn folder(&mut self, path: &str) {
        self.folder = path.to_string();
    }

    /// Another music file; `read` says whether its tags have to be read.
    pub fn found(&mut self, now: Instant, read: bool) {
        self.found += 1;
        self.to_read += u64::from(read);
        self.sample(now);
    }

    /// The files of a folder that did not change.
    pub fn passed(&mut self, now: Instant, files: usize) {
        self.found += files as u64;
        self.sample(now);
    }

    /// All folders are looked through.
    pub fn counted(&mut self, now: Instant) {
        self.counted = true;
        self.folder.clear();
        // Passing files that did not change is much faster than reading.
        self.samples = VecDeque::from([(now, self.dealt_with())]);
    }

    pub fn begin(&mut self, path: &str) {
        self.reading.push(path.to_string());
    }

    /// `song` is None if the file could not be read.
    pub fn end(&mut self, now: Instant, path: &str, song: Option<ScanSong>) {
        self.reading.retain(|p| p != path);
        self.read += 1;
        match song {
            Some(song) => self.song = Some(song),
            None => self.unreadable += 1,
        }
        self.sample(now);
    }

    pub fn files(&self) -> u64 {
        self.found
    }

    fn dealt_with(&self) -> u64 {
        self.found - (self.to_read - self.read)
    }

    fn sample(&mut self, now: Instant) {
        if self.samples.back().is_none_or(|(at, _)| now.duration_since(*at) >= SAMPLE_EVERY) {
            self.samples.push_back((now, self.dealt_with()));
            while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= PACE {
                self.samples.pop_front();
            }
        }
    }

    /// None while nobody can know. With more files than the last time it is
    /// open how many there will be.
    fn total(&self) -> Option<u64> {
        if self.counted { Some(self.found) } else { self.known.filter(|known| *known > self.found) }
    }

    pub fn show(&self, now: Instant) -> ScanProgress {
        let done = self.dealt_with();
        let total = self.total();
        let percent = total.map(|t| if t == 0 { 100.0 } else { (done as f64 / t as f64 * 1000.0).floor() / 10.0 });
        let remaining_s = total.and_then(|t| {
            let (since, before) = *self.samples.front()?;
            let passed = now.duration_since(since);
            if t == done {
                return Some(0);
            }
            (passed >= PACE_MIN && done > before)
                .then(|| ((t - done) as f64 * passed.as_secs_f64() / (done - before) as f64).ceil() as u64)
        });
        ScanProgress {
            running: true,
            started: Some(self.started),
            elapsed_s: now.duration_since(self.began).as_secs(),
            files_found: self.found,
            counted: self.counted,
            to_read: self.to_read,
            read: self.read,
            unreadable: self.unreadable,
            percent,
            remaining_s,
            folder: (!self.counted).then(|| self.folder.clone()),
            reading: self.reading.clone(),
            song: self.song.clone(),
            last: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, s: u64) -> Instant {
        start + Duration::from_secs(s)
    }

    #[test]
    fn a_first_scan_has_no_percentage_until_the_files_are_counted() {
        let t = Instant::now();
        let mut p = Progress::new(t, 0, None);
        (0..100).for_each(|_| p.found(at(t, 1), true));
        (0..10).for_each(|i| p.end(at(t, 2 + i), "x", None));
        let shown = p.show(at(t, 12));
        assert_eq!((shown.percent, shown.remaining_s), (None, None));
        p.counted(at(t, 12));
        assert_eq!(p.show(at(t, 12)).percent, Some(10.0));
        assert_eq!(p.show(at(t, 12)).remaining_s, None, "no pace yet");
        // One every 2 s: 80 left take 160 s.
        (1..=10).for_each(|i| p.end(at(t, 12 + 2 * i), "x", None));
        let shown = p.show(at(t, 32));
        assert_eq!((shown.percent, shown.remaining_s, shown.elapsed_s), (Some(20.0), Some(160), 32));
    }

    #[test]
    fn a_later_scan_knows_from_the_start_how_many_there_were() {
        let t = Instant::now();
        let mut p = Progress::new(t, 0, Some(1000));
        (1..=500).for_each(|i| p.found(at(t, i / 50), false));
        let shown = p.show(at(t, 10));
        assert_eq!((shown.percent, shown.remaining_s), (Some(50.0), Some(10)));
        (0..500).for_each(|_| p.found(at(t, 20), false));
        assert_eq!(p.show(at(t, 20)).percent, None, "it may be any number now");
        p.counted(at(t, 21));
        let shown = p.show(at(t, 21));
        assert_eq!((shown.percent, shown.remaining_s), (Some(100.0), Some(0)));
    }

    #[test]
    fn the_remaining_time_follows_the_pace_of_the_last_minutes() {
        let t = Instant::now();
        let mut p = Progress::new(t, 0, None);
        (0..10_000).for_each(|_| p.found(t, true));
        p.counted(t);
        // An hour at one a second, then ten a second.
        (1..=3600).for_each(|s| p.end(at(t, s), "x", None));
        (1..=400).for_each(|s| (0..10).for_each(|_| p.end(at(t, 3600 + s), "x", None)));
        let left = p.show(at(t, 4000)).remaining_s.unwrap();
        assert!((235..=245).contains(&left), "{left}");
    }

    #[test]
    fn an_empty_folder_is_done() {
        let t = Instant::now();
        let mut p = Progress::new(t, 0, None);
        p.counted(t);
        assert_eq!(p.show(t).percent, Some(100.0));
    }
}
