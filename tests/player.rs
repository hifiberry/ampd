mod common;
use ampd::decode::{Decoder, Format};
use ampd::output::{self, Output};
use ampd::player::{Player, State};
use ampd::queue::{Mode, Modes};
use common::fixture;
use std::fs::File;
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
    fn discard(&mut self) {}
    fn drain(&mut self) { self.0.0.lock().unwrap().drained += 1; }
    fn close(&mut self) {}
}

fn player(songs: &[&str]) -> (Player, Recorder) {
    let out = Recorder::default();
    let p = Player::new(
        Arc::new(|uri: &str| Decoder::open(Box::new(File::open(fixture(uri)).map_err(|e| ampd::decode::Error::Read(e.into()))?), uri.rsplit_once('.').map(|(_, e)| e))),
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
    p.seek(None, 300).unwrap();
    assert_eq!(p.status().elapsed_ms, 300);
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
