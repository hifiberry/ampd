//! Music from the network, against small servers that misbehave as real ones do.
use ampd::decode::Error;
use ampd::source::{self, Cancel, Song};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

/// Answers each request with what `answer` writes. Given: the path, the
/// header lines, and how many requests came before.
fn serve(answer: impl Fn(&mut TcpStream, &str, &[String], usize) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (answer, count) = (Arc::new(answer), Arc::new(AtomicUsize::new(0)));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (answer, count) = (answer.clone(), count.clone());
            std::thread::spawn(move || {
                let mut stream = stream;
                let lines: Vec<String> = BufReader::new(stream.try_clone().unwrap())
                    .lines().map_while(Result::ok).take_while(|l| !l.is_empty()).collect();
                let Some(path) = lines.first().and_then(|l| l.split(' ').nth(1)) else { return };
                answer(&mut stream, path, &lines, count.fetch_add(1, Ordering::SeqCst));
            });
        }
    });
    url
}
fn reply(s: &mut TcpStream, headers: &str, body: &[u8]) {
    let _ = s.write_all(format!("HTTP/1.1 200 OK\r\n{headers}\r\n").as_bytes());
    let _ = s.write_all(body);
}
fn gone(s: &mut TcpStream) {
    let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\n\r\n");
}
fn open(url: &str) -> Result<Song, Error> {
    source::open(std::path::Path::new("/nonexistent"), url, &Cancel::default())
}
fn frames(song: &mut Song) -> usize {
    let mut n = 0;
    loop {
        match song.decoder.next() {
            Ok(Some(b)) => n += b.samples.len() / b.format.channels as usize,
            Ok(None) => return n,
            // How a station ends that does not answer any more.
            Err(e) if song.stream.is_some() && e.to_string().contains("404") => return n,
            Err(e) => panic!("{e}"),
        }
    }
}
fn title(song: &Song) -> Option<String> {
    song.stream.as_ref().unwrap().tags.lock().unwrap().title.clone()
}

#[test]
fn a_file_from_a_server_plays_and_seeks() {
    let url = serve(|s, _, headers, _| {
        let body = fixture("tone-aac.m4a");
        let from = headers.iter().find_map(|h| h.to_ascii_lowercase().strip_prefix("range: bytes=")?.trim_end_matches('-').parse::<usize>().ok());
        let part = &body[from.unwrap_or(0)..];
        let status = if from.is_some() { "206 Partial Content" } else { "200 OK" };
        let _ = s.write_all(format!("HTTP/1.1 {status}\r\nAccept-Ranges: bytes\r\nContent-Type: audio/mp4\r\nContent-Length: {}\r\n\r\n", part.len()).as_bytes());
        let _ = s.write_all(part);
    });
    let mut song = open(&format!("{url}/a%20b.m4a?x=1")).unwrap();
    assert_eq!(song.decoder.duration_ms(), Some(500));
    assert_eq!(frames(&mut song), 22050);
    let mut song = open(&url).unwrap();
    song.decoder.seek(250).unwrap();
    assert_eq!(frames(&mut song), 11025);
}

