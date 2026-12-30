//! Music over HTTP: files, which can be entered anywhere, and radio stations,
//! which go on for ever and send titles between the sound.

use super::pipe::{pipe, Cancel, Receiver, Sender};
use super::url::Url;
use super::{Stream, Tags};
use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use symphonia::core::io::MediaSource;

const CONNECT: Duration = Duration::from_secs(8);
/// A station that sends nothing for this long has lost us.
const SILENCE: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: u32 = 8;
const MAX_HEAD: u64 = 64 * 1024;
/// Waits before calling again when the line was lost. After the last, the
/// station or file is given up.
const AGAIN: [u64; 8] = [100, 500, 1000, 2000, 4000, 8000, 8000, 8000];
/// A station that gave this much, or for this long, was really there.
const SOME_SOUND: usize = 64 * 1024;
const SOME_TIME: Duration = Duration::from_secs(5);

enum Line {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Line {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        match self {
            Line::Plain(s) => s.read(out),
            Line::Tls(s) => s.read(out),
        }
    }
}

// Ring lacks the newest key exchanges but is small and builds everywhere
// without CMake. What travels here is music.
#[allow(deprecated)]
fn tls() -> Result<Arc<rustls::ClientConfig>> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config = rustls::ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
        .with_safe_default_protocol_versions().map_err(Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(CONFIG.get_or_init(|| Arc::new(config)).clone())
}

fn call(url: &Url, request: &[u8]) -> Result<Line> {
    let mut last = Error::new(ErrorKind::NotFound, format!("{} has no address", url.host));
    for address in (url.host.as_str(), url.port).to_socket_addrs()? {
        let mut stream = match TcpStream::connect_timeout(&address, CONNECT) {
            Ok(stream) => stream,
            Err(e) => {
                last = e;
                continue;
            }
        };
        stream.set_read_timeout(Some(SILENCE))?;
        stream.set_write_timeout(Some(SILENCE))?;
        if !url.tls {
            stream.write_all(request)?;
            return Ok(Line::Plain(stream));
        }
        let name = rustls::pki_types::ServerName::try_from(url.host.clone()).map_err(Error::other)?;
        let session = rustls::ClientConnection::new(tls()?, name).map_err(Error::other)?;
        let mut stream = rustls::StreamOwned::new(session, stream);
        stream.write_all(request)?;
        stream.flush()?;
        return Ok(Line::Tls(Box::new(stream)));
    }
    Err(last)
}

enum Rest {
    /// Until the line is cut.
    Open,
    Length(u64),
    /// What is left of this chunk; None after the last one.
    Chunk(Option<u64>),
}

pub struct Answer {
    /// Where redirects led.
    pub url: Url,
    status: u16,
    headers: Vec<(String, String)>,
    line: BufReader<Line>,
    rest: Rest,
    /// Of the whole file. None if it is not known, as with a station.
    pub length: Option<u64>,
}

fn text(bytes: &[u8]) -> String {
    // Older stations send Latin-1, whose characters are those of Unicode.
    std::str::from_utf8(bytes).map_or_else(|_| bytes.iter().map(|b| char::from(*b)).collect(), str::to_string)
}

fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    data.chunks(3).flat_map(|c| {
        let n = c.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - c.len()));
        (0..4).map(move |i| if i > c.len() { '=' } else { DIGITS[(n >> (18 - 6 * i)) as usize & 63].into() })
    }).collect()
}

fn unescape(s: &str) -> Vec<u8> {
    let (mut out, bytes, mut at) = (Vec::new(), s.as_bytes(), 0);
    while at < bytes.len() {
        let code = s.get(at + 1..at + 3).filter(|_| bytes[at] == b'%').and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(code.unwrap_or(bytes[at]));
        at += if code.is_some() { 3 } else { 1 };
    }
    out
}

/// Ask for what is at `url`, from this byte on.
pub fn get(url: &Url, from: u64) -> Result<Answer> {
    let mut url = url.clone();
    for _ in 0..MAX_REDIRECTS {
        let answer = ask(&url, from)?;
        match (answer.status, answer.header("location")) {
            (301 | 302 | 303 | 307 | 308, Some(to)) => url = url.join(to)?,
            (200, _) if from == 0 => return Ok(answer),
            (206, _) => return Ok(answer),
            (200, _) => return Err(Error::new(ErrorKind::Unsupported, "the server only sends the file from its start")),
            (status, _) => {
                let kind = match status {
                    404 => ErrorKind::NotFound,
                    // Too slow, too often: that passes.
                    408 | 429 => ErrorKind::Other,
                    400..500 => ErrorKind::PermissionDenied,
                    _ => ErrorKind::Other,
                };
                return Err(Error::new(kind, format!("the server answered {status}")));
            }
        }
    }
    Err(Error::other("the server sends us in circles"))
}

