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
    let _ = s.write_all(b"HTTP/1.1 410 Gone\r\n\r\n");
}
fn missing(s: &mut TcpStream) {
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
            Err(e) if song.stream.is_some() && e.to_string().contains("410") => return n,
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

const AAC: &str = "Content-Type: audio/aac\r\nicy-name: X\r\n";

/// Reads for a while. Returns the frames, and how it ended if it did.
fn listen(song: &mut Song, most: Duration) -> (usize, Option<String>) {
    let (start, mut n) = (Instant::now(), 0);
    while start.elapsed() < most {
        match song.decoder.next() {
            Ok(Some(b)) => n += b.samples.len() / b.format.channels as usize,
            Ok(None) => return (n, Some("the end".into())),
            Err(e) => return (n, Some(e.to_string())),
        }
    }
    (n, None)
}

/// A station whose source comes back is not there for a moment.
#[test]
fn a_station_may_be_missing_for_a_moment() {
    for status in ["404 Not Found", "503 Service Unavailable"] {
        let url = serve(move |s, _, _, n| match n {
            1 => { let _ = s.write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes()); }
            3 => gone(s),
            _ => reply(s, AAC, &fixture("tone.aac")),
        });
        assert!(frames(&mut open(&url).unwrap()) >= 2 * 22050 - 4096, "{status}");
    }
}

#[test]
fn a_station_that_has_nothing_to_say_is_given_up() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let url = serve(move |s, _, _, n| {
        count.fetch_add(1, Ordering::SeqCst);
        reply(s, AAC, if n == 0 { fixture("tone.aac") } else { vec![] }.as_slice());
    });
    let mut song = open(&url).unwrap();
    let reader = std::thread::spawn(move || listen(&mut song, Duration::from_secs(3)));
    std::thread::sleep(Duration::from_secs(3));
    assert!(calls.load(Ordering::SeqCst) <= 4, "called {} times in 3 s", calls.load(Ordering::SeqCst));
    drop(reader);
}

