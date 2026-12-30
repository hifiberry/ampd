//! Saved playlists: M3U files in one folder, as MPD keeps them.

use crate::protocol::{Ack, Code, Result};
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 32 * 1024 * 1024;

pub struct Playlists {
    dir: PathBuf,
    music: String,
}

fn none() -> Ack {
    Ack::new(Code::NoExist, "No such playlist")
}

impl From<std::io::Error> for Ack {
    fn from(e: std::io::Error) -> Ack {
        log::error!("playlists: {e}");
        Ack::new(Code::System, e.to_string())
    }
}

impl Playlists {
    pub fn new(dir: PathBuf, music_dir: &Path) -> Playlists {
        Playlists { dir, music: format!("{}/", music_dir.display()) }
    }

    /// Only a name, never a way to another folder.
    fn path(&self, name: &str) -> Result<PathBuf> {
        if name.is_empty() || name.starts_with('.') || name.contains('/') || name.chars().any(char::is_control) {
            return Err(Ack::argument("Bad playlist name"));
        }
        Ok(self.dir.join(format!("{name}.m3u")))
    }

    /// Names and the time of the last change, sorted.
    pub fn list(&self) -> Vec<(String, i64)> {
        let mut found: Vec<_> = std::fs::read_dir(&self.dir).into_iter().flatten().flatten().filter_map(|e| {
            let name = e.file_name().to_str()?.strip_suffix(".m3u")?.to_string();
            self.path(&name).ok()?;
            let changed = e.metadata().ok()?.modified().ok()?;
            Some((name, changed.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)))
        }).collect();
        found.sort_unstable();
        found
    }

    /// What the file names. Whether that is music is for others to say.
    pub fn read(&self, name: &str) -> Result<Vec<String>> {
        let path = self.path(name)?;
        let size = std::fs::metadata(&path).map_err(|_| none())?.len();
        if size > MAX_BYTES {
            return Err(Ack::new(Code::TooLarge, "Playlist is too large"));
        }
        let text = String::from_utf8_lossy(&std::fs::read(path)?).into_owned();
        Ok(text.trim_start_matches('\u{feff}').lines().map(str::trim_end)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.strip_prefix(&self.music).unwrap_or(l).to_string())
            .collect())
    }

    pub fn write(&self, name: &str, songs: &[String]) -> Result<()> {
        let path = self.path(name)?;
        std::fs::create_dir_all(&self.dir)?;
        let new = self.dir.join(format!(".{name}.new"));
        std::fs::write(&new, songs.iter().map(|s| format!("{s}\n")).collect::<String>())?;
        Ok(std::fs::rename(new, path)?)
    }

    pub fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.path(name)?.exists())
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        std::fs::remove_file(self.path(name)?).map_err(|_| none())
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        let (from, to) = (self.path(from)?, self.path(to)?);
        if !from.exists() {
            return Err(none());
        }
        if to.exists() {
            return Err(Ack::new(Code::Exist, "Playlist exists already"));
        }
        Ok(std::fs::rename(from, to)?)
    }
}
