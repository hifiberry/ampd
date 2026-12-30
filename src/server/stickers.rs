//! Stickers: small notes clients keep about songs, such as ratings. They
//! cannot be found again by a scan, so they have a database of their own.

use crate::library::{is_damage, put_aside};
use crate::protocol::{number, Ack, Code, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::Mutex;

pub struct Stickers(Mutex<Connection>);

impl From<rusqlite::Error> for Ack {
    fn from(e: rusqlite::Error) -> Ack {
        log::error!("stickers: {e}");
        Ack::new(Code::System, e.to_string())
    }
}

impl Stickers {
    pub fn open(path: &Path) -> rusqlite::Result<Stickers> {
        match Stickers::try_open(path) {
            Err(e) if is_damage(&e) => {
                put_aside(path);
                Stickers::try_open(path)
            }
            result => result,
        }
    }

    fn try_open(path: &Path) -> rusqlite::Result<Stickers> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS sticker(uri TEXT NOT NULL, name TEXT NOT NULL, value TEXT NOT NULL,
            PRIMARY KEY(uri, name)) WITHOUT ROWID")?;
        Ok(Stickers(Mutex::new(conn)))
    }

    /// Everything behind `sticker`. Returns what to answer, and whether
    /// something changed.
    pub fn command(&self, args: &[String], is_song: impl Fn(&str) -> Result<bool>) -> Result<(Vec<(&'static str, String)>, bool)> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let conn = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let missing = |name: &str| Ack::new(Code::NoExist, format!("no such sticker: \"{name}\""));
        if args.get(1).is_some_and(|t| *t != "song") {
            return Err(Ack::argument(format!("unknown sticker domain \"{}\"", args[1])));
        }
        if let ["set" | "inc" | "dec", _, uri, ..] = args[..] && !is_song(uri)? {
            return Err(Ack::new(Code::NoExist, "No such song"));
        }
        let get = |uri: &str, name: &str| conn.query_row("SELECT value FROM sticker WHERE uri = ? AND name = ?", [uri, name], |r| r.get::<_, String>(0)).optional();
        let set = |uri: &str, name: &str, value: &str| conn.execute("INSERT OR REPLACE INTO sticker VALUES(?, ?, ?)", [uri, name, value]);
        match args[..] {
            ["get", _, uri, name] => {
                let value = get(uri, name)?.ok_or_else(|| missing(name))?;
                Ok((vec![("sticker", format!("{name}={value}"))], false))
            }
            ["set", _, uri, name, value] => {
                if name.is_empty() || name.contains('=') {
                    return Err(Ack::argument("bad sticker name"));
                }
                set(uri, name, value)?;
                Ok((vec![], true))
            }
            [how @ ("inc" | "dec"), _, uri, name, by] => {
                let (by, now): (i64, i64) = (number(by)?, get(uri, name)?.and_then(|v| v.parse().ok()).unwrap_or(0));
                let to = if how == "inc" { now.saturating_add(by) } else { now.saturating_sub(by) };
                set(uri, name, &to.to_string())?;
                Ok((vec![], true))
            }
            ["delete", _, uri] => Ok((vec![], conn.execute("DELETE FROM sticker WHERE uri = ?", [uri])? > 0)),
            ["delete", _, uri, name] => {
                if conn.execute("DELETE FROM sticker WHERE uri = ? AND name = ?", [uri, name])? == 0 {
                    return Err(missing(name));
                }
                Ok((vec![], true))
            }
            ["list", _, uri] => {
                let mut stmt = conn.prepare("SELECT name, value FROM sticker WHERE uri = ? ORDER BY name")?;
                let rows = stmt.query_map([uri], |r| Ok(("sticker", format!("{}={}", r.get::<_, String>(0)?, r.get::<_, String>(1)?))))?;
                Ok((rows.collect::<rusqlite::Result<_>>()?, false))
            }
            ["find", _, base, name, ref test @ ..] => {
                let (condition, value) = match *test {
                    [] => ("?4 = ''", ""),
                    ["=", v] => ("value = ?4", v),
                    ["<", v] => ("value < ?4", v),
                    [">", v] => ("value > ?4", v),
                    ["eq", v] => ("CAST(value AS INTEGER) = CAST(?4 AS INTEGER)", v),
                    ["lt", v] => ("CAST(value AS INTEGER) < CAST(?4 AS INTEGER)", v),
                    ["gt", v] => ("CAST(value AS INTEGER) > CAST(?4 AS INTEGER)", v),
                    ["contains", v] => ("instr(value, ?4) > 0", v),
                    ["starts_with", v] => ("instr(value, ?4) = 1", v),
                    _ => return Err(Ack::argument("bad sticker filter")),
                };
                let base = base.trim_matches('/');
                let mut stmt = conn.prepare(&format!(
                    "SELECT uri, value FROM sticker WHERE name = ?1 AND (?2 = '' OR uri = ?2 OR (uri > ?2 || '/' AND uri < ?3)) AND {condition} ORDER BY uri"))?;
                let mut rows = stmt.query(params![name, base, format!("{base}0"), value])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(("file", row.get(0)?));
                    out.push(("sticker", format!("{name}={}", row.get::<_, String>(1)?)));
                }
                Ok((out, false))
            }
            _ => Err(Ack::argument("bad request")),
        }
    }
}
