mod common;
use ampd::decode::Format;
use ampd::output::{self, Output};
use ampd::player::{Player, State};
use ampd::queue::{Mode, Modes};
use ampd::source::{self, Cancel};
use common::fixture;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Heard {
    opened: Vec<Format>,
    samples: Vec<i32>,
    /// How many samples the test lets through.
    allowed: usize,
    paused: bool,
    fail: bool,
    drained: usize,
    slow_drain: bool,
    draining: bool,
    discarded: usize,
}

/// Records what is played, and blocks when the test has not allowed more.
#[derive(Clone, Default)]
struct Recorder(Arc<(Mutex<Heard>, Condvar)>);

impl Recorder {
    fn allow(&self, samples: usize) {
        self.0.0.lock().unwrap().allowed = samples;
        self.0.1.notify_all();
    }
    fn get<T>(&self, f: impl Fn(&Heard) -> T) -> T {
        f(&self.0.0.lock().unwrap())
    }
}

impl Output for Recorder {
    fn open(&mut self, format: Format) -> output::Result<()> {
        let mut h = self.0.0.lock().unwrap();
        if h.fail {
            return Err(output::Error("no such device".into()));
        }
        h.opened.push(format);
        Ok(())
    }
    fn write(&mut self, samples: &[i32]) -> output::Result<()> {
        let mut h = self.0.0.lock().unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while h.samples.len() + samples.len() > h.allowed {
            assert!(Instant::now() < until, "never allowed");
            h = self.0.1.wait_timeout(h, Duration::from_millis(20)).unwrap().0;
        }
        h.samples.extend_from_slice(samples);
        Ok(())
    }
    fn delay(&mut self) -> u64 { 0 }
    fn pause(&mut self, pause: bool) -> output::Result<()> {
        self.0.0.lock().unwrap().paused = pause;
        Ok(())
    }
    fn discard(&mut self) { self.0.0.lock().unwrap().discarded += 1; }
    fn drain(&mut self) {
        let slow = { let mut h = self.0.0.lock().unwrap(); h.draining = true; h.drained += 1; h.slow_drain };
        if slow { std::thread::sleep(Duration::from_millis(200)); }
    }
    fn close(&mut self) {}
}

fn player(songs: &[&str]) -> (Player, Recorder) {
    let out = Recorder::default();
    let p = Player::new(
        Arc::new(|uri: &str, cancel: &Cancel| source::open(&fixture(""), uri, cancel)),
        Box::new(out.clone()),
    );
    p.edit(|q| q.insert(songs.iter().map(|s| s.to_string()).collect(), None)).unwrap();
    (p, out)
}

