//! The protocol as clients see it.
mod common;
use ampd::library::Library;
use ampd::output::{Mixer, Null};
use ampd::player::Player;
use ampd::source::Cancel;
use ampd::server::{Access, Server};
use common::{fixture, Music};
use lofty::tag::ItemKey;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct FakeMixer(Mutex<u8>, Mutex<Option<Box<dyn Fn() + Send>>>);
impl Mixer for FakeMixer {
    fn volume(&self) -> Option<u8> { Some(*self.0.lock().unwrap()) }
    fn set_volume(&self, percent: u8) -> ampd::output::Result<()> {
        *self.0.lock().unwrap() = percent;
        if let Some(f) = &*self.1.lock().unwrap() { f() }
        Ok(())
    }
    fn on_change(&self, f: Box<dyn Fn() + Send>) { *self.1.lock().unwrap() = Some(f); }
}

struct Daemon {
    addr: SocketAddr,
    _runtime: tokio::runtime::Runtime,
    _music: Music,
    lib: Arc<Library>,
}

fn start(music: Music, access: Access, mixer: Option<Arc<dyn Mixer>>) -> Daemon {
    let lib = Arc::new(music.scanned());
    let dir = music.dir();
    let player = Player::new(Arc::new(move |uri: &str, cancel: &Cancel| ampd::source::open(&dir, uri, cancel)), Box::new(Null::default()));
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let server = Server::new(lib.clone(), Arc::new(player), mixer, access, music.tmp.path().join("playlists"), &music.tmp.path().join("stickers.db")).unwrap();
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();
    runtime.spawn(server.serve(listener));
    Daemon { addr, _runtime: runtime, _music: music, lib }
}

/// Two albums and a song without tags.
fn music() -> Music {
    let m = Music::new();
    m.track("abba/gold/1.flac", "Gold", "ABBA", "Dancing Queen", 1);
    m.track("abba/gold/2.flac", "Gold", "ABBA", "Waterloo", 2);
    m.song("mix/3.flac", &[(ItemKey::TrackTitle, "Jóga"), (ItemKey::AlbumTitle, "Mix"), (ItemKey::TrackArtist, "Björk"),
        (ItemKey::TrackArtist, "Guest"), (ItemKey::AlbumArtist, "Various"), (ItemKey::Genre, "Pop"), (ItemKey::RecordingDate, "1997")]);
    m.song("untagged.flac", &[]);
    std::fs::copy(fixture("cover.jpg"), m.dir().join("abba/gold/cover.jpg")).unwrap();
    m
}
fn daemon() -> Daemon {
    start(music(), Access::default(), Some(Arc::new(FakeMixer(Mutex::new(40), Mutex::default()))))
}

