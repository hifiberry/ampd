//! Sound and volume through ALSA.

use super::scale::Scale;
use super::{Error, Mixer, Output, Result};
use crate::decode;
use alsa::mixer::{MilliBel, Selem, SelemChannelId, SelemId};
use alsa::pcm::{Access, Format, HwParams, State, PCM};
use alsa::{Direction, Round, ValueOr};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BUFFER_US: u32 = 500_000;
const PERIOD_US: u32 = 100_000;
/// A device that takes nothing for this long is broken.
const STUCK: Duration = Duration::from_secs(10);

/// Best first. Samples have 32 bits here, and none are lost with the first.
const FORMATS: [Format; 4] = [Format::S32LE, Format::S24LE, Format::S243LE, Format::S16LE];

fn error(what: &str) -> impl Fn(alsa::Error) -> Error + '_ {
    move |e| Error(format!("{what}: {e}"))
}

pub struct Alsa {
    name: String,
    device: Option<Device>,
}

struct Device {
    pcm: PCM,
    rate: u32,
    channels: usize,
    format: Format,
    buffer: usize,
    /// The last sound written, as much as the device can hold: what a pause
    /// cuts off is written again.
    recent: VecDeque<i32>,
    /// Frames to write again after the pause.
    held: Option<usize>,
}

impl Alsa {
    pub fn new(name: &str) -> Alsa {
        Alsa { name: name.into(), device: None }
    }
}

impl Device {
    fn open(name: &str, wanted: decode::Format) -> Result<Device> {
        // Never waits by itself; `write` does, by the clock.
        let pcm = PCM::new(name, Direction::Playback, true).map_err(error(name))?;
        let (format, buffer) = {
            let hw = HwParams::any(&pcm).map_err(error(name))?;
            hw.set_access(Access::RWInterleaved).map_err(error("access"))?;
            let format = FORMATS.into_iter().find(|f| hw.test_format(*f).is_ok())
                .ok_or_else(|| Error(format!("{name} has no sample format ampd can write")))?;
            hw.set_format(format).map_err(error("sample format"))?;
            hw.set_channels(wanted.channels).map_err(|e| Error(format!("{} channels: {e}", wanted.channels)))?;
            hw.set_rate(wanted.rate, ValueOr::Nearest).map_err(|e| Error(format!("{} Hz: {e}", wanted.rate)))?;
            hw.set_buffer_time_near(BUFFER_US, ValueOr::Nearest).map_err(error("buffer"))?;
            hw.set_period_time_near(PERIOD_US, ValueOr::Nearest).map_err(error("period"))?;
            pcm.hw_params(&hw).map_err(error(name))?;
            (format, hw.get_buffer_size().map_err(error("buffer"))?)
        };
        {
            let sw = pcm.sw_params_current().map_err(error(name))?;
            sw.set_start_threshold(buffer / 4).map_err(error("start"))?;
            pcm.sw_params(&sw).map_err(error(name))?;
        }
        log::info!("{name}: {} Hz, {} channels, {format:?}, buffer of {buffer} frames", wanted.rate, wanted.channels);
        Ok(Device {
            pcm,
            rate: wanted.rate,
            channels: wanted.channels as usize,
            format,
            buffer: buffer as usize,
            recent: VecDeque::new(),
            held: None,
        })
    }

    /// Free space. Starts the device again after it ran dry.
    fn room(&self) -> Result<usize> {
        match self.pcm.avail_update() {
            Ok(frames) => Ok(frames.max(0) as usize),
            Err(e) => {
                if self.pcm.state() == State::XRun {
                    log::warn!("the sound device ran dry");
                }
                self.pcm.try_recover(e, true).map_err(error("sound device"))?;
                Ok(self.pcm.avail_update().map_err(error("sound device"))?.max(0) as usize)
            }
        }
    }