/// Without a length the end can look like a lost line.
#[test]
fn a_file_without_a_clean_end_is_not_played_for_ever() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let url = serve(move |s, _, _, _| {
        count.fetch_add(1, Ordering::SeqCst);
        let body = fixture("tone.aac");
        let mut out = format!("{:x}\r\n", body.len()).into_bytes();
        out.extend(body);
        out.extend(b"\r\n");
        reply(s, "Transfer-Encoding: chunked\r\nContent-Type: audio/aac\r\n", &out);
    });
    let (n, end) = listen(&mut open(&url).unwrap(), Duration::from_secs(3));
    assert!(end.is_some() && n >= 20000, "{n} {end:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_file_goes_on_after_the_server_was_away() {
    let body = {
        let mut wav = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.wav")).unwrap();
        let sound: Vec<u8> = wav[wav.len() - 40000..].to_vec();
        (0..60).for_each(|_| wav.extend(&sound));
        let (all, at) = (wav.len(), wav.windows(4).position(|w| w == b"data").unwrap());
        wav[4..8].copy_from_slice(&(all as u32 - 8).to_le_bytes());
        wav[at + 4..at + 8].copy_from_slice(&((all - at - 8) as u32).to_le_bytes());
        wav
    };
    let whole = body.clone();
    let away = Arc::new(std::sync::Mutex::new(None::<Instant>));
    let url = serve(move |s, _, headers, _| {
        let from = headers.iter().find_map(|h| h.to_ascii_lowercase().strip_prefix("range: bytes=")?.trim_end_matches('-').parse::<usize>().ok()).unwrap_or(0);
        let since = *away.lock().unwrap();
        if since.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
            let _ = s.write_all(b"HTTP/1.1 503 Busy\r\n\r\n");
            return;
        }
        let part = &whole[from..];
        let _ = s.write_all(format!("HTTP/1.1 {}\r\nAccept-Ranges: bytes\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\n\r\n",
            if from > 0 { "206 Partial Content" } else { "200 OK" }, part.len()).as_bytes());
        if since.is_none() && from > 0 || since.is_none() && part.len() == whole.len() {
            let _ = s.write_all(&part[..part.len().min(300_000)]);
            *away.lock().unwrap() = Some(Instant::now());
        } else {
            let _ = s.write_all(part);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.wav"), &body).unwrap();
    let want = frames(&mut source::open(dir.path(), "a.wav", &Cancel::default()).unwrap());
    assert_eq!(listen(&mut open(&url).unwrap(), Duration::from_secs(8)), (want, Some("the end".into())));
}

/// A line cut in the middle of a frame goes on in the middle of another.
#[test]
fn a_station_survives_a_cut_anywhere() {
    let ends: Vec<_> = (0..100).map(|cut| std::thread::spawn(move || {
        let url = serve(move |s, _, _, n| {
            let body = fixture("tone.aac");
            match n {
                0 => reply(s, AAC, &body[..body.len() / 2]),
                1 => reply(s, AAC, &body[100 + cut * 7..]),
                _ => gone(s),
            }
        });
        listen(&mut open(&url).unwrap(), Duration::from_secs(4)).1.unwrap_or_default()
    })).collect();
    for (cut, end) in ends.into_iter().enumerate() {
        let end = end.join().unwrap();
        assert!(end.contains("410"), "cut {cut}: {end}");
    }
}

/// `list` gives the first and the last number for the n-th playlist.
fn moving_hls(list: impl Fn(usize) -> (usize, usize) + Send + Sync + 'static, lost: usize) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let log = Arc::new(std::sync::Mutex::new(vec![]));
    let (seen, lists) = (log.clone(), AtomicUsize::new(0));
    let url = serve(move |s, path, _, _| {
        if path == "/l.m3u8" {
            let (first, last) = list(lists.fetch_add(1, Ordering::SeqCst));
            let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
            (first..=last).for_each(|i| text += &format!("#EXTINF:0.5,\n/s{i}.ts\n"));
            return reply(s, "", text.as_bytes());
        }
        seen.lock().unwrap().push(path.to_string());
        if path == format!("/s{lost}.ts") { missing(s) } else { reply(s, "", &fixture("tone.ts")) }
    });
    (url + "/l.m3u8", log)
}

#[test]
fn hls_goes_on_after_a_missing_file() {
    let (url, log) = moving_hls(|n| (n, n + 4), 5);
    let (_, end) = listen(&mut open(&url).unwrap(), Duration::from_secs(5));
    assert_eq!(end, None);
    assert!(log.lock().unwrap().iter().any(|p| p == "/s7.ts"), "{log:?}");
}

#[test]
fn hls_does_not_jump_back_for_an_old_playlist() {
    let (url, log) = moving_hls(|n| if n == 2 { (80, 100) } else { (82 + n, 102 + n) }, 0);
    listen(&mut open(&url).unwrap(), Duration::from_secs(3));
    let log = log.lock().unwrap();
    assert!(log.len() > 4 && log.windows(2).all(|w| w[0] < w[1]), "{log:?}");
    // But a station that counts anew is followed.
    drop(log);
    let (url, log) = moving_hls(|n| if n < 2 { (900 + n, 904 + n) } else { (n, n + 4) }, 0);
    listen(&mut open(&url).unwrap(), Duration::from_secs(3));
    assert_eq!(log.lock().unwrap().iter().filter(|p| p.len() < 7).min().map(String::as_str), Some("/s4.ts"), "{log:?}");
}

/// The next station needs the line and the memory.
#[test]
fn a_slow_hls_file_is_not_loaded_after_leaving() {
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let url = serve(move |s, path, _, _| match path {
        "/l.m3u8" => reply(s, "", b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\na.ts\n#EXTINF:1,\nb.ts\n#EXT-X-ENDLIST\n"),
        "/a.ts" => reply(s, "", &fixture("tone.ts")),
        _ => {
            reply(s, "", b"");
            while s.write_all(&[0x47; 1000]).is_ok() {
                count.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    });
    let song = open(&format!("{url}/l.m3u8")).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    drop(song);
    std::thread::sleep(Duration::from_millis(300));
    let before = sent.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    assert!(before > 0 && sent.load(Ordering::SeqCst) == before);
}

/// A recording has no newer files to go on with, only later ones.
#[test]
fn hls_leaves_out_a_file_that_is_never_there() {
    let url = serve(|s, path, _, _| match path {
        "/l.m3u8" => reply(s, "", b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\na.ts\n#EXTINF:1,\nlost.ts\n#EXTINF:1,\nb.ts\n#EXT-X-ENDLIST\n"),
        "/lost.ts" => missing(s),
        _ => reply(s, "", &fixture("tone.ts")),
    });
    let one = frames(&mut open_file("tone.aac"));
    let (n, end) = listen(&mut open(&format!("{url}/l.m3u8")).unwrap(), Duration::from_secs(5));
    assert!(end.as_deref() == Some("the end") && n.abs_diff(2 * one) <= 2 * 1024, "{n} {end:?}");
}

#[test]
fn a_station_that_sends_only_empty_lines_is_called_again() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let url = serve(move |s, _, _, _| {
        count.fetch_add(1, Ordering::SeqCst);
        let body = fixture("tone.aac");
        reply(s, "Transfer-Encoding: chunked\r\nContent-Type: audio/aac\r\nicy-name: X\r\n", format!("{:x}\r\n", body.len()).as_bytes());
        let _ = s.write_all(&body);
        while s.write_all(&b"\r\n".repeat(1000)).is_ok() {}
    });
    let song = open(&url).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(calls.load(Ordering::SeqCst) >= 2);
    drop(song);
}
