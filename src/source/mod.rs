//! Where music comes from: files of the library, and the network.

mod hls;
mod http;
mod pipe;
mod ts;
mod url;

pub use pipe::Cancel;

use crate::decode::{Decoder, Error, Result};
use crate::replay_gain::{self, Gains};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use url::Url;

/// Playlists that point to playlists that point to...
const MAX_HOPS: u32 = 5;
const MAX_PLAYLIST: u64 = 1024 * 1024;

/// What a station says about itself. The title changes with the song.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tags {
    pub name: Option<String>,
    pub title: Option<String>,
}

/// Music without an end.
#[derive(Clone, Default)]
pub struct Stream {
    pub tags: Arc<Mutex<Tags>>,
}

pub struct Song {
    pub decoder: Decoder,
    /// None for something with a beginning and an end.
    pub stream: Option<Stream>,
    pub gains: Gains,
}

pub fn is_url(uri: &str) -> bool {
    Url::parse(uri).is_ok()
}

/// Open a song by its path in the library, or a stream by its address.
pub fn open(music_dir: &Path, uri: &str, cancel: &Cancel) -> Result<Song> {
    if !uri.contains("://") {
        let path = music_dir.join(uri);
        let file = std::fs::File::open(&path).map_err(|e| Error::Read(e.into()))?;
        return Ok(Song { decoder: Decoder::open(Box::new(file), extension(uri))?, stream: None, gains: replay_gain::read(&path) });
    }
    let failed = |e: std::io::Error| Error::Read(e.into());
    let mut url = Url::parse(uri).map_err(failed)?;
    for _ in 0..MAX_HOPS {
        // Connecting can take long, so it happens where it can be left.
        let from = url.clone();
        let mut answer = pipe::unless_cancelled(cancel, move || http::get(&from, 0)).map_err(failed)?;
        let kind = answer.header("content-type").unwrap_or_default().split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        let path = answer.url.path().to_ascii_lowercase();
        let list = kind.contains("mpegurl") || kind.contains("scpls") || [".m3u", ".m3u8", ".pls"].iter().any(|e| path.ends_with(e));
        if !list {
            return play(answer, &kind, cancel);
        }
        let base = answer.url.clone();
        let text = pipe::unless_cancelled(cancel, move || {
            let mut text = Vec::new();
            answer.by_ref().take(MAX_PLAYLIST).read_to_end(&mut text)?;
            Ok(String::from_utf8_lossy(&text).into_owned())
        }).map_err(failed)?;
        if text.contains("#EXT-X-") {
            let (source, extension, stream) = hls::open(&base, text, cancel).map_err(failed)?;
            return Ok(Song { decoder: Decoder::open(Box::new(source), Some(extension))?, stream: Some(stream), gains: Gains::default() });
        }
        url = base.join(first_entry(&text).ok_or(Error::Unsupported)?).map_err(failed)?;
    }
    Err(Error::Read("too many playlists in a row".into()))
}

fn play(answer: http::Answer, kind: &str, cancel: &Cancel) -> Result<Song> {
    let hint = match kind {
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/aac" | "audio/aacp" | "audio/x-aac" => "aac",
        "audio/ogg" | "application/ogg" | "audio/opus" | "audio/vorbis" => "ogg",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "video/mp4" => "m4a",
        "text/html" => return Err(Error::Unsupported),
        _ => extension(answer.url.path()).unwrap_or_default(),
    }.to_string();
    if answer.length.is_some() {
        let source = http::File::new(answer, cancel.clone());
        return Ok(Song { decoder: Decoder::open(Box::new(source), Some(&hint))?, stream: None, gains: Gains::default() });
    }
    let (source, stream) = http::live(answer, cancel);
    Ok(Song { decoder: Decoder::open(Box::new(source), Some(&hint))?, stream: Some(stream), gains: Gains::default() })
}

fn extension(path: &str) -> Option<&str> {
    path.rsplit('/').next()?.rsplit_once('.').map(|(_, e)| e)
}

/// The first address in an M3U or PLS playlist.
fn first_entry(text: &str) -> Option<&str> {
    let mut lines = text.lines().map(str::trim).map(|l| l.trim_start_matches('\u{feff}')).filter(|l| !l.is_empty());
    if text.to_ascii_lowercase().contains("[playlist]") {
        return lines.find_map(|l| l.split_once('=').filter(|(k, _)| k.to_ascii_lowercase().starts_with("file"))).map(|(_, v)| v.trim());
    }
    lines.find(|l| !l.starts_with('#'))
}
