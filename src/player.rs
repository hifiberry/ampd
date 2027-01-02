//! Plays the queue.
//!
//! One thread decodes ahead, one feeds the device. What both decide on is
//! behind one lock, which nobody holds while reading, decoding or writing.
//!
//! Every time a song is started it gets a number, its *play*. Decoded sound
//! carries it, so the same song twice in a row stays two songs.

use crate::decode::{self, Format};
use crate::output::Output;
use crate::queue::{self, Modes, Queue};
use crate::replay_gain::{self, Gains, Settings};
use crate::source::{Cancel, Song, Tags};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// Opens what a queue entry names.
pub type Opener = Arc<dyn Fn(&str, &Cancel) -> decode::Result<Song> + Send + Sync>;

/// Sound decoded ahead.
const AHEAD_MS: u64 = 3000;
/// The same for a station, whose line can be bad for a moment.
const STREAM_AHEAD_MS: u64 = 10_000;
/// A station starts, and starts again after it ran dry, with this much.
const STREAM_START_MS: u64 = 1500;
/// A song starts, and goes on after a seek, with this much: a file server can
/// take a moment for the next part.
const SONG_START_MS: u64 = 500;
/// Enough, whatever the format: 40 MB.
const AHEAD_SAMPLES: usize = 10_000_000;
/// Commands take effect between two pieces, so they are kept short.
const PIECE_FRAMES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Stop,
    Play,
    Pause,
}

/// What changed, for clients that wait for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Player,
    Queue,
    Options,
}

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub state: State,
    /// Position and id.
    pub song: Option<(usize, u32)>,
    pub next: Option<(usize, u32)>,
    pub elapsed_ms: u64,
    pub duration_ms: Option<u64>,
    pub format: Option<Format>,
    pub error: Option<String>,
    /// What the station that plays says about itself.
    pub stream: Option<Tags>,
    pub modes: Modes,
    pub queue_version: u32,
    pub queue_length: usize,
}

/// What a restart needs to go on.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub songs: Vec<String>,
    /// A position.
    pub current: Option<usize>,
    pub elapsed_ms: u64,
    pub state: State,
    pub modes: Modes,
    /// None leaves it as configured.
    pub replay_gain: Option<replay_gain::Mode>,
}

enum Piece {
    Sound { play: u64, id: u32, format: Format, samples: Vec<i32>, end_ms: u64, duration_ms: Option<u64>, tags: Option<Arc<Tags>>, gains: Gains },
    /// A song that could not be opened takes its turn, and is over.
    Failed { play: u64, id: u32 },
    End,
}

#[derive(Clone)]
struct Target {
    play: u64,
    id: u32,
    uri: String,
    from_ms: u64,
}

/// What was prepared to follow the song that is heard.
#[derive(Clone, Copy, PartialEq)]
enum Ahead {
    Undecided,
    Song(u32),
    End,
}

/// The song at the device.
#[derive(Default)]
struct Heard {
    play: u64,
    /// Where the sound the device has got ends.
    written_ms: u64,
    /// What was heard, and when that was so.
    base_ms: u64,
    since: Option<Instant>,
    duration_ms: Option<u64>,
    format: Option<Format>,
    tags: Option<Arc<Tags>>,
}

struct Inner {
    queue: Queue,
    state: State,
    error: Option<String>,
    pieces: VecDeque<Piece>,
    heard: Heard,
    ahead: Ahead,
    last_play: u64,
    /// The decoder's job. It looks here again when `job` changes.
    target: Option<Target>,
    job: u64,
    /// The play that was decoded to its end, if what follows is still open.
    decoded: Option<u64>,
    /// Whoever loads the target's sound stops when this is cancelled.
    cancel: Cancel,
    /// The play that gathers sound to start with, and how much, in ms.
    gathering: Option<(u64, u64)>,
    /// Changes when what was written before no longer counts.
    epoch: u64,
    discard: bool,
    /// Songs in a row that gave no sound.
    failures: usize,
    closing: bool,
    replay_gain: Settings,
    played_us: u64,
}

struct Shared {
    inner: Mutex<Inner>,
    wake: Condvar,
    changes: broadcast::Sender<Change>,
}

pub struct Player {
    shared: Arc<Shared>,
}

