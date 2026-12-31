//! Bringing the database in line with the music folder.
//!
//! One thread walks the folders, a few read tags, and the calling thread
//! writes. A new song is stored as soon as it is found, as what its name says;
//! its tags follow. The first scan reads no tags before all songs are listed:
//! that takes minutes, the tags of a large share take hours.
//!
//! The walk runs ahead and leaves its list in a file, so that it is soon
//! known how much there is to do. Files are committed in batches, so songs show up while a long scan
//! runs and an interrupted scan goes on where it stopped.

use super::ahead::{self, Ahead, Entry, Listing};
use super::tags::{self, Tags};
use super::text::{album_folder, pack, stable_id};
use super::{db::{self, Leaf}, guess, *};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::Metadata;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::time::{Duration, Instant};

/// Reading tags waits for the disk or the network more than for the CPU.
const TAG_READERS: usize = 4;
/// Folders listed at the same time, and at most in advance in one folder.
const LISTERS: usize = 8;
const AHEAD: usize = 32;
/// With as many new songs their tags wait until all are listed, as in the
/// first scan: somebody connected a share.
const MANY_NEW: usize = 500;
const BATCH: usize = 500;
const BATCH_TIME: Duration = Duration::from_secs(3);
const LOG_EVERY: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct File {
    path: String,
    mtime: i64,
    size: i64,
    playable: bool,
}

enum Found {
    /// New, and known by its name alone.
    Listed(File, Tags),
    /// None if it could not be read.
    Read(File, Option<Tags>),
    /// All songs are listed.
    End,
}

/// The files still to be read, in a file of their own: the walk is far ahead
/// of the readers, and a few hundred thousand paths are a lot of memory.
///
/// With `hold` the readers get nothing before [`ListWriter::release`].
fn list(db: &Path, hold: bool) -> std::io::Result<(ListWriter, ListReader)> {
    let path = db::with_suffix(db, ".scan");
    let write = std::fs::File::create(&path)?;
    let read = std::fs::File::open(&path);
    // It goes with the last of the two that is closed, whatever happens.
    std::fs::remove_file(&path)?;
    let (added, waiting) = channel();
    Ok((ListWriter { file: write, added, held: hold.then_some(0) }, ListReader { file: BufReader::new(read?), waiting }))
}

struct ListWriter {
    file: std::fs::File,
    /// One for each complete line.
    added: Sender<()>,
    held: Option<u64>,
}

impl ListWriter {
    fn add(&mut self, f: &File) -> std::io::Result<()> {
        // A path has no line breaks, see [`Walk::folder`].
        self.file.write_all(format!("{} {} {} {}\n", f.mtime, f.size, u8::from(f.playable), f.path).as_bytes())?;
        if let Some(held) = &mut self.held {
            *held += 1;
            return Ok(());
        }
        self.added.send(()).map_err(|_| ErrorKind::BrokenPipe.into())
    }

    /// From now on the readers get nothing until [`Self::release`].
    fn hold(&mut self) {
        self.held.get_or_insert(0);
    }

    fn release(&mut self) {
        for _ in 0..self.held.take().unwrap_or(0) {
            if self.added.send(()).is_err() {
                break;
            }
        }
    }
}

struct ListReader {
    file: BufReader<std::fs::File>,
    waiting: Receiver<()>,
}

impl ListReader {
    /// Waits for the walk. None at its end.
    fn next(&mut self) -> Option<std::io::Result<File>> {
        self.waiting.recv().ok()?;
        let mut line = String::new();
        if let Err(e) = self.file.read_line(&mut line) {
            return Some(Err(e));
        }
        let mut parts = line.trim_end_matches('\n').splitn(4, ' ');
        let mut part = || parts.next().unwrap_or_default();
        let (mtime, size, playable, path) = (part().parse(), part().parse(), part() == "1", part().to_string());
        Some(match (mtime, size) {
            (Ok(mtime), Ok(size)) if !path.is_empty() => Ok(File { path, mtime, size, playable }),
            _ => Err(std::io::Error::other("the list of files to read is damaged")),
        })
    }
}

