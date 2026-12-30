#![allow(dead_code)]
use ampd::library::{Config, Library};
use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::{ItemKey, Tag, TagExt};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// A music folder and a database in a directory of their own.
pub struct Music {
    pub tmp: TempDir,
}

impl Music {
    pub fn new() -> Music {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("music")).unwrap();
        Music { tmp }
    }
    pub fn dir(&self) -> PathBuf {
        self.tmp.path().join("music")
    }
    pub fn open(&self) -> Library {
        Library::open(Config::new(self.dir(), self.tmp.path().join("library.db"))).unwrap()
    }
    pub fn scanned(&self) -> Library {
        let lib = self.open();
        lib.scan().unwrap();
        lib
    }
    /// A FLAC file with exactly these tags.
    pub fn song(&self, path: &str, tags: &[(ItemKey, &str)]) -> PathBuf {
        let to = self.dir().join(path);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(fixture("tone.flac"), &to).unwrap();
        retag(&to, tags);
        to
    }
    /// A song with the usual tags. An empty album artist writes none.
    pub fn track(&self, path: &str, album: &str, album_artist: &str, title: &str, no: u32) -> PathBuf {
        let no = no.to_string();
        let mut tags = vec![
            (ItemKey::TrackTitle, title),
            (ItemKey::AlbumTitle, album),
            (ItemKey::TrackNumber, no.as_str()),
        ];
        if !album_artist.is_empty() {
            tags.push((ItemKey::AlbumArtist, album_artist));
            tags.push((ItemKey::TrackArtist, album_artist));
        }
        self.song(path, &tags)
    }
}

pub fn retag(path: &Path, tags: &[(ItemKey, &str)]) {
    let file = lofty::read_from_path(path).unwrap();
    let mut tag = Tag::new(file.primary_tag_type());
    for (key, value) in tags {
        tag.push(lofty::tag::TagItem::new(*key, lofty::tag::ItemValue::Text(value.to_string())));
    }
    file.primary_tag().unwrap().remove_from_path(path, WriteOptions::default()).unwrap();
    tag.save_to_path(path, WriteOptions::default()).unwrap();
    let _ = file.properties();
}
