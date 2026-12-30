//! HLS: a playlist that names short files and grows while the station plays.

use super::pipe::{pipe, unless_cancelled, Cancel, Receiver, Sender};
use super::ts::Demuxer;
use super::url::Url;
use super::{http, Stream, MAX_PLAYLIST};
use std::io::{Error, ErrorKind, Read, Result};
use std::time::{Duration, Instant};

/// This many files behind the newest, as the standard asks for.
const BEHIND: usize = 3;
const MAX_SEGMENT: u64 = 64 * 1024 * 1024;
const TRIES: u32 = 3;
/// A station without anything new for so long is given up.
const PATIENCE: Duration = Duration::from_secs(40);
/// No single file takes this long on a line that can carry the station.
const MAX_LOADING: Duration = Duration::from_secs(60);
/// So many files behind is not a slow server any more.
const FAR_BEHIND: u64 = 20;

#[derive(Debug, Default, PartialEq)]
struct Playlist {
    /// Number and address of each file.
    segments: Vec<(u64, String)>,
    /// Comes before the first file, for fragmented MP4.
    map: Option<String>,
    target: u64,
    ended: bool,
    encrypted: bool,
    ranges: bool,
}

/// The value of `name` in `A=1,B="x,y"`.
fn attribute<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = line.split_once(':')?.1;
    loop {
        let (key, after) = rest.split_once('=')?;
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"')?,
            None => after.split_at(after.find(',').unwrap_or(after.len())),
        };
        if key.trim() == name {
            return Some(value);
        }
        rest = next.trim_start_matches(',');
    }
}

/// The best list with sound only, or the best of all.
fn variant(text: &str) -> Option<String> {
    let mut best: Option<((bool, u64), &str, Option<&str>)> = None;
    let mut lines = text.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if !line.starts_with("#EXT-X-STREAM-INF") {
            continue;
        }
        let Some(address) = lines.find(|l| !l.is_empty() && !l.starts_with('#')) else { break };
        let video = attribute(line, "RESOLUTION").is_some()
            || attribute(line, "CODECS").is_some_and(|c| ["avc", "hvc", "hev", "av01", "vp09"].iter().any(|v| c.contains(v)));
        let rank = (!video, attribute(line, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0));
        if best.is_none_or(|(b, ..)| rank > b) {
            best = Some((rank, address, attribute(line, "AUDIO")));
        }
    }
    let (_, address, group) = best?;
    // The sound of a video can be in a list of its own.
    let own = group.and_then(|group| {
        text.lines().map(str::trim)
            .filter(|l| l.starts_with("#EXT-X-MEDIA") && attribute(l, "TYPE") == Some("AUDIO") && attribute(l, "GROUP-ID") == Some(group))
            .filter_map(|l| attribute(l, "URI").map(|uri| (attribute(l, "DEFAULT") != Some("YES"), uri)))
            .min_by_key(|(other, _)| *other)
    });
    Some(own.map_or(address, |(_, uri)| uri).to_string())
}

fn parse(text: &str) -> Playlist {
    let mut list = Playlist { target: 5, ..Default::default() };
    let mut number = 0;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let value = || line.split_once(':').and_then(|(_, v)| v.trim().parse::<u64>().ok());
        if line.starts_with("#EXT-X-TARGETDURATION") {
            list.target = value().unwrap_or(5).clamp(1, 60);
        } else if line.starts_with("#EXT-X-MEDIA-SEQUENCE") {
            number = value().unwrap_or(0);
        } else if line.starts_with("#EXT-X-MAP") {
            list.map = attribute(line, "URI").map(str::to_string);
        } else if line.starts_with("#EXT-X-KEY") {
            list.encrypted = attribute(line, "METHOD") != Some("NONE");
        } else if line.starts_with("#EXT-X-BYTERANGE") {
            list.ranges = true;
        } else if line.starts_with("#EXT-X-ENDLIST") {
            list.ended = true;
        } else if !line.starts_with('#') {
            list.segments.push((number, line.to_string()));
            number += 1;
        }
    }
    list
}