struct Walk<'a> {
    lib: &'a Library,
    root: &'a Path,
    db: &'a Connection,
    jobs: ListWriter,
    results: SyncSender<std::io::Result<Found>>,
    /// How many songs were new.
    new: usize,
    check: bool,
    /// Folders that need no look inside if their time is this one.
    trusted: HashMap<String, Leaf>,
    /// The same for the next scan. Only folders without others in them: the
    /// time of a folder says nothing about what is further below.
    folders: HashMap<String, Leaf>,
    /// The folders passed over, and how many songs are in them.
    passed: HashSet<String>,
    passed_songs: u64,
    /// How many songs were found, in the folders looked into.
    songs: u64,
    /// By device, see `keeps_times`.
    kept: HashMap<u64, bool>,
    /// How many files must be read.
    to_read: usize,
    seen: HashSet<i64>,
    /// Folders whose songs must be kept: we could not look inside.
    unavailable: Vec<String>,
    /// Folders that were on another disk than the folder around them.
    mounts: HashSet<String>,
    /// The same as this scan finds it.
    mounted: HashSet<String>,
    ahead: Ahead,
    /// The links and mounts we are in; their names are not about music.
    bases: Vec<String>,
    /// (device, inode) of the folders we are in, against links in a circle.
    inside: Vec<(u64, u64)>,
}

fn mtime(m: &Metadata) -> i64 {
    m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec())
}