fn wait(what: &str, f: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < until, "waited in vain: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}
const SONG: usize = 22050;
const ALL: usize = usize::MAX;

fn position(p: &Player) -> Option<usize> {
    p.status().song.map(|(at, _)| at)
}

#[test]
fn songs_follow_each_other_without_a_gap_and_playback_stops_at_the_end() {
    let (p, out) = player(&["tone.flac", "tone.wav", "tone.m4a"]);
    out.allow(ALL);
    p.play(None).unwrap();
    wait("the end", || p.status().state == State::Stop);
    let whole = out.get(|h| h.samples.clone());
    assert_eq!(whole.len(), 3 * SONG);
    // 440 Hz for 0.5 s are whole periods: the songs join as one tone.
    for at in [SONG, 2 * SONG] {
        let step = (whole[at] - whole[at - 1]).unsigned_abs();
        let normal = (whole[1] - whole[0]).unsigned_abs();
        assert!(step < normal * 11 / 10, "a jump of {step} at {at}, normal {normal}");
    }
    assert_eq!(out.get(|h| h.drained), 1, "the last sound is not cut off");
    assert_eq!(position(&p), None);
}

#[test]
fn the_device_is_opened_again_only_for_another_format() {
    let (p, out) = player(&["tone.flac", "tone.m4a", "tone.opus"]);
    out.allow(ALL);
    p.play(None).unwrap();
    wait("the end", || p.status().state == State::Stop);
    let rates: Vec<u32> = out.get(|h| h.opened.iter().map(|f| f.rate).collect());
    assert_eq!(rates, [44100, 48000]);
}

#[test]
fn elapsed_time_and_song_are_what_is_heard_not_what_is_decoded() {
    let (p, out) = player(&["tone.flac", "tone.flac"]);
    out.allow(SONG / 2);
    p.play(None).unwrap();
    wait("half", || p.status().elapsed_ms > 150);
    std::thread::sleep(Duration::from_millis(50));
    let s = p.status();
    assert_eq!(s.song.unwrap().0, 0);
    assert!(s.elapsed_ms <= 250, "{}", s.elapsed_ms);
    assert_eq!(s.duration_ms, Some(500));
    out.allow(SONG + SONG / 2);
    wait("the second", || position(&p) == Some(1));
}

#[test]
fn seek_and_next_drop_what_was_decoded_ahead() {
    let (p, out) = player(&["tone.flac", "tone.wav"]);
    out.allow(SONG / 4);
    p.play(None).unwrap();
    wait("a start", || p.status().elapsed_ms > 0);
    p.seek(None, 400).unwrap();
    let before = out.get(|h| h.samples.len());
    p.next().unwrap();
    out.allow(ALL);
    wait("the end", || p.status().state == State::Stop);
    let after = out.get(|h| h.samples.len()) - before;
    // One block may be under way when "next" comes.
    assert!((SONG..=SONG + 4096 + SONG / 4).contains(&after), "{after}");
}

#[test]
fn seeking_moves_the_elapsed_time_at_once() {
    let (p, out) = player(&["tone.flac"]);
    out.allow(0);
    p.play(None).unwrap();
    wait("the first piece to be written", || !out.get(|h| h.opened.is_empty()));
    let discarded = out.get(|h| h.discarded);
    p.seek(None, 300).unwrap();
    assert_eq!(p.status().elapsed_ms, 300);
    out.allow(4096);
    wait("the device to forget the old sound", || out.get(|h| h.discarded) > discarded);
    assert!(p.status().elapsed_ms >= 300, "the old piece moved the time back");
    out.allow(ALL);
    wait("the end", || p.status().state == State::Stop);
    assert!(out.get(|h| h.samples.len()) <= SONG * 2 / 5 + 4096);
}

#[test]
fn a_pause_holds_the_sound_and_goes_on_where_it_was() {
    let (p, out) = player(&["tone.flac"]);
    out.allow(SONG / 2);
    p.play(None).unwrap();
    wait("a start", || p.status().elapsed_ms > 0);
    p.pause(true);
    out.allow(ALL);
    wait("the pause", || out.get(|h| h.paused));
    let n = out.get(|h| h.samples.len());
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(out.get(|h| h.samples.len()), n);
    assert_eq!(p.status().state, State::Pause);
    p.pause(false);
    wait("the end", || p.status().state == State::Stop);
    assert_eq!(out.get(|h| h.samples.len()), SONG);
}

#[test]
fn a_change_of_the_queue_changes_what_was_prepared() {
    let (p, out) = player(&["tone.flac", "tone.opus"]);
    out.allow(SONG / 2);
    p.play(None).unwrap();
    std::thread::sleep(Duration::from_millis(100)); // the second is decoded by now
    p.edit(|q| q.insert(vec!["tone.wav".into()], Some(1))).unwrap();
    p.edit(|q| q.remove(2..3)).unwrap();
    out.allow(ALL);
    wait("the end", || p.status().state == State::Stop);
    assert_eq!(out.get(|h| (h.samples.len(), h.opened.len())), (2 * SONG, 1));
}

#[test]
fn a_song_added_during_the_last_one_is_played() {
    let (p, out) = player(&["tone.flac"]);
    out.allow(SONG / 2);
    p.play(None).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    p.edit(|q| q.insert(vec!["tone.wav".into()], None)).unwrap();
    out.allow(ALL);
    wait("the end", || p.status().state == State::Stop);
    assert_eq!(out.get(|h| h.samples.len()), 2 * SONG);
}

#[test]
fn a_removed_song_stops_and_the_next_one_plays() {
    let (p, out) = player(&["tone.flac", "tone.wav"]);
    out.allow(SONG / 4);
    p.play(None).unwrap();
    wait("a start", || p.status().elapsed_ms > 0);
    p.edit(|q| q.remove(0..1)).unwrap();
    out.allow(ALL);
    wait("the end", || p.status().state == State::Stop);
    assert!(out.get(|h| h.samples.len()) <= SONG + SONG / 4 + 4096);
    let (p, out) = player(&["tone.flac"]);
    out.allow(SONG / 4);
    p.play(None).unwrap();
    p.edit(|q| { q.clear(); Ok(()) }).unwrap();
    wait("silence", || p.status().state == State::Stop);
}

#[test]
fn what_cannot_be_played_is_skipped_with_its_reason() {
    let (p, out) = player(&["missing.flac", "make.sh", "tone.flac"]);
    out.allow(ALL);
    p.play(None).unwrap();
    wait("the end", || p.status().state == State::Stop);
    assert_eq!(out.get(|h| h.samples.len()), SONG);
    assert!(p.status().error.unwrap().contains("make.sh"));
}

/// With repeat on, a queue of nothing playable must not spin for ever.
#[test]
fn a_queue_of_unplayable_songs_stops() {
    let (p, _out) = player(&["missing.flac", "gone.flac"]);
    p.edit(|q| { q.set_modes(Modes { repeat: true, ..Default::default() }); Ok(()) }).unwrap();
    p.play(None).unwrap();
    wait("the stop", || p.status().state == State::Stop);
}

#[test]
fn a_device_that_does_not_open_is_reported() {
    let (p, out) = player(&["tone.flac"]);
    out.0.0.lock().unwrap().fail = true;
    p.play(None).unwrap();
    wait("the error", || p.status().error.is_some_and(|e| e.contains("no such device")));
    assert_ne!(p.status().state, State::Play);
    out.0.0.lock().unwrap().fail = false;
    out.allow(ALL);
    p.play(None).unwrap();
    wait("the end", || p.status().state == State::Stop);
    assert_eq!(out.get(|h| h.samples.len()), SONG);
}

#[test]
fn modes_apply_to_what_was_prepared_and_consume_removes() {
    let (p, out) = player(&["tone.flac", "tone.wav", "tone.flac"]);
    out.allow(SONG / 2);
    p.play(None).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    p.edit(|q| { q.set_modes(Modes { single: Mode::On, consume: Mode::On, ..Default::default() }); Ok(()) }).unwrap();
    out.allow(ALL);
    wait("the end", || p.status().state == State::Stop);
    assert_eq!(out.get(|h| h.samples.len()), SONG);
    assert_eq!(p.queue(|q| q.items().len()), 2);
}

#[test]
fn previous_stop_and_play_by_id() {
    let (p, out) = player(&["tone.flac", "tone.wav"]);
    out.allow(0);
    let second = p.queue(|q| q.items()[1].id);
    p.play(Some(second)).unwrap();
    assert_eq!(position(&p), Some(1));
    p.previous().unwrap();
    assert_eq!(position(&p), Some(0));
    p.stop();
    assert_eq!((p.status().state, p.status().elapsed_ms), (State::Stop, 0));
    assert_eq!(position(&p), Some(0), "stop remembers the song");
    assert!(p.play(Some(999)).is_err());
}

#[test]
fn a_restart_goes_on_where_it_was() {
    let (p, out) = player(&["tone.flac", "tone.wav", "tone.m4a"]);
    out.allow(0);
    let second = p.queue(|q| q.items()[1].id);
    p.edit(|q| { q.set_modes(Modes { repeat: true, single: Mode::Oneshot, ..Default::default() }); Ok(()) }).unwrap();
    p.seek(Some(second), 300).unwrap();
    p.pause(true);
    let text = serde_json::to_string(&p.save()).unwrap();

    let (p, out) = player(&[]);
    p.restore(serde_json::from_str(&text).unwrap());
    let s = p.status();
    assert_eq!((s.state, s.song.unwrap().0, s.elapsed_ms, s.queue_length), (State::Pause, 1, 300, 3));
    assert_eq!((s.modes.repeat, s.modes.single), (true, Mode::Oneshot));
    out.allow(ALL);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(out.get(|h| h.samples.len()), 0, "paused stays paused");
    p.edit(|q| { q.set_modes(Modes::default()); Ok(()) }).unwrap();
    p.pause(false);
    wait("the end", || p.status().state == State::Stop);
    assert_eq!(out.get(|h| h.samples.len()), SONG * 2 / 5 + SONG);
}

#[test]
fn a_stopped_queue_stays_stopped_after_a_restart() {
    let (p, _out) = player(&["tone.flac", "tone.wav"]);
    let saved = p.save();
    let (p, _out) = player(&[]);
    p.restore(saved);
    assert_eq!((p.status().state, p.status().queue_length), (State::Stop, 2));
}

/// Whatever clients do in whatever order, the player neither hangs nor
/// loses its way.
#[test]
fn a_storm_of_commands_leaves_a_working_player() {
    use rand::{rngs::StdRng, RngExt, SeedableRng};
    for seed in 0..8 {
        let mut rng = StdRng::seed_from_u64(seed);
        let (p, out) = player(&["tone.flac", "tone.opus", "missing.flac", "tone.wav", "tone.m4a"]);
        out.allow(ALL);
        for _ in 0..400 {
            let len = p.queue(|q| q.items().len());
            let at = rng.random_range(0..len + 1);
            let id = p.queue(|q| q.items().get(at).map(|i| i.id));
            match rng.random_range(0..14) {
                0 | 1 => drop(p.play(id)),
                2 => p.stop(),
                3 => p.pause(rng.random_bool(0.5)),
                4 => drop(p.next()),
                5 => drop(p.previous()),
                6 | 7 => drop(p.seek(id, rng.random_range(0..700))),
                8 | 9 => drop(p.edit(|q| q.insert(vec!["tone.wav".into()], Some(at)))),
                10 => drop(p.edit(|q| q.remove(at..at + 1))),
                11 => drop(p.edit(|q| q.move_to(at..at + 1, 0))),
                12 => {
                    let one = |n| [Mode::Off, Mode::On, Mode::Oneshot][n];
                    let modes = Modes { repeat: rng.random_bool(0.5), random: rng.random_bool(0.5),
                        single: one(rng.random_range(0..3)), consume: one(rng.random_range(0..3)) };
                    p.edit(|q| { q.set_modes(modes); Ok(()) }).unwrap();
                }
                _ => std::thread::sleep(Duration::from_micros(rng.random_range(0..3000))),
            }
            let s = p.status();
            assert!(s.state == State::Stop || s.song.is_some(), "seed {seed}: playing nothing");
        }
        p.edit(|q| {
            q.clear();
            q.set_modes(Modes::default());
            q.insert(vec!["tone.wav".into(), "tone.flac".into()], None)
        }).unwrap();
        let before = out.get(|h| h.samples.len());
        p.play(None).unwrap();
        wait(&format!("the end with seed {seed}"), || p.status().state == State::Stop);
        let heard = out.get(|h| h.samples.len()) - before;
        assert!((2 * SONG..=2 * SONG + 4096).contains(&heard), "seed {seed}: {heard}");
    }
}

#[test]
fn a_pause_does_not_move_the_time() {
    let (p, _) = player(&[]);
    let songs = p.save();
    let p = Player::new(Arc::new(|uri: &str, cancel: &Cancel| source::open(&fixture(""), uri, cancel)), Box::new(ampd::output::Null::default()));
    p.restore(ampd::player::Saved { songs: vec!["tone.flac".into()], ..songs });
    p.play(None).unwrap();
    wait("some sound", || p.status().elapsed_ms > 100);
    let before = p.status().elapsed_ms;
    p.pause(true);
    let after = p.status().elapsed_ms;
    assert!((before..before + 40).contains(&after), "{before} {after}");
    // The piece under way is still heard. Then the time stands still.
    std::thread::sleep(Duration::from_millis(150));
    let settled = p.status().elapsed_ms;
    assert!((after..after + 100).contains(&settled), "{after} {settled}");
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(p.status().elapsed_ms, settled);
}

/// A station in AAC, two seconds of it at once, then as slow as it plays,
/// with another title after the first second.
fn station() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || for stream in listener.incoming().flatten() {
        std::thread::spawn(move || {
            let mut s = stream;
            let _ = s.read(&mut [0; 1000]);
            let _ = s.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: audio/aac\r\nicy-name: Test FM\r\nicy-metaint: 4607\r\n\r\n");
            let sound = std::fs::read(fixture("tone.aac")).unwrap();
            assert_eq!(sound.len(), 4607);
            for i in 0..100 {
                let mut text = format!("StreamTitle='Song {}';", i / 2).into_bytes();
                text.resize(32, 0);
                if s.write_all(&[&sound[..], &[2], &text].concat()).is_err() { return; }
                if i > 3 { std::thread::sleep(Duration::from_millis(500)); }
            }
        });
    });
    url
}

