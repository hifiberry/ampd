//! The music library: scanned from the music folder, kept in SQLite, queried
//! from disk so that memory does not grow with the collection.

mod ahead;
mod cover;
mod db;
mod enrich;
mod guess;
mod progress;
mod query;
mod scan;
mod select;
mod split;
mod tags;
mod text;
mod types;

pub use cover::Image;
pub(crate) use db::{is_damage, put_aside};
pub use select::{pattern, Entry, Filter, Match, Sort, Tag};
pub use split::DEFAULT_SEPARATORS;
pub use types::*;

use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::broadcast;

/// Idle read connections worth keeping; each holds a page cache.
const MAX_IDLE_READERS: usize = 4;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("a scan is already running")]
    ScanRunning,
    #[error("another scan was asked for")]
    Interrupted,
    #[error("the check found too much to be silent about")]
    Outgrown,
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone)]
pub struct Config {
    pub music_dir: PathBuf,
    pub db: PathBuf,
    /// Where an album artist naming several artists is split.
    pub separators: Vec<String>,
}

impl Config {
    pub fn new(music_dir: impl Into<PathBuf>, db: impl Into<PathBuf>) -> Config {
        Config {
            music_dir: music_dir.into(),
            db: db.into(),
            separators: DEFAULT_SEPARATORS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

/// What a scan looks into.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Full,
    /// Only folders whose time has changed.
    Quick,
    /// Everything, after a quick scan. Nobody is told or waits for it.
    Check,
}

pub struct Library {
    config: Config,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    events: broadcast::Sender<Event>,
    scanning: AtomicBool,
    /// The scan that runs is the check after another one, of which nobody is
    /// told and which ends when it is in the way.
    checking: AtomicBool,
    interrupt: AtomicBool,
    /// Whether the check has changed something.
    stored: AtomicBool,
    damaged: AtomicBool,
    progress: Mutex<Option<progress::Progress>>,
    last_scan: Mutex<Option<LastScan>>,
    /// When the last scan ended, in seconds since 1970.
    updated: AtomicU64,
    requested: Mutex<Requested>,
}

/// Scans asked for with [`Library::request_scan`].
#[derive(Default)]
struct Requested {
    running: bool,
    again: bool,
    /// Look into every folder afterwards, even if that was done today.
    check: bool,
    /// How many checks in a row were interrupted.
    cut: u32,
}

/// A start looks into every folder only if that was not done for so long.
const CHECK_AFTER_S: u64 = 24 * 3600;
const MAX_CUT: u32 = 3;

fn unix(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Library {
    pub fn open(config: Config) -> Result<Library> {
        let changed = std::fs::metadata(&config.db).ok().and_then(|m| m.modified().ok());
        let mut writer = db::open_or_rebuild(&config.db)?;
        match db::use_separators(&mut writer, &config.separators) {
            Err(e) if db::is_damage(&e) => {
                drop(writer);
                db::mark_damaged(&config.db);
                writer = db::open_or_rebuild(&config.db)?;
                db::use_separators(&mut writer, &config.separators)?;
            }
            result => result?,
        }
        Ok(Library {
            config,
            writer: Mutex::new(writer),
            readers: Mutex::new(Vec::new()),
            events: broadcast::channel(64).0,
            scanning: AtomicBool::new(false),
            checking: AtomicBool::new(false),
            interrupt: AtomicBool::new(false),
            stored: AtomicBool::new(false),
            damaged: AtomicBool::new(false),
            progress: Mutex::default(),
            last_scan: Mutex::default(),
            updated: AtomicU64::new(changed.map_or(0, unix)),
            requested: Mutex::default(),
        })
    }

    pub fn music_dir(&self) -> &Path {
        &self.config.music_dir
    }

    pub fn is_scanning(&self) -> bool {
        self.scanning.load(Ordering::SeqCst) && !self.checking.load(Ordering::SeqCst)
    }

    /// What the running scan does and how far it is, and how the last one went.
    pub fn scan_progress(&self) -> ScanProgress {
        let now = self.progress(|p| p.show(std::time::Instant::now())).unwrap_or_default();
        let last = self.last_scan.lock().unwrap_or_else(|e| e.into_inner()).clone();
        ScanProgress { last, ..now }
    }

    /// Do something with the state of the running scan, if there is one.
    fn progress<T>(&self, f: impl FnOnce(&mut progress::Progress) -> T) -> Option<T> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(f)
    }

    /// A scan found the database damaged. It is rebuilt when the library is
    /// opened the next time.
    pub fn is_damaged(&self) -> bool {
        self.damaged.load(Ordering::SeqCst)
    }

    /// When the last scan ended, in seconds since 1970.
    pub fn updated(&self) -> u64 {
        self.updated.load(Ordering::Relaxed)
    }

    /// Scan in the background. A request made while a scan runs starts one more
    /// when it ends: the change it is about may be in a folder already passed.
    ///
    /// The scan looks only into folders whose time has changed, which finds
    /// new, deleted and renamed files. Programs that write tags into the file
    /// as it is do not change the folder, so a check of all files follows.
    pub fn request_scan(self: &Arc<Self>) {
        self.request(true);
    }

    /// The same, but with the check only once a day.
    pub fn scan_at_start(self: &Arc<Self>) {
        self.request(false);
    }

    fn request(self: &Arc<Self>, check: bool) {
        let lib = self.clone();
        let mut requested = self.requested.lock().unwrap_or_else(|e| e.into_inner());
        requested.check |= check;
        if requested.running {
            requested.again = true;
            self.interrupt.store(true, Ordering::SeqCst);
            return;
        }
        requested.running = true;
        self.interrupt.store(false, Ordering::SeqCst);
        std::thread::spawn(move || loop {
            lib.scan_and_check();
            let mut requested = lib.requested.lock().unwrap_or_else(|e| e.into_inner());
            requested.running = std::mem::take(&mut requested.again);
            lib.interrupt.store(false, Ordering::SeqCst);
            if !requested.running {
                break;
            }
        });
    }

    fn scan_and_check(&self) {
        let (asked, cut) = {
            let mut requested = self.requested.lock().unwrap_or_else(|e| e.into_inner());
            (std::mem::take(&mut requested.check), requested.cut)
        };
        if asked && let Err(e) = db::forget_checked(&self.writer()) {
            log::error!("cannot ask for a check: {e}");
        }
        // Somebody who asks all the time would never get the check.
        let kind = if cut < MAX_CUT { Kind::Quick } else { Kind::Full };
        let result = self.run(kind).and_then(|(_, passed)| {
            let now = unix(std::time::SystemTime::now());
            let last = self.read(|conn| Ok(db::checked(conn)?))?;
            // A clock that was wrong must not put it off for years.
            let due = last.is_none_or(|last| last > now || now - last >= CHECK_AFTER_S);
            // Nothing was passed over if the scan itself was the check.
            if passed > 0 && due { self.run(Kind::Check).map(drop) } else { Ok(()) }
        });
        let result = match result {
            Err(Error::Outgrown) => self.run(Kind::Full).map(drop),
            result => result,
        };
        let interrupted = matches!(result, Err(Error::Interrupted));
        if let Err(e) = result && !interrupted {
            log::error!("scan failed: {e}");
        }
        let mut requested = self.requested.lock().unwrap_or_else(|e| e.into_inner());
        requested.cut = if interrupted { requested.cut + 1 } else { 0 };
    }

    /// Everything that happens from now on. A receiver that falls behind is
    /// told so and should read the library's version again.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn emit(&self, event: Event) {
        // No receiver is not an error.
        let _ = self.events.send(event);
    }

    /// A poisoned lock means another thread panicked. SQLite rolls back what
    /// that thread left unfinished, so the connection is still good.
    fn writer(&self) -> MutexGuard<'_, Connection> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` on a read connection. Reads never wait for a running scan.
    fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let idle = self.readers.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let conn = match idle {
            Some(conn) => conn,
            None => db::open_reader(&self.config.db)?,
        };
        let result = f(&conn);
        if result.is_ok() {
            let mut idle = self.readers.lock().unwrap_or_else(|e| e.into_inner());
            if idle.len() < MAX_IDLE_READERS {
                idle.push(conn);
            }
        }
        result
    }

    /// Announce a committed change.
    fn announce(&self, version: String, generation: String) {
        self.emit(Event::Changed { version, generation });
    }
}
