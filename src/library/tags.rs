//! Reading the tags of one file.

use lofty::config::{ParseOptions, ParsingMode};
use lofty::error::FileParseError;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag};
use std::path::Path;

const PLAYABLE: &[&str] = &["flac", "mp3", "ogg", "oga", "opus", "m4a", "m4b", "mp4", "aac", "wav", "wave", "aif", "aiff", "dsf", "dff"];
/// Listed so that they do not silently disappear.
const KNOWN: &[&str] = &["wma", "ape", "wv", "mpc"];

/// None if the file is not music, else whether ampd can play it.
pub fn music(path: &Path) -> Option<bool> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if PLAYABLE.contains(&ext.as_str()) {
        Some(true)
    } else {
        KNOWN.contains(&ext.as_str()).then_some(false)
    }
}

#[derive(Debug, Default)]
pub struct Tags {
    pub title: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub album_artists: Vec<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub date: Option<String>,
    pub genres: Vec<String>,
    pub duration_ms: u64,
    pub sample_rate: Option<u32>,
    pub bits: Option<u32>,
    pub channels: Option<u32>,
}

fn all(tag: &Tag, key: ItemKey) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in tag.get_strings(key).flat_map(|v| v.split('\0')).map(str::trim) {
        if !v.is_empty() && !out.iter().any(|o| o == v) {
            out.push(v.to_string());
        }
    }
    out
}

fn first(tag: &Tag, key: ItemKey) -> Option<String> {
    all(tag, key).into_iter().next()
}

/// "3" and "3/12" are both 3.
fn number(tag: &Tag, key: ItemKey) -> Option<u32> {
    first(tag, key)?.split('/').next()?.trim().parse().ok()
}

/// The disk or the network failed, not the file. Damaged files also end too
/// early or hold nonsense, and no later attempt changes that.
fn may_pass(e: &FileParseError) -> bool {
    use std::io::ErrorKind::{InvalidData, InvalidInput, UnexpectedEof};
    std::iter::successors(Some(e as &dyn std::error::Error), |e| e.source())
        .filter_map(|e| e.downcast_ref::<std::io::Error>())
        .any(|e| !matches!(e.kind(), InvalidData | InvalidInput | UnexpectedEof))
}

/// What can be read of a file. A file that cannot be parsed has no tags; it is
/// still a file in the library. None if it is worth trying again.
pub fn read(path: &Path) -> Option<Tags> {
    // The parsers see whatever is on a user's disk. A panic in one of them
    // must cost one file, not the scan.
    match std::panic::catch_unwind(|| parse(path)) {
        Ok(Ok(tags)) => Some(tags),
        Ok(Err(e)) if may_pass(&e) => {
            log::warn!("{}: cannot be read now: {e}", path.display());
            None
        }
        Ok(Err(e)) => {
            log::warn!("{}: cannot read tags: {e}", path.display());
            Some(Tags::default())
        }
        Err(_) => {
            log::error!("{}: the tag parser failed", path.display());
            Some(Tags::default())
        }
    }
}

fn parse(path: &Path) -> Result<Tags, FileParseError> {
    let mut options = ParseOptions::new();
    options.read_cover_art(false).parsing_mode(ParsingMode::Relaxed);
    let file = Probe::open(path)?.options(options).guess_file_type()?.read()?;
    let p = file.properties();
    let mut tags = Tags {
        duration_ms: p.duration().as_millis() as u64,
        sample_rate: p.sample_rate(),
        bits: p.bit_depth().map(u32::from),
        channels: p.channels().map(u32::from),
        ..Default::default()
    };
    if let Some(t) = file.primary_tag().or_else(|| file.first_tag()) {
        tags.title = first(t, ItemKey::TrackTitle);
        tags.artists = all(t, ItemKey::TrackArtist);
        tags.album = first(t, ItemKey::AlbumTitle);
        tags.album_artists = all(t, ItemKey::AlbumArtist);
        tags.track = number(t, ItemKey::TrackNumber);
        tags.disc = number(t, ItemKey::DiscNumber);
        tags.date = [ItemKey::RecordingDate, ItemKey::Year, ItemKey::ReleaseDate].into_iter().find_map(|k| first(t, k));
        for g in all(t, ItemKey::Genre).iter().flat_map(|g| g.split(';')).map(str::trim) {
            if !g.is_empty() && !tags.genres.iter().any(|o| o == g) {
                tags.genres.push(g.to_string());
            }
        }
    }
    Ok(tags)
}