#[test]
fn a_station_plays_with_its_name_and_changing_title() {
    let (p, out) = player(&[&station(), "tone.flac"]);
    out.allow(0);
    p.play(None).unwrap();
    out.allow(ALL);
    wait("the title", || p.status().stream.is_some_and(|t| t.title.is_some()));
    let s = p.status();
    assert_eq!(s.stream.unwrap().name.as_deref(), Some("Test FM"));
    assert_eq!(s.duration_ms, None);
    assert_eq!(p.seek(None, 1000), Err(ampd::queue::Error::NotSeekable));
    assert_eq!(p.status().state, State::Play);
    wait("another title", || p.status().stream.is_some_and(|t| t.title.as_deref() == Some("Song 2")));
    p.next().unwrap();
    wait("the file", || p.status().state == State::Stop);
    assert!(p.status().stream.is_none());
}

/// The next song must not wait until a dead server is given up.
#[test]
fn a_dead_station_can_be_left_at_once() {
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (p, out) = player(&[&format!("http://{}/", silent.local_addr().unwrap()), "tone.flac"]);
    out.allow(ALL);
    p.play(None).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    p.next().unwrap();
    wait("the file to have played", || p.status().state == State::Stop);
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
    assert_eq!(out.get(|h| h.samples.len()), SONG);
}

