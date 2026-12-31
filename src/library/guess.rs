//! What a song probably is, from the names of its file and folders. It is
//! shown until the tags are read, which takes hours for a large share.

use super::tags::Tags;
use super::text::album_folder;

/// `path` below the folder `base`, which is a share or disk linked or mounted
/// into the music folder and says nothing about the music.
pub fn guess(path: &str, base: &str) -> Tags {
    let below = path.strip_prefix(base).map_or(path, |p| p.trim_start_matches('/'));
    let (dir, file) = below.rsplit_once('/').unwrap_or(("", below));
    let folder = album_folder(dir);
    let disc = dir.strip_prefix(folder).and_then(|d| number(d.trim_start_matches(|c: char| !c.is_ascii_digit())).0);

    let (artist, album) = match folder.rsplit_once('/') {
        Some((above, album)) => (Some(above.rsplit('/').next().unwrap_or(above)), Some(album)),
        None => match folder.split_once(" - ") {
            Some((artist, album)) => (Some(artist), Some(album)),
            None => ((!folder.is_empty()).then_some(folder), None),
        },
    };
    let (date, album) = album.map_or((None, None), |a| {
        let (date, name) = year(a);
        (date, Some(name))
    });
    let artist = artist.map(str::trim).filter(|a| !a.is_empty());

    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem).trim();
    let (track, mut title) = number(stem);
    if let Some(rest) = artist.and_then(|a| title.strip_prefix(a)).and_then(|t| t.strip_prefix(" - ")) {
        title = rest.trim();
    }
    let artists: Vec<String> = artist.map(String::from).into_iter().collect();
    Tags {
        title: Some(title.to_string()).filter(|t| !t.is_empty()),
        album_artists: artists.clone(),
        artists,
        album: album.map(String::from),
        track,
        disc,
        date,
        ..Tags::default()
    }
}

/// "03 - Name", "03. Name", "03_Name" and "03 Name", but not "99 Red Balloons".
fn number(text: &str) -> (Option<u32>, &str) {
    let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, rest) = text.split_at(digits);
    let name = rest.trim_start_matches([' ', '-', '.', '_']);
    let marked = rest.trim_start().starts_with(['-', '.', '_']) || (rest.starts_with(' ') && number.starts_with('0'));
    if (1..=3).contains(&digits) && (rest.is_empty() || marked) && (!name.is_empty() || rest.is_empty()) {
        (number.parse().ok(), if name.is_empty() { text } else { name })
    } else {
        (None, text)
    }
}

/// "[1976] Name", "(1976) Name" and "1976 - Name", without the number
/// and the mark that downloads have at the end.
fn year(album: &str) -> (Option<String>, &str) {
    let is_year = |y: &str| y.len() == 4 && y.bytes().all(|b| b.is_ascii_digit()) && (y.starts_with("19") || y.starts_with("20"));
    let bracketed = |open, close| album.strip_prefix(open).and_then(|a: &str| a.split_once(close));
    let dated = bracketed('[', ']').or_else(|| bracketed('(', ')')).or_else(|| album.split_once(" - "));
    let (date, name) = match dated {
        Some((y, name)) if is_year(y) && !name.trim().is_empty() => (Some(y.to_string()), name.trim()),
        _ => (None, album.trim()),
    };
    let short = name.strip_suffix(']').and_then(|n| n.rsplit_once('['))
        .filter(|(n, id)| !n.trim().is_empty() && id.len() >= 4 && !is_year(id) && id.bytes().all(|b| b.is_ascii_digit()))
        .map(|(n, _)| n.trim());
    let name = short.unwrap_or(name);
    // Tags have this mark elsewhere, if at all.
    (date, name.strip_suffix("(Explicit)").map(str::trim).filter(|n| !n.is_empty()).unwrap_or(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(path: &str, base: &str) -> (String, String, String, Option<u32>, Option<u32>, String) {
        let t = guess(path, base);
        let text = |v: Option<String>| v.unwrap_or_else(|| "-".into());
        (text(t.artists.first().cloned()), text(t.album), text(t.title), t.track, t.disc, text(t.date))
    }
    fn is(artist: &str, album: &str, title: &str, track: Option<u32>, disc: Option<u32>, date: &str)
        -> (String, String, String, Option<u32>, Option<u32>, String) {
        (artist.into(), album.into(), title.into(), track, disc, date.into())
    }

    #[test]
    fn names_of_files_and_folders_say_what_a_song_is() {
        assert_eq!(all("nas/Bob Seger/[1976] Night Moves [81126298]/06 - Bob Seger - Mainstreet.flac", "nas"),
            is("Bob Seger", "Night Moves", "Mainstreet", Some(6), None, "1976"));
        assert_eq!(all("ABBA/Gold/CD 2/03. SOS.mp3", ""), is("ABBA", "Gold", "SOS", Some(3), Some(2), "-"));
        assert_eq!(all("rock/ABBA/1992 - Gold/01 SOS.mp3", ""), is("ABBA", "Gold", "SOS", Some(1), None, "1992"));
        assert_eq!(all("nas/Nena - Live/99 Red Balloons.ogg", "nas"), is("Nena", "Live", "99 Red Balloons", None, None, "-"));
        assert_eq!(all("a/Hits (Live) (Explicit) [4295]/x.mp3", "").1, "Hits (Live)");
        assert_eq!(all("a/Hits [1999]/x.mp3", "").1, "Hits [1999]");
        assert_eq!(all("ABBA/SOS.mp3", ""), is("ABBA", "-", "SOS", None, None, "-"));
        assert_eq!(all("nas/SOS.mp3", "nas"), is("-", "-", "SOS", None, None, "-"));
        assert_eq!(all("a/1984/1999.flac", ""), is("a", "1984", "1999", None, None, "-"));
        assert_eq!(all("a/b/07.flac", ""), is("a", "b", "07", Some(7), None, "-"));
        assert_eq!(all("a/(2001)/- .flac", ""), is("a", "(2001)", "-", None, None, "-"));
    }
}
