//! Songs by any combination of tags, and the folders they are in: what the
//! MPD protocol asks for.

use super::query::{track, TRACK};
use super::text::{fold, unpack};
use super::*;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::OptionalExtension;
use std::collections::BTreeSet;
use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    File,
    Artist,
    AlbumArtist,
    Album,
    Title,
    Track,
    Disc,
    Date,
    Genre,
}

impl Tag {
    /// The tags of a song; a file's name is none.
    pub const ALL: [Tag; 8] =
        [Tag::Artist, Tag::AlbumArtist, Tag::Album, Tag::Title, Tag::Track, Tag::Disc, Tag::Date, Tag::Genre];

    pub fn name(self) -> &'static str {
        match self {
            Tag::File => "file",
            Tag::Artist => "Artist",
            Tag::AlbumArtist => "AlbumArtist",
            Tag::Album => "Album",
            Tag::Title => "Title",
            Tag::Track => "Track",
            Tag::Disc => "Disc",
            Tag::Date => "Date",
            Tag::Genre => "Genre",
        }
    }

    pub fn parse(name: &str) -> Option<Tag> {
        Tag::ALL.into_iter().chain([Tag::File]).find(|t| t.name().eq_ignore_ascii_case(name))
    }

    /// Never NULL. Several values are separated as in [`text::pack`].
    fn column(self) -> &'static str {
        match self {
            Tag::File => "path",
            Tag::Artist => "artist",
            // A song without one belongs to its artist's album.
            Tag::AlbumArtist => "(CASE album_artist WHEN '' THEN artist ELSE album_artist END)",
            Tag::Album => "coalesce(album, '')",
            Tag::Title => "coalesce(title, '')",
            Tag::Track => "coalesce(CAST(track AS TEXT), '')",
            Tag::Disc => "coalesce(CAST(disc AS TEXT), '')",
            Tag::Date => "coalesce(date, '')",
            Tag::Genre => "genre",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    Equals,
    Contains,
    StartsWith,
    Regex,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    /// Of a tag with several values, one has to match. No tag means any.
    Tag { tag: Option<Tag>, kind: Match, value: String, fold: bool },
    /// Songs in this folder or below, or this song.
    Base(String),
    /// Seconds since 1970.
    ModifiedSince(i64),
    Not(Box<Filter>),
    And(Vec<Filter>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Path,
    Tag(Tag),
    Modified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Folder(String),
    Song(String),
}

/// A short pattern can stand for a huge one. This is enough for what people
/// look for, and every column that is searched holds one.
const PATTERN_BYTES: usize = 256 * 1024;

pub fn pattern(text: &str) -> std::result::Result<regex::Regex, regex::Error> {
    regex::RegexBuilder::new(text).size_limit(PATTERN_BYTES).dfa_size_limit(PATTERN_BYTES).build()
}

pub fn add_functions(conn: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("fold", 1, flags, |ctx| Ok(fold(ctx.get_raw(0).as_str()?)))?;
    // The pattern is compiled once per statement, not once per song.
    conn.create_scalar_function("matches", 2, flags, |ctx| {
        let pattern = ctx.get_or_create_aux(0, |v| -> std::result::Result<_, Box<dyn std::error::Error + Send + Sync>> {
            Ok(pattern(v.as_str()?)?)
        })?;
        Ok(ctx.get_raw(1).as_str()?.split('\u{1f}').any(|v| pattern.is_match(v)))
    })
}

/// The first text that is after everything in this folder: '0' follows '/'.
fn after(folder: &str) -> String {
    format!("{folder}0")
}

impl Filter {
    /// How many patterns have to be kept while it runs.
    pub fn patterns(&self) -> usize {
        match self {
            Filter::And(all) => all.iter().map(Filter::patterns).sum(),
            Filter::Not(one) => one.patterns(),
            Filter::Tag { kind: Match::Regex, .. } => 1,
            _ => 0,
        }
    }

    /// An index leads to the songs.
    fn by_album(&self) -> bool {
        match self {
            Filter::And(all) => all.iter().any(Filter::by_album),
            Filter::Tag { tag: Some(Tag::Album), kind: Match::Equals, value, fold: false } => !value.is_empty(),
            _ => false,
        }
    }

    fn sql(&self, out: &mut String, args: &mut Vec<Value>) {
        match self {
            Filter::And(all) if all.is_empty() => out.push('1'),
            Filter::And(all) => join(all, " AND ", out, |f, out| f.sql(out, args)),
            Filter::Not(f) => {
                out.push_str("NOT ");
                f.sql(out, args);
            }
            Filter::ModifiedSince(t) => {
                out.push_str("(mtime >= ?)");
                args.push(Value::Integer(t.saturating_mul(1_000_000_000)));
            }
            Filter::Base(folder) if folder.is_empty() => out.push('1'),
            Filter::Base(folder) => {
                out.push_str("(path = ? OR (path > ? AND path < ?))");
                args.extend([folder.clone(), format!("{folder}/"), after(folder)].map(Value::Text));
            }
            Filter::Tag { tag: None, kind, value, fold } => join(&Tag::ALL, " OR ", out, |t, out| {
                Filter::Tag { tag: Some(*t), kind: *kind, value: value.clone(), fold: *fold }.sql(out, args);
            }),
            // These two have an index.
            Filter::Tag { tag: Some(Tag::File), kind: Match::Equals, value, fold: false } => {
                out.push_str("(path = ?)");
                args.push(Value::Text(value.clone()));
            }
            Filter::Tag { tag: Some(Tag::Album), kind: Match::Equals, value, fold: false } if !value.is_empty() => {
                out.push_str("(album IS NOT NULL AND album_id IN (SELECT id FROM album WHERE sort = ? AND name = ?))");
                args.extend([fold(value), value.clone()].map(Value::Text));
            }
            Filter::Tag { tag: Some(tag), kind, value, fold: folded } => {
                let column = tag.column();
                if *kind == Match::Regex {
                    out.push_str(&format!("matches(?, {column})"));
                    args.push(Value::Text(if *folded { format!("(?i){value}") } else { value.clone() }));
                    return;
                }
                let (column, value) = match folded {
                    true => (format!("fold({column})"), fold(value)),
                    false => (column.to_string(), value.clone()),
                };
                if value.is_empty() && *kind == Match::Equals {
                    out.push_str(&format!("({column} = '')"));
                    return;
                }
                out.push_str(&match kind {
                    Match::Equals => format!("(instr(char(31) || {column} || char(31), char(31) || ? || char(31)) > 0)"),
                    Match::StartsWith => format!("(instr(char(31) || {column}, char(31) || ?) > 0)"),
                    _ => format!("(instr({column}, ?) > 0)"),
                });
                args.push(Value::Text(value));
            }
        }
    }
}

fn join<T>(all: &[T], by: &str, out: &mut String, mut each: impl FnMut(&T, &mut String)) {
    out.push('(');
    for (i, one) in all.iter().enumerate() {
        if i > 0 {
            out.push_str(by);
        }
        each(one, out);
    }
    out.push(')');
}

impl Library {
    /// The songs a filter finds, one at a time until `each` returns false.
    pub fn each_song(
        &self, filter: &Filter, (sort, down): (Sort, bool), window: Range<usize>, each: &mut dyn FnMut(Track) -> bool,
    ) -> Result<()> {
        let (mut sql, mut args) = (format!("{TRACK} WHERE "), Vec::new());
        filter.sql(&mut sql, &mut args);
        let key = match sort {
            // The plus keeps SQLite from reading the whole library in order of
            // the path when the album leads to a few songs.
            Sort::Path if filter.by_album() => "+path".to_string(),
            Sort::Path => "path".to_string(),
            Sort::Modified => "mtime".to_string(),
            Sort::Tag(Tag::Track) => "track".to_string(),
            Sort::Tag(Tag::Disc) => "disc".to_string(),
            Sort::Tag(t) => format!("fold({})", t.column()),
        };
        let down = if down { " DESC" } else { "" };
        sql.push_str(&format!(" ORDER BY {key}{down}{} LIMIT ? OFFSET ?", if sort == Sort::Path { "" } else { ", path" }));
        let number = |n: usize| Value::Integer(i64::try_from(n).unwrap_or(i64::MAX));
        args.extend([number(window.len()), number(window.start)]);
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
            while let Some(row) = rows.next()? {
                if !each(track(row)?) {
                    break;
                }
            }
            Ok(())
        })
    }

    /// The song with this path.
    pub fn song(&self, path: &str) -> Result<Option<Track>> {
        let q = TrackQuery { path: Some(path.into()), ..Default::default() };
        Ok(self.tracks(&q)?.pop())
    }

    /// The paths of the songs in a folder, or of this one song.
    pub fn paths(&self, base: &str) -> Result<Vec<String>> {
        let (mut sql, mut args) = ("SELECT path FROM song WHERE ".to_string(), Vec::new());
        Filter::Base(base.into()).sql(&mut sql, &mut args);
        sql.push_str(" ORDER BY path");
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(args), |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// How many songs, and how long they play together.
    pub fn count(&self, filter: &Filter) -> Result<(u64, u64)> {
        let (mut sql, mut args) = ("SELECT count(*), coalesce(sum(duration_ms), 0) FROM song WHERE ".to_string(), Vec::new());
        filter.sql(&mut sql, &mut args);
        self.read(|conn| {
            let row = |r: &rusqlite::Row| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64));
            Ok(conn.prepare_cached(&sql)?.query_row(rusqlite::params_from_iter(args), row)?)
        })
    }

    /// Every combination of values these tags have, sorted. A missing tag is
    /// an empty value.
    pub fn values(&self, tags: &[Tag], filter: &Filter) -> Result<BTreeSet<Vec<String>>> {
        let columns: Vec<&str> = tags.iter().map(|t| t.column()).collect();
        let (mut sql, mut args) = (format!("SELECT DISTINCT {} FROM song WHERE ", columns.join(", ")), Vec::new());
        filter.sql(&mut sql, &mut args);
        self.read(|conn| {
            let mut found = BTreeSet::new();
            let mut stmt = conn.prepare_cached(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
            while let Some(row) = rows.next()? {
                let mut combinations = vec![Vec::new()];
                for i in 0..tags.len() {
                    let mut values = unpack(row.get_ref(i)?.as_str().map_err(rusqlite::Error::from)?);
                    if values.is_empty() {
                        values.push(String::new());
                    }
                    combinations = combinations.iter()
                        .flat_map(|c: &Vec<String>| values.iter().map(move |v| c.iter().chain([v]).cloned().collect()))
                        .collect();
                }
                found.extend(combinations);
            }
            Ok(found)
        })
    }

    /// What is directly in a folder: songs first, each sorted. None if
    /// there is no such folder.
    pub fn folder(&self, folder: &str) -> Result<Option<Vec<Entry>>> {
        let (prefix, end) = match folder {
            "" => (String::new(), None),
            f => (format!("{f}/"), Some(after(f))),
        };
        self.read(|conn| {
            // From one entry to the next by index, however much is below them.
            let mut stmt = conn.prepare_cached("SELECT path FROM song WHERE path >= ? ORDER BY path LIMIT 1")?;
            let (mut folders, mut songs, mut from) = (Vec::new(), Vec::new(), prefix.clone());
            while let Some(path) = stmt.query_row([&from], |r| r.get::<_, String>(0)).optional()? {
                if end.as_ref().is_some_and(|e| path >= *e) {
                    break;
                }
                match path[prefix.len()..].split_once('/') {
                    Some((name, _)) => {
                        let name = format!("{prefix}{name}");
                        from = after(&name);
                        folders.push(name);
                    }
                    None => {
                        from = format!("{path}\u{1}");
                        songs.push(Entry::Song(path));
                    }
                }
            }
            // Found in the order of "name/", which is another one.
            folders.sort_unstable();
            songs.extend(folders.into_iter().map(Entry::Folder));
            Ok((!songs.is_empty() || folder.is_empty()).then_some(songs))
        })
    }

    /// Read every file again with the next scan, changed or not.
    pub fn forget_times(&self) -> Result<()> {
        self.writer().execute_batch("BEGIN IMMEDIATE; UPDATE song SET size = -1; DELETE FROM folder; COMMIT")?;
        Ok(())
    }
}
