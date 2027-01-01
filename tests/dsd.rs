//! DSD is played as PCM.

mod common;
use ampd::decode::Decoder;
use ampd::library::TrackQuery;
use common::Music;
use std::io::Cursor;

const DSD64: u32 = 2_822_400;
/// Half a second and a bit: ends neither with a block nor with a sample of PCM.
const LENGTH: usize = 1_411_200 + 808;

/// What a converter makes of a tone: bits whose density follows it.
fn modulate(hz: f64, peak: f64, rate: u32, bits: usize) -> Vec<bool> {
    let (mut a, mut b) = (0.0, 0.0);
    (0..bits).map(|i| {
        let x = peak * (std::f64::consts::TAU * hz * i as f64 / f64::from(rate)).sin();
        let bit = b >= 0.0;
        let y = if bit { 1.0 } else { -1.0 };
        a += x - y;
        b += a - y;
        bit
    }).collect()
}

/// Bytes with the first bit highest. What is missing in the last one is 0.
fn pack(bits: &[bool]) -> Vec<u8> {
    bits.chunks(8).map(|c| c.iter().enumerate().fold(0, |b, (i, on)| b | u8::from(*on) << (7 - i))).collect()
}

fn dsf(rate: u32, channels: &[Vec<bool>], lsb_first: bool, id3: &[u8]) -> Vec<u8> {
    let bytes: Vec<Vec<u8>> = channels.iter()
        .map(|c| pack(c).into_iter().map(|b| if lsb_first { b.reverse_bits() } else { b }).collect()).collect();
    let mut data = vec![];
    for at in (0..bytes[0].len()).step_by(4096) {
        for c in &bytes {
            let block = &c[at..c.len().min(at + 4096)];
            data.extend(block);
            data.resize(data.len() + 4096 - block.len(), 0);
        }
    }
    let end = 28 + 52 + 12 + data.len() as u64;
    let mut f = b"DSD ".to_vec();
    f.extend(28u64.to_le_bytes());
    f.extend((end + id3.len() as u64).to_le_bytes());
    f.extend((if id3.is_empty() { 0 } else { end }).to_le_bytes());
    f.extend(b"fmt ");
    f.extend(52u64.to_le_bytes());
    let kind = [0, 1, 2, 3, 4, 6, 7][channels.len()];
    for v in [1, 0, kind, channels.len() as u32, rate, if lsb_first { 1 } else { 8 }] {
        f.extend(v.to_le_bytes());
    }
    f.extend((channels[0].len() as u64).to_le_bytes());
    f.extend(4096u32.to_le_bytes());
    f.extend(0u32.to_le_bytes());
    f.extend(b"data");
    f.extend((12 + data.len() as u64).to_le_bytes());
    f.extend(data);
    f.extend(id3);
    f
}

fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut c = id.to_vec();
    c.extend((data.len() as u64).to_be_bytes());
    c.extend(data);
    c.resize(c.len() + data.len() % 2, 0);
    c
}

fn dff(rate: u32, channels: &[Vec<bool>], compression: &[u8; 4], id3: &[u8]) -> Vec<u8> {
    let bytes: Vec<Vec<u8>> = channels.iter().map(|c| pack(c)).collect();
    let data: Vec<u8> = (0..bytes[0].len()).flat_map(|i| bytes.iter().map(move |c| c[i])).collect();
    let mut ids = (channels.len() as u16).to_be_bytes().to_vec();
    for i in 0..channels.len() {
        ids.extend([b"SLFT", b"SRGT"][i % 2]);
    }
    let mut name = compression.to_vec();
    name.extend(b"\x0enot compressed\0");
    let mut prop = b"SND ".to_vec();
    prop.extend(chunk(b"FS  ", &rate.to_be_bytes()));
    prop.extend(chunk(b"CHNL", &ids));
    prop.extend(chunk(b"CMPR", &name));
    let mut form = b"DSD ".to_vec();
    form.extend(chunk(b"FVER", &[1, 5, 0, 0]));
    form.extend(chunk(b"PROP", &prop));
    form.extend(chunk(compression, &data));
    if !id3.is_empty() {
        form.extend(chunk(b"ID3 ", id3));
    }
    chunk(b"FRM8", &form)
}

