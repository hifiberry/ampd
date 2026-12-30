//! ReplayGain: how much louder or quieter a song has to be to sound like the
//! others. This is about the song; the volume is the system's.

use lofty::file::TaggedFileExt;
use lofty::tag::ItemKey;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    Track,
    Album,
    /// By song while random is on, else by album.
    Auto,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        [Mode::Off, Mode::Track, Mode::Album, Mode::Auto].into_iter().find(|m| m.name() == s)
    }
    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Track => "track",
            Mode::Album => "album",
            Mode::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Settings {
    pub mode: Mode,
    /// In decibels, for songs with a gain and for those without.
    pub preamp: f64,
    pub missing_preamp: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Gain {
    decibels: f64,
    /// The loudest sample, where 1 is the loudest possible.
    peak: Option<f64>,
}

/// What a song's tags say.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Gains {
    track: Option<Gain>,
    album: Option<Gain>,
}

fn number(s: &str) -> Option<f64> {
    let s = s.trim();
    let s = s.get(..s.len().saturating_sub(2)).filter(|_| s.to_ascii_lowercase().ends_with("db")).unwrap_or(s);
    s.trim().parse().ok().filter(|n: &f64| n.is_finite())
}

/// A missing or damaged tag is no gain, and no reason not to play.
pub fn read(path: &Path) -> Gains {
    let Some(file) = std::panic::catch_unwind(|| lofty::read_from_path(path).ok()).ok().flatten() else { return Gains::default() };
    let get = |key: ItemKey| file.tags().iter().find_map(|t| t.get_string(key)).and_then(number);
    let gain = |gain, peak| {
        let decibels = get(gain).filter(|g| g.abs() <= 60.0)?;
        Some(Gain { decibels, peak: get(peak).filter(|p| *p > 0.0) })
    };
    Gains {
        track: gain(ItemKey::ReplayGainTrackGain, ItemKey::ReplayGainTrackPeak),
        album: gain(ItemKey::ReplayGainAlbumGain, ItemKey::ReplayGainAlbumPeak),
    }
}

impl Gains {
    /// What to multiply samples with. None leaves them as they are.
    pub fn factor(&self, settings: &Settings, random: bool) -> Option<f64> {
        let gain = match (settings.mode, random) {
            (Mode::Off, _) => return None,
            (Mode::Track, _) | (Mode::Auto, true) => self.track.or(self.album),
            (Mode::Album, _) | (Mode::Auto, false) => self.album.or(self.track),
        };
        let (decibels, peak) = match gain {
            Some(g) => (g.decibels + settings.preamp, g.peak.unwrap_or(1.0)),
            None => (settings.missing_preamp, 1.0),
        };
        // Never so loud that the loudest sample is cut off.
        let factor = 10f64.powf(decibels / 20.0).min((1.0 / peak).max(if decibels <= 0.0 { 0.0 } else { 1.0 }));
        (factor != 1.0).then_some(factor)
    }
}

pub fn apply(samples: &mut [i32], factor: f64) {
    // `as` limits what is out of range.
    samples.iter_mut().for_each(|s| *s = (f64::from(*s) * factor).round() as i32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_programs_write_them() {
        for (s, want) in [("-7.03 dB", Some(-7.03)), ("+1.5dB", Some(1.5)), (" 0.9 ", Some(0.9)), ("dB", None), ("é", None), ("nan", None)] {
            assert_eq!(number(s), want, "{s}");
        }
    }

    #[test]
    fn the_mode_chooses_and_the_peak_limits() {
        let g = |decibels, peak| Some(Gain { decibels, peak });
        let gains = Gains { track: g(-6.0206, None), album: g(12.0, Some(0.5)) };
        let factor = |mode, random| gains.factor(&Settings { mode, ..Default::default() }, random);
        assert_eq!(factor(Mode::Off, false), None);
        assert!((factor(Mode::Track, false).unwrap() - 0.5).abs() < 1e-4);
        assert_eq!(factor(Mode::Album, false), Some(2.0));
        assert_eq!(factor(Mode::Auto, true), factor(Mode::Track, false));
        assert_eq!(factor(Mode::Auto, false), factor(Mode::Album, false));
        let loud = Gains { track: g(6.0, None), album: None };
        assert_eq!(loud.factor(&Settings { mode: Mode::Album, ..Default::default() }, false), None, "unknown peak: not louder");
        assert_eq!(Gains::default().factor(&Settings { mode: Mode::Track, ..Default::default() }, false), None);
    }
}
