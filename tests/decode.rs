mod common;
use ampd::decode::Decoder;
use common::fixture;
use std::fs::File;

fn open(name: &str) -> Decoder {
    let ext = name.rsplit_once('.').unwrap().1;
    Decoder::open(Box::new(File::open(fixture(name)).unwrap()), Some(ext)).unwrap()
}

/// First channel, as fractions of full scale.
fn rest(d: &mut Decoder) -> Vec<f64> {
    let mut out = vec![];
    while let Some(block) = d.next().unwrap() {
        out.extend(block.samples.iter().step_by(block.format.channels as usize).map(|s| *s as f64 / 2f64.powi(31)));
    }
    out
}

/// The largest difference from the tone the fixtures were made of, from its
/// frame `from` on. Any shift in time shows up here.
fn error(samples: &[f64], rate: f64, from: usize) -> f64 {
    samples.iter().enumerate()
        .map(|(i, s)| (s - 0.125 * (std::f64::consts::TAU * 440.0 * (i + from) as f64 / rate).sin()).abs())
        .fold(0.0, f64::max)
}

const LOSSLESS: &[&str] = &["tone.flac", "tone.m4a", "tone.wav", "tone.aiff"];
/// With the error each codec is allowed, of a tone at 0.125.
const LOSSY: &[(&str, u32, f64)] = &[("tone.mp3", 44100, 0.03), ("tone.ogg", 44100, 0.03), ("tone.opus", 48000, 0.05), ("tone-aac.m4a", 44100, 0.03)];

#[test]
fn lossless_files_are_decoded_exactly() {
    for name in LOSSLESS {
        let mut d = open(name);
        let samples = rest(&mut d);
        assert_eq!(samples.len(), 22050, "{name}");
        let e = error(&samples, 44100.0, 0);
        assert!(e < 1.0 / 16384.0, "{name}: {e}");
    }
}

/// Encoders add silence at both ends. Left in, it is a gap between songs.
#[test]
fn lossy_files_have_no_added_silence() {
    for (name, rate, allowed) in LOSSY {
        let mut d = open(name);
        let samples = rest(&mut d);
        assert_eq!(samples.len(), *rate as usize / 2, "{name}");
        let e = error(&samples[1000..samples.len() - 1000], *rate as f64, 1000);
        assert!(e < *allowed, "{name}: {e}");
    }
}

#[test]
fn seeking_lands_on_the_exact_frame() {
    let lossy = LOSSY.iter().map(|(n, r, a)| (*n, *r, *a));
    for (name, rate, allowed) in LOSSLESS.iter().map(|n| (*n, 44100, 0.001)).chain(lossy) {
        let mut d = open(name);
        d.next().unwrap();
        d.seek(250).unwrap();
        let samples = rest(&mut d);
        assert_eq!(samples.len(), rate as usize / 4, "{name}");
        // A lossy decoder needs a moment to settle.
        let e = error(&samples[3000..samples.len() - 1000], rate as f64, rate as usize / 4 + 3000);
        assert!(e < allowed, "{name}: {e}");
    }
}

#[test]
fn the_format_and_duration_are_known_at_once() {
    let d = open("tone.wav");
    let f = d.format();
    assert_eq!((f.rate, f.channels, f.bits), (44100, 1, 24));
    assert_eq!(d.duration_ms(), Some(500));
}

#[test]
fn what_is_not_music_is_an_error() {
    let make = |data: &'static [u8]| Decoder::open(Box::new(std::io::Cursor::new(data)), Some("flac"));
    assert!(make(b"").is_err());
    assert!(make(b"hello, this is no music at all").is_err());
}
