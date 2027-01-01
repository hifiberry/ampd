//! The database: opening it, and the rows every part of the library shares.

use super::split::split;
use super::text::{fold, pack, stable_id, unpack};
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Raise it when the tables change, or when more kinds of files can be read or
/// played: folders that did not change are not looked into again. An older database is rebuilt by a scan.
const SCHEMA_VERSION: i64 = 3;

/// Tables that end in `_info` and `_split` hold what clients sent. They are
/// keyed by name or by stable id and never touched by a scan.
const SCHEMA: &str = "
CREATE TABLE meta(id TEXT NOT NULL, version INTEGER NOT NULL);
CREATE TABLE song(
  id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, mtime INTEGER NOT NULL, size INTEGER NOT NULL,
  title TEXT, artist TEXT NOT NULL, album TEXT, album_id INTEGER, album_artist TEXT NOT NULL,
  track INTEGER, disc INTEGER, date TEXT, genre TEXT NOT NULL, duration_ms INTEGER NOT NULL,
  sample_rate INTEGER, bits INTEGER, channels INTEGER, playable INTEGER NOT NULL);
CREATE INDEX song_album ON song(album_id);
CREATE VIRTUAL TABLE song_fts USING fts5(title, artist, album, content='', contentless_delete=1,
  tokenize='unicode61 remove_diacritics 2');
CREATE TABLE album(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, sort TEXT NOT NULL, folded TEXT NOT NULL,
  artist_raw TEXT NOT NULL, artists TEXT NOT NULL, folder TEXT NOT NULL, date TEXT,
  genres TEXT NOT NULL, tracks INTEGER NOT NULL, duration_ms INTEGER NOT NULL);
CREATE INDEX album_sort ON album(sort, name, id);
CREATE INDEX album_raw ON album(artist_raw);
CREATE TABLE artist(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, sort TEXT NOT NULL);
CREATE INDEX artist_sort ON artist(sort, name);
CREATE TABLE album_artist(album_id INTEGER NOT NULL, artist_id INTEGER NOT NULL,
  PRIMARY KEY(album_id, artist_id)) WITHOUT ROWID;
CREATE INDEX album_artist_artist ON album_artist(artist_id);
CREATE TABLE mount(path TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE artist_info(name TEXT PRIMARY KEY, is_multi INTEGER NOT NULL, meta TEXT) WITHOUT ROWID;
CREATE TABLE artist_split(name TEXT PRIMARY KEY, parts TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE album_info(album_id INTEGER PRIMARY KEY, genres TEXT NOT NULL);
";

pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    p.into()
}

pub fn is_damage(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt))
}

/// Keep a damaged database for whoever wants to look, out of the way.
pub fn put_aside(path: &Path) {
    let aside = with_suffix(path, ".broken");
    log::error!("{} is damaged; moved to {}", path.display(), aside.display());
    let _ = std::fs::rename(path, aside);
    drop_log(path);
}

fn drop_log(path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(with_suffix(path, suffix));
    }
}

/// Damage in later pages shows when a scan reads them. The database is in use
/// then, so the next start deals with it.
pub fn mark_damaged(path: &Path) {
    let _ = std::fs::write(with_suffix(path, ".damaged"), "");
}

/// Open the database for writing. One that is damaged is put aside and one of
/// another version is dropped: everything but the looked-up details comes back
/// with the next scan, and those are sent again for a new generation.
pub fn open_or_rebuild(path: &Path) -> rusqlite::Result<Connection> {
    if std::fs::remove_file(with_suffix(path, ".damaged")).is_ok() {
        put_aside(path);
    }
    match open_writer(path) {
        Ok(Some(conn)) => return Ok(conn),
        Ok(None) => {
            log::warn!("{} is from another version and will be rebuilt", path.display());
            let _ = std::fs::remove_file(path);
            drop_log(path);
        }
        Err(e) if is_damage(&e) => put_aside(path),
        Err(e) => return Err(e),
    }
    open_writer(path)?.ok_or(rusqlite::Error::InvalidQuery)
}

/// None if the database has another schema version.
fn open_writer(path: &Path) -> rusqlite::Result<Option<Connection>> {
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // A power cut can lose the last commits but not damage the file.
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "cache_size", -8000)?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version == 0 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA)?;
        tx.execute("INSERT INTO meta VALUES(?, 0)", [format!("{:016x}", rand::random::<u64>())])?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
    } else if version != SCHEMA_VERSION {
        return Ok(None);
    }
    conn.execute_batch("CREATE TABLE IF NOT EXISTS setting(name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS leaf(path TEXT PRIMARY KEY, mtime INTEGER NOT NULL, songs INTEGER NOT NULL) WITHOUT ROWID;
        -- The songs still to be read. Every scan asks for them, and the song table is large.
        CREATE INDEX IF NOT EXISTS song_unread ON song(path) WHERE size = -1;")?;
    Ok(Some(conn))
}

