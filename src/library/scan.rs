//! Bringing the database in line with the music folder.
//!
//! One thread walks the folders, a few read tags, and the calling thread
//! writes. Files are committed in batches, so songs show up while a long scan
//! runs and an interrupted scan goes on where it stopped.

use super::tags::{self, Tags};
use super::text::{album_folder, pack, stable_id};
use super::{db, *};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

/// Reading tags waits for the disk or the network more than for the CPU.
const TAG_READERS: usize = 4;
const BATCH: usize = 500;
const BATCH_TIME: Duration = Duration::from_secs(3);

struct File {
    path: String,
    mtime: i64,
    size: i64,
    playable: bool,
}

struct Walk<'a> {
    root: &'a Path,
    db: &'a Connection,
    jobs: SyncSender<File>,
    seen: HashSet<i64>,
    /// Folders whose songs must be kept: we could not look inside.
    unavailable: Vec<String>,
    /// Folders that were on another disk than the folder around them.
    mounts: HashSet<String>,
    /// The same as this scan finds it.
    mounted: HashSet<String>,
    /// (device, inode) of the folders we are in, against links in a circle.
    inside: Vec<(u64, u64)>,
}

fn mtime(m: &Metadata) -> i64 {
    m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec())
}

impl Walk<'_> {
    /// Still the folder it was, and not what a lost disk left behind?
    fn is_there(&self, rel: &str, key: (u64, u64)) -> bool {
        std::fs::metadata(self.root.join(rel)).is_ok_and(|m| (m.dev(), m.ino()) == key)
    }

    /// `around` is the device of the folder this one is in.
    fn folder(&mut self, rel: &str, meta: &Metadata, linked: bool, around: u64) -> Result<()> {
        let key = (meta.dev(), meta.ino());
        if self.inside.contains(&key) {
            return Ok(());
        }
        let entries = std::fs::read_dir(self.root.join(rel)).and_then(|d| d.collect::<std::io::Result<Vec<_>>>());
        let mut entries = match entries {
            Ok(e) => e,
            Err(e) => {
                log::warn!("cannot read {rel}: {e}");
                self.unavailable.push(rel.to_string());
                return Ok(());
            }
        };
        // A network share is linked into the music folder, a disk may be
        // mounted there. Not mounted, the folder is empty.
        let mounted = !linked && key.0 != around;
        let lost = !mounted && self.mounts.contains(rel);
        if entries.is_empty() && (linked || lost || !self.is_there(rel, key)) {
            self.unavailable.push(rel.to_string());
        }
        if mounted || (lost && entries.is_empty()) {
            self.mounted.insert(rel.to_string());
        }
        entries.sort_by_key(|e| e.file_name());
        self.inside.push(key);
        for entry in entries {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                log::warn!("skipped, the name is not UTF-8: {}", entry.path().display());
                continue;
            };
            // The protocol and our tables are made of lines.
            if name.starts_with('.') || name.contains(['\n', '\u{1f}']) {
                continue;
            }
            let path = if rel.is_empty() { name.to_string() } else { format!("{rel}/{name}") };
            let linked = entry.file_type().is_ok_and(|t| t.is_symlink());
            match std::fs::metadata(entry.path()) {
                Ok(m) if m.is_dir() => self.folder(&path, &m, linked, key.0)?,
                Ok(m) if m.is_file() => self.file(path, &m)?,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound && !linked => {
                    // Deleted just now, or everything around it is gone.
                    if !self.is_there(rel, key) {
                        self.unavailable.push(rel.to_string());
                        break;
                    }
                }
                Err(_) => self.unavailable.push(path),
            }
        }
        self.inside.pop();
        Ok(())
    }

    fn file(&mut self, path: String, meta: &Metadata) -> Result<()> {
        let Some(playable) = tags::music(Path::new(&path)) else { return Ok(()) };
        let file = File { mtime: mtime(meta), size: meta.size() as i64, playable, path };
        let known: Option<(i64, i64, i64, bool)> = self.db
            .prepare_cached("SELECT id, mtime, size, playable FROM song WHERE path = ?")?
            .query_row([&file.path], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?;
        if let Some((id, mtime, size, was_playable)) = known {
            self.seen.insert(id);
            if (mtime, size, was_playable) == (file.mtime, file.size, playable) {
                return Ok(());
            }
        }
        // The readers stop only when the writer failed; it has the error.
        let _ = self.jobs.send(file);
        Ok(())
    }
}

/// The id of a song, whether it is new, and the albums it left and joined.
type Stored = (i64, bool, [Option<i64>; 2]);

/// Store one file. Without tags the file could not be read: a song we know
/// stays as it is, a new one is listed, and the next scan tries both again.
fn store(conn: &Connection, f: &File, t: Option<&Tags>) -> rusqlite::Result<Option<Stored>> {
    let unread = t.is_none();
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
        None if unread => None,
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

/// Resets the flag and reports the end however the scan ends.
struct Running<'a>(&'a Library, u64);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.scanning.store(false, Ordering::SeqCst);
        self.0.emit(Event::Scan { running: false, done: self.1 });
    }
}

