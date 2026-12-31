//! Cover art: an image in the album's folder, else one inside a song.

use super::*;
use lofty::file::TaggedFileExt;
use std::path::Path;

const NAMES: &[&str] = &["cover", "folder", "album", "front"];
const TYPES: &[&str] = &["jpg", "jpeg", "png", "webp"];
/// Larger than any sensible cover, small enough not to exhaust a small device.
const MAX_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Image {
    pub mime: String,
    pub data: Vec<u8>,
}

/// By content: names and tags lie.
fn mime(data: &[u8]) -> &'static str {
    match data {
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ => "application/octet-stream",
    }
}

fn in_folder(dir: &Path) -> Option<Image> {
    let best = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_ascii_lowercase();
            let (stem, ext) = name.rsplit_once('.')?;
            let rank = NAMES.iter().position(|n| *n == stem)?;
            TYPES.contains(&ext).then(|| (rank, name.clone(), e.path()))
        })
        .min()?;
    if std::fs::metadata(&best.2).ok()?.len() > MAX_BYTES {
        return None;
    }
    let data = std::fs::read(best.2).ok()?;
    Some(Image { mime: mime(&data).into(), data })
}

fn in_file(path: &Path) -> Option<Image> {
    let file = std::panic::catch_unwind(|| lofty::read_from_path(path).ok()).ok()??;
    let pictures = || file.tags().iter().flat_map(|t| t.pictures());
    let picture = pictures().find(|p| p.pic_type() == lofty::picture::PictureType::CoverFront).or_else(|| pictures().next())?;
    let data = picture.data().to_vec();
    Some(Image { mime: mime(&data).into(), data })
}

/// Clients remember that there is no cover. If the song is not there either,
/// a drive or a share is away, and nothing is known about covers.
fn none_only_if_there(image: Option<Image>, song: &Path) -> Result<Option<Image>> {
    if image.is_none() {
        std::fs::metadata(song)?;
    }
    Ok(image)
}

impl Library {
    pub fn album_cover(&self, id: Id) -> Result<Option<Image>> {
        let Some(found) = self.album(id)? else { return Ok(None) };
        let root = self.music_dir();
        let Some(first) = found.tracks.first().map(|t| root.join(&t.path)) else { return Ok(None) };
        let image = first
            .parent()
            .and_then(in_folder)
            .or_else(|| in_folder(&root.join(&found.album.folder)))
            .or_else(|| in_file(&first));
        none_only_if_there(image, &first)
    }

    /// A song's own image first: in a folder of singles each has its own.
    pub fn track_cover(&self, id: Id) -> Result<Option<Image>> {
        let Some(track) = self.track(id)? else { return Ok(None) };
        let path = self.music_dir().join(&track.path);
        none_only_if_there(in_file(&path).or_else(|| path.parent().and_then(in_folder)), &path)
    }

    /// The image in a song's folder.
    pub fn folder_cover(&self, path: &str) -> Option<Image> {
        self.music_dir().join(path).parent().and_then(in_folder)
    }

    /// The image inside a song's file.
    pub fn embedded_cover(&self, path: &str) -> Option<Image> {
        in_file(&self.music_dir().join(path))
    }
}