pub fn open_reader(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.pragma_update(None, "cache_size", -2000)?;
    super::select::add_functions(&conn)?;
    Ok(conn)
}

/// (version, generation)
pub fn tokens(conn: &Connection) -> rusqlite::Result<(String, String)> {
    conn.query_row("SELECT id, version FROM meta", [], |r| {
        let id: String = r.get(0)?;
        let version: i64 = r.get(1)?;
        Ok((format!("{id}-{version}"), id))
    })
}

pub fn bump(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("UPDATE meta SET version = version + 1", []).map(drop)
}

/// Split the album artists again if that was last done with other separators.
pub fn use_separators(conn: &mut Connection, separators: &[String]) -> rusqlite::Result<()> {
    let wanted = json(separators);
    let tx = conn.transaction()?;
    let used: Option<String> =
        tx.query_row("SELECT value FROM setting WHERE name = 'separators'", [], |r| r.get(0)).optional()?;
    if used.as_ref() == Some(&wanted) {
        return Ok(());
    }
    let albums: Vec<i64> = tx.prepare("SELECT id FROM album")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for id in &albums {
        refresh_album(&tx, *id, separators)?;
    }
    if !albums.is_empty() {
        drop_unused_artists(&tx)?;
        bump(&tx)?;
    }
    tx.execute("INSERT OR REPLACE INTO setting VALUES('separators', ?)", [wanted])?;
    tx.commit()
}

/// How many music files the last complete scan found.
pub fn known_files(conn: &Connection) -> rusqlite::Result<Option<u64>> {
    conn.query_row("SELECT CAST(value AS INTEGER) FROM setting WHERE name = 'files'", [], |r| r.get::<_, i64>(0))
        .optional().map(|n| n.map(|n| n as u64))
}

/// A folder without others in it, as the last scan found it.
#[derive(Clone, Copy, PartialEq)]
pub struct Leaf {
    pub mtime: i64,
    pub songs: u64,
}

/// The folders that need no look inside while their time stays the same. What
/// counts as music may differ in another version, so it looks at all of them.
pub fn known_folders(conn: &Connection) -> rusqlite::Result<HashMap<String, Leaf>> {
    let by: Option<String> = conn.query_row("SELECT value FROM setting WHERE name = 'folders_by'", [], |r| r.get(0)).optional()?;
    if by.as_deref() != Some(env!("CARGO_PKG_VERSION")) {
        return Ok(HashMap::new());
    }
    // A song that is only listed yet, or could not be read.
    let unread: HashSet<String> = conn.prepare("SELECT path FROM song WHERE size = -1")?
        .query_map([], |r| Ok(dir_of(r.get_ref(0)?.as_str()?).to_string()))?
        .collect::<rusqlite::Result<_>>()?;
    let mut known: HashMap<String, Leaf> = conn.prepare("SELECT path, mtime, songs FROM leaf")?
        .query_map([], |r| Ok((r.get(0)?, Leaf { mtime: r.get(1)?, songs: r.get::<_, i64>(2)? as u64 })))?.collect::<rusqlite::Result<_>>()?;
    known.retain(|path, _| !unread.contains(path));
    Ok(known)
}

pub fn set_known_folders(conn: &Connection, folders: &HashMap<String, Leaf>) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM leaf", [])?;
    let mut add = conn.prepare("INSERT INTO leaf VALUES(?, ?, ?)")?;
    for (path, leaf) in folders {
        add.execute((path, leaf.mtime, leaf.songs as i64))?;
    }
    conn.execute("INSERT OR REPLACE INTO setting VALUES('folders_by', ?)", [env!("CARGO_PKG_VERSION")]).map(drop)
}

/// When a scan last looked into every folder, in seconds since 1970.
pub fn checked(conn: &Connection) -> rusqlite::Result<Option<u64>> {
    conn.query_row("SELECT CAST(value AS INTEGER) FROM setting WHERE name = 'checked'", [], |r| r.get::<_, i64>(0))
        .optional().map(|n| n.map(|n| n as u64))
}

pub fn set_checked(conn: &Connection, when: u64) -> rusqlite::Result<()> {
    conn.execute("INSERT OR REPLACE INTO setting VALUES('checked', ?)", [when.to_string()]).map(drop)
}

/// Have every folder looked into, also if ampd is started again before.
pub fn forget_checked(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM setting WHERE name = 'checked'", []).map(drop)
}

pub fn set_known_files(conn: &Connection, files: u64) -> rusqlite::Result<()> {
    conn.execute("INSERT OR REPLACE INTO setting VALUES('files', ?)", [files.to_string()]).map(drop)
}