/// The usual tags, as ID3v2.4.
fn id3() -> Vec<u8> {
    let mut frames = vec![];
    for (id, text) in [(b"TIT2", "Tone"), (b"TPE1", "Singer"), (b"TPE2", "Band"), (b"TALB", "Tones"), (b"TRCK", "3")] {
        frames.extend(id);
        frames.extend((text.len() as u32 + 1).to_be_bytes());
        frames.extend([0, 0, 3]);
        frames.extend(text.as_bytes());
    }
    let mut tag = b"ID3\x04\0\0\0\0".to_vec();
    tag.extend([(frames.len() >> 7) as u8, (frames.len() & 127) as u8]);
    tag.extend(frames);
    tag
}

fn open(file: Vec<u8>) -> ampd::decode::Result<Decoder> {
    Decoder::open(Box::new(Cursor::new(file)), None)
}

/// All channels, as fractions of full scale.
fn rest(d: &mut Decoder) -> Vec<Vec<f64>> {
    let mut out = vec![vec![]; d.format().channels as usize];
    while let Some(block) = d.next().unwrap() {
        assert_eq!(block.format, d.format());
        for (i, s) in block.samples.iter().enumerate() {
            out[i % block.format.channels as usize].push(f64::from(*s) / 2f64.powi(31));
        }
    }
    out
}

/// How much of a tone there is, over whole periods of a multiple of 10 Hz.
fn level(samples: &[f64], hz: f64, rate: u32) -> f64 {
    let samples = &samples[..samples.len() - samples.len() % (rate as usize / 10)];
    let (mut re, mut im) = (0.0, 0.0);
    for (i, s) in samples.iter().enumerate() {
        let (sin, cos) = (std::f64::consts::TAU * hz * i as f64 / f64::from(rate)).sin_cos();
        (re, im) = (re + s * cos, im + s * sin);
    }
    2.0 * re.hypot(im) / samples.len() as f64
}

fn stereo(rate: u32, bits: usize) -> Vec<Vec<bool>> {
    vec![modulate(440.0, 0.25, rate, bits), modulate(1000.0, 0.125, rate, bits)]
}

#[test]
fn both_kinds_of_file_are_played_as_pcm() {
    let tones = stereo(DSD64, LENGTH);
    let files = [("dsf", dsf(DSD64, &tones, true, b"")), ("dsf, other bit order", dsf(DSD64, &tones, false, b"")),
        ("dff", dff(DSD64, &tones, b"DSD ", b""))];
    for (name, file) in files {
        let mut d = open(file).unwrap();
        let f = d.format();
        assert_eq!((f.rate, f.channels, f.bits), (176_400, 2, 24), "{name}");
        assert_eq!(d.duration_ms(), Some(500), "{name}");
        let all = rest(&mut d);
        assert_eq!(all[0].len(), LENGTH / 16, "{name}");
        for (channel, hz, peak) in [(0, 440.0, 0.25), (1, 1000.0, 0.125)] {
            let (own, other) = (level(&all[channel], hz, f.rate), level(&all[1 - channel], hz, f.rate));
            assert!((own - peak).abs() < 0.0005, "{name}, channel {channel}: {own}");
            assert!(other < 0.0005, "{name}, channel {channel} in the other: {other}");
        }
    }
}

/// No delay at the start and nothing missing: albums go on without a gap.
#[test]
fn the_sound_is_neither_late_nor_noisy() {
    let all = rest(&mut open(dsf(DSD64, &stereo(DSD64, LENGTH), true, b"")).unwrap());
    let worst = all[0][200..all[0].len() - 200].iter().enumerate()
        // A sample stands for 16 bits, and its time is their middle.
        .map(|(i, s)| (s - 0.25 * (std::f64::consts::TAU * 440.0 * (i as f64 + 200.0 + 7.5 / 16.0) / 176_400.0).sin()).abs())
        .fold(0.0, f64::max);
    assert!(worst < 0.01, "{worst}");
}

/// The noise DSD has above what can be heard is left out.
#[test]
fn high_frequencies_are_kept_and_noise_is_not() {
    for (hz, least, most) in [(20_000.0, 0.249, 0.251), (80_000.0, 0.0, 0.00001)] {
        let tone = vec![modulate(hz, 0.25, DSD64, DSD64 as usize / 5)];
        let all = rest(&mut open(dsf(DSD64, &tone, true, b"")).unwrap());
        let got = level(&all[0][1000..], hz, 176_400);
        assert!((least..=most).contains(&got), "{hz} Hz: {got}");
    }
}