/// `mounts` is what /proc/self/mountinfo says. "fuseblk" may be exFAT as well.
fn is_fat(mounts: &str, dev: u64) -> bool {
    let (major, minor) = (((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff), (dev & 0xff) | ((dev >> 12) & !0xff));
    let device = format!("{major}:{minor}");
    mounts.lines().any(|line| {
        line.split(' ').nth(2) == Some(device.as_str())
            && line.split_once(" - ").and_then(|(_, fs)| fs.split(' ').next()).is_some_and(|fs| ["vfat", "msdos", "exfat", "fuseblk"].contains(&fs))
    })
}

fn is_under(path: &str, dir: &str) -> bool {
    dir.is_empty() || path.strip_prefix(dir).is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// Whether nothing has happened for a while. A file that is still being copied
/// changes without a change to its folder, and two changes at almost the same
/// time look like one.
fn is_settled(mtime: i64) -> bool {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64);
    now.saturating_sub(mtime) > 600_000_000_000
}

/// The protocol and our tables are made of lines.
fn hidden(name: &std::ffi::OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let name = name.as_bytes();
    name.starts_with(b".") || name.iter().any(|b| [b'\n', 0x1f].contains(b))
}

impl Walk<'_> {
    /// Gone from a folder that is still the one we are in?
    fn is_deleted(&self, rel: &str) -> bool {
        let gone = std::fs::metadata(self.root.join(rel)).is_err_and(|e| e.kind() == ErrorKind::NotFound);
        let around = std::fs::metadata(self.root.join(db::dir_of(rel)));
        gone && around.is_ok_and(|m| self.inside.last() == Some(&ahead::key(&m)))
    }

    /// `around` is the device of the folder this one is in.
    fn folder(&mut self, rel: &str, meta: &Metadata, linked: bool, around: u64, listing: Option<Receiver<Listing>>) -> Result<()> {
        if self.inside.contains(&ahead::key(meta)) {
            return Ok(());
        }
        if self.check && self.lib.interrupt.load(Ordering::SeqCst) {
            return Err(Error::Interrupted);
        }
        self.lib.progress(|p| p.folder(rel));
        // The walk goes on in order, so nobody else waits for an answer.
        let listing = listing.and_then(|l| l.recv().ok()).unwrap_or_else(|| ahead::list(&self.root.join(rel)));
        let there = listing.there;
        let (now, entries) = match (listing.meta, listing.entries) {
            (Ok(now), Ok(entries)) => (now, entries),
            (_, Err(e)) | (Err(e), _) => {
                if e.kind() != ErrorKind::NotFound || linked || !self.is_deleted(rel) {
                    log::warn!("cannot read {rel}: {e}");
                    self.unavailable.push(rel.to_string());
                }
                return Ok(());
            }
        };
        let key = ahead::key(&now);
        if self.inside.contains(&key) {
            return Ok(());
        }
        // A network share is linked into the music folder, a disk may be
        // mounted there. Not mounted, the folder is empty.
        let left = entries.is_empty() && meta.dev() != around;
        let mounted = !linked && (key.0 != around || left);
        let lost = !mounted && self.mounts.contains(rel);
        if entries.is_empty() && (linked || lost || !there || key != ahead::key(meta)) || (!there && !entries.is_empty()) {
            self.unavailable.push(rel.to_string());
        }
        if mounted || (lost && entries.is_empty()) {
            self.mounted.insert(rel.to_string());
        }
        if linked || mounted {
            self.bases.push(rel.to_string());
        }
        self.inside.push(key);
        // A link can lead elsewhere tomorrow without a change here.
        let simple = |e: &Entry| hidden(&e.name) || (!e.linked && e.meta.as_ref().is_ok_and(|m| !m.is_dir() && is_settled(mtime(m))));
        let leaf = !linked && !mounted && !lost && there && self.keeps_times(key.0) && is_settled(mtime(&now)) && entries.iter().all(simple);
        let songs = self.songs;
        // Another disk is always looked into: it may be another one today.
        let unchanged: Vec<bool> = entries.iter().map(|e| {
            let Some(name) = e.name.to_str().filter(|_| !self.trusted.is_empty() && !e.linked) else { return false };
            let path = if rel.is_empty() { name.to_string() } else { format!("{rel}/{name}") };
            e.meta.as_ref().is_ok_and(|m| m.is_dir() && m.dev() == key.0 && self.trusted.get(&path).is_some_and(|leaf| leaf.mtime == mtime(m)))
                && !self.mounts.contains(&path)
        }).collect();
        let mut folders: VecDeque<_> = entries.iter().enumerate()
            .filter(|(i, e)| !unchanged[*i] && !hidden(&e.name) && e.name.to_str().is_some())
            .filter_map(|(i, e)| e.meta.as_ref().ok().filter(|m| m.is_dir()).map(|_| (i, self.root.join(rel).join(&e.name))))
            .collect();
        let mut asked = VecDeque::new();
        for (i, entry) in entries.into_iter().enumerate() {
            if hidden(&entry.name) {
                continue;
            }
            let Some(name) = entry.name.to_str() else {
                log::warn!("skipped, the name is not UTF-8: {}", self.root.join(rel).join(&entry.name).display());
                continue;
            };
            let path = if rel.is_empty() { name.to_string() } else { format!("{rel}/{name}") };
            match entry.meta {
                Ok(_) if unchanged[i] => self.pass(path),
                Ok(m) if m.is_dir() => {
                    // A few at a time, or a folder of ten thousand albums
                    // would have all of its files in memory.
                    if asked.is_empty() {
                        let next: Vec<_> = folders.drain(..folders.len().min(AHEAD)).collect();
                        let (numbers, next): (Vec<_>, Vec<_>) = next.into_iter().unzip();
                        asked = numbers.into_iter().zip(self.ahead.ask(next)).collect();
                    }
                    let listing = asked.pop_front().filter(|(number, _)| *number == i).map(|(_, l)| l);
                    self.folder(&path, &m, entry.linked, key.0, listing)?;
                }
                Ok(m) if m.is_file() => self.file(path, &m)?,
                Ok(_) => {}
                // Deleted just now; if the folder is gone, all of it is kept.
                Err(e) if e.kind() == ErrorKind::NotFound && !entry.linked => {}
                Err(_) => self.unavailable.push(path),
            }
        }
        if leaf {
            self.folders.insert(rel.to_string(), Leaf { mtime: mtime(&now), songs: self.songs - songs });
        }
        self.inside.pop();
        if linked || mounted {
            self.bases.pop();
        }
        Ok(())
    }

    /// Whether this disk changes the time of a folder with its files. Some
    /// systems do not do that on FAT, and the disk may have been in one.
    fn keeps_times(&mut self, dev: u64) -> bool {
        *self.kept.entry(dev).or_insert_with(|| {
            let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
            !is_fat(&mounts, dev)
        })
    }

    /// A folder with the same files as the last time. Its songs are not looked
    /// up: after a boot, those of a whole library take a slow disk a minute.
    fn pass(&mut self, path: String) {
        let leaf = self.trusted[&path];
        self.lib.progress(|p| p.passed(Instant::now(), leaf.songs));
        self.folders.insert(path.clone(), leaf);
        self.passed.insert(path);
        self.passed_songs += leaf.songs;
    }

    fn file(&mut self, path: String, meta: &Metadata) -> Result<()> {
        let Some(playable) = tags::music(Path::new(&path)) else { return Ok(()) };
        self.songs += 1;
        let file = File { mtime: mtime(meta), size: meta.size() as i64, playable, path };
        let known: Option<(i64, i64, i64, bool)> = self.db
            .prepare_cached("SELECT id, mtime, size, playable FROM song WHERE path = ?")?
            .query_row([&file.path], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?;
        let new = known.is_none();
        if let Some((id, mtime, size, was_playable)) = known {
            self.seen.insert(id);
            if (mtime, size, was_playable) == (file.mtime, file.size, playable) {
                self.lib.progress(|p| p.found(Instant::now(), false));
                return Ok(());
            }
        }
        self.lib.progress(|p| p.found(Instant::now(), true));
        self.to_read += 1;
        if self.check && self.to_read == MANY_NEW {
            return Err(Error::Outgrown);
        }
        if new {
            let base = self.bases.last().map_or("", |b| b.as_str());
            let guess = guess::guess(&file.path, base);
            self.results.send(Ok(Found::Listed(file.clone(), guess))).map_err(|_| std::io::Error::from(ErrorKind::BrokenPipe))?;
        }
        if new {
            self.new += 1;
            if self.new == MANY_NEW {
                self.jobs.hold();
            }
        }
        // The readers stop before the walk only when the writer failed, which
        // has the error. This one just ends the walk.
        Ok(self.jobs.add(&file)?)
    }
}

/// The id of a song, whether it is new, and the albums it left and joined.
type Stored = (i64, bool, [Option<i64>; 2]);

/// Store one file. If its tags were not read, a song we know stays as it is, a
/// new one is listed, and the next scan tries both again.
fn store(conn: &Connection, found: &Found) -> rusqlite::Result<Option<Stored>> {
    let (f, t, unread) = match found {
        Found::Listed(f, guess) => (f, Some(guess), true),
        Found::Read(f, tags) => (f, tags.as_ref(), tags.is_none()),
        Found::End => return Ok(None),
    };
    let nameless = t.is_none();
    let size = if unread { -1 } else { f.size };
    let nothing = Tags::default();
    let t = t.unwrap_or(&nothing);
    let folder = album_folder(db::dir_of(&f.path));
    let album_artist = pack(&t.album_artists);
    let old: Option<Option<i64>> = conn
        .prepare_cached("SELECT album_id FROM song WHERE path = ?")?
        .query_row([&f.path], |r| r.get(0))
        .optional()?;
    if unread && old.is_some() {
        return Ok(None);
    }
    let artist = pack(&t.artists);
    let album_id = match &t.album {
        Some(album) => Some(stable_id(&[&album_artist, album, folder])),
        None if nameless => None,
        // Loose songs are kept together by artist.
        None => Some(stable_id(&[if album_artist.is_empty() { &artist } else { &album_artist }, "", folder])),
    };
    let id: i64 = conn
        .prepare_cached(
            "INSERT INTO song(path, mtime, size, title, artist, album, album_id, album_artist, track, disc, date,
               genre, duration_ms, sample_rate, bits, channels, playable)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(path) DO UPDATE SET mtime=excluded.mtime, size=excluded.size, title=excluded.title,
               artist=excluded.artist, album=excluded.album, album_id=excluded.album_id,
               album_artist=excluded.album_artist, track=excluded.track, disc=excluded.disc, date=excluded.date,
               genre=excluded.genre, duration_ms=excluded.duration_ms, sample_rate=excluded.sample_rate,
               bits=excluded.bits, channels=excluded.channels, playable=excluded.playable
             RETURNING id")?
        .query_row(
            params![f.path, f.mtime, size, t.title, artist, t.album, album_id, album_artist, t.track, t.disc, t.date,
                pack(&t.genres), t.duration_ms as i64, t.sample_rate, t.bits, t.channels, f.playable],
            |r| r.get(0))?;
    if old.is_some() {
        conn.prepare_cached("DELETE FROM song_fts WHERE rowid = ?")?.execute([id])?;
    }
    conn.prepare_cached("INSERT INTO song_fts(rowid, title, artist, album) VALUES(?,?,?,?)")?
        .execute(params![id, t.title, artist, t.album])?;
    Ok(Some((id, old.is_none(), [old.flatten(), album_id])))
}

fn song(path: &str, tags: &Tags) -> ScanSong {
    ScanSong {
        path: path.to_string(),
        title: tags.title.clone(),
        artist: tags.artists.first().or(tags.album_artists.first()).cloned(),
        album: tags.album.clone(),
    }
}

/// One line for the log.
impl std::fmt::Display for ScanProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "scan: {} of {} new or changed files read", self.read, self.to_read)?;
        match self.percent {
            Some(percent) => write!(f, ", {percent} %")?,
            None => write!(f, ", still counting ({} found)", self.files_found)?,
        }
        if let Some(s) = self.remaining_s {
            write!(f, ", {}:{:02} h left", s / 3600, s % 3600 / 60)?;
        }
        match &self.song {
            Some(song) => write!(f, "; {}", song.path),
            None => Ok(()),
        }
    }
}