/// The server puts titles between the sound; none of it may reach the ear.
#[test]
fn station_and_title_are_taken_out_of_the_stream() {
    let url = serve(|s, _, headers, n| {
        assert!(headers.iter().any(|h| h.eq_ignore_ascii_case("icy-metadata: 1")), "asked for titles");
        if n > 0 { return gone(s); }
        let mut body = vec![];
        for (i, part) in fixture("tone.aac").chunks(1000).enumerate() {
            body.extend(part);
            if part.len() < 1000 { break; }
            let text = match i { 0 => "StreamTitle='Björk - It's Oh So Quiet';StreamUrl='';", _ => "" };
            body.push(text.len().div_ceil(16) as u8);
            body.extend(text.as_bytes());
            body.resize(body.len() + text.len().next_multiple_of(16) - text.len(), 0);
        }
        reply(s, "Content-Type: audio/aac\r\nicy-name: Radio Test\r\nicy-metaint: 1000\r\n", &body);
    });
    let mut song = open(&url).unwrap();
    assert_eq!(frames(&mut song), frames(&mut open_file("tone.aac")));
    assert_eq!(title(&song).as_deref(), Some("Björk - It's Oh So Quiet"));
    assert_eq!(song.stream.unwrap().tags.lock().unwrap().name.as_deref(), Some("Radio Test"));
}
fn open_file(name: &str) -> Song {
    source::open(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures"), name, &Cancel::default()).unwrap()
}

#[test]
fn servers_of_all_kinds() {
    let called = std::sync::atomic::AtomicBool::new(false);
    let url = serve(move |s, path, _, _| {
        let body = fixture("tone.mp3");
        match path {
            "/shoutcast" if called.swap(true, Ordering::SeqCst) => gone(s),
            "/shoutcast" => { let _ = s.write_all(b"ICY 200 OK\r\ncontent-type:audio/mpeg\r\n\r\n"); let _ = s.write_all(&body); }
            "/chunked" => {
                let mut out = vec![];
                for c in body.chunks(777) {
                    out.extend(format!("{:x};ext=1\r\n", c.len()).as_bytes());
                    out.extend(c);
                    out.extend(b"\r\n");
                }
                out.extend(b"0\r\n\r\n");
                reply(s, "Transfer-Encoding: chunked\r\nContent-Type: audio/mpeg\r\n", &out);
            }
            "/moved" => { let _ = s.write_all(b"HTTP/1.1 302 Found\r\nLocation: sub/../chunked\r\n\r\n"); }
            "/loop" => { let _ = s.write_all(b"HTTP/1.1 302 Found\r\nLocation: /loop\r\n\r\n"); }
            "/list.m3u" => reply(s, "Content-Type: audio/x-mpegurl\r\n", b"#EXTM3U\n#EXTINF:-1,x\n\nchunked\n"),
            "/list.pls" => reply(s, "Content-Type: audio/x-scpls\r\n", b"[playlist]\nNumberOfEntries=1\nFile1=/chunked\n"),
            "/page" => reply(s, "Content-Type: text/html\r\n", b"<html>no radio</html>"),
            _ => { let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\n\r\n"); }
        }
    });
    let want = frames(&mut open_file("tone.mp3"));
    for path in ["shoutcast", "chunked", "moved", "list.m3u", "list.pls"] {
        let got = frames(&mut open(&format!("{url}/{path}")).unwrap_or_else(|e| panic!("{path}: {e}")));
        assert!(got.abs_diff(want) <= 1152 * 2, "{path}: {got} {want}");
    }
    assert!(open(&format!("{url}/gone")).err().unwrap().to_string().contains("404"));
    assert!(open(&format!("{url}/loop")).is_err());
    assert!(open(&format!("{url}/page")).is_err());
    assert!(open("http://127.0.0.1:1/").is_err());
}

#[test]
fn a_station_that_drops_the_line_is_called_again() {
    let url = serve(|s, _, _, n| match n {
        // A station has no end, so this is a lost connection.
        0..3 => reply(s, "Content-Type: audio/aac\r\nicy-name: X\r\n", &fixture("tone.aac")),
        _ => gone(s),
    });
    let mut song = open(&url).unwrap();
    let n = frames(&mut song);
    let one = frames(&mut open_file("tone.aac"));
    assert!(n >= one * 3 - 4096, "{n} of 3 x {one}");
}

/// "Next" must not wait for a server that says nothing.
#[test]
fn a_silent_server_can_be_left_at_once() {
    let url = serve(|s, _, _, _| {
        reply(s, "Content-Type: audio/aac\r\n", &fixture("tone.aac")[..200]);
        std::thread::sleep(Duration::from_secs(20));
    });
    let cancel = Cancel::default();
    let c = cancel.clone();
    std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(200)); c.cancel(); });
    let start = Instant::now();
    assert!(source::open(std::path::Path::new("/"), &url, &cancel).is_err());
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
}

#[test]
fn an_ogg_station_starts_anew_with_each_song() {
    let mut song = open_file("chained.ogg");
    let one = frames(&mut open_file("tone.ogg"));
    assert_eq!(frames(&mut song), 2 * one);
}

fn hls(kind: &'static str) -> String {
    serve(move |s, path, _, n| match (path, kind) {
        ("/master.m3u8", _) => reply(s, "Content-Type: application/vnd.apple.mpegurl\r\n",
            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\"\nlow/none.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\n/live.m3u8\n"),
        // A window that moves on by one with each request, then ends.
        ("/live.m3u8", "ts") => {
            let first = n.saturating_sub(2).min(2);
            let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
            (first..first + 2).for_each(|i| text += &format!("#EXTINF:0.5,\nseg{i}.ts\n"));
            if first == 2 { text += "#EXT-X-ENDLIST\n" }
            reply(s, "", text.as_bytes());
        }
        ("/live.m3u8", "mp4") => reply(s, "", b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.5,\nseg.m4s\n#EXT-X-ENDLIST\n"),
        ("/live.m3u8", _) => reply(s, "", b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n#EXTINF:0.5,\nseg0.ts\n#EXT-X-ENDLIST\n"),
        ("/init.mp4", _) => { let f = fixture("tone-frag.mp4"); let at = moof(&f); reply(s, "", &f[..at]) }
        ("/seg.m4s", _) => { let f = fixture("tone-frag.mp4"); let at = moof(&f); reply(s, "", &f[at..]) }
        (p, _) if p.starts_with("/seg") => reply(s, "Content-Type: video/mp2t\r\n", &fixture("tone.ts")),
        _ => { let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\n\r\n"); }
    }) + "/master.m3u8"
}
/// Where the first fragment starts.
fn moof(f: &[u8]) -> usize {
    f.windows(4).position(|w| w == b"moof").unwrap() - 4
}

#[test]
fn hls_with_transport_streams() {
    let mut song = open(&hls("ts")).unwrap();
    let one = frames(&mut open_file("tone.aac"));
    let got = frames(&mut song);
    assert!(got.abs_diff(4 * one) <= 4 * 1024, "{got}, one segment has {one}");
    assert!(song.stream.is_some());
}

#[test]
fn hls_with_fragmented_mp4_and_with_encryption() {
    assert!(frames(&mut open(&hls("mp4")).unwrap()) >= 22050);
    assert!(open(&hls("encrypted")).err().unwrap().to_string().contains("encrypted"));
}