fn micros(samples: usize, format: Format) -> u64 {
    samples as u64 * 1_000_000 / (u64::from(format.rate) * u64::from(format.channels)).max(1)
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn wait<'a>(&self, guard: MutexGuard<'a, Inner>) -> MutexGuard<'a, Inner> {
        self.wake.wait(guard).unwrap_or_else(|e| e.into_inner())
    }
    fn tell(&self, change: Change) {
        let _ = self.changes.send(change);
    }
}

impl Inner {
    fn current_id(&self) -> Option<u32> {
        self.queue.current().map(|(_, i)| i.id)
    }

    /// Give the decoder a song. Returns its play.
    fn aim(&mut self, id: u32, from_ms: u64) -> u64 {
        self.last_play += 1;
        self.leave();
        self.decoded = None;
        self.target = self.queue.get(id).map(|i| Target { play: self.last_play, id, uri: i.uri.clone(), from_ms });
        self.last_play
    }

    /// Whatever is being loaded is no longer wanted.
    fn leave(&mut self) {
        self.job += 1;
        self.gathering = None;
        std::mem::take(&mut self.cancel).cancel();
    }

    /// There is not enough sound yet to start with.
    fn gathers(&mut self) -> bool {
        let Some((play, enough_ms)) = self.gathering else { return false };
        let done = self.decoded == Some(play) || self.buffered_ms() >= enough_ms || self.buffered_samples() >= AHEAD_SAMPLES
            // What plays before it goes on.
            || matches!(self.pieces.front(), Some(Piece::Sound { play: p, .. } | Piece::Failed { play: p, .. }) if *p != play);
        if done && self.pieces.front().is_some_and(|p| matches!(p, Piece::Sound { play: p, .. } if *p == play)) {
            self.gathering = None;
        }
        !done
    }

    /// Play a song at once, dropping everything prepared.
    fn start(&mut self, id: u32, from_ms: u64) {
        let play = self.aim(id, from_ms);
        self.silence();
        self.failures = 0;
        self.error = None;
        self.heard = Heard { play, written_ms: from_ms, base_ms: from_ms, ..Default::default() };
    }

    fn silence(&mut self) {
        self.pieces.clear();
        self.ahead = Ahead::Undecided;
        self.epoch += 1;
        self.discard = true;
    }

    fn stop(&mut self) {
        self.silence();
        self.state = State::Stop;
        self.target = None;
        self.decoded = None;
        self.leave();
        self.heard = Heard::default();
    }

    /// Decide what follows the song that is heard.
    fn decide(&mut self) {
        let next = self.queue.upcoming().filter(|_| self.failures <= self.queue.items().len());
        match next {
            Some(id) => {
                self.aim(id, 0);
                self.ahead = Ahead::Song(id);
            }
            None => {
                self.leave();
                self.target = None;
                self.decoded = None;
                self.pieces.push_back(Piece::End);
                self.ahead = Ahead::End;
            }
        }
    }

    /// The queue was edited: is what plays and what was prepared still right?
    fn check(&mut self, before: Option<u32>) {
        if self.state == State::Stop {
            return;
        }
        let current = self.current_id();
        if current != before {
            match current {
                Some(id) => self.start(id, 0),
                None => self.stop(),
            }
            return;
        }
        let prepared = match self.ahead {
            Ahead::Undecided => return,
            Ahead::Song(id) => Some(id),
            Ahead::End => None,
        };
        if self.queue.upcoming() != prepared {
            let heard = self.heard.play;
            self.pieces.retain(|p| matches!(p, Piece::Sound { play, .. } | Piece::Failed { play, .. } if *play == heard));
            self.decide();
        }
    }

    fn buffered_ms(&self) -> u64 {
        self.pieces.iter().map(|p| match p {
            // Some streams come in pieces much shorter than a millisecond.
            Piece::Sound { format, samples, .. } => micros(samples.len(), *format),
            _ => 0,
        }).sum::<u64>() / 1000
    }

    fn buffered_samples(&self) -> usize {
        self.pieces.iter().map(|p| if let Piece::Sound { samples, .. } = p { samples.len() } else { 0 }).sum()
    }

    fn elapsed_ms(&self) -> u64 {
        let passed = match (self.state, self.heard.since) {
            (State::Play, Some(since)) => since.elapsed().as_millis() as u64,
            _ => 0,
        };
        (self.heard.base_ms + passed).min(self.heard.written_ms)
    }

