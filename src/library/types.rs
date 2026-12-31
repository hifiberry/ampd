//! What the library hands out and takes in. The JSON of the library interface
//! is these types, so a change here is a change for its clients.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An id that stays the same across rescans and new databases. JSON carries it
/// as a string: a number of this size does not survive JavaScript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id(pub i64);

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::str::FromStr for Id {
    type Err = std::num::ParseIntError;
    fn from_str(s: &str) -> Result<Id, Self::Err> {
        s.parse().map(Id)
    }
}
impl Serialize for Id {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Id, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Album {
    pub id: Id,
    pub name: String,
    pub artists: Vec<String>,
    /// The album artist as tagged, before it was split.
    pub album_artist: String,
    pub date: Option<String>,
    pub genres: Vec<String>,
    /// Relative to the music folder.
    pub folder: String,
    pub track_count: u32,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AlbumDetail {
    #[serde(flatten)]
    pub album: Album,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Track {
    pub id: Id,
    /// Relative to the music folder; the name the MPD protocol uses too.
    pub path: String,
    pub title: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub album_id: Option<Id>,
    pub album_artists: Vec<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub date: Option<String>,
    pub genres: Vec<String>,
    pub duration_ms: u64,
    pub sample_rate: Option<u32>,
    pub bits: Option<u32>,
    pub channels: Option<u32>,
    /// False for a format ampd has no decoder for.
    pub playable: bool,
    /// When the file changed, in seconds since 1970.
    #[serde(skip)]
    pub modified: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Artist {
    pub id: Id,
    pub name: String,
    pub is_multi: bool,
    pub album_count: u32,
    pub metadata: Option<ArtistMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ArtistMeta {
    pub mbid: Vec<String>,
    pub genres: Vec<String>,
    pub thumb_url: Vec<String>,
    pub banner_url: Vec<String>,
    pub biography: Option<String>,
    pub biography_source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Genre {
    pub name: String,
    pub albums: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub albums: u64,
    pub artists: u64,
    pub tracks: u64,
    pub scanning: bool,
    /// Changes with anything a client can see. Compare for equality only.
    pub version: String,
    /// Changes when the library was rebuilt from nothing.
    pub generation: String,
}

#[derive(Debug, Clone, Default)]
pub struct Page {
    pub offset: u64,
    pub limit: Option<u64>,
}

/// Every filter that is set has to match; of several genres, one.
#[derive(Debug, Clone, Default)]
pub struct AlbumQuery {
    pub artist: Option<Id>,
    pub artist_name: Option<String>,
    pub name: Option<String>,
    pub genres: Vec<String>,
    pub text: Option<String>,
    pub page: Page,
}

#[derive(Debug, Clone, Default)]
pub struct ArtistQuery {
    pub mbid: Option<String>,
    pub name: Option<String>,
    pub genres: Vec<String>,
    pub text: Option<String>,
    pub page: Page,
}

#[derive(Debug, Clone, Default)]
pub struct TrackQuery {
    pub album: Option<Id>,
    pub path: Option<String>,
    pub text: Option<String>,
    pub page: Page,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ScanReport {
    pub added: u64,
    pub updated: u64,
    pub removed: u64,
    /// Folders that could not be read. Their songs were kept.
    pub unavailable: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Changed { version: String, generation: String },
    /// Every few seconds while a scan runs, and when it ends.
    Scan(Box<ScanProgress>),
    /// The check after a scan found something that the scan had not seen.
    Checked,
}

/// What a scan does and how far it is. Without one, only `last` is filled.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ScanProgress {
    pub running: bool,
    /// In seconds since 1970.
    pub started: Option<u64>,
    pub elapsed_s: u64,
    /// Music files seen so far; all of them once `counted`.
    pub files_found: u64,
    pub counted: bool,
    /// New and changed files among them. Only their tags are read.
    pub to_read: u64,
    pub read: u64,
    pub unreadable: u64,
    /// Of all files, how many are dealt with. None while it is not known how
    /// many there are.
    pub percent: Option<f64>,
    pub remaining_s: Option<u64>,
    /// The folder looked through now, until all are.
    pub folder: Option<String>,
    /// The files being read now.
    pub reading: Vec<String>,
    /// The song read last.
    pub song: Option<ScanSong>,
    pub last: Option<LastScan>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ScanSong {
    pub path: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

/// The last scan since the start of the program.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LastScan {
    /// In seconds since 1970.
    pub finished: u64,
    pub took_s: u64,
    /// Why it did not get to the end.
    pub error: Option<String>,
    #[serde(flatten)]
    pub report: ScanReport,
}

/// What was looked up about an artist. The fields replace what was stored.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ArtistSummary {
    pub name: String,
    #[serde(default)]
    pub mbid: Vec<String>,
    #[serde(default)]
    pub is_multi: bool,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub thumb_url: Vec<String>,
    #[serde(default)]
    pub banner_url: Vec<String>,
    #[serde(default)]
    pub biography: Option<String>,
    #[serde(default)]
    pub biography_source: Option<String>,
    /// The artists an album artist tagged as `name` really is.
    #[serde(default)]
    pub split_into: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AlbumGenres {
    pub id: Id,
    #[serde(default)]
    pub genres: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrichmentBatch {
    /// The generation the batch was looked up for. None makes no claim.
    #[serde(default)]
    pub library_generation: Option<String>,
    #[serde(default)]
    pub artists: Vec<ArtistSummary>,
    #[serde(default)]
    pub albums: Vec<AlbumGenres>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Applied {
    pub artists: usize,
    pub albums: usize,
    pub library_version: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("the batch is for another generation of the library")]
    Stale { current: String },
    #[error(transparent)]
    Library(#[from] super::Error),
}
impl From<rusqlite::Error> for ApplyError {
    fn from(e: rusqlite::Error) -> Self {
        ApplyError::Library(e.into())
    }
}