struct Raw(BufReader<TcpStream>);
impl Raw {
    fn new(d: &Daemon) -> Raw {
        let s = TcpStream::connect(d.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut raw = Raw(BufReader::new(s));
        assert!(raw.line().starts_with("OK MPD 0."));
        raw
    }
    fn line(&mut self) -> String {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        line.trim_end_matches('\n').to_string()
    }
    fn send(&mut self, text: &str) {
        self.0.get_mut().write_all(format!("{text}\n").as_bytes()).unwrap();
    }
    fn answer(&mut self) -> Vec<String> {
        let mut out = vec![];
        loop {
            let line = self.line();
            if line == "OK" { return out; }
            let end = line.starts_with("ACK") || line.is_empty();
            out.push(line);
            if end { return out; }
        }
    }
    fn ask(&mut self, text: &str) -> Vec<String> {
        self.send(text);
        self.answer()
    }
    /// Only the values of one key.
    fn get(&mut self, text: &str, key: &str) -> Vec<String> {
        self.ask(text).iter().filter_map(|l| l.strip_prefix(&format!("{key}: "))).map(str::to_string).collect()
    }
}

#[test]
fn the_client_audiocontrol_uses_works() {
    let d = daemon();
    let mut c = mpd::Client::connect(d.addr).unwrap();
    let stats = c.stats().unwrap();
    assert_eq!((stats.songs, stats.albums, stats.artists), (4, 2, 3));
    let mut all = mpd::Query::new();
    all.and(mpd::Term::LastMod, "1970-01-01T00:00:00Z");
    let songs = c.find(&all, (0, 3)).unwrap();
    assert_eq!(songs.len(), 3);
    assert_eq!(songs[0].file, "abba/gold/1.flac");
    assert_eq!(songs[0].title.as_deref(), Some("Dancing Queen"));
    assert_eq!(songs[0].duration, Some(Duration::from_secs(1)), "the crate reads whole seconds");
    assert_eq!(c.find(&all, (3, 6)).unwrap().len(), 1);
    c.push(&songs[0]).unwrap();
    let id = c.insert(&songs[1], 0).unwrap();
    assert_eq!(id, 2);
    let queue = c.queue().unwrap();
    assert_eq!(queue.iter().map(|s| s.file.as_str()).collect::<Vec<_>>(), ["abba/gold/2.flac", "abba/gold/1.flac"]);
    c.random(true).unwrap();
    c.random(false).unwrap();
    c.repeat(true).unwrap();
    c.single(true).unwrap();
    c.switch(queue[1].place.unwrap().id).unwrap();
    let s = c.status().unwrap();
    assert_eq!((s.state, s.repeat, s.single, s.random, s.volume), (mpd::State::Play, true, true, false, 40));
    assert_eq!(s.song.unwrap().pos, 1);
    assert_eq!(c.currentsong().unwrap().unwrap().file, "abba/gold/1.flac");
    c.pause(true).unwrap();
    assert_eq!(c.status().unwrap().state, mpd::State::Pause);
    c.stop().unwrap();
    assert_eq!(c.status().unwrap().state, mpd::State::Stop);
    c.delete(0).unwrap();
    c.clear().unwrap();
    assert!(c.queue().unwrap().is_empty());
    assert_eq!(c.music_directory().unwrap(), d.lib.music_dir().to_str().unwrap());
    c.volume(30).unwrap();
    assert_eq!(c.status().unwrap().volume, 30);
    c.ping().unwrap();
    c.update().unwrap();
}

#[test]
fn a_song_looks_as_clients_expect() {
    let d = daemon();
    let mut c = Raw::new(&d);
    let mut song = c.ask("find title Jóga");
    assert!(song.remove(1).starts_with("Last-Modified: 20"));
    assert_eq!(song, ["file: mix/3.flac", "Format: 44100:16:1", "Title: Jóga", "Album: Mix", "Artist: Björk",
        "Artist: Guest", "AlbumArtist: Various", "Genre: Pop", "Date: 1997", "Time: 1", "duration: 0.500"]);
}

#[test]
fn search_and_filters() {
    let d = daemon();
    let mut c = Raw::new(&d);
    let mut files = |q: &str| c.get(q, "file").join(" ");
    let gold = "abba/gold/1.flac abba/gold/2.flac";
    assert_eq!(files("find album Gold"), gold);
    assert_eq!(files("find album gold"), "");
    assert_eq!(files("search album gol"), gold);
    assert_eq!(files("search any bjork"), "mix/3.flac");
    assert_eq!(files("find artist Guest"), "mix/3.flac");
    assert_eq!(files("find artist Gues"), "");
    assert_eq!(files("find artist ABBA title Waterloo"), "abba/gold/2.flac");
    assert_eq!(files(r#"find "((albumartist == 'ABBA') AND (title != 'Waterloo'))""#), "abba/gold/1.flac");
    assert_eq!(files(r#"find "(title =~ '^Wat')""#), "abba/gold/2.flac");
    assert_eq!(files(r#"find "(title starts_with 'Dan')""#), "abba/gold/1.flac");
    assert_eq!(files(r#"find "(artist starts_with 'Gu')""#), "mix/3.flac");
    assert_eq!(files(r#"find "(base 'abba')""#), gold);
    assert_eq!(files(r#"find "(base 'abb')""#), "");
    assert_eq!(files(r#"find "(artist == '')""#), "untagged.flac");
    assert_eq!(files("find file mix/3.flac"), "mix/3.flac");
    assert_eq!(files(r#"find "(modified-since '2100-01-01T00:00:00Z')""#), "");
    assert_eq!(files("find album Gold sort -Title"), "abba/gold/2.flac abba/gold/1.flac");
    assert_eq!(files("find album Gold sort Title window 1:2"), "abba/gold/2.flac");
    assert_eq!(files(r#"search title "100%""#), "");
    assert_eq!(c.ask("count album Gold"), ["songs: 2", "playtime: 1"]);
    assert_eq!(c.ask("find album"), ["ACK [2@0] {find} Incorrect number of filter arguments"]);
}

#[test]
fn a_song_without_album_is_not_in_one_for_clients() {
    let m = Music::new();
    m.song("x.flac", &[(ItemKey::TrackTitle, "x"), (ItemKey::TrackArtist, "Ann")]);
    let d = start(m, Access::default(), None);
    let mut c = Raw::new(&d);
    assert_eq!(c.get("find album \"Unknown Album\"", "file").len(), 0);
    assert_eq!(c.get("find album \"\"", "file"), ["x.flac"]);
}

#[test]
fn list_gives_each_value_once() {
    let d = daemon();
    let mut c = Raw::new(&d);
    assert_eq!(c.ask("list artist"), ["Artist: ", "Artist: ABBA", "Artist: Björk", "Artist: Guest"]);
    assert_eq!(c.ask("list album artist ABBA"), ["Album: Gold"]);
    assert_eq!(c.ask("list album ABBA"), ["Album: Gold"], "the oldest form");
    assert_eq!(c.ask("list album group albumartist"),
        ["AlbumArtist: ", "Album: ", "AlbumArtist: ABBA", "Album: Gold", "AlbumArtist: Various", "Album: Mix"]);
    assert_eq!(c.ask("list title \"(album == 'Gold')\""), ["Title: Dancing Queen", "Title: Waterloo"]);
    assert_eq!(c.ask("list foo")[0], "ACK [2@0] {list} Unknown tag type: foo");
}

#[test]
fn browsing_folders() {
    let d = daemon();
    let mut c = Raw::new(&d);
    let names = |v: Vec<String>| v.into_iter().filter(|l| l.starts_with("directory") || l.starts_with("file")).collect::<Vec<_>>();
    assert_eq!(names(c.ask("lsinfo")), ["file: untagged.flac", "directory: abba", "directory: mix"]);
    assert_eq!(names(c.ask("lsinfo /")), names(c.ask("lsinfo \"\"")));
    assert_eq!(names(c.ask("lsinfo abba")), ["directory: abba/gold"]);
    assert_eq!(names(c.ask("lsinfo abba/gold")), ["file: abba/gold/1.flac", "file: abba/gold/2.flac"]);
    assert_eq!(names(c.ask("lsinfo mix/3.flac")), ["file: mix/3.flac"]);
    assert_eq!(c.ask("lsinfo abb"), ["ACK [50@0] {lsinfo} No such directory"]);
    assert_eq!(c.ask("listall abba"), ["directory: abba", "directory: abba/gold", "file: abba/gold/1.flac", "file: abba/gold/2.flac"]);
}

#[test]
fn queue_editing() {
    let d = daemon();
    let mut c = Raw::new(&d);
    assert!(c.ask("add abba").is_empty());
    let files = |c: &mut Raw| c.get("playlistinfo", "file").join(" ");
    assert_eq!(files(&mut c), "abba/gold/1.flac abba/gold/2.flac");
    assert_eq!(c.ask("addid mix/3.flac 0"), ["Id: 3"]);
    assert_eq!(c.get("playlistid 3", "Pos"), ["0"]);
    c.ask("move 0 2");
    assert_eq!(files(&mut c), "abba/gold/1.flac abba/gold/2.flac mix/3.flac");
    c.ask("swapid 1 3");
    assert_eq!(files(&mut c), "mix/3.flac abba/gold/2.flac abba/gold/1.flac");
    let version: u32 = c.get("status", "playlist")[0].parse().unwrap();
    c.ask("deleteid 2");
    assert_eq!(c.get(&format!("plchanges {version}"), "Id"), ["1"]);
    assert_eq!(c.ask(&format!("plchangesposid {version}")), ["cpos: 1", "Id: 1"]);
    c.ask("delete 0:");
    assert_eq!(c.get("status", "playlistlength"), ["0"]);
    assert!(c.ask("add \"\"").is_empty());
    assert_eq!(c.get("status", "playlistlength"), ["4"]);
    c.ask("play 1");
    c.ask("add untagged.flac +0");
    assert_eq!(c.get("playlistinfo 2", "file"), ["untagged.flac"]);
    for (cmd, reply) in [
        ("add nowhere.flac", "ACK [50@0] {add} No such directory"),
        ("add ../../etc/passwd", "ACK [50@0] {add} No such directory"),
        ("add file:///etc/passwd", "ACK [2@0] {add} Unsupported URI scheme"),
        ("addid nowhere.flac", "ACK [50@0] {addid} No such song"),
        ("play 99", "ACK [2@0] {play} Bad song index"),
        ("playid 99", "ACK [50@0] {playid} No such song"),
        ("delete 99", "ACK [2@0] {delete} Bad song index"),
        ("play x", "ACK [2@0] {play} Integer expected: x"),
        ("random 2", "ACK [2@0] {random} Boolean (0/1) expected: 2"),
        ("pause 1 2 3", "ACK [2@0] {pause} too many arguments for \"pause\""),
        ("deleteid", "ACK [2@0] {deleteid} too few arguments for \"deleteid\""),
        ("frobnicate", "ACK [5@0] {} unknown command \"frobnicate\""),
    ] {
        assert_eq!(c.ask(cmd), [reply], "{cmd}");
    }
}

#[test]
fn status_and_modes() {
    let d = daemon();
    let mut c = Raw::new(&d);
    c.ask("add abba");
    for cmd in ["next", "previous", "seekcur 1"] {
        let name = cmd.split(' ').next().unwrap();
        assert_eq!(c.ask(cmd), [format!("ACK [55@0] {{{name}}} Not playing")]);
    }
    c.ask("single oneshot");
    c.ask("consume 1");
    let s = c.ask("status");
    for want in ["volume: 40", "repeat: 0", "random: 0", "single: oneshot", "consume: 1", "partition: default", "playlistlength: 2", "state: stop"] {
        assert!(s.contains(&want.to_string()), "{want} in {s:?}");
    }
    c.ask("single 0");
    c.ask("play");
    c.ask("pause");
    let s = c.ask("status");
    for want in ["state: pause", "song: 0", "songid: 1", "nextsong: 1", "nextsongid: 2"] {
        assert!(s.contains(&want.to_string()), "{want} in {s:?}");
    }
    c.ask("seekcur 0.2");
    assert_eq!(c.get("status", "elapsed"), ["0.200"]);
    c.ask("seekcur +0.1");
    assert_eq!(c.get("status", "elapsed"), ["0.300"]);
    c.ask("volume -15");
    assert_eq!(c.ask("getvol"), ["volume: 25"]);
    assert!(c.ask("setvol 101")[0].starts_with("ACK [2@0] {setvol}"));
}

/// Volume belongs to the system. Without its control there is none.
#[test]
fn no_mixer_means_no_volume() {
    let d = start(music(), Access::default(), None);
    let mut c = Raw::new(&d);
    assert_eq!(c.get("status", "volume"), ["-1"]);
    assert_eq!(c.ask("setvol 50"), ["ACK [52@0] {setvol} problems setting volume"]);
    assert!(c.ask("getvol").is_empty());
}

#[test]
fn command_lists() {
    let d = daemon();
    let mut c = Raw::new(&d);
    c.send("command_list_ok_begin\nadd abba\nping\ncommand_list_end");
    assert_eq!(c.answer(), ["list_OK", "list_OK"]);
    c.send("command_list_begin\nclear\nadd nowhere\nadd abba\ncommand_list_end");
    assert_eq!(c.answer(), ["ACK [50@1] {add} No such directory"]);
    assert_eq!(c.get("status", "playlistlength"), ["0"], "what follows an error is not done");
}

#[test]
fn idle_tells_what_changed() {
    let d = daemon();
    let (mut a, mut b) = (Raw::new(&d), Raw::new(&d));
    a.send("idle");
    b.ask("add abba");
    assert_eq!(a.answer(), ["changed: playlist"]);
    a.send("idle options mixer");
    b.ask("add mix");
    b.ask("setvol 20");
    assert_eq!(a.answer(), ["changed: mixer"]);
    // What happened between two idles is not lost.
    assert_eq!(a.ask("idle playlist"), ["changed: playlist"]);
    a.send("idle");
    a.send("noidle");
    assert_eq!(a.answer(), Vec::<String>::new());
    b.ask("random 1");
    assert_eq!(a.ask("idle options"), ["changed: options"]);
    b.ask("play");
    assert_eq!(a.ask("idle player"), ["changed: player"]);
    a.send("idle database");
    d._music.track("new.flac", "New", "N", "N", 1);
    b.ask("update");
    assert_eq!(a.answer(), ["changed: database"]);
    assert!(a.ask("idle nonsense")[0].starts_with("ACK [2@0] {idle}"));
}

#[test]
fn cover_art_comes_in_pieces() {
    let d = daemon();
    let want = std::fs::read(fixture("cover.jpg")).unwrap();
    let mut c = Raw::new(&d);
    c.ask("binarylimit 64");
    let mut got = vec![];
    while got.len() < want.len() {
        c.send(&format!("albumart abba/gold/1.flac {}", got.len()));
        assert_eq!(c.line(), format!("size: {}", want.len()));
        let n: usize = c.line().strip_prefix("binary: ").unwrap().parse().unwrap();
        assert!(n > 0 && n <= 64);
        let mut piece = vec![0; n + 1];
        c.0.read_exact(&mut piece).unwrap();
        assert_eq!(piece.pop(), Some(b'\n'));
        got.extend(piece);
        assert_eq!(c.line(), "OK");
    }
    assert!(got == want);
    assert_eq!(c.ask("albumart mix/3.flac 0"), ["ACK [50@0] {albumart} No file exists"]);
    assert_eq!(c.ask("albumart ../library.db 0"), ["ACK [50@0] {albumart} No file exists"]);
    assert!(c.ask("readpicture mix/3.flac 0").is_empty());
}

#[test]
fn a_password_gives_its_permissions() {
    let access = Access { passwords: vec![("secret".into(), Access::parse("read,add,control,admin").unwrap())], default: Access::parse("read").unwrap(), ..Access::default() };
    let d = start(music(), access, None);
    let mut c = Raw::new(&d);
    assert_eq!(c.ask("clear"), ["ACK [4@0] {clear} you don't have permission for \"clear\""]);
    assert!(c.get("commands", "command").contains(&"status".to_string()));
    assert!(c.get("notcommands", "command").contains(&"clear".to_string()));
    assert_eq!(c.ask("password wrong"), ["ACK [3@0] {password} incorrect password"]);
    assert!(c.ask("password secret").is_empty());
    assert!(c.ask("clear").is_empty());
}

#[test]
fn a_client_that_sends_nonsense_is_cut_off() {
    let d = daemon();
    let mut c = Raw::new(&d);
    let _ = c.0.get_mut().write_all(&vec![b'x'; 3 << 20]);
    let mut rest = vec![];
    let _ = c.0.read_to_end(&mut rest);
    assert!(rest.len() < 200);
    assert_eq!(Raw::new(&d).ask("ping"), Vec::<String>::new());
}

#[test]
fn folders_with_similar_names_and_songs_without_album_artist() {
    let m = Music::new();
    m.track("abba/1.flac", "A", "ABBA", "One", 1);
    m.track("abba-live/2.flac", "B", "ABBA", "Two", 1);
    m.song("3.flac", &[(ItemKey::TrackTitle, "Three"), (ItemKey::TrackArtist, "Solo")]);
    let d = start(m, Access::default(), None);
    let mut c = Raw::new(&d);
    assert_eq!(c.get(r#"find "(base 'abba')""#, "file"), ["abba/1.flac"]);
    assert_eq!(c.get("listall abba", "file"), ["abba/1.flac"]);
    assert_eq!(c.get("lsinfo", "directory"), ["abba", "abba-live"]);
    assert_eq!(c.get("find albumartist Solo", "file"), ["3.flac"]);
    assert_eq!(c.get(r#"find "(album != 'A')""#, "file"), ["3.flac", "abba-live/2.flac"]);
}

#[test]
fn places_relative_to_the_current_song() {
    let d = daemon();
    let mut c = Raw::new(&d);
    c.ask("add abba");
    c.ask("add mix");
    c.ask("add untagged.flac");
    let ids = |c: &mut Raw| c.get("playlistinfo", "Id").join("");
    c.ask("play 2");
    c.ask("move 0 +0");
    assert_eq!(ids(&mut c), "2314", "right after the current song");
    c.ask("move 3 -0");
    assert_eq!(ids(&mut c), "2431", "right before it");
    c.ask("move 0 -0");
    assert_eq!(ids(&mut c), "4231");
    assert!(c.ask("move 2 +0")[0].starts_with("ACK [2@0] {move}"), "a song has no place relative to itself");
    assert_eq!(c.ask("addid mix/3.flac +1"), ["Id: 5"]);
    assert_eq!(ids(&mut c), "42315");
}

#[test]
fn saved_playlists() {
    let d = daemon();
    let mut c = Raw::new(&d);
    let mut other = Raw::new(&d);
    c.ask("add abba");
    other.send("idle stored_playlist");
    assert!(c.ask("save one").is_empty());
    assert_eq!(other.answer(), ["changed: stored_playlist"]);
    assert_eq!(c.ask("save one"), ["ACK [56@0] {save} Playlist already exists"]);
    assert!(c.ask("save one append").is_empty());
    assert_eq!(c.get("listplaylist one", "file").len(), 4);
    assert!(c.ask("save one replace").is_empty());
    let text = std::fs::read_to_string(d._music.tmp.path().join("playlists/one.m3u")).unwrap();
    assert_eq!(text, "abba/gold/1.flac\nabba/gold/2.flac\n", "MPD can read it too");
    assert_eq!(c.get("listplaylists", "playlist"), ["one"]);
    assert!(c.ask("listplaylists")[1].starts_with("Last-Modified: 20"));
    assert_eq!(c.get("listplaylistinfo one 1:2", "Title"), ["Waterloo"]);
    assert_eq!(c.ask("playlistlength one"), ["songs: 2", "playtime: 1"]);
    c.ask("playlistadd one mix");
    c.ask("playlistadd new http://x.invalid/a");
    c.ask("playlistmove one 2 0");
    c.ask("playlistdelete one 1");
    assert_eq!(c.get("listplaylist one", "file"), ["mix/3.flac", "abba/gold/2.flac"]);
    c.ask("clear");
    c.ask("load one 1:");
    c.ask("load one 0:1 0");
    assert_eq!(c.get("playlistinfo", "file"), ["mix/3.flac", "abba/gold/2.flac"]);
    c.ask("rename one two");
    assert!(c.ask("searchaddpl found album gol").is_empty());
    assert_eq!(c.get("listplaylist found", "file").len(), 2);
    c.ask("playlistclear found");
    assert!(c.ask("listplaylist found").is_empty());
    for (cmd, reply) in [
        ("listplaylist none", "ACK [50@0] {listplaylist} No such playlist"), ("load none", "ACK [50@0] {load} No such playlist"),
        ("rm none", "ACK [50@0] {rm} No such playlist"), ("rename two new", "ACK [56@0] {rename} Playlist exists already"),
        ("save a/b", "ACK [2@0] {save} Bad playlist name"), ("save ../x", "ACK [2@0] {save} Bad playlist name"),
        ("save \"\"", "ACK [2@0] {save} Bad playlist name"), ("rm ../library", "ACK [2@0] {rm} Bad playlist name"),
        ("playlistdelete two 9", "ACK [2@0] {playlistdelete} Bad song index"),
        ("playlistadd two nowhere", "ACK [50@0] {playlistadd} No such directory"),
    ] {
        assert_eq!(c.ask(cmd), [reply], "{cmd}");
    }
    assert!(c.ask("rm two").is_empty());
}

/// A playlist is a file anyone can write; it must not lead out of the music.
#[test]
fn a_playlist_from_elsewhere_loads_only_music() {
    let d = daemon();
    let dir = d._music.tmp.path().join("playlists");
    std::fs::create_dir_all(&dir).unwrap();
    let inside = d.lib.music_dir().join("mix/3.flac");
    std::fs::write(dir.join("x.m3u"), format!("\u{feff}#EXTM3U\r\n#EXTINF:1,x\r\n{}\r\n/etc/passwd\r\n../library.db\r\nhttp://x.invalid/a\r\n", inside.display())).unwrap();
    let mut c = Raw::new(&d);
    assert_eq!(c.get("listplaylist x", "file").len(), 4, "the comment behind the byte order mark is none of them");
    assert!(c.ask("load x").is_empty());
    assert_eq!(c.get("playlistinfo", "file"), ["mix/3.flac", "http://x.invalid/a"]);
}

#[test]
fn stickers() {
    let d = daemon();
    let mut c = Raw::new(&d);
    assert!(c.ask("sticker set song mix/3.flac rating 5").is_empty());
    c.ask("sticker set song abba/gold/1.flac rating 10");
    assert_eq!(c.ask("sticker get song mix/3.flac rating"), ["sticker: rating=5"]);
    assert_eq!(c.ask("sticker list song mix/3.flac"), ["sticker: rating=5"]);
    assert_eq!(c.ask("sticker find song \"\" rating"), ["file: abba/gold/1.flac", "sticker: rating=10", "file: mix/3.flac", "sticker: rating=5"]);
    assert_eq!(c.ask("sticker find song mix rating"), ["file: mix/3.flac", "sticker: rating=5"]);
    assert_eq!(c.get("sticker find song \"\" rating = 5", "file"), ["mix/3.flac"]);
    assert_eq!(c.get("sticker find song \"\" rating gt 6", "file"), ["abba/gold/1.flac"], "as numbers");
    c.ask("sticker inc song mix/3.flac rating 2");
    assert_eq!(c.ask("sticker get song mix/3.flac rating"), ["sticker: rating=7"]);
    assert!(c.ask("sticker delete song mix/3.flac rating").is_empty());
    assert_eq!(c.ask("sticker delete song mix/3.flac rating"), ["ACK [50@0] {sticker} no such sticker: \"rating\""]);
    assert_eq!(c.ask("sticker get song mix/3.flac rating"), ["ACK [50@0] {sticker} no such sticker: \"rating\""]);
    assert_eq!(c.ask("sticker set song nowhere rating 5"), ["ACK [50@0] {sticker} No such song"]);
}

#[test]
fn searching_the_queue_and_the_rest() {
    let d = daemon();
    let mut c = Raw::new(&d);
    c.ask("add mix");
    c.ask("add abba");
    assert_eq!(c.get("playlistfind title Waterloo", "Pos"), ["2"]);
    assert_eq!(c.get("playlistsearch title wat", "file"), ["abba/gold/2.flac"]);
    assert_eq!(c.ask("searchcount album gold"), ["songs: 2", "playtime: 1"]);
    assert_eq!(c.ask("replay_gain_status"), ["replay_gain_mode: off"]);
    c.ask("replay_gain_mode album");
    assert_eq!(c.ask("replay_gain_status"), ["replay_gain_mode: album"]);
    assert_eq!(c.ask("replay_gain_mode foo"), ["ACK [2@0] {replay_gain_mode} Unrecognized replay gain mode"]);
    assert_eq!(c.ask("listpartitions"), ["partition: default"]);
}

fn patient(patience: Duration) -> Daemon {
    start(music(), Access { patience, ..Access::default() }, None)
}

/// A page in anybody's browser can send a request with such a body.
#[test]
fn a_web_page_cannot_give_commands() {
    let d = daemon();
    for head in ["POST / HTTP/1.1\r\nHost: x\r\n\r\n", "command_list_begin\nPOST / HTTP/1.1\r\n\r\ncommand_list_end\n"] {
        let mut web = TcpStream::connect(d.addr).unwrap();
        web.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = web.write_all(format!("{head}add abba\nsetvol 100\n").as_bytes());
        let mut answer = Vec::new();
        let _ = web.read_to_end(&mut answer);
        let mut c = Raw::new(&d);
        assert_eq!((c.get("status", "volume"), c.get("status", "playlistlength")), (vec!["40".into()], vec!["0".into()]));
    }
}

/// It takes memory although it has no text.
#[test]
fn a_command_list_of_empty_lines_ends() {
    let d = daemon();
    let mut c = Raw::new(&d);
    c.send("command_list_begin");
    let lines = vec![b'\n'; 1 << 20];
    let refused = (0..20).any(|_| c.0.get_mut().write_all(&lines).is_err());
    assert!(refused, "20 million commands were taken");
}

#[test]
fn a_filter_cannot_take_all_memory() {
    let d = daemon();
    let mut c = Raw::new(&d);
    assert_eq!(c.ask(r#"count "(title =~ 'W.*loo')""#)[0], "songs: 1");
    let many: Vec<String> = (0..9).map(|i| format!("(title !~ 'x{i}')")).collect();
    assert!(c.ask(&format!("count \"({})\"", many.join(" AND ")))[0].starts_with("ACK [2@0] {count}"));
    assert!(c.ask(r#"count "(title =~ '\\\\w{100}')""#)[0].starts_with("ACK [2@0] {count} Bad regular expression"));
}

#[test]
fn addresses_have_a_limit() {
    let d = daemon();
    let mut c = Raw::new(&d);
    assert!(c.ask(&format!("add http://h/{}", "a".repeat(4000))).is_empty());
    for command in ["add", "addid", "load", "playlistadd x"] {
        let reply = c.ask(&format!("{command} http://h/{}", "a".repeat(9000)));
        assert!(reply[0].starts_with("ACK [2@0]"), "{command}: {reply:?}");
    }
}

#[test]
fn silent_clients_are_let_go_but_not_those_that_wait() {
    let d = patient(Duration::from_millis(300));
    let (mut silent, mut waiting, mut half) = (Raw::new(&d), Raw::new(&d), Raw::new(&d));
    waiting.send("idle options");
    half.0.get_mut().write_all(b"sta").unwrap();
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!((silent.line(), half.line()), (String::new(), String::new()));
    Raw::new(&d).ask("random 1");
    assert_eq!(waiting.answer(), ["changed: options"]);
}

/// One change, one event, however many addresses are served.
#[test]
fn two_listeners_announce_a_change_once() {
    let music = music();
    let (lib, dir) = (Arc::new(music.scanned()), music.dir());
    let player = Player::new(Arc::new(move |u: &str, c: &Cancel| ampd::source::open(&dir, u, c)), Box::new(Null::default()));
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let server = Server::new(lib.clone(), Arc::new(player), None, Access::default(), music.tmp.path().join("p"), &music.tmp.path().join("s.db")).unwrap();
    let mut addr = None;
    for _ in 0..3 {
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        addr = Some(listener.local_addr().unwrap());
        runtime.spawn(server.clone().serve(listener));
    }
    let d = Daemon { addr: addr.unwrap(), _runtime: runtime, _music: music, lib };
    let (mut a, mut b) = (Raw::new(&d), Raw::new(&d));
    for i in 0..10 {
        a.send("idle options");
        b.ask(&format!("random {}", (i + 1) % 2));
        assert_eq!(a.answer(), ["changed: options"]);
        a.send("idle options");
        std::thread::sleep(Duration::from_millis(20));
        a.send("noidle");
        assert!(a.answer().is_empty(), "announced twice");
    }
}

#[test]
fn all_addresses_of_both_kinds_can_be_served() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let four = ampd::server::listen("0.0.0.0:0".parse().unwrap(), true).unwrap();
        let port = four.local_addr().unwrap().port();
        ampd::server::listen(format!("[::]:{port}").parse().unwrap(), true).unwrap();
    });
}

/// Ratings are nice to have. Music plays without them.
#[test]
fn damaged_stickers_are_put_aside() {
    let music = music();
    std::fs::write(music.tmp.path().join("stickers.db"), "no database at all, but long enough to be looked at".repeat(50)).unwrap();
    let d = start(music, Access::default(), None);
    assert!(Raw::new(&d).ask("sticker set song mix/3.flac rating 5").is_empty());
    assert!(d._music.tmp.path().join("stickers.db.broken").exists());
}

/// It comes in small pieces; the file is read once.
#[test]
fn a_cover_in_pieces_is_one_picture() {
    let d = daemon();
    let file = d._music.dir().join("abba/gold/cover.jpg");
    let want = std::fs::read(&file).unwrap();
    let mut c = Raw::new(&d);
    c.ask("binarylimit 64");
    let mut got: Vec<u8> = Vec::new();
    while got.len() < want.len() {
        c.send(&format!("albumart abba/gold/1.flac {}", got.len()));
        assert_eq!(c.line(), format!("size: {}", want.len()));
        let n: usize = c.line().strip_prefix("binary: ").unwrap().parse().unwrap();
        let mut piece = vec![0; n + 1];
        c.0.read_exact(&mut piece).unwrap();
        got.extend(&piece[..n]);
        assert_eq!(c.line(), "OK");
        // Only the first piece needs the file.
        let _ = std::fs::remove_file(&file);
    }
    assert!(got == want);
}