    /// A piece of another play than the one heard is about to be played.
    fn turn_to(&mut self, play: u64, id: u32) -> bool {
        let options = self.queue.advance(Some(id));
        self.heard = Heard { play, ..Default::default() };
        self.ahead = Ahead::Undecided;
        options
    }
}

impl Player {
    pub fn new(open: Opener, output: Box<dyn Output>) -> Player {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                queue: Queue::default(),
                state: State::Stop,
                error: None,
                pieces: VecDeque::new(),
                heard: Heard::default(),
                ahead: Ahead::Undecided,
                last_play: 0,
                target: None,
                job: 0,
                decoded: None,
                cancel: Cancel::default(),
                gathering: None,
                epoch: 0,
                discard: false,
                failures: 0,
                closing: false,
                replay_gain: Settings::default(),
                played_us: 0,
            }),
            wake: Condvar::new(),
            changes: broadcast::channel(256).0,
        });
        let (decoding, playing) = (shared.clone(), shared.clone());
        std::thread::Builder::new().name("decode".into()).spawn(move || decode_ahead(&decoding, &open)).expect("a thread");
        std::thread::Builder::new().name("output".into()).spawn(move || feed(&playing, output)).expect("a thread");
        Player { shared }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.shared.changes.subscribe()
    }

    /// Change something under the lock, then wake the threads and the clients.
    fn act<T>(&self, f: impl FnOnce(&mut Inner) -> T) -> T {
        let mut inner = self.shared.lock();
        let before = (inner.queue.version(), inner.queue.modes(), inner.epoch, inner.state, inner.current_id());
        let result = f(&mut inner);
        let after = (inner.queue.version(), inner.queue.modes(), inner.epoch, inner.state, inner.current_id());
        drop(inner);
        self.shared.wake.notify_all();
        if before.0 != after.0 {
            self.shared.tell(Change::Queue);
        }
        if before.1 != after.1 {
            self.shared.tell(Change::Options);
        }
        if (before.2, before.3, before.4) != (after.2, after.3, after.4) {
            self.shared.tell(Change::Player);
        }
        result
    }

    /// Look at the queue. Everything waits meanwhile, so be quick.
    pub fn queue<T>(&self, f: impl FnOnce(&Queue) -> T) -> T {
        f(&self.shared.lock().queue)
    }

    /// Change the queue or its modes.
    pub fn edit<T>(&self, f: impl FnOnce(&mut Queue) -> queue::Result<T>) -> queue::Result<T> {
        self.act(|inner| {
            let before = inner.current_id();
            let result = f(&mut inner.queue);
            inner.check(before);
            result
        })
    }

    /// Play this song, or go on, or start with the current or first one.
    pub fn play(&self, id: Option<u32>) -> queue::Result<()> {
        self.act(|inner| {
            if let Some(id) = id {
                inner.queue.select(id)?;
                inner.start(id, 0);
            } else if inner.state == State::Stop {
                let Some(id) = inner.current_id().or_else(|| inner.queue.first()) else { return Ok(()) };
                if inner.current_id().is_none() {
                    inner.queue.advance(Some(id));
                }
                inner.start(id, 0);
            }
            inner.state = State::Play;
            Ok(())
        })
    }

    pub fn pause(&self, pause: bool) {
        self.act(|inner| {
            let elapsed = inner.elapsed_ms();
            match (inner.state, pause) {
                (State::Play, true) => inner.state = State::Pause,
                (State::Pause, false) => inner.state = State::Play,
                _ => return,
            }
            // The clock stands still, or starts from here again.
            inner.heard.base_ms = elapsed;
            inner.heard.since = Some(Instant::now());
        });
    }

    pub fn stop(&self) {
        self.act(|inner| {
            if inner.state != State::Stop {
                inner.stop();
            }
        });
    }

    fn skip(&self, to: fn(&mut Queue) -> Option<u32>) -> queue::Result<()> {
        self.act(|inner| {
            if inner.state == State::Stop {
                return Ok(());
            }
            let next = to(&mut inner.queue);
            inner.queue.advance(next);
            match next {
                Some(id) => {
                    inner.start(id, 0);
                    inner.state = State::Play;
                }
                None => inner.stop(),
            }
            Ok(())
        })
    }

    pub fn next(&self) -> queue::Result<()> {
        self.skip(Queue::following)
    }

    pub fn previous(&self) -> queue::Result<()> {
        self.skip(|q| q.previous())
    }

    /// Go to a time in this song, or in the current one.
    pub fn seek(&self, id: Option<u32>, to_ms: u64) -> queue::Result<()> {
        self.act(|inner| {
            let id = id.or(inner.current_id()).ok_or(queue::Error::NoSuchId)?;
            let same = inner.current_id() == Some(id);
            if same && inner.heard.tags.is_some() {
                return Err(queue::Error::NotSeekable);
            }
            if !same {
                inner.queue.select(id)?;
            }
            let duration = inner.heard.duration_ms.filter(|_| same);
            inner.start(id, to_ms);
            inner.heard.duration_ms = duration;
            if inner.state == State::Stop {
                inner.state = State::Play;
            }
            Ok(())
        })
    }

    /// Takes effect with the next piece of sound.
    pub fn set_replay_gain(&self, settings: Settings) {
        self.shared.lock().replay_gain = settings;
        self.shared.tell(Change::Options);
    }

    pub fn replay_gain(&self) -> Settings {
        self.shared.lock().replay_gain
    }

    /// How long sound was played since the start.
    pub fn played_ms(&self) -> u64 {
        self.shared.lock().played_us / 1000
    }

    pub fn clear_error(&self) {
        self.act(|inner| inner.error = None);
    }

    pub fn save(&self) -> Saved {
        let inner = self.shared.lock();
        Saved {
            songs: inner.queue.items().iter().map(|i| i.uri.clone()).collect(),
            current: inner.queue.current().map(|(at, _)| at),
            elapsed_ms: inner.elapsed_ms(),
            state: inner.state,
            modes: inner.queue.modes(),
            replay_gain: Some(inner.replay_gain.mode),
        }
    }

    /// Replaces the queue.
    pub fn restore(&self, saved: Saved) {
        self.act(|inner| {
            inner.stop();
            inner.replay_gain.mode = saved.replay_gain.unwrap_or(inner.replay_gain.mode);
            inner.queue.restore(saved.songs, saved.current, saved.modes);
            if let Some(id) = inner.current_id().filter(|_| saved.state != State::Stop) {
                inner.start(id, saved.elapsed_ms);
                inner.state = saved.state;
            }
        });
    }

    pub fn status(&self) -> Status {
        let mut inner = self.shared.lock();
        let at = |inner: &Inner, id: Option<u32>| id.and_then(|id| Some((inner.queue.position(id).ok()?, id)));
        let next = inner.queue.upcoming();
        Status {
            state: inner.state,
            song: at(&inner, inner.current_id()),
            next: at(&inner, next),
            elapsed_ms: inner.elapsed_ms(),
            duration_ms: inner.heard.duration_ms,
            format: inner.heard.format,
            error: inner.error.clone(),
            stream: inner.heard.tags.as_deref().cloned(),
            modes: inner.queue.modes(),
            queue_version: inner.queue.version(),
            queue_length: inner.queue.items().len(),
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.lock().closing = true;
        self.shared.wake.notify_all();
    }
}

