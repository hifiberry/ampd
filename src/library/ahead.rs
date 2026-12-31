//! Listing folders a few at a time. A share answers several questions sooner
//! than one after the other; the walk itself still goes in order.

use std::collections::VecDeque;
use std::fs::Metadata;
use std::io::{ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

pub struct Entry {
    pub name: std::ffi::OsString,
    pub linked: bool,
    pub meta: Result<Metadata>,
}

pub struct Listing {
    /// Sorted by name.
    pub entries: Result<Vec<Entry>>,
    /// The folder is still the one it was and not what a lost disk left
    /// behind. Only looked at if something is missing.
    pub there: bool,
}

pub fn is_there(path: &Path, meta: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == (meta.dev(), meta.ino()))
}

pub fn list(path: &Path, meta: &Metadata) -> Listing {
    let entries = std::fs::read_dir(path).and_then(|dir| {
        // What a file is comes along with its name from most servers, and is
        // only remembered for a moment.
        let mut entries = dir
            .map(|e| e.map(|e| Entry {
                name: e.file_name(),
                linked: e.file_type().is_ok_and(|t| t.is_symlink()),
                meta: std::fs::metadata(e.path()),
            }))
            .collect::<Result<Vec<_>>>()?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    });
    let missing = |e: &Entry| e.meta.as_ref().is_err_and(|e| e.kind() == ErrorKind::NotFound);
    let there = match &entries {
        Ok(e) if e.is_empty() || e.iter().any(missing) => is_there(path, meta),
        _ => true,
    };
    Listing { entries, there }
}

struct Job {
    path: PathBuf,
    meta: Metadata,
    to: SyncSender<Listing>,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    closed: bool,
}

/// Ends its threads when dropped.
#[derive(Default)]
pub struct Ahead(Arc<(Mutex<Queue>, Condvar)>);

fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue.lock().unwrap_or_else(|e| e.into_inner())
}

impl Ahead {
    pub fn start<'s>(scope: &'s std::thread::Scope<'s, '_>, threads: usize) -> Ahead {
        let ahead = Ahead::default();
        for _ in 0..threads {
            let shared = ahead.0.clone();
            scope.spawn(move || {
                let (queue, changed) = &*shared;
                loop {
                    let mut waiting = lock(queue);
                    let job = loop {
                        if waiting.closed {
                            return;
                        }
                        // The latest are the deepest, and needed first.
                        match waiting.jobs.pop_back() {
                            Some(job) => break job,
                            None => waiting = changed.wait(waiting).unwrap_or_else(|e| e.into_inner()),
                        }
                    };
                    drop(waiting);
                    let _ = job.to.send(list(&job.path, &job.meta));
                }
            });
        }
        ahead
    }

    /// Ask for several folders; the first is needed first.
    pub fn ask(&self, folders: Vec<(PathBuf, Metadata)>) -> Vec<Receiver<Listing>> {
        let (jobs, answers): (Vec<_>, Vec<_>) = folders.into_iter().map(|(path, meta)| {
            let (to, answer) = sync_channel(1);
            (Job { path, meta, to }, answer)
        }).unzip();
        lock(&self.0.0).jobs.extend(jobs.into_iter().rev());
        self.0.1.notify_all();
        answers
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        lock(&self.0.0).closed = true;
        self.0.1.notify_all();
    }
}
