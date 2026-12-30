//! Folding, hashing and packing of text.

use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// Separates the values of a tag that has several, in one column.
const UNIT: char = '\u{1f}';

/// Lower case without accents, for sorting and searching.
pub fn fold(s: &str) -> String {
    s.nfkd().filter(|c| !is_combining_mark(*c)).flat_map(char::to_lowercase).collect()
}

pub fn pack<S: AsRef<str>>(values: &[S]) -> String {
    let mut out = String::new();
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push(UNIT);
        }
        out.extend(v.as_ref().chars().filter(|c| *c != UNIT));
    }
    out
}

pub fn unpack(s: &str) -> Vec<String> {
    s.split(UNIT).filter(|v| !v.is_empty()).map(str::to_string).collect()
}

/// FNV-1a over the parts, kept positive. Written out here because ids are
/// stored by clients: the standard library's hasher may change with a release.
pub fn stable_id(parts: &[&str]) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for b in part.bytes().chain([0]) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    (h >> 1) as i64
}

/// A LIKE pattern for "contains `s`", to be used with ESCAPE '\'.
pub fn like(s: &str) -> String {
    let mut out = String::from("%");
    for c in fold(s).chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// A full-text query: every word is the start of a word in the song. None if
/// there is no word in `s`.
pub fn fts(s: &str) -> Option<String> {
    let words: Vec<String> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// The folder of an album whose song is in `dir`: a folder per disc is part of
/// the album's folder.
pub fn album_folder(dir: &str) -> &str {
    let (parent, last) = dir.rsplit_once('/').unwrap_or(("", dir));
    let lower = last.to_ascii_lowercase();
    let number = ["cd", "disc", "disk", "dvd"]
        .iter()
        .find_map(|p| lower.strip_prefix(p))
        .map(|r| r.trim_start_matches([' ', '-', '_', '.']));
    let is_disc = number.is_some_and(|n| {
        let rest = n.trim_start_matches(|c: char| c.is_ascii_digit());
        rest.len() < n.len() && !rest.starts_with(char::is_alphanumeric)
    });
    // A disc folder at the top has nothing above it to belong to.
    if is_disc && !parent.is_empty() { parent } else { dir }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_never_change() {
        // Clients store these. If this fails, every stored id breaks.
        assert_eq!(stable_id(&["a", "b"]), stable_id(&["a", "b"]));
        assert_ne!(stable_id(&["ab", ""]), stable_id(&["a", "b"]));
        assert_eq!(stable_id(&["Björk"]), 1615620022334322744);
    }

    #[test]
    fn only_disc_folders_are_left_out() {
        for (dir, want) in [
            ("A/B/CD1", "A/B"), ("A/B/Disc 02", "A/B"), ("A/B/disk-1 (live)", "A/B"),
            ("A/B", "A/B"), ("A/Discovery", "A/Discovery"), ("A/CD", "A/CD"),
            ("A/CD1st", "A/CD1st"), ("CD1", "CD1"), ("", ""),
        ] {
            assert_eq!(album_folder(dir), want, "{dir}");
        }
    }
}