/// The song being decoded.
struct Source {
    target: Target,
    song: Song,
    tags: Option<Arc<Tags>>,
    /// Frames since `target.from_ms`.
    frames: u64,
}

/// Decoders take apart what others wrote, and some of it is damaged in ways
/// their authors did not think of. That must cost one song, not the player.
fn guarded<T>(f: impl FnOnce() -> decode::Result<T>) -> decode::Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(decode::Error::Read("the decoder failed".into())))
}

enum Job {
    Open(Target, Cancel),
    Decode,
}

fn decode_ahead(shared: &Shared, open: &Opener) {
    let mut job = 0;
    let mut source: Option<Source> = None;
    loop {
        let todo = {
            let mut inner = shared.lock();
            loop {
                if inner.closing {
                    return;
                }
                if inner.job != job {
                    job = inner.job;
                    source = None;
                    if let Some(target) = inner.target.clone() {
                        break Job::Open(target, inner.cancel.clone());
                    }
                }
                if inner.decoded == Some(inner.heard.play) && inner.state != State::Stop {
                    inner.decide();
                    shared.wake.notify_all();
                    continue;
                }
                let ahead = match &source {
                    Some(s) if s.song.stream.is_some() => STREAM_AHEAD_MS,
                    Some(_) => AHEAD_MS,
                    None => 0,
                };
                if inner.buffered_ms() < ahead && inner.buffered_samples() < AHEAD_SAMPLES {
                    break Job::Decode;
                }
                inner = shared.wait(inner);
            }
        };

        let failed = match todo {
            Job::Open(mut target, cancel) => {
                let opened = guarded(|| {
                    let mut song = open(&target.uri, &cancel)?;
                    // A station plays what it plays now.
                    if song.stream.is_some() {
                        target.from_ms = 0;
                    } else if target.from_ms > 0 {
                        song.decoder.seek(target.from_ms)?;
                    }
                    Ok(song)
                });
                match opened {
                    Ok(song) => {
                        let mut inner = shared.lock();
                        if inner.job == job {
                            if song.stream.is_some() {
                                inner.gathering = Some((target.play, STREAM_START_MS));
                            } else if inner.heard.play == target.play {
                                // Not if it follows another song: that one still plays.
                                inner.gathering = Some((target.play, SONG_START_MS));
                            }
                        }
                        source = Some(Source { target, song, frames: 0, tags: None });
                        continue;
                    }
                    Err(e) => Some((target, e, true)),
                }
            }
            Job::Decode => {
                let Some(s) = &mut source else { continue };
                match guarded(|| s.song.decoder.next()) {
                    Ok(Some(block)) => {
                        let pieces = cut(s, block);
                        let mut inner = shared.lock();
                        if inner.job == job {
                            inner.failures = 0;
                            inner.pieces.extend(pieces);
                            shared.wake.notify_all();
                        }
                        continue;
                    }
                    Ok(None) => {
                        let play = s.target.play;
                        source = None;
                        let mut inner = shared.lock();
                        if inner.job == job {
                            inner.decoded = Some(play);
                            // Nothing more to wait for, if it gathers.
                            shared.wake.notify_all();
                        }
                        continue;
                    }
                    Err(e) => source.take().map(|s| (s.target, e, false)),
                }
            }
        };

        if let Some((target, e, unopened)) = failed {
            log::error!("{}: {e}", target.uri);
            let mut inner = shared.lock();
            if inner.job == job {
                inner.error = Some(format!("Failed to play {}: {e}", target.uri));
                inner.decoded = Some(target.play);
                if unopened {
                    inner.failures += 1;
                    inner.pieces.push_back(Piece::Failed { play: target.play, id: target.id });
                }
                drop(inner);
                shared.wake.notify_all();
                shared.tell(Change::Player);
            }
        }
    }
}