/// `gone` tells that nobody waits for it any more.
fn load(url: &Url, most: u64, gone: &dyn Fn() -> bool) -> Result<Vec<u8>> {
    let start = Instant::now();
    let mut answer = http::get(url, 0)?.take(most);
    let (mut data, mut buffer) = (Vec::new(), [0; 16 * 1024]);
    loop {
        if gone() || start.elapsed() > MAX_LOADING {
            return Err(ErrorKind::TimedOut.into());
        }
        match answer.read(&mut buffer) {
            Ok(0) => return Ok(data),
            Ok(n) => data.extend(&buffer[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Bare AAC files start with a tag that says when they were made.
fn without_tag(data: &[u8]) -> &[u8] {
    match data {
        [b'I', b'D', b'3', _, _, _, a, b, c, d, ..] => {
            let length = [a, b, c, d].iter().fold(0, |n, b| n << 7 | usize::from(**b & 0x7f));
            data.get(10 + length..).unwrap_or_default()
        }
        _ => data,
    }
}

struct Station {
    url: Url,
    list: Playlist,
    /// The number of the next file.
    next: u64,
    demuxer: Option<Demuxer>,
    /// How often the server refused the next file.
    refused: u32,
    /// How many playlists in a row were older than what was played.
    old: u32,
}

impl Station {
    /// The next file's sound; None if there is no new one yet.
    fn segment(&mut self, gone: &dyn Fn() -> bool) -> Result<Option<Vec<u8>>> {
        // Too slow, and the file is gone: go on with the oldest there is.
        let Some((number, address)) = self.list.segments.iter().find(|(n, _)| *n >= self.next).cloned() else { return Ok(None) };
        let data = self.url.join(&address).and_then(|url| load(&url, MAX_SEGMENT, gone)).inspect_err(|e| {
            if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) {
                self.refused += 1;
                if self.refused == TRIES {
                    // It will not come. Better a gap than the end.
                    (self.next, self.refused) = (number + 1, 0);
                }
            }
        })?;
        (self.next, self.refused) = (number + 1, 0);
        if self.demuxer.is_none() && self.list.map.is_none() && Demuxer::is_ts(&data) {
            self.demuxer = Some(Demuxer::default());
        }
        Ok(Some(match &mut self.demuxer {
            Some(demuxer) => demuxer.feed(&data),
            None => without_tag(&data).to_vec(),
        }))
    }

    /// Load the playlist again.
    fn reload(&mut self, gone: &dyn Fn() -> bool) -> Result<()> {
        let text = load(&self.url, MAX_PLAYLIST, gone)?;
        let list = parse(&String::from_utf8_lossy(&text));
        let Some(end) = list.segments.last().map(|(n, _)| n + 1) else {
            return Err(Error::other("the station's playlist is empty"));
        };
        self.list = list;
        if end >= self.next {
            self.old = 0;
            return Ok(());
        }
        // One of several servers can be a little behind. If all are, or it is
        // far behind, the station has started to count anew.
        self.old += 1;
        if self.next - end > FAR_BEHIND || self.old >= 3 {
            self.next = self.list.segments[self.list.segments.len().saturating_sub(BEHIND)].0;
            (self.old, self.refused) = (0, 0);
        }
        Ok(())
    }

    fn run(&mut self, sender: &Sender) -> Result<()> {
        let gone = || sender.is_closed();
        let (mut played, mut failures, mut trouble) = (Instant::now(), 0, None);
        while !gone() {
            let wait = match self.segment(&gone) {
                Ok(Some(sound)) => {
                    sender.send(&sound);
                    (played, failures, trouble) = (Instant::now(), 0, None);
                    continue;
                }
                Ok(None) if self.list.ended => break,
                Ok(None) => self.list.target * 500,
                Err(e) => {
                    log::info!("{}: {e}; trying again", self.url.host);
                    trouble = Some(e);
                    failures += 1;
                    125 << failures.min(5)
                }
            };
            // Nothing for so long: it has ended without saying so.
            if played.elapsed() > PATIENCE.max(Duration::from_secs(self.list.target * 10)) {
                return Err(trouble.unwrap_or_else(|| Error::other("the station sends nothing new")));
            }
            sender.sleep(Duration::from_millis(wait));
            if !self.list.ended && !gone() && let Err(e) = self.reload(&gone) {
                log::info!("{}: {e}; trying again", self.url.host);
                trouble = Some(e);
            }
        }
        Ok(())
    }
}

/// `text` was loaded from `base`. Returns the sound, and what it is.
pub fn open(base: &Url, text: String, cancel: &Cancel) -> Result<(Receiver, &'static str, Stream)> {
    let base = base.clone();
    let left = cancel.clone();
    let (mut station, first, kind) = unless_cancelled(cancel, move || {
        let gone = || left.is_cancelled();
        let (url, text) = match variant(&text) {
            Some(address) => {
                let url = base.join(&address)?;
                let text = load(&url, MAX_PLAYLIST, &gone)?;
                (url, String::from_utf8_lossy(&text).into_owned())
            }
            None => (base, text),
        };
        let list = parse(&text);
        if list.encrypted {
            return Err(Error::other("the station is encrypted"));
        }
        if list.ranges {
            return Err(Error::other("HLS with byte ranges is not supported"));
        }
        let start = if list.ended { 0 } else { list.segments.len().saturating_sub(BEHIND) };
        let next = list.segments.get(start).ok_or_else(|| Error::other("the station's playlist is empty"))?.0;
        let mut first = match &list.map {
            Some(map) => load(&url.join(map)?, MAX_SEGMENT, &gone)?,
            None => Vec::new(),
        };
        let mut station = Station { url, list, next, demuxer: None, refused: 0, old: 0 };
        first.extend(station.segment(&gone)?.unwrap_or_default());
        let kind = match (&station.demuxer, &station.list.map) {
            (Some(demuxer), _) => demuxer.kind().ok_or_else(|| Error::other("no sound ampd can play in this station"))?,
            (None, Some(_)) => "mp4",
            _ => "aac",
        };
        Ok((station, first, kind))
    })?;
    let (sender, receiver) = pipe(cancel);
    std::thread::Builder::new().name("hls".into()).spawn(move || {
        sender.send(&first);
        let result = station.run(&sender);
        sender.finish(result);
    })?;
    Ok((receiver, kind, Stream::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_sound_is_chosen() {
        let line = "#EXT-X-STREAM-INF:BANDWIDTH=";
        assert_eq!(variant(&format!("#EXTM3U\n{line}64000\na\n{line}128000,CODECS=\"mp4a.40.2\"\nb\n{line}900000,CODECS=\"avc1.4,mp4a.40.2\"\nc\n")).as_deref(), Some("b"));
        let video = format!("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"g\",NAME=\"x,y\",URI=\"other\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"g\",DEFAULT=YES,URI=\"sound\"\n{line}9,RESOLUTION=1x1,AUDIO=\"g\"\nvideo\n");
        assert_eq!(variant(&video).as_deref(), Some("sound"));
        assert_eq!(variant("#EXTM3U\n#EXTINF:1,\nx.ts\n"), None);
    }

    #[test]
    fn a_playlist_is_read() {
        let list = parse("#EXTM3U\r\n#EXT-X-TARGETDURATION:6\r\n#EXT-X-MEDIA-SEQUENCE:41\r\n#EXT-X-KEY:METHOD=NONE\r\n#EXTINF:6.0,Title\r\na.aac\r\n#EXTINF:6,\r\nb.aac\r\n");
        assert_eq!(list, Playlist { segments: vec![(41, "a.aac".into()), (42, "b.aac".into())], target: 6, ..Default::default() });
        assert!(parse("#EXT-X-KEY:METHOD=AES-128,URI=\"k\"").encrypted);
    }

    #[test]
    fn the_tag_before_the_sound_is_cut() {
        assert_eq!(without_tag(b"ID3\x04\0\0\0\0\0\x03abc\xff\xf1"), b"\xff\xf1");
        assert_eq!(without_tag(b"\xff\xf1"), b"\xff\xf1");
        assert_eq!(without_tag(b"ID3\x04\0\0\x7f\x7f\x7f\x7f"), b"");
    }
}