/// Samples come out unchanged unless a gain is asked for and there is one.
#[test]
fn replay_gain_makes_songs_equally_loud() {
    use ampd::replay_gain::{Mode, Settings};
    use lofty::tag::ItemKey;
    let m = common::Music::new();
    m.song("a.flac", &[(ItemKey::ReplayGainTrackGain, "-6.02 dB"), (ItemKey::ReplayGainAlbumGain, "+12.04 dB"), (ItemKey::ReplayGainAlbumPeak, "0.5")]);
    let loudness = |mode| {
        let (dir, out) = (m.dir(), Recorder::default());
        let p = Player::new(Arc::new(move |uri: &str, c: &Cancel| source::open(&dir, uri, c)), Box::new(out.clone()));
        p.set_replay_gain(Settings { mode, ..Default::default() });
        p.edit(|q| q.insert(vec!["a.flac".into()], None)).unwrap();
        out.allow(ALL);
        p.play(None).unwrap();
        wait("the end", || p.status().state == State::Stop);
        out.get(|h| h.samples.iter().map(|s| f64::from(*s).abs()).fold(0.0, f64::max))
    };
    let plain = loudness(Mode::Off);
    assert!((loudness(Mode::Track) / plain - 0.5).abs() < 0.001);
    assert!((loudness(Mode::Album) / plain - 2.0).abs() < 0.001, "no more than the peak allows");
}

