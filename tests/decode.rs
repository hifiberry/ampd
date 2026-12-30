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

/// A scratch or a bad download costs a moment, not the rest of the song.
#[test]
fn a_damaged_packet_does_not_end_the_song() {
    let whole = std::fs::read(fixture("tone.m4a")).unwrap();
    let mdat = whole.windows(4).position(|w| w == b"mdat").unwrap() + 4;
    for at in 0..40 {
        let mut bytes = whole.clone();
        let hit = mdat + 50 + at * 97;
        if hit + 2 >= bytes.len() { break; }
        bytes[hit] ^= 0xff;
        bytes[hit + 1] ^= 0x55;
        let Ok(mut d) = Decoder::open(Box::new(std::io::Cursor::new(bytes)), Some("m4a")) else { continue };
        loop {
            match d.next() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => panic!("damage at {hit}: {e}"),
            }
        }
    }
}

fn wav(rate: u32, channels: u16) -> Vec<u8> {
    let data = vec![0u8; 100_000];
    let mut v = b"RIFF".to_vec();
    v.extend((36 + data.len() as u32).to_le_bytes());
    v.extend(b"WAVEfmt \x10\0\0\0\x01\0");
    v.extend(channels.to_le_bytes());
    v.extend(rate.to_le_bytes());
    v.extend(rate.wrapping_mul(2 * u32::from(channels)).to_le_bytes());
    v.extend((2 * channels).to_le_bytes());
    v.extend(16u16.to_le_bytes());
    v.extend(b"data");
    v.extend((data.len() as u32).to_le_bytes());
    v.extend(data);
    v
}

#[test]
fn impossible_formats_are_refused() {
    let open = |rate, channels| Decoder::open(Box::new(std::io::Cursor::new(wav(rate, channels))), Some("wav"));
    assert!(open(384_000, 2).is_ok());
    for (rate, channels) in [(0, 2), (0x8000_0000, 2), (2_000_000, 2)] {
        assert!(open(rate, channels).is_err(), "{rate}");
    }
}

/// Running out of stack would end the program, not only the song.
#[test]
fn deeply_nested_atoms_are_harmless() {
    for kind in [b"moov", b"trak", b"meta", b"udta", b"ilst"] {
        let n = 9_999u32;
        let mut file = vec![];
        for i in 0..n {
            let extra = if kind == b"meta" { 4 } else { 0 };
            file.extend(((n - i) * (8 + extra)).to_be_bytes());
            file.extend(kind);
            file.resize(file.len() + extra as usize, 0);
        }
        assert!(Decoder::open(Box::new(std::io::Cursor::new(file)), Some("m4a")).is_err());
    }
}