    fn put(&self, samples: &[i32]) -> alsa::Result<usize> {
        match self.format {
            Format::S32LE => self.pcm.io_i32()?.writei(samples),
            Format::S24LE => {
                let samples: Vec<i32> = samples.iter().map(|s| s >> 8).collect();
                self.pcm.io_i32_s24()?.writei(&samples)
            }
            Format::S243LE => {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| { let b = s.to_le_bytes(); [b[1], b[2], b[3]] }).collect();
                self.pcm.io_bytes().writei(&bytes)
            }
            _ => {
                let samples: Vec<i16> = samples.iter().map(|s| (s >> 16) as i16).collect();
                self.pcm.io_i16()?.writei(&samples)
            }
        }
    }

    /// Write everything, sleeping while the device is full. Its poll
    /// descriptor is not used: PipeWire's plugin stops signalling it once the
    /// stream was dropped, and next or seek would hang.
    fn write(&mut self, mut samples: &[i32]) -> Result<()> {
        let mut progress = Instant::now();
        while !samples.is_empty() {
            let room = self.room()?;
            let frames = samples.len() / self.channels;
            if room == 0 || (room < frames && room < self.buffer / 4) {
                if progress.elapsed() > STUCK {
                    return Err(Error("the sound device takes no more sound".into()));
                }
                let wanted = frames.min(self.buffer / 4) - room;
                let wait = Duration::from_secs_f64(wanted as f64 / f64::from(self.rate));
                std::thread::sleep(wait.clamp(Duration::from_millis(2), Duration::from_millis(100)));
                continue;
            }
            let (now, _) = samples.split_at(room.min(frames) * self.channels);
            match self.put(now) {
                Ok(done) => {
                    self.remember(&samples[..done * self.channels]);
                    samples = &samples[done * self.channels..];
                    progress = Instant::now();
                }
                Err(e) if e.errno() == libc_again() => std::thread::sleep(Duration::from_millis(2)),
                Err(e) => self.pcm.try_recover(e, true).map_err(error("sound device"))?,
            }
        }
        Ok(())
    }

    fn remember(&mut self, samples: &[i32]) {
        self.recent.extend(samples);
        let most = self.buffer * self.channels;
        if self.recent.len() > most {
            self.recent.drain(..self.recent.len() - most);
        }
    }

    fn delay(&self) -> usize {
        match self.pcm.state() {
            State::Running | State::Prepared | State::Draining => self.pcm.delay().map_or(0, |d| d.max(0) as usize),
            _ => 0,
        }
    }

    fn drain(&mut self) {
        // Silence behind the last sound, so that a device that goes on to the
        // end of its period has nothing old to play.
        let silence = self.rate as usize / 10;
        if self.write(&vec![0; silence * self.channels]).is_err() {
            return;
        }
        if self.pcm.state() == State::Prepared {
            let _ = self.pcm.start();
        }
        let until = Instant::now() + Duration::from_millis(1500);
        while self.pcm.state() == State::Running && Instant::now() < until {
            let left = self.delay();
            if left <= silence {
                break;
            }
            let wait = Duration::from_secs_f64((left - silence) as f64 / f64::from(self.rate));
            std::thread::sleep(wait.clamp(Duration::from_millis(1), Duration::from_millis(50)));
        }
        self.discard();
    }

    fn discard(&mut self) {
        let _ = self.pcm.drop();
        if let Err(e) = self.pcm.prepare() {
            log::warn!("sound device: {e}");
        }
        self.recent.clear();
        self.held = None;
    }
}

fn libc_again() -> i32 {
    // EAGAIN, on every system ALSA exists for.
    11
}

impl Output for Alsa {
    fn open(&mut self, format: decode::Format) -> Result<()> {
        // Some devices can be open only once.
        self.device = None;
        self.device = Some(Device::open(&self.name, format)?);
        Ok(())
    }

    fn write(&mut self, samples: &[i32]) -> Result<()> {
        self.device.as_mut().ok_or_else(|| Error("the sound device is not open".into()))?.write(samples)
    }

    fn delay(&mut self) -> u64 {
        self.device.as_ref().map_or(0, |d| d.held.unwrap_or_else(|| d.delay()) as u64)
    }

    fn pause(&mut self, pause: bool) -> Result<()> {
        let Some(d) = &mut self.device else { return Ok(()) };
        if pause && d.held.is_none() {
            let left = d.delay().min(d.recent.len() / d.channels);
            d.pcm.drop().map_err(error("pause"))?;
            d.held = Some(left);
        } else if !pause && let Some(left) = d.held.take() {
            d.pcm.prepare().map_err(error("pause"))?;
            let again: Vec<i32> = d.recent.drain(d.recent.len() - left * d.channels..).collect();
            d.recent.clear();
            d.write(&again)?;
        }
        Ok(())
    }

    fn discard(&mut self) {
        if let Some(d) = &mut self.device {
            d.discard();
        }
    }