/// Whatever a damaged file does to a decoder, the next song plays.
#[test]
fn a_decoder_that_fails_badly_costs_one_song() {
    let (p, out) = player(&["damaged-frag.mp4", "tone.flac"]);
    out.allow(ALL);
    p.play(None).unwrap();
    wait("the good song", || out.get(|h| h.samples.len()) >= SONG && p.status().state == State::Stop);
    let out = Recorder::default();
    let p = Player::new(Arc::new(|uri: &str, c: &Cancel| {
        assert!(uri != "boom", "as a bug in a decoder does");
        source::open(&fixture(""), uri, c)
    }), Box::new(out.clone()));
    p.edit(|q| q.insert(vec!["boom".into(), "tone.flac".into()], None)).unwrap();
    out.allow(ALL);
    p.play(None).unwrap();
    wait("the good song", || out.get(|h| h.samples.len()) == SONG);
}

#[test]
fn seeking_in_another_song_leaves_the_station() {
    let (p, out) = player(&[&station(), "tone.flac"]);
    out.allow(ALL);
    p.play(None).unwrap();
    wait("the station", || p.status().stream.is_some());
    let id = p.queue(|q| q.items()[1].id);
    p.seek(Some(id), 100).unwrap();
    assert_eq!((position(&p), p.status().stream.is_none(), p.status().duration_ms), (Some(1), true, None));
    wait("the end", || p.status().state == State::Stop);
}

/// Less sound than a station gathers before it starts, and then the end.
#[test]
fn a_short_stream_after_a_song_does_not_hang() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || for mut s in listener.incoming().flatten() {
        use std::io::{Read, Write};
        let _ = s.read(&mut [0; 1000]);
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/aac\r\n\r\n");
        let _ = s.write_all(&std::fs::read(fixture("tone.aac")).unwrap());
        std::thread::sleep(Duration::from_millis(700));
    });
    let (p, out) = player(&["tone.flac", &url, "tone.wav"]);
    out.allow(ALL);
    p.play(None).unwrap();
    // Asking for the status would wake nobody, but neither does it help.
    wait("the last song", || p.status().state == State::Stop);
    assert!(out.get(|h| h.samples.len()) >= 3 * SONG - 4096);
}

