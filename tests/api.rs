mod common;
use ampd::library::Library;
use common::*;
use lofty::tag::ItemKey;
use serde_json::{json, Value};
use std::sync::Arc;
use ureq::http::Response;
use ureq::{Agent, Body};

struct Server {
    addr: std::net::SocketAddr,
    lib: Arc<Library>,
    http: Agent,
    _rt: tokio::runtime::Runtime,
}

fn serve(lib: Library) -> Server {
    let lib = Arc::new(lib);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();
    rt.spawn(ampd::api::serve(listener, lib.clone()));
    let http = Agent::config_builder().http_status_as_error(false).build().into();
    Server { addr, lib, http, _rt: rt }
}

impl Server {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
    fn raw(&self, path: &str) -> Response<Body> {
        self.http.get(self.url(path)).call().unwrap()
    }
    fn get(&self, path: &str) -> Value {
        let mut r = self.raw(path);
        assert_eq!(r.status(), 200, "{path}");
        r.body_mut().read_json().unwrap()
    }
    fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let mut r = self.http.post(self.url(path)).send_json(body).unwrap();
        (r.status().as_u16(), r.body_mut().read_json().unwrap_or(Value::Null))
    }
}

fn two_albums() -> (Music, Server) {
    let m = Music::new();
    m.song("1/1.flac", &[(ItemKey::AlbumTitle, "One"), (ItemKey::AlbumArtist, "A & B"), (ItemKey::TrackTitle, "x"), (ItemKey::Genre, "Rock")]);
    m.song("2/1.flac", &[(ItemKey::AlbumTitle, "Two"), (ItemKey::AlbumArtist, "B"), (ItemKey::TrackTitle, "y"), (ItemKey::Genre, "Jazz")]);
    let lib = m.scanned();
    (m, serve(lib))
}

fn names(v: &Value) -> Vec<&str> {
    v.as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap()).collect()
}

/// With Nagle's algorithm the end of a list waits for the client's delayed
/// acknowledgement, 40 ms on Linux, once a connection is used again.
#[test]
fn a_list_does_not_wait_for_an_acknowledgement() {
    let (_m, s) = two_albums();
    let mut times: Vec<_> = (0..15).map(|_| {
        let start = std::time::Instant::now();
        s.get("/albums");
        start.elapsed()
    }).collect();
    times.sort();
    assert!(times[7] < std::time::Duration::from_millis(30), "{times:?}");
}

#[test]
fn the_library_is_browsed_from_artist_to_track() {
    let (_m, s) = two_albums();
    let status = s.get("/library");
    assert_eq!((&status["albums"], &status["artists"], &status["tracks"]), (&json!(2), &json!(2), &json!(2)));

    let artists = s.get("/artists");
    assert_eq!(names(&artists["artists"]), ["A", "B"]);
    assert_eq!(artists["version"], status["version"]);
    let b = artists["artists"][1]["id"].as_str().expect("ids are strings");
    assert_eq!(s.get(&format!("/artists/{b}"))["album_count"], 2);

    let albums = s.get(&format!("/albums?artist={b}"));
    assert_eq!(names(&albums["albums"]), ["One", "Two"]);
    assert!(albums["albums"][0].get("tracks").is_none(), "lists carry no tracks");
    let one = albums["albums"][0]["id"].as_str().unwrap();
    assert_eq!(s.get(&format!("/albums/{one}"))["tracks"][0]["path"], "1/1.flac");
}

#[test]
fn filters_and_pages_are_taken_from_the_query() {
    let (_m, s) = two_albums();
    let albums = |q: &str| names(&s.get(&format!("/albums?{q}"))["albums"]).join(",");
    assert_eq!(albums("genre=Rock&genre=Jazz"), "One,Two");
    assert_eq!(albums("genre=Jazz"), "Two");
    assert_eq!(albums("text=tw"), "Two");
    assert_eq!(albums("artist_name=A"), "One");
    assert_eq!(albums("name=Two"), "Two");
    assert_eq!(albums("offset=1&limit=1"), "Two");
    assert_eq!(albums("text=nothing"), "");
    assert_eq!(s.get("/tracks?path=2%2F1.flac")["tracks"][0]["title"], "y");
    assert_eq!(s.get("/tracks?text=x")["tracks"].as_array().unwrap().len(), 1);
    assert_eq!(s.get("/genres")["genres"], json!([{"name": "Jazz", "albums": 1}, {"name": "Rock", "albums": 1}]));
}

#[test]
fn a_mistake_in_a_request_is_named() {
    let (_m, s) = two_albums();
    for path in ["/albums?genr=Rock", "/albums?limit=many", "/albums?artist=x", "/albums/x"] {
        let mut r = s.raw(path);
        assert_eq!(r.status(), 400, "{path}");
        assert!(r.body_mut().read_json::<Value>().unwrap()["error"].is_string(), "{path}");
    }
    for path in ["/albums/1", "/artists/1", "/albums/1/cover", "/tracks/1/cover", "/nothing"] {
        assert_eq!(s.raw(path).status(), 404, "{path}");
    }
}