    fn drain(&mut self) {
        if let Some(d) = &mut self.device {
            d.drain();
        }
    }

    fn close(&mut self) {
        self.device = None;
    }
}

type Listener = Box<dyn Fn() + Send>;

/// The system's volume control.
pub struct Control {
    device: String,
    name: String,
    state: Mutex<Volume>,
    listener: Mutex<Option<Listener>>,
}

#[derive(Default)]
struct Volume {
    percent: Option<u8>,
    /// What we set, and the level that was: steps can be coarser than a
    /// percent, and a client that adds 1 has to get somewhere.
    set: Option<(u8, i64)>,
}

fn scale(control: &Selem) -> Scale {
    let (min, max) = control.get_playback_db_range();
    if min.0 < max.0 {
        return Scale { min: min.0, max: max.0, decibels: true };
    }
    let (min, max) = control.get_playback_volume_range();
    Scale { min, max, decibels: false }
}

/// The first channel's step, and the percentage it is.
fn read(control: &Selem) -> alsa::Result<(i64, u8)> {
    let channel = SelemChannelId::mono();
    let step = control.get_playback_volume(channel)?;
    let scale = scale(control);
    let level = if scale.decibels { control.get_playback_vol_db(channel)?.0 } else { step };
    Ok((step, scale.percent(level)))
}

impl Control {
    /// Never fails: the control may appear later, and until then there is no
    /// volume.
    pub fn new(device: &str, name: &str) -> Arc<Control> {
        let control = Arc::new(Control { device: device.into(), name: name.into(), state: Mutex::default(), listener: Mutex::new(None) });
        let watched = control.clone();
        std::thread::Builder::new().name("mixer".into()).spawn(move || watched.watch()).expect("a thread");
        control
    }

    fn with<T>(&self, mixer: &alsa::Mixer, f: impl FnOnce(&Selem) -> alsa::Result<T>) -> Result<T> {
        let control = mixer.find_selem(&SelemId::new(&self.name, 0))
            .ok_or_else(|| Error(format!("{} has no control {}", self.device, self.name)))?;
        f(&control).map_err(error(&self.name))
    }

    fn open(&self) -> Result<alsa::Mixer> {
        alsa::Mixer::new(&self.device, false).map_err(error(&self.device))
    }

    /// Follow what other programs do with the control.
    fn watch(&self) {
        let mut told = false;
        loop {
            let result = self.open().and_then(|mixer| loop {
                self.update(self.with(&mixer, read)?);
                told = false;
                let since = Instant::now();
                mixer.wait(None).map_err(error(&self.name))?;
                if mixer.handle_events().map_err(error(&self.name))? == 0 && since.elapsed() < Duration::from_millis(1) {
                    // A device that went away can report events without end.
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            let Err::<(), _>(e) = result else { continue };
            if !std::mem::replace(&mut told, true) {
                log::warn!("no volume: {e}");
            }
            self.change(|v| v.percent = None);
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    fn update(&self, (step, percent): (i64, u8)) {
        self.change(|v| v.percent = Some(v.set.filter(|(_, s)| *s == step).map_or(percent, |(p, _)| p)));
    }

    /// Tell the listener if the volume is another one afterwards.
    fn change(&self, f: impl FnOnce(&mut Volume)) {
        let changed = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let before = state.percent;
            f(&mut state);
            before != state.percent
        };
        if changed && let Some(tell) = &*self.listener.lock().unwrap_or_else(|e| e.into_inner()) {
            tell();
        }
    }
}

impl Mixer for Control {
    fn volume(&self) -> Option<u8> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).percent
    }

    fn set_volume(&self, percent: u8) -> Result<()> {
        let mixer = self.open()?;
        let step = self.with(&mixer, |control| {
            let scale = scale(control);
            let level = scale.level(percent);
            // Rounded up, or the lowest percents would be mute.
            if !scale.decibels {
                control.set_playback_volume_all(level)?;
            } else {
                control.set_playback_db_all(MilliBel(level), if percent == 0 { Round::Floor } else { Round::Ceil })?;
            }
            control.get_playback_volume(SelemChannelId::mono())
        })?;
        self.change(|v| {
            v.set = Some((percent, step));
            v.percent = Some(percent);
        });
        Ok(())
    }

    fn on_change(&self, f: Listener) {
        *self.listener.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }
}