/// Resets the flag and reports the end however the scan ends.
struct Running<'a>(&'a Library);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        *self.0.progress.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.0.scanning.store(false, Ordering::SeqCst);
        if !self.0.checking.swap(false, Ordering::SeqCst) {
            self.0.emit(Event::Scan(Box::new(self.0.scan_progress())));
        }
    }
}

impl Library {
    /// Look for new, changed and removed files in every folder. Blocks until
    /// done.
    pub fn scan(&self) -> Result<ScanReport> {
        self.run(Kind::Full).map(|(report, _)| report)
    }

    /// Look only into folders whose time has changed, which it does when files
    /// are added, removed or renamed.
    pub fn quick_scan(&self) -> Result<ScanReport> {
        self.run(Kind::Quick).map(|(report, _)| report)
    }

    /// Also says how many folders were passed over.
    pub(super) fn run(&self, kind: Kind) -> Result<(ScanReport, usize)> {
        if self.scanning.swap(true, Ordering::SeqCst) {
            return Err(Error::ScanRunning);
        }
        let check = kind == Kind::Check;
        self.checking.store(check, Ordering::SeqCst);
        self.stored.store(false, Ordering::SeqCst);
        let _running = Running(self);
        let began = Instant::now();
        let result = self.look(began, kind);
        if !check {
            *self.last_scan.lock().unwrap_or_else(|e| e.into_inner()) = Some(LastScan {
                finished: unix(std::time::SystemTime::now()),
                took_s: began.elapsed().as_secs(),
                error: result.as_ref().err().map(|e| e.to_string()),
                report: result.as_ref().map(|(r, _)| r.clone()).unwrap_or_default(),
            });
        } else if self.stored.load(Ordering::SeqCst) {
            // Also if it was broken off: the next scan does not see it again.
            self.emit(Event::Checked);
        }
        if let Err(Error::Db(e)) = &result && db::is_damage(e) {
            log::error!("the library is damaged and will be rebuilt at the next start");
            db::mark_damaged(&self.config.db);
            self.damaged.store(true, Ordering::SeqCst);
        }
        result
    }

