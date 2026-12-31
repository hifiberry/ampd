//! Reading the library.

use super::text::{like, unpack};
use super::{db, *};
use rusqlite::{types::Value, Connection, Row};

const ALBUM: &str = "SELECT id, name, artists, artist_raw, date, genres, folder, tracks, duration_ms FROM album";
const ARTIST: &str = "SELECT a.id, a.name, coalesce(i.is_multi, 0), i.meta, i.name IS NOT NULL,
  (SELECT count(*) FROM album_artist WHERE artist_id = a.id) FROM artist a LEFT JOIN artist_info i ON i.name = a.name";
pub(super) const TRACK: &str = "SELECT id, path, title, artist, album, album_id, album_artist, track, disc, date, genre,
  duration_ms, sample_rate, bits, channels, playable, mtime / 1000000000 FROM song";

/// A statement put together from the filters that are set.
struct Sql {
    text: String,
    args: Vec<Value>,
    filtered: bool,
}

impl Sql {
    fn new(select: &str) -> Sql {
        Sql { text: select.into(), args: vec![], filtered: false }
    }
    fn filter(&mut self, condition: &str, args: impl IntoIterator<Item = Value>) {
        self.text.push_str(if self.filtered { " AND " } else { " WHERE " });
        self.text.push_str(condition);
        self.args.extend(args);
        self.filtered = true;
    }
    /// One of `genres` is in the JSON list `list`.
    fn genres(&mut self, list: &str, genres: &[String]) {
        if !genres.is_empty() {
            let marks = vec!["?"; genres.len()].join(",");
            self.filter(
                &format!("EXISTS(SELECT 1 FROM json_each({list}) WHERE value IN ({marks}))"),
                genres.iter().cloned().map(Value::Text),
            );
        }
    }
    fn finish(&mut self, order: &str, page: &Page) {
        self.text.push_str(" ORDER BY ");
        self.text.push_str(order);
        self.text.push_str(" LIMIT ? OFFSET ?");
        let number = |n: u64| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
        self.args.push(page.limit.map_or(Value::Integer(-1), number));
        self.args.push(number(page.offset));
    }
    /// Hand each row to `each` until it returns false.
    fn run<T>(self, conn: &Connection, map: fn(&Row) -> rusqlite::Result<T>, each: &mut dyn FnMut(T) -> bool) -> Result<()> {
        let mut stmt = conn.prepare_cached(&self.text)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(self.args))?;
        while let Some(row) = rows.next()? {
            if !each(map(row)?) {
                break;
            }
        }
        Ok(())
    }
}

fn strings(json: &str) -> Vec<String> {
    serde_json::from_str(json).unwrap_or_default()
}

fn album(r: &Row) -> rusqlite::Result<Album> {
    Ok(Album {
        id: Id(r.get(0)?),
        name: r.get(1)?,
        artists: unpack(r.get_ref(2)?.as_str()?),
        album_artist: r.get(3)?,
        date: r.get(4)?,
        genres: strings(r.get_ref(5)?.as_str()?),
        folder: r.get(6)?,
        track_count: r.get(7)?,
        duration_ms: r.get::<_, i64>(8)? as u64,
    })
}

fn artist(r: &Row) -> rusqlite::Result<Artist> {
    let meta: Option<String> = r.get(3)?;
    let known: bool = r.get(4)?;
    Ok(Artist {
        id: Id(r.get(0)?),
        name: r.get(1)?,
        is_multi: r.get(2)?,
        album_count: r.get(5)?,
        // An artist nothing was looked up for has empty details. None is an
        // answer: the name stands for several artists.
        metadata: match meta {
            Some(m) => Some(serde_json::from_str(&m).unwrap_or_default()),
            None if known => None,
            None => Some(ArtistMeta::default()),
        },
    })
}

pub(super) fn track(r: &Row) -> rusqlite::Result<Track> {
    Ok(Track {
        id: Id(r.get(0)?),
        path: r.get(1)?,
        title: r.get(2)?,
        artists: unpack(r.get_ref(3)?.as_str()?),
        album: r.get(4)?,
        album_id: r.get::<_, Option<i64>>(5)?.map(Id),
        album_artists: unpack(r.get_ref(6)?.as_str()?),
        track: r.get(7)?,
        disc: r.get(8)?,
        date: r.get(9)?,
        genres: unpack(r.get_ref(10)?.as_str()?),
        duration_ms: r.get::<_, i64>(11)? as u64,
        sample_rate: r.get(12)?,
        bits: r.get(13)?,
        channels: r.get(14)?,
        playable: r.get(15)?,
        modified: r.get(16)?,
    })
}

fn collect<T>(run: impl FnOnce(&mut dyn FnMut(T) -> bool) -> Result<()>) -> Result<Vec<T>> {
    let mut out = Vec::new();
    run(&mut |item| {
        out.push(item);
        true
    })?;
    Ok(out)
}