fn cut(s: &mut Source, block: decode::Block) -> Vec<Piece> {
    let format = block.format;
    let width = format.channels.max(1) as usize;
    if let Some(stream) = &s.song.stream {
        let now = stream.tags.lock().unwrap_or_else(|e| e.into_inner());
        if s.tags.as_deref() != Some(&*now) {
            s.tags = Some(Arc::new(now.clone()));
        }
    }
    let tags = s.tags.clone();
    let piece = |samples: Vec<i32>| {
        s.frames += (samples.len() / width) as u64;
        Piece::Sound {
            play: s.target.play,
            id: s.target.id,
            format,
            end_ms: s.target.from_ms + s.frames * 1000 / u64::from(format.rate.max(1)),
            duration_ms: if tags.is_some() { None } else { s.song.decoder.duration_ms() },
            tags: tags.clone(),
            gains: s.song.gains,
            samples,
        }
    };
    if block.samples.len() <= PIECE_FRAMES * width {
        vec![block.samples].into_iter().map(piece).collect()
    } else {
        block.samples.chunks(PIECE_FRAMES * width).map(<[i32]>::to_vec).map(piece).collect()
    }
}

fn feed(shared: &Shared, mut output: Box<dyn Output>) {
    enum Todo {
        Discard,
        Close,
        Pause(bool),
        /// With what to multiply its samples.
        Play(Piece, Option<f64>),
    }
    let mut opened: Option<Format> = None;
    let mut paused = false;
    loop {
        let (todo, epoch, turned) = {
            let mut inner = shared.lock();
            loop {
                if inner.closing {
                    output.close();
                    return;
                }
                let epoch = inner.epoch;
                if std::mem::take(&mut inner.discard) {
                    break (Todo::Discard, epoch, None);
                }
                if inner.state == State::Stop && opened.is_some() {
                    break (Todo::Close, epoch, None);
                }
                let pause = inner.state == State::Pause;
                if opened.is_some() && pause != paused {
                    break (Todo::Pause(pause), epoch, None);
                }
                if inner.state == State::Play && !inner.gathers()
                    && let Some(piece) = inner.pieces.pop_front() {
                        let turned = match &piece {
                            Piece::Sound { play, id, .. } | Piece::Failed { play, id } if *play != inner.heard.play => {
                                let version = inner.queue.version();
                                let options = inner.turn_to(*play, *id);
                                Some((version != inner.queue.version(), options))
                            }
                            _ => None,
                        };
                        // There is room now, or something to decide.
                        shared.wake.notify_all();
                        let factor = match &piece {
                            Piece::Sound { gains, .. } => gains.factor(&inner.replay_gain, inner.queue.modes().random),
                            _ => None,
                        };
                        break (Todo::Play(piece, factor), epoch, turned);
                    }
                inner = shared.wait(inner);
            }
        };
        if let Some((queue, options)) = turned {
            shared.tell(Change::Player);
            if queue {
                shared.tell(Change::Queue);
            }
            if options {
                shared.tell(Change::Options);
            }
        }

        match todo {
            Todo::Discard => {
                if opened.is_some() {
                    output.discard();
                }
            }
            Todo::Close => {
                output.close();
                (opened, paused) = (None, false);
            }
            Todo::Pause(pause) => {
                if let Err(e) = output.pause(pause) {
                    log::warn!("cannot pause: {e}");
                }
                paused = pause;
            }
            Todo::Play(Piece::Failed { .. }, _) => {}
            Todo::Play(Piece::End, _) => {
                output.drain();
                let mut inner = shared.lock();
                // A song may have been added meanwhile.
                if inner.epoch != epoch || inner.ahead != Ahead::End {
                    continue;
                }
                let version = inner.queue.version();
                let options = inner.queue.advance(None);
                let error = inner.error.take();
                inner.stop();
                inner.error = error;
                let queue = version != inner.queue.version();
                drop(inner);
                shared.wake.notify_all();
                shared.tell(Change::Player);
                if queue {
                    shared.tell(Change::Queue);
                }
                if options {
                    shared.tell(Change::Options);
                }
            }
            Todo::Play(Piece::Sound { play, format, mut samples, end_ms, duration_ms, tags, .. }, factor) => {
                if let Some(factor) = factor {
                    replay_gain::apply(&mut samples, factor);
                }
                let result = (|| {
                    let same = opened.is_some_and(|o| (o.rate, o.channels) == (format.rate, format.channels));
                    if !same {
                        if opened.take().is_some() {
                            output.drain();
                        }
                        output.open(format)?;
                        opened = Some(format);
                    }
                    output.write(&samples)
                })();
                let mut inner = shared.lock();
                if result.is_ok() {
                    inner.played_us += micros(samples.len(), format);
                }
                if inner.epoch != epoch {
                    continue;
                }
                match result {
                    Ok(()) => {
                        let delay = output.delay() * 1000 / u64::from(format.rate.max(1));
                        let first = inner.heard.format.is_none() || inner.heard.tags != tags;
                        if tags.is_some() && inner.pieces.is_empty() && inner.decoded != Some(play) {
                            // Ran dry. Better one longer gap than many.
                            inner.gathering = Some((play, STREAM_START_MS));
                        }
                        inner.heard = Heard {
                            play,
                            written_ms: end_ms,
                            base_ms: end_ms.saturating_sub(delay),
                            since: Some(Instant::now()),
                            duration_ms,
                            format: Some(format),
                            tags,
                        };
                        drop(inner);
                        if first {
                            // The length and format of the song are known now.
                            shared.tell(Change::Player);
                        }
                    }
                    Err(e) => {
                        log::error!("sound output: {e}");
                        inner.stop();
                        inner.error = Some(format!("Failed to open or write to the sound device: {e}"));
                        drop(inner);
                        output.close();
                        opened = None;
                        // Do not spin if a client keeps trying.
                        std::thread::sleep(Duration::from_millis(50));
                        shared.wake.notify_all();
                        shared.tell(Change::Player);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rounded to milliseconds these would be nothing, and pile up for ever.
    #[test]
    fn short_pieces_count_as_sound() {
        let format = Format { rate: 192_000, channels: 2, bits: 24 };
        assert_eq!(micros(48, format), 125);
        assert_eq!(micros(384_000, format), 1_000_000);
    }
}