/// How many songs there are. Counting them reads megabytes, which takes long
/// while a slow disk is busy, so the number is kept between scans.
pub fn count_songs(conn: &Connection) -> rusqlite::Result<u64> {
    let kept = conn.query_row("SELECT CAST(value AS INTEGER) FROM setting WHERE name = 'songs'", [], |r| r.get::<_, i64>(0)).optional()?;
    kept.map_or_else(|| conn.query_row("SELECT count(*) FROM song", [], |r| r.get::<_, i64>(0)), Ok).map(|n| n as u64)
}

/// To be called with every change of the number.
pub fn forget_song_count(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM setting WHERE name = 'songs'", []).map(drop)
}

pub fn keep_song_count(conn: &Connection) -> rusqlite::Result<()> {
    let songs = count_songs(conn)?;
    conn.execute("INSERT OR REPLACE INTO setting VALUES('songs', ?)", [songs.to_string()]).map(drop)
}

/// The album of the songs that name none.
pub const UNKNOWN: &str = "Unknown Album";

pub const VARIOUS: &str = "Various Artists";

/// Build an album's row again from its songs and what clients sent about it,
/// or remove it with its last song. Returns how many artists were created.
/// Artists left without an album stay until [`drop_unused_artists`].
pub fn refresh_album(conn: &Connection, id: i64, separators: &[String]) -> rusqlite::Result<usize> {
    let mut name = None;
    let mut folder = String::new();
    let (mut tagged, mut performers) = (None::<String>, BTreeSet::new());
    let (mut date, mut genres) = (None::<String>, Vec::<String>::new());
    let (mut tracks, mut duration) = (0i64, 0i64);
    {
        let mut stmt = conn.prepare_cached(
            "SELECT path, album, album_artist, artist, date, genre, duration_ms FROM song
             WHERE album_id = ? ORDER BY disc, track, path")?;
        let mut rows = stmt.query([id])?;
        while let Some(r) = rows.next()? {
            if name.is_none() {
                name = Some(r.get::<_, Option<String>>(1)?.unwrap_or_else(|| UNKNOWN.to_string()));
                let path: String = r.get(0)?;
                folder = super::text::album_folder(dir_of(&path)).to_string();
            }
            let album_artist: String = r.get(2)?;
            if tagged.is_none() && !album_artist.is_empty() {
                tagged = Some(album_artist);
            }
            performers.insert(r.get::<_, String>(3)?);
            date = date.or(r.get(4)?);
            for g in unpack(&r.get::<_, String>(5)?) {
                if !genres.contains(&g) {
                    genres.push(g);
                }
            }
            tracks += 1;
            duration += r.get::<_, i64>(6)?;
        }
    }
    conn.prepare_cached("DELETE FROM album_artist WHERE album_id = ?")?.execute([id])?;
    let Some(name) = name else {
        conn.prepare_cached("DELETE FROM album WHERE id = ?")?.execute([id])?;
        return Ok(0);
    };

    let values = match tagged {
        Some(t) => unpack(&t),
        None if performers.len() == 1 => performers.first().map(|p| unpack(p)).unwrap_or_default(),
        None => vec![VARIOUS.to_string()],
    };
    let values = if values.is_empty() { vec!["Unknown Artist".to_string()] } else { values };
    let raw = values.join("; ");
    let claimed: Option<String> = conn
        .prepare_cached("SELECT parts FROM artist_split WHERE name = ?")?
        .query_row([&raw], |r| r.get(0))
        .optional()?;
    let artists = match (claimed, values.as_slice()) {
        (Some(parts), _) => unpack(&parts),
        // Several values are several artists already.
        (None, [one]) => split(one, separators),
        (None, _) => values,
    };
    let sent: Option<String> = conn
        .prepare_cached("SELECT genres FROM album_info WHERE album_id = ?")?
        .query_row([id], |r| r.get(0))
        .optional()?;
    let genres = sent.map(|g| unpack(&g)).unwrap_or(genres);

    let sort = fold(&name);
    let folded = format!("{sort}\n{}", fold(&raw));
    conn.prepare_cached("INSERT OR REPLACE INTO album VALUES(?,?,?,?,?,?,?,?,?,?,?)")?.execute(params![
        id, name, sort, folded, raw, pack(&artists), folder, date, json(&genres), tracks, duration
    ])?;
    let mut created = 0;
    for artist in &artists {
        let artist_id = stable_id(&[artist]);
        created += conn
            .prepare_cached("INSERT OR IGNORE INTO artist VALUES(?,?,?)")?
            .execute(params![artist_id, artist, fold(artist)])?;
        conn.prepare_cached("INSERT OR IGNORE INTO album_artist VALUES(?,?)")?.execute([id, artist_id])?;
    }
    Ok(created)
}

pub fn drop_unused_artists(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute("DELETE FROM artist WHERE NOT EXISTS(SELECT 1 FROM album_artist WHERE artist_id = artist.id)", [])
}

pub fn json(values: &[String]) -> String {
    serde_json::to_string(values).expect("strings are always valid JSON")
}

pub fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}