    fn look(&self, began: Instant, kind: Kind) -> Result<(ScanReport, usize)> {
        let check = kind == Kind::Check;
        let reader = db::open_reader(&self.config.db)?;
        let known = db::known_files(&reader)?;
        let known_folders = db::known_folders(&reader)?;
        if !check {
            *self.progress.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(progress::Progress::new(began, unix(std::time::SystemTime::now()), known));
            self.emit(Event::Scan(Box::new(self.scan_progress())));
        }
        let root = self.config.music_dir.as_path();
        let root_meta = std::fs::metadata(root)?;
        std::fs::read_dir(root)?;
        let linked = std::fs::symlink_metadata(root)?.is_symlink();
        // Without a folder around it, it is a disk of its own as `/` is.
        let around = std::fs::canonicalize(root)?.parent().and_then(|p| std::fs::metadata(p).ok()).map_or(root_meta.dev(), |m| m.dev());

        let mounts = reader.prepare("SELECT path FROM mount")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let (jobs, job_queue) = list(&self.config.db, known.unwrap_or(0) == 0)?;
        let (results, result_queue) = sync_channel::<std::io::Result<Found>>(256);
        // Shared by the readers alone: once they are gone, so is the list, and
        // a walk that still adds to it ends.
        let job_queue = std::sync::Arc::new(Mutex::new(job_queue));
        let mut report = ScanReport::default();
        // Folders with files whose tags could not be read now.
        let mut unread = HashSet::new();

        let trusted = if kind == Kind::Quick { known_folders.clone() } else { HashMap::new() };
        let walked = std::thread::scope(|s| {
            // Nobody waits for the check, but somebody may listen to music.
            let ahead = Ahead::start(s, if check { 2 } else { LISTERS });
            let listed = results.clone();
            let walk = s.spawn(move || {
                let mut w = Walk {
                    lib: self, root, db: &reader, jobs, results: listed, new: 0, check, trusted, folders: HashMap::new(), passed: HashSet::new(), passed_songs: 0, songs: 0, kept: HashMap::new(), to_read: 0, ahead, bases: vec![], seen: HashSet::new(), unavailable: vec![], mounts, mounted: HashSet::new(), inside: vec![],
                };
                w.folder("", &root_meta, linked, around, None)?;
                // If nobody listens, the writer failed and has the error.
                let _ = w.results.send(Ok(Found::End));
                w.jobs.release();
                Ok::<_, Error>((w.seen, w.unavailable, w.mounted, w.folders, w.passed, w.passed_songs))
            });
            for _ in 0..TAG_READERS {
                let (job_queue, results) = (job_queue.clone(), results.clone());
                s.spawn(move || loop {
                    let job = job_queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                    let Some(file) = job else { break };
                    if check && self.interrupt.load(Ordering::SeqCst) {
                        break;
                    }
                    let result = file.map(|file| {
                        self.progress(|p| p.begin(&file.path));
                        let tags = tags::read(&root.join(&file.path));
                        self.progress(|p| p.end(Instant::now(), &file.path, tags.as_ref().map(|t| song(&file.path, t))));
                        Found::Read(file, tags)
                    });
                    if results.send(result).is_err() {
                        break;
                    }
                });
            }
            drop((job_queue, results));
            // Owned here, so that a failed write ends the readers and the walk.
            let result_queue = result_queue;

            let mut new_ids = HashSet::new();
            let mut open = true;
            let mut told = Instant::now();
            let mut shown: Option<Instant> = None;
            while open {
                if !check && shown.is_none_or(|at| at.elapsed() >= BATCH_TIME) {
                    shown = Some(Instant::now());
                    self.emit(Event::Scan(Box::new(self.scan_progress())));
                }
                if !check && told.elapsed() >= LOG_EVERY {
                    told = Instant::now();
                    log::info!("{}", self.scan_progress());
                }
                let mut batch = Vec::new();
                let mut listed = false;
                let until = Instant::now() + BATCH_TIME;
                while batch.len() < BATCH {
                    match result_queue.recv_timeout(until.saturating_duration_since(Instant::now())) {
                        Ok(r) => match r? {
                            Found::End => {
                                listed = true;
                                break;
                            }
                            Found::Read(f, None) => {
                                unread.insert(db::dir_of(&f.path).to_string());
                                batch.push(Found::Read(f, None));
                            }
                            found => batch.push(found),
                        },
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => {
                            open = false;
                            break;
                        }
                    }
                }
                if !batch.is_empty() {
                    self.write(|tx| {
                        db::forget_song_count(tx)?;
                        let mut albums = HashSet::new();
                        for found in &batch {
                            let Some((id, new, touched)) = store(tx, found)? else { continue };
                            albums.extend(touched.into_iter().flatten());
                            if new_ids.insert(id) {
                                if new { report.added += 1 } else { report.updated += 1 }
                            }
                        }
                        self.refresh(tx, albums)
                    })?;
                    self.stored.store(true, Ordering::SeqCst);
                }
                if listed {
                    // Whoever hears this can read all of them.
                    self.progress(|p| p.counted(Instant::now()));
                    shown = None;
                }
            }
            let (mut seen, unavailable, mounted, folders, passed, passed_songs) = walk.join().unwrap_or_else(|p| std::panic::resume_unwind(p))?;
            seen.extend(new_ids);
            Ok::<_, Error>((seen, unavailable, mounted, folders, passed, passed_songs))
        });
        // The threads end one after the other, with an error or without.
        if check && self.interrupt.load(Ordering::SeqCst) {
            return Err(Error::Interrupted);
        }
        let (seen, unavailable, mounted, mut folders, passed, passed_songs) = walked?;

        // A share that is away now has not changed, as far as we know.
        for (path, leaf) in &known_folders {
            if unavailable.iter().any(|dir| is_under(path, dir)) {
                folders.entry(path.clone()).or_insert(*leaf);
            }
        }
        folders.retain(|path, _| !unread.contains(path));
        // To find the missing songs, all of them are read. None is missing if
        // the numbers say so; a scan that passes over nothing does not rely on
        // that.
        let complete = !passed.is_empty()
            && self.read(|conn| Ok(db::count_songs(conn)?))? == seen.len() as u64 + passed_songs;
        if !complete {
            self.remove_missing(&seen, &passed, unavailable, &mut report)?;
        }
        let passed = passed.len();
        let mut writer = self.writer();
        let tx = writer.transaction()?;
        tx.execute("DELETE FROM mount", [])?;
        for path in &mounted {
            tx.execute("INSERT INTO mount VALUES(?)", [path])?;
        }
        if folders != known_folders {
            db::set_known_folders(&tx, &folders)?;
        }
        db::keep_song_count(&tx)?;
        // Not if a share with songs was away.
        if passed == 0 && report.unavailable.is_empty() {
            db::set_checked(&tx, unix(std::time::SystemTime::now()))?;
        }
        if let Some(files) = self.progress(|p| p.files()) {
            db::set_known_files(&tx, files)?;
        }
        tx.commit()?;
        drop(writer);
        self.updated.store(unix(std::time::SystemTime::now()), Ordering::Relaxed);
        log::info!("{} finished after {} s, {passed} folders unchanged: {report:?}", if check { "check" } else { "scan" }, began.elapsed().as_secs());
        Ok((report, passed))
    }

