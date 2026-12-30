//! The part of an MP4 track that is music.
//!
//! AAC encoders put silence at both ends. An MP4 says how much, in an edit list
//! or, from iTunes, in a comment. Symphonia reads neither.

use std::io::{Read, Result, Seek, SeekFrom};

/// Atoms are read whole up to this size; the ones needed here are tiny.
const MAX_ATOM: u64 = 64 * 1024;
/// Damaged files can nest and repeat without end.
const MAX_ATOMS: u32 = 10_000;
/// What is needed here is five deep.
const MAX_DEPTH: u32 = 8;

/// In units of the track's own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Music {
    pub start: i64,
    pub end: Option<i64>,
}

#[derive(Default)]
struct Found {
    movie_scale: u64,
    /// Of the first track; sound comes first in music files.
    media_scale: Option<u64>,
    edit: Option<(u64, i64)>,
    itunes: Option<(u64, u64)>,
    atoms: u32,
}

fn be(data: &[u8], at: usize, len: usize) -> Option<u64> {
    data.get(at..at + len).map(|b| b.iter().fold(0, |n, b| n << 8 | u64::from(*b)))
}

/// Leaves the source at its start.
pub fn music(source: &mut (impl Read + Seek)) -> Result<Option<Music>> {
    let mut found = Found::default();
    let result = source.seek(SeekFrom::End(0)).and_then(|end| {
        source.seek(SeekFrom::Start(0))?;
        walk(source, end, MAX_DEPTH, &mut found)
    });
    source.seek(SeekFrom::Start(0))?;
    result?;
    Ok(found.music())
}

fn walk(s: &mut (impl Read + Seek), end: u64, depth: u32, found: &mut Found) -> Result<()> {
    let Some(depth) = depth.checked_sub(1) else { return Ok(()) };
    let mut at = s.stream_position()?;
    while at + 8 <= end && found.atoms < MAX_ATOMS {
        found.atoms += 1;
        let mut head = [0u8; 16];
        s.seek(SeekFrom::Start(at))?;
        s.read_exact(&mut head[..8])?;
        let (mut size, mut header) = (be(&head, 0, 4).unwrap_or(0), 8);
        if size == 1 {
            s.read_exact(&mut head[8..])?;
            (size, header) = (be(&head, 8, 8).unwrap_or(0), 16);
        } else if size == 0 {
            size = end - at;
        }
        let Some(next) = at.checked_add(size).filter(|n| size >= header && *n <= end) else { break };
        match &head[4..8] {
            b"moov" | b"trak" | b"edts" | b"mdia" | b"udta" | b"ilst" => walk(s, next, depth, found)?,
            b"meta" => {
                s.seek(SeekFrom::Start(at + header + 4))?;
                walk(s, next, depth, found)?;
            }
            kind @ (b"mvhd" | b"mdhd" | b"elst" | b"----") if size - header <= MAX_ATOM => {
                let mut data = vec![0; (size - header) as usize];
                s.read_exact(&mut data)?;
                found.atom(kind, &data);
            }
            _ => {}
        }
        at = next;
    }
    Ok(())
}

impl Found {
    fn atom(&mut self, kind: &[u8], d: &[u8]) -> Option<()> {
        let long = *d.first()? == 1;
        match kind {
            b"mvhd" => self.movie_scale = be(d, if long { 20 } else { 12 }, 4)?,
            b"mdhd" => self.media_scale = self.media_scale.or(be(d, if long { 20 } else { 12 }, 4)),
            b"elst" if self.edit.is_none() => {
                let width = if long { 8 } else { 4 };
                for i in 0..be(d, 4, 4)?.min(16) as usize {
                    let entry = 8 + i * (2 * width + 4);
                    let start = be(d, entry + width, width)?;
                    let start = if long { start as i64 } else { i64::from(start as u32 as i32) };
                    // -1 is a pause before the music.
                    if start >= 0 {
                        self.edit = Some((be(d, entry, width)?, start));
                        break;
                    }
                }
            }
            b"----" => {
                let text = String::from_utf8_lossy(d);
                let (_, value) = text.split_once("iTunSMPB")?;
                let mut numbers = value.split_whitespace().filter_map(|w| u64::from_str_radix(w, 16).ok());
                let (_, delay, _, count) = (numbers.next()?, numbers.next()?, numbers.next()?, numbers.next()?);
                self.itunes = Some((delay, count));
            }
            _ => {}
        }
        Some(())
    }

    fn music(&self) -> Option<Music> {
        if let Some((delay, count)) = self.itunes.filter(|(delay, count)| *count > 0 && *delay < 1 << 20) {
            return Some(Music { start: delay as i64, end: i64::try_from(delay.checked_add(count)?).ok() });
        }
        let (length, start) = self.edit?;
        let scale = self.media_scale?;
        // The length has the movie's coarser clock: round up, never cut music.
        let length = (u128::from(length) * u128::from(scale)).div_ceil(u128::from(self.movie_scale.max(1)));
        // 0 means "to the end" in a file written in pieces.
        let end = if length == 0 { None } else { start.checked_add(i64::try_from(length).ok()?) };
        Some(Music { start, end })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(kind: &[u8], body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
    }

    #[test]
    fn itunes_says_where_the_music_is() {
        let text = b"....mean....com.apple.iTunes....name....iTunSMPB....data........ 00000000 00000840 000001CA 00000000003F31F6 00000000";
        let ilst = atom(b"ilst", &atom(b"----", text));
        let file = atom(b"moov", &atom(b"udta", &atom(b"meta", &[&[0; 4][..], &ilst].concat())));
        let got = music(&mut std::io::Cursor::new(file)).unwrap();
        assert_eq!(got, Some(Music { start: 0x840, end: Some(0x840 + 0x3F31F6) }));
    }

    #[test]
    fn damaged_files_end_the_search() {
        for file in [vec![], vec![0; 100], atom(b"moov", &[0xff; 40]), atom(b"moov", &atom(b"elst", &[0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]))] {
            assert_eq!(music(&mut std::io::Cursor::new(file)).unwrap(), None);
        }
    }
}