#[test]
fn every_usual_rate_is_played() {
    for (rate, pcm) in [(DSD64, 176_400), (2 * DSD64, 176_400), (4 * DSD64, 176_400), (8 * DSD64, 176_400), (3_072_000, 192_000), (12_288_000, 192_000)] {
        let mut d = open(dsf(rate, &[modulate(1000.0, 0.25, rate, rate as usize / 8)], true, b"")).unwrap();
        assert_eq!((d.format().rate, d.format().channels), (pcm, 1), "{rate}");
        let all = rest(&mut d);
        assert_eq!(all[0].len(), pcm as usize / 8, "{rate}");
        let got = level(&all[0], 1000.0, pcm);
        assert!((got - 0.25).abs() < 0.0005, "{rate}: {got}");
    }
}

#[test]
fn surround_channels_keep_their_place() {
    let hz = [300.0, 500.0, 700.0, 60.0, 900.0, 1100.0];
    let tones: Vec<_> = hz.iter().map(|hz| modulate(*hz, 0.25, DSD64, LENGTH)).collect();
    for file in [dsf(DSD64, &tones, true, b""), dff(DSD64, &tones, b"DSD ", b"")] {
        let all = rest(&mut open(file).unwrap());
        for (c, hz) in hz.iter().enumerate() {
            assert!((level(&all[c], *hz, 176_400) - 0.25).abs() < 0.0005, "channel {c}");
        }
    }
}

#[test]
fn seeking_lands_on_the_exact_frame() {
    let tones = stereo(DSD64, LENGTH);
    for file in [dsf(DSD64, &tones, true, b""), dff(DSD64, &tones, b"DSD ", b"")] {
        let whole = rest(&mut open(file.clone()).unwrap());
        let mut d = open(file).unwrap();
        for (ms, frame) in [(250, 44_100), (0, 0), (499, 88_023), (1, 176)] {
            d.seek(ms).unwrap();
            let part = rest(&mut d);
            assert!(part[0] == whole[0][frame..] && part[1] == whole[1][frame..], "{ms}");
        }
        d.seek(60_000).unwrap();
        assert_eq!(d.next().unwrap(), None);
    }
}

/// A download that was cut off ends where it ends.
#[test]
fn a_shorter_file_plays_to_its_end() {
    let tones = stereo(DSD64, LENGTH);
    for mut file in [dsf(DSD64, &tones, true, b""), dff(DSD64, &tones, b"DSD ", b"")] {
        file.truncate(file.len() / 2);
        let n = rest(&mut open(file).unwrap())[0].len();
        assert!((40_000..45_000).contains(&n), "{n}");
    }
}

#[test]
fn compressed_and_damaged_files_are_refused_or_harmless() {
    let tones = stereo(DSD64, 20_000);
    assert!(matches!(open(dff(DSD64, &tones, b"DST ", b"")), Err(ampd::decode::Error::Unsupported)));
    for whole in [dsf(DSD64, &tones, true, b""), dff(DSD64, &tones, b"DSD ", b"")] {
        for at in 0..200 {
            for with in [0, 1, 0x7f, 0xff] {
                let mut file = whole.clone();
                file[at] = with;
                let Ok(mut d) = open(file) else { continue };
                let mut samples = 0;
                while let Ok(Some(block)) = d.next() {
                    samples += block.samples.len();
                }
                assert!(samples < 1_000_000, "byte {at}");
                let _ = d.seek(u64::MAX);
                let _ = d.next();
            }
        }
        for end in 0..200 {
            let _ = open(whole[..end].to_vec());
        }
    }
}

#[test]
fn the_library_has_them_with_their_tags() {
    let tones = stereo(DSD64, LENGTH);
    for (name, file) in [("a.dsf", dsf(DSD64, &tones, true, &id3())), ("a.dff", dff(DSD64, &tones, b"DSD ", &id3()))] {
        let m = Music::new();
        std::fs::write(m.dir().join(name), file).unwrap();
        let lib = m.scanned();
        let t = &lib.tracks(&TrackQuery::default()).unwrap()[0];
        assert_eq!((t.title.as_deref(), t.album.as_deref(), t.track), (Some("Tone"), Some("Tones"), Some(3)), "{name}");
        assert_eq!((&t.artists[0][..], &t.album_artists[0][..]), ("Singer", "Band"), "{name}");
        assert_eq!((t.sample_rate, t.bits, t.channels), (Some(DSD64), Some(1), Some(2)), "{name}");
        assert!((499..=502).contains(&t.duration_ms), "{name}: {}", t.duration_ms);
        assert!(t.playable, "{name}");
    }
}