impl Library {
    pub fn status(&self) -> Result<Status> {
        self.read(|conn| {
            let count = |table: &str| conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0));
            let (version, generation) = db::tokens(conn)?;
            Ok(Status {
                albums: count("album")? as u64,
                artists: count("artist")? as u64,
                tracks: db::count_songs(conn)?,
                scanning: self.is_scanning(),
                version,
                generation,
            })
        })
    }

    /// How many albums are not named by any song.
    pub fn unknown_albums(&self) -> Result<u64> {
        let sql = "SELECT count(*) FROM album WHERE sort = ? AND name = ?";
        self.read(|conn| Ok(conn.query_row(sql, [&text::fold(db::UNKNOWN), db::UNKNOWN], |r| r.get::<_, i64>(0))? as u64))
    }

    /// Only the version, for answering "has anything changed" cheaply.
    pub fn version(&self) -> Result<String> {
        self.read(|conn| Ok(db::tokens(conn)?.0))
    }

    /// Albums one at a time, sorted by name, without holding them all.
    pub fn each_album(&self, q: &AlbumQuery, each: &mut dyn FnMut(Album) -> bool) -> Result<()> {
        let mut sql = Sql::new(ALBUM);
        if let Some(Id(id)) = q.artist {
            sql.filter("id IN (SELECT album_id FROM album_artist WHERE artist_id = ?)", [Value::Integer(id)]);
        }
        if let Some(name) = &q.artist_name {
            sql.filter(
                "id IN (SELECT album_id FROM album_artist JOIN artist ON artist.id = artist_id WHERE artist.name = ?)",
                [Value::Text(name.clone())],
            );
        }
        if let Some(name) = &q.name {
            sql.filter("sort = ? AND name = ?", [Value::Text(text::fold(name)), Value::Text(name.clone())]);
        }
        sql.genres("genres", &q.genres);
        if let Some(t) = &q.text {
            sql.filter("folded LIKE ? ESCAPE '\\'", [Value::Text(like(t))]);
        }
        sql.finish("sort, name, id", &q.page);
        self.read(|conn| sql.run(conn, album, each))
    }

    pub fn albums(&self, q: &AlbumQuery) -> Result<Vec<Album>> {
        collect(|each| self.each_album(q, each))
    }

    pub fn album(&self, id: Id) -> Result<Option<AlbumDetail>> {
        let mut found = None;
        self.read(|conn| {
            let mut sql = Sql::new(ALBUM);
            sql.filter("id = ?", [Value::Integer(id.0)]);
            sql.run(conn, album, &mut |a| {
                found = Some(a);
                false
            })
        })?;
        let Some(album) = found else { return Ok(None) };
        let tracks = self.tracks(&TrackQuery { album: Some(id), ..Default::default() })?;
        Ok(Some(AlbumDetail { album, tracks }))
    }

    /// Without biographies: those of ten thousand artists are megabytes.
    pub fn each_artist(&self, q: &ArtistQuery, each: &mut dyn FnMut(Artist) -> bool) -> Result<()> {
        let mut sql = Sql::new(ARTIST);
        if let Some(name) = &q.name {
            sql.filter("a.name = ?", [Value::Text(name.clone())]);
        }
        if let Some(mbid) = &q.mbid {
            sql.filter("EXISTS(SELECT 1 FROM json_each(i.meta, '$.mbid') WHERE value = ?)", [Value::Text(mbid.clone())]);
        }
        sql.genres("i.meta, '$.genres'", &q.genres);
        if let Some(t) = &q.text {
            sql.filter("a.sort LIKE ? ESCAPE '\\'", [Value::Text(like(t))]);
        }
        sql.finish("a.sort, a.name", &q.page);
        let brief = |r: &Row| {
            let mut artist = artist(r)?;
            if let Some(meta) = &mut artist.metadata {
                (meta.biography, meta.biography_source) = (None, None);
            }
            Ok(artist)
        };
        self.read(|conn| sql.run(conn, brief, each))
    }

    pub fn artists(&self, q: &ArtistQuery) -> Result<Vec<Artist>> {
        collect(|each| self.each_artist(q, each))
    }

    pub fn artist(&self, id: Id) -> Result<Option<Artist>> {
        let mut sql = Sql::new(ARTIST);
        sql.filter("a.id = ?", [Value::Integer(id.0)]);
        Ok(collect(|each| self.read(|conn| sql.run(conn, artist, each)))?.pop())
    }

    /// Tracks of an album in playing order, all others by path.
    pub fn each_track(&self, q: &TrackQuery, each: &mut dyn FnMut(Track) -> bool) -> Result<()> {
        let mut sql = Sql::new(TRACK);
        if let Some(Id(id)) = q.album {
            sql.filter("album_id = ?", [Value::Integer(id)]);
        }
        if let Some(path) = &q.path {
            sql.filter("path = ?", [Value::Text(path.clone())]);
        }
        if let Some(t) = &q.text {
            let Some(words) = text::fts(t) else { return Ok(()) };
            sql.filter("id IN (SELECT rowid FROM song_fts WHERE song_fts MATCH ?)", [Value::Text(words)]);
        }
        sql.finish(if q.album.is_some() { "disc, track, path" } else { "path" }, &q.page);
        self.read(|conn| sql.run(conn, track, each))
    }

    pub fn tracks(&self, q: &TrackQuery) -> Result<Vec<Track>> {
        collect(|each| self.each_track(q, each))
    }

    pub fn track(&self, id: Id) -> Result<Option<Track>> {
        let mut sql = Sql::new(TRACK);
        sql.filter("id = ?", [Value::Integer(id.0)]);
        Ok(collect(|each| self.read(|conn| sql.run(conn, track, each)))?.pop())
    }

    pub fn genres(&self) -> Result<Vec<Genre>> {
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT value, count(*) FROM album, json_each(album.genres) GROUP BY value ORDER BY value")?;
            let rows = stmt.query_map([], |r| Ok(Genre { name: r.get(0)?, albums: r.get(1)? }))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}