    fn remove_missing(&self, seen: &HashSet<i64>, passed: &HashSet<String>, unavailable: Vec<String>, report: &mut ScanReport) -> Result<()> {
        let mut gone: Vec<(i64, Option<i64>)> = Vec::new();
        let mut kept = vec![false; unavailable.len()];
        self.read(|conn| {
            let mut stmt = conn.prepare("SELECT id, path, album_id FROM song")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                if seen.contains(&id) {
                    continue;
                }
                let path = r.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
                if passed.contains(db::dir_of(path)) {
                    continue;
                }
                match unavailable.iter().position(|dir| is_under(path, dir)) {
                    Some(i) => kept[i] = true,
                    None => gone.push((id, r.get(2)?)),
                }
            }
            Ok(())
        })?;
        for batch in gone.chunks(BATCH) {
            self.write(|tx| {
                db::forget_song_count(tx)?;
                for (id, _) in batch {
                    tx.prepare_cached("DELETE FROM song WHERE id = ?")?.execute([id])?;
                    tx.prepare_cached("DELETE FROM song_fts WHERE rowid = ?")?.execute([id])?;
                }
                self.refresh(tx, batch.iter().filter_map(|(_, album)| *album).collect())
            })?;
            self.stored.store(true, Ordering::SeqCst);
        }
        report.removed = gone.len() as u64;
        report.unavailable = unavailable.into_iter().zip(kept).filter_map(|(dir, kept)| kept.then_some(dir)).collect();
        for dir in &report.unavailable {
            log::warn!("{dir} is not available; its songs were kept");
        }
        Ok(())
    }

    /// One transaction that changes the library, with its version and event.
    fn write(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<()>) -> Result<()> {
        let mut writer = self.writer();
        // Waits here if another program writes, instead of failing half way.
        let tx = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        f(&tx)?;
        db::bump(&tx)?;
        let (version, generation) = db::tokens(&tx)?;
        tx.commit()?;
        drop(writer);
        self.announce(version, generation);
        Ok(())
    }

    fn refresh(&self, conn: &Connection, albums: HashSet<i64>) -> rusqlite::Result<()> {
        for id in albums {
            db::refresh_album(conn, id, &self.config.separators)?;
        }
        db::drop_unused_artists(conn).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disks_with_fat_are_known_by_their_device() {
        let mounts = "24 1 179:2 / / rw,noatime - ext4 /dev/mmcblk0p2 rw\n30 24 8:17 / /media/usb\\040disk rw shared:5 - exfat /dev/sdb1 rw\n31 24 0:44 / /mnt rw - cifs //nas/exfat rw\n";
        let dev = |major: u64, minor: u64| (major << 8) | minor;
        assert!(is_fat(mounts, dev(8, 17)));
        assert!(!is_fat(mounts, dev(179, 2)) && !is_fat(mounts, dev(0, 44)) && !is_fat(mounts, dev(8, 1)));
    }
}