fn ask(url: &Url, from: u64) -> Result<Answer> {
    let mut request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: ampd/{}\r\nAccept: */*\r\nIcy-MetaData: 1\r\nConnection: close\r\n",
        url.target, url.authority(), env!("CARGO_PKG_VERSION"));
    if from > 0 {
        request += &format!("Range: bytes={from}-\r\n");
    }
    if let Some(login) = &url.login {
        request += &format!("Authorization: Basic {}\r\n", base64(&unescape(login)));
    }
    let mut line = BufReader::new(call(url, format!("{request}\r\n").as_bytes())?);

    let mut head = Vec::new();
    let mut limited = (&mut line).take(MAX_HEAD);
    loop {
        let start = head.len();
        if limited.read_until(b'\n', &mut head)? == 0 {
            return Err(Error::new(ErrorKind::UnexpectedEof, "the server closed the line without an answer"));
        }
        if head[start..].trim_ascii().is_empty() {
            break;
        }
    }
    let mut lines = head.split(|b| *b == b'\n').map(|l| text(l.trim_ascii()));
    // "HTTP/1.1 200 OK", or "ICY 200 OK" from older stations.
    let first = lines.next().unwrap_or_default();
    let status = first.split(' ').nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| Error::other("not an HTTP server"))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())))
        .collect();
    let mut answer = Answer { url: url.clone(), status, headers, line, rest: Rest::Open, length: None };
    if answer.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        answer.rest = Rest::Chunk(Some(0));
    } else if let Some(n) = answer.header("content-length").and_then(|v| v.parse::<u64>().ok()) {
        answer.rest = Rest::Length(n);
        // Some stations claim a length nothing could have.
        answer.length = from.checked_add(n).filter(|n| *n < 1 << 40 && !answer.is_station());
    }
    Ok(answer)
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    fn is_station(&self) -> bool {
        self.headers.iter().any(|(k, _)| k.starts_with("icy-"))
    }

    /// The size line before a chunk. None behind the last chunk.
    fn next_chunk(&mut self) -> Result<Option<u64>> {
        // One empty line is the end of the chunk before.
        for _ in 0..2 {
            let mut size = Vec::new();
            if (&mut self.line).take(1024).read_until(b'\n', &mut size)? == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            let size = text(size.trim_ascii());
            if size.is_empty() {
                continue;
            }
            let size = size.split(';').next().unwrap_or_default().trim();
            let size = u64::from_str_radix(size, 16).map_err(|_| Error::other("a damaged answer"))?;
            return Ok((size > 0).then_some(size));
        }
        Err(Error::other("a damaged answer"))
    }
}

impl Read for Answer {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if let Rest::Chunk(Some(0)) = self.rest {
            self.rest = Rest::Chunk(self.next_chunk()?);
        }
        let most = match self.rest {
            Rest::Open => u64::MAX,
            Rest::Length(n) | Rest::Chunk(Some(n)) => n,
            Rest::Chunk(None) => 0,
        };
        let most = usize::try_from(most).unwrap_or(usize::MAX).min(out.len());
        if most == 0 {
            return Ok(0);
        }
        let n = self.line.read(&mut out[..most])?;
        match &mut self.rest {
            Rest::Open => {}
            _ if n == 0 => return Err(ErrorKind::UnexpectedEof.into()),
            Rest::Length(left) | Rest::Chunk(Some(left)) => *left -= n as u64,
            Rest::Chunk(None) => {}
        }
        Ok(n)
    }
}

/// A file on a server.
pub struct File {
    url: Url,
    length: u64,
    seekable: bool,
    at: u64,
    pipe: Option<Receiver>,
    /// The first answer, until it is read.
    first: Option<Answer>,
    failures: usize,
    cancel: Cancel,
}

impl File {
    pub fn new(answer: Answer, cancel: Cancel) -> File {
        File {
            url: answer.url.clone(),
            length: answer.length.unwrap_or(0),
            seekable: answer.header("accept-ranges").is_some_and(|v| v.eq_ignore_ascii_case("bytes")),
            at: 0,
            pipe: None,
            first: Some(answer),
            failures: 0,
            cancel,
        }
    }

    /// Load in the background from where we are.
    fn start(&mut self) -> Result<Receiver> {
        let (sender, receiver) = pipe(&self.cancel);
        let first = self.first.take().filter(|_| self.at == 0);
        let (url, at) = (self.url.clone(), self.at);
        std::thread::Builder::new().name("download".into()).spawn(move || {
            let result = first.map_or_else(|| get(&url, at), Ok).and_then(|mut answer| copy(&mut answer, &sender));
            sender.finish(result.map(drop));
        })?;
        Ok(receiver)
    }
}

/// Pass everything on. Returns how much it was.
fn copy(from: &mut impl Read, to: &Sender) -> Result<u64> {
    let (mut buffer, mut total) = ([0; 16 * 1024], 0);
    loop {
        let n = match from.read(&mut buffer) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        total += n as u64;
        if n == 0 || !to.send(&buffer[..n]) {
            return Ok(total);
        }
    }
}

impl Read for File {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        if self.at >= self.length {
            return Ok(0);
        }
        loop {
            let mut pipe = match self.pipe.take() {
                Some(pipe) => pipe,
                None => self.start()?,
            };
            match pipe.read(out) {
                Ok(n) if n > 0 || out.is_empty() => {
                    self.pipe = Some(pipe);
                    self.failures = 0;
                    self.at += n as u64;
                    return Ok(n);
                }
                result => {
                    self.lost(result.err().unwrap_or(ErrorKind::ConnectionReset.into()))?;
                }
            }
        }
    }
}

impl File {
    /// A lost line is taken up again, if the server can do that.
    fn lost(&mut self, e: Error) -> Result<()> {
        self.failures += 1;
        let refused = matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied | ErrorKind::Unsupported);
        let wait = AGAIN.get(self.failures - 1).filter(|_| !refused && (self.seekable || self.at == 0));
        let Some(wait) = wait.filter(|_| !self.cancel.is_cancelled()) else { return Err(e) };
        log::info!("{}: {e}; going on from byte {}", self.url.host, self.at);
        self.cancel.sleep(Duration::from_millis(*wait));
        Ok(())
    }
}

impl Seek for File {
    fn seek(&mut self, to: SeekFrom) -> Result<u64> {
        let to = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.at.checked_add_signed(n),
            SeekFrom::End(n) => self.length.checked_add_signed(n),
        }.ok_or(ErrorKind::InvalidInput)?;
        // A short way ahead is faster on the line there is.
        if to > self.at && to - self.at <= 64 * 1024 && self.pipe.is_some() {
            let skip = to - self.at;
            std::io::copy(&mut self.take(skip), &mut std::io::sink())?;
        }
        if to != self.at {
            self.pipe = None;
            self.at = to;
        }
        Ok(to)
    }
}

impl MediaSource for File {
    fn is_seekable(&self) -> bool {
        self.seekable
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

/// Takes the titles out of the sound.
struct Titles {
    every: usize,
    /// Sound until the next title.
    left: usize,
    /// The title being read: its length, once known, and what is there.
    title: Option<(Option<usize>, Vec<u8>)>,
}

impl Titles {
    fn new(answer: &Answer) -> Titles {
        let every = answer.header("icy-metaint").and_then(|v| v.parse().ok()).unwrap_or(0);
        Titles { every, left: every, title: None }
    }

    /// Hands sound to `sound` and complete titles to `tags`.
    fn split(&mut self, mut data: &[u8], tags: &Stream, mut sound: impl FnMut(&[u8]) -> bool) -> bool {
        if self.every == 0 {
            return sound(data);
        }
        while !data.is_empty() {
            match &mut self.title {
                None => {
                    let (now, rest) = data.split_at(self.left.min(data.len()));
                    if !now.is_empty() && !sound(now) {
                        return false;
                    }
                    self.left -= now.len();
                    data = rest;
                    if self.left == 0 {
                        self.title = Some((None, Vec::new()));
                    }
                }
                Some((length @ None, _)) => {
                    *length = Some(usize::from(data[0]) * 16);
                    data = &data[1..];
                }
                Some((Some(length), got)) => {
                    let (now, rest) = data.split_at((*length - got.len()).min(data.len()));
                    got.extend(now);
                    data = rest;
                }
            }
            if let Some((Some(length), got)) = &self.title && got.len() == *length {
                if let Some(title) = title(&text(got)) {
                    tags.tags.lock().unwrap_or_else(|e| e.into_inner()).title = Some(title).filter(|t| !t.is_empty());
                }
                (self.title, self.left) = (None, self.every);
            }
        }
        true
    }
}

/// `StreamTitle='It's a song';StreamUrl='';`, where only the next field or the
/// end tells which quote is the last.
fn title(text: &str) -> Option<String> {
    let rest = text.split_once("StreamTitle='")?.1.trim_end_matches('\0');
    let is_field = |s: &str| s.split_once("='").is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric()));
    let end = rest.match_indices("';").map(|(at, _)| at).find(|at| rest[at + 2..].trim().is_empty() || is_field(&rest[at + 2..]));
    let end = end.or_else(|| rest.rfind('\''))?;
    Some(rest[..end].trim().to_string())
}

/// A station. Lost lines are taken up again, so only a station that is gone
/// for good ends.
pub fn live(mut answer: Answer, cancel: &Cancel) -> (Receiver, Stream) {
    let (sender, receiver) = pipe(cancel);
    let name = answer.header("icy-name").map(str::to_string).filter(|n| !n.is_empty());
    let stream = Stream { tags: Arc::new(std::sync::Mutex::new(Tags { name, title: None })) };
    let (tags, url, station) = (stream.clone(), answer.url.clone(), answer.is_station());
    let run = move || {
        let mut tries = 0;
        let result = loop {
            let (start, mut got) = (Instant::now(), 0);
            let mut titles = Titles::new(&answer);
            let mut buffer = [0; 16 * 1024];
            let ended = loop {
                match answer.read(&mut buffer) {
                    Ok(0) => break Ok(()),
                    Ok(n) => {
                        got += n;
                        if !titles.split(&buffer[..n], &tags, |sound| sender.send(sound)) {
                            break Ok(());
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => break Err(e),
                }
            };
            if sender.is_closed() {
                break Ok(());
            }
            if !station {
                // A file whose length was not told may end like a lost line.
                break ended.or_else(|e| if e.kind() == ErrorKind::UnexpectedEof { Ok(()) } else { Err(e) });
            }
            if got >= SOME_SOUND || start.elapsed() >= SOME_TIME {
                tries = 0;
            }
            log::info!("{}: {}; calling again", url.host, ended.err().map_or("the line was closed".into(), |e| e.to_string()));
            match again(&url, &sender, &mut tries) {
                Ok(next) => answer = next,
                Err(e) => break Err(e),
            }
        };
        sender.finish(result);
    };
    if let Err(e) = std::thread::Builder::new().name("station".into()).spawn(run) {
        log::error!("no thread for the station: {e}");
    }
    (receiver, stream)
}

/// Call a lost station again. `tries` counts the calls since it last played.
fn again(url: &Url, sender: &Sender, tries: &mut usize) -> Result<Answer> {
    let mut last = Error::other("the station sends nothing");
    while let Some(wait) = AGAIN.get(*tries) {
        *tries += 1;
        sender.sleep(Duration::from_millis(*wait));
        if sender.is_closed() {
            break;
        }
        match get(url, 0) {
            Ok(answer) => return Ok(answer),
            // Not 404: a station whose source comes back is not there for a while.
            Err(e) if e.kind() == ErrorKind::PermissionDenied => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_can_contain_anything() {
        assert_eq!(title("StreamTitle='It's; a 'song'';StreamUrl='http://x';").as_deref(), Some("It's; a 'song'"));
        assert_eq!(title("StreamTitle='';").as_deref(), Some(""));
        assert_eq!(title("StreamTitle='News, Pia Pietsch';json='{}';").as_deref(), Some("News, Pia Pietsch"));
        assert_eq!(title("StreamTitle='';json='{\"a\":1}';\0\0").as_deref(), Some(""));
        assert_eq!(title("StreamTitle='cut off'").as_deref(), Some("cut off"));
        assert_eq!(title("StreamUrl='x';"), None);
        assert_eq!(text(b"Bj\xf6rk"), "Björk");
    }

    /// Network reads end anywhere, also in the middle of a title.
    #[test]
    fn titles_are_found_however_the_data_is_cut() {
        let mut whole = b"aaaa\x02StreamTitle='x';".to_vec();
        whole.resize(4 + 1 + 32, 0);
        whole.extend(b"bbbb\0cc");
        for size in 1..whole.len() {
            let mut titles = Titles { every: 4, left: 4, title: None };
            let (stream, mut sound) = (Stream::default(), Vec::<u8>::new());
            for part in whole.chunks(size) {
                titles.split(part, &stream, |s| { sound.extend(s); true });
            }
            assert_eq!(sound, b"aaaabbbbcc", "pieces of {size}");
            assert_eq!(stream.tags.lock().unwrap().title.as_deref(), Some("x"));
        }
    }

    #[test]
    fn logins_are_sent_as_servers_expect_them() {
        // From RFC 7617.
        assert_eq!(base64(b"Aladdin:open sesame"), "QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        assert_eq!(unescape("a%3Ab%zz%"), b"a:b%zz%");
    }
}
