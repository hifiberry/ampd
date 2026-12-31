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
    /// The folder itself, as it was when it was listed.
    pub meta: Result<Metadata>,
    /// Sorted by name.
    pub entries: Result<Vec<Entry>>,
    /// The folder is still the one it was and not what a lost disk left
    /// behind. If not, the entries end where that was noticed.
    pub there: bool,
}

pub fn key(meta: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

fn is_there(path: &Path, meta: &Metadata) -> bool {
    std::fs::metadata(path).is_ok_and(|m| key(&m) == key(meta))
}

/// What the parent folder knew is too old to tell what the entries belong to:
/// a disk may have been mounted here since.
pub fn list(path: &Path) -> Listing {
    let mut listing = try_list(path);
    // Mounted or unmounted while we looked.
    for _ in 0..2 {
        if listing.there {
            break;
        }
        listing = try_list(path);
    }
    listing
}

fn try_list(path: &Path) -> Listing {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return Listing { entries: Err(e.kind().into()), meta: Err(e), there: true },
    };
    let mut there = true;
    let entries = std::fs::read_dir(path).and_then(|dir| {
        let mut entries = vec![];
        // What a file is comes along with its name from most servers, and is
        // only remembered for a moment.
        for e in dir {
            let e = e?;
            let mut found = std::fs::metadata(e.path());
            if found.as_ref().is_err_and(|e| e.kind() == ErrorKind::NotFound) {
                // Deleted just now, or everything around it is gone. Asked at
                // once, and then again for the file: a share that was away for
                // a moment looks as if nothing had been.
                there = is_there(path, &meta);
                found = std::fs::metadata(e.path());
            }
            entries.push(Entry { name: e.file_name(), linked: e.file_type().is_ok_and(|t| t.is_symlink()), meta: found });
            if !there {
                break;
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    });
    there = there && is_there(path, &meta);
    Listing { meta: Ok(meta), entries, there }
}

struct Job {
    path: PathBuf,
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
                    let _ = job.to.send(list(&job.path));
                }
            });
        }
        ahead
    }

    /// Ask for several folders; the first is needed first.
    pub fn ask(&self, folders: Vec<PathBuf>) -> Vec<Receiver<Listing>> {
        let (jobs, answers): (Vec<_>, Vec<_>) = folders.into_iter().map(|path| {
            let (to, answer) = sync_channel(1);
            (Job { path, to }, answer)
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