#[test]
fn a_song_added_while_the_last_one_fades_out_plays() {
    let (p, out) = player(&["tone.flac"]);
    out.0.0.lock().unwrap().slow_drain = true;
    out.allow(ALL);
    p.play(None).unwrap();
    wait("the end of the song", || out.get(|h| h.draining));
    p.edit(|q| q.insert(vec!["tone.wav".into()], None)).unwrap();
    wait("both", || out.get(|h| h.samples.len()) == 2 * SONG);
    wait("the end", || p.status().state == State::Stop);
}

#[test]
fn the_length_of_one_song_is_not_shown_for_another() {
    let (p, out) = player(&["tone.flac", "tone.wav"]);
    out.allow(4096 * 2);
    p.play(None).unwrap();
    wait("the length", || p.status().duration_ms == Some(500));
    let (first, second) = p.queue(|q| (q.items()[0].id, q.items()[1].id));
    // Stands still before the first sound, so what is shown is a guess.
    out.0.0.lock().unwrap().allowed = 0;
    p.seek(Some(first), 100).unwrap();
    assert_eq!(p.status().duration_ms, Some(500));
    p.seek(Some(second), 100).unwrap();
    assert_eq!(p.status().duration_ms, None);
    out.allow(ALL);
}

/// A file on a server that answers up to some place, and the rest when told.
/// Its end, where tags can be, is there at once.
struct Slow {
    data: std::io::Cursor<Vec<u8>>,
    until: u64,
    go: Arc<(Mutex<bool>, Condvar)>,
}

impl std::io::Read for Slow {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let at = self.data.position();
        let mut go = self.go.0.lock().unwrap();
        let tags = self.data.get_ref().len() as u64 - 4096;
        while (self.until..tags).contains(&at) && !*go {
            go = self.go.1.wait(go).unwrap();
        }
        let most = if *go || at >= tags { buf.len() } else { buf.len().min((self.until - at) as usize) };
        self.data.read(&mut buf[..most])
    }
}

impl std::io::Seek for Slow {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.data.seek(to)
    }
}

impl symphonia::core::io::MediaSource for Slow {
    fn is_seekable(&self) -> bool { true }
    fn byte_len(&self) -> Option<u64> { Some(self.data.get_ref().len() as u64) }
}

/// Two seconds, of which `ready_ms` after `from_ms` can be read at once.
fn slow_song(from_ms: u64, ready_ms: u64) -> (Player, Recorder, Arc<(Mutex<bool>, Condvar)>) {
    const BYTES: u64 = 88_200;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + 2 * BYTES as u32).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(44_100u32.to_le_bytes());
    wav.extend((BYTES as u32).to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend((2 * BYTES as u32).to_le_bytes());
    wav.resize(44 + 2 * BYTES as usize, 1);
    let go = Arc::new((Mutex::new(false), Condvar::new()));
    let (out, gate) = (Recorder::default(), go.clone());
    out.allow(ALL);
    let p = Player::new(
        Arc::new(move |_: &str, _: &Cancel| {
            let data = std::io::Cursor::new(wav.clone());
            let slow = Slow { data, until: 44 + (from_ms + ready_ms) * BYTES / 1000, go: gate.clone() };
            Ok(source::Song {
                decoder: ampd::decode::Decoder::open(Box::new(slow), Some("wav"))?,
                gains: Default::default(),
                stream: None,
            })
        }),
        Box::new(out.clone()),
    );
    p.edit(|q| q.insert(vec!["slow.wav".into()], None)).unwrap();
    (p, out, go)
}

/// Otherwise the device runs dry if the server takes a moment for the rest.
#[test]
fn a_song_starts_with_some_sound_in_reserve() {
    for from_ms in [0, 1000] {
        let (p, out, go) = slow_song(from_ms, 300);
        let id = p.queue(|q| q.items()[0].id);
        p.seek(Some(id), from_ms).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(out.get(|h| h.samples.len()), 0, "from {from_ms} ms");
        *go.0.lock().unwrap() = true;
        go.1.notify_all();
        wait("the sound", || out.get(|h| h.samples.len()) > SONG / 2);
    }
}

#[test]
fn a_song_does_not_wait_for_more_than_it_needs_to_start() {
    let (p, out, go) = slow_song(0, 1000);
    p.play(None).unwrap();
    wait("the sound", || out.get(|h| h.samples.len()) > SONG / 2);
    *go.0.lock().unwrap() = true;
    go.1.notify_all();
}