impl Library {
    /// Look for new, changed and removed files. Blocks until done.
    pub fn scan(&self) -> Result<ScanReport> {
        let result = self.look();
        if let Err(Error::Db(e)) = &result && db::is_damage(e) {
            log::error!("the library is damaged and will be rebuilt at the next start");
            db::mark_damaged(&self.config.db);
            self.damaged.store(true, Ordering::SeqCst);
        }
        result
    }

    fn look(&self) -> Result<ScanReport> {
        if self.scanning.swap(true, Ordering::SeqCst) {
            return Err(Error::ScanRunning);
        }
        let mut running = Running(self, 0);
        self.emit(Event::Scan { running: true, done: 0 });
        let root = self.config.music_dir.as_path();
        let root_meta = std::fs::metadata(root)?;
        std::fs::read_dir(root)?;
        let linked = std::fs::symlink_metadata(root)?.is_symlink();
        // Without a folder around it, it is a disk of its own as `/` is.
        let around = std::fs::canonicalize(root)?.parent().and_then(|p| std::fs::metadata(p).ok()).map_or(root_meta.dev(), |m| m.dev());

        let reader = db::open_reader(&self.config.db)?;
        let mounts = reader.prepare("SELECT path FROM mount")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let (jobs, job_queue) = sync_channel::<File>(256);
        let (results, result_queue) = sync_channel::<(File, Option<Tags>)>(256);
        // Shared by the readers alone: once they are gone, so is the queue,
        // and a walk that is still sending ends instead of waiting for ever.
        let job_queue = std::sync::Arc::new(Mutex::new(job_queue));
        let mut report = ScanReport::default();

        let (seen, unavailable, mounted) = std::thread::scope(|s| {
            let walk = s.spawn(move || {
                let mut w = Walk {
                    root, db: &reader, jobs, seen: HashSet::new(), unavailable: vec![], mounts, mounted: HashSet::new(), inside: vec![],
                };
                w.folder("", &root_meta, linked, around).map(|()| (w.seen, w.unavailable, w.mounted))
            });
            for _ in 0..TAG_READERS {
                let (job_queue, results) = (job_queue.clone(), results.clone());
                s.spawn(move || loop {
                    let job = job_queue.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok(file) = job else { break };
                    let tags = tags::read(&root.join(&file.path));
                    if results.send((file, tags)).is_err() {
                        break;
                    }
                });
            }
            drop((job_queue, results));
            // Owned here, so that a failed write ends the readers and the walk.
            let result_queue = result_queue;

            let mut new_ids = Vec::new();
            let mut open = true;
            while open {
                let mut batch = Vec::new();
                let until = Instant::now() + BATCH_TIME;
                while batch.len() < BATCH {
                    match result_queue.recv_timeout(until.saturating_duration_since(Instant::now())) {
                        Ok(r) => batch.push(r),
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => {
                            open = false;
                            break;
                        }
                    }
                }
                if batch.is_empty() {
                    continue;
                }
                self.write(|tx| {
                    let mut albums = HashSet::new();
                    for (file, tags) in &batch {
                        let Some((id, new, touched)) = store(tx, file, tags.as_ref())? else { continue };
                        albums.extend(touched.into_iter().flatten());
                        new_ids.push(id);
                        if new { report.added += 1 } else { report.updated += 1 }
                    }
                    self.refresh(tx, albums)
                })?;
                running.1 += batch.len() as u64;
                self.emit(Event::Scan { running: true, done: running.1 });
            }
            let (mut seen, unavailable, mounted) = walk.join().unwrap_or_else(|p| std::panic::resume_unwind(p))?;
            seen.extend(new_ids);
            Ok::<_, Error>((seen, unavailable, mounted))
        })?;

        self.remove_missing(&seen, unavailable, &mut report)?;
        let mut writer = self.writer();
        let tx = writer.transaction()?;
        tx.execute("DELETE FROM mount", [])?;
        for path in &mounted {
            tx.execute("INSERT INTO mount VALUES(?)", [path])?;
        }
        tx.commit()?;
        drop(writer);
        self.updated.store(unix(std::time::SystemTime::now()), Ordering::Relaxed);
        log::info!("scan finished: {report:?}");
        Ok(report)
    }

    fn remove_missing(&self, seen: &HashSet<i64>, unavailable: Vec<String>, report: &mut ScanReport) -> Result<()> {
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
                let under = |dir: &String| dir.is_empty() || path.strip_prefix(dir.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/'));
                match unavailable.iter().position(under) {
                    Some(i) => kept[i] = true,
                    None => gone.push((id, r.get(2)?)),
                }
            }
            Ok(())
        })?;
        for batch in gone.chunks(BATCH) {
            self.write(|tx| {
                for (id, _) in batch {
                    tx.prepare_cached("DELETE FROM song WHERE id = ?")?.execute([id])?;
                    tx.prepare_cached("DELETE FROM song_fts WHERE rowid = ?")?.execute([id])?;
                }
                self.refresh(tx, batch.iter().filter_map(|(_, album)| *album).collect())
            })?;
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
        let tx = writer.transaction()?;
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