#[test]
fn an_unchanged_list_is_not_sent_again() {
    let (_m, s) = two_albums();
    let etag = s.raw("/albums").headers()["etag"].to_str().unwrap().to_string();
    let again = || s.http.get(s.url("/albums")).header("If-None-Match", &etag).call().unwrap().status();
    assert_eq!(again(), 304);
    s.post("/enrichment", json!({"artists": [{"name": "A", "mbid": ["m"]}]}));
    assert_eq!(again(), 200);
}

#[test]
fn enrichment_is_applied_or_refused() {
    let (_m, s) = two_albums();
    let (code, body) = s.post("/enrichment", json!({"artists": [{"name": "A & B", "split_into": ["A & B"]}]}));
    assert_eq!((code, &body["albums"]), (200, &json!(1)));
    assert_eq!(names(&s.get("/artists")["artists"]), ["A & B", "B"]);
    let (code, body) = s.post("/enrichment", json!({"library_generation": "old", "artists": []}));
    assert_eq!(code, 409);
    assert_eq!(body["library_generation"], s.get("/library")["generation"]);
    assert_eq!(s.post("/enrichment", json!({"artist": []})).0, 422);
}

#[test]
fn a_cover_is_served_with_its_type() {
    let m = Music::new();
    std::fs::copy(fixture("tone.mp3"), m.dir().join("a.mp3")).unwrap();
    let s = serve(m.scanned());
    let id = s.get("/albums")["albums"][0]["id"].as_str().unwrap().to_string();
    let mut r = s.raw(&format!("/albums/{id}/cover"));
    assert_eq!(r.headers()["content-type"], "image/jpeg");
    assert_eq!(r.body_mut().read_to_vec().unwrap(), std::fs::read(fixture("cover.jpg")).unwrap());
}

/// A web page the owner has open must not reach the library through a host
/// name that resolves to this machine.
#[test]
fn only_requests_addressed_to_this_machine_are_answered() {
    let (_m, s) = two_albums();
    let as_host = |h: &str| s.http.get(s.url("/library")).header("Host", h).call().unwrap().status();
    assert_eq!(as_host("evil.example"), 403);
    assert_eq!(as_host("localhost:6601"), 200);
    let from = |page: &str| s.http.post(s.url("/library/update")).header("Origin", page).send_empty().unwrap().status();
    assert_eq!((from("http://evil.example"), from("null")), (403.try_into().unwrap(), 403.try_into().unwrap()));
    assert_eq!(from("http://localhost:1080"), 202);
}

#[test]
fn events_start_with_the_state_and_follow_an_update() {
    let (m, s) = two_albums();
    let (mut ws, _) = tungstenite::connect(format!("ws://{}/events", s.addr)).unwrap();
    let mut next = || -> Value { serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap() };
    let first = next();
    assert_eq!((&first["type"], &first["version"]), (&json!("changed"), &json!(s.lib.version().unwrap())));

    m.track("3/1.flac", "Three", "C", "z", 1);
    assert_eq!(s.post("/library/update", Value::Null).0, 202);
    let mut types = vec![];
    loop {
        let e = next();
        types.push(e["type"].as_str().unwrap().to_string());
        if e["type"] == "scan" && e["running"] == false {
            break;
        }
    }
    assert!(types.contains(&"changed".to_string()));
    let scan = s.get("/library/scan");
    assert_eq!((&scan["running"], &scan["percent"], &scan["reading"]), (&json!(false), &Value::Null, &json!([])));
    assert_eq!((&scan["last"]["added"], &scan["last"]["error"]), (&json!(1), &Value::Null));
    assert_eq!(s.get("/library")["albums"], 3);
}

/// A file copied while a scan runs may be in a folder it has passed already.
#[test]
fn an_update_asked_for_during_a_scan_scans_again() {
    let m = Music::new();
    for i in 0..300 {
        std::fs::write(m.dir().join(format!("{i}.wma")), b"").unwrap();
    }
    let s = serve(m.open());
    let mut rx = s.lib.subscribe();
    s.lib.request_scan();
    s.lib.request_scan();
    s.lib.request_scan();
    let mut ends = 0;
    let mut until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < until {
        match rx.try_recv() {
            Ok(ampd::library::Event::Scan(scan)) if !scan.running => {
                ends += 1;
                if ends == 2 {
                    // Long enough for a third to show up.
                    until = std::time::Instant::now() + std::time::Duration::from_millis(300);
                }
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    assert_eq!(ends, 2, "requests during a scan are one more scan");
}
