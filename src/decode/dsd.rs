//! DSD as PCM, from DSF and DFF files.
//!
//! DSD has one bit per sample, a few million times a second; how many of them
//! are 1 is the sound. A low-pass filter over the bits turns that into PCM and
//! leaves out the noise DSD has above what can be heard.
//!
//! A table has what eight bits add to each of the samples they are a part of,
//! in a row. So a few samples next to each other are added up at once, by a
//! processor with vectors. One lookup for each sample and byte is too slow for
//! a Raspberry Pi 3, and so is adding whole rows to sums in memory.
//!
//! Full scale is full scale: music made to the SACD rules, which allow half of
//! it and a little more, is 6 dB quieter than it could be, and never clips.

use super::{Block, Error, Format, MAX_CHANNELS, Result, read};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use symphonia::core::io::MediaSource;

/// Silence. All bits 0 would be as loud as it gets.
const IDLE: u8 = 0x69;
/// Length of the filter, in samples of PCM.
const LENGTH: usize = 24;
/// The middle of its slope and how steep that is: with `LENGTH`, everything up
/// to 22 kHz is kept, and what would fold back is 120 dB down.
const CUTOFF: f64 = 50.0 / 176.4;
const KAISER: f64 = 12.3;
/// Samples of PCM added up at once.
const LANES: usize = 8;
/// Samples of PCM at a time, a multiple of that.
const FRAMES: u64 = 2048;
/// Bytes of a channel in a piece of a DFF file, where any number will do.
const PIECE: u64 = 4096;
/// A file with a larger header than this is damaged.
const MAX_HEADER: u64 = 65_536;
/// Larger than any file, and small enough to calculate with.
const MAX_BYTES: u64 = 1 << 50;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Layout {
    /// A block of each channel in turn.
    Blocks { lsb_first: bool },
    /// A byte of each channel in turn.
    Bytes,
}

/// Where the music is and what it is like.
struct Header {
    layout: Layout,
    channels: u32,
    rate: u32,
    /// Of each channel.
    bits: u64,
    start: u64,
    /// Bytes of each channel in a piece.
    piece: u64,
}

/// What a byte adds to the samples it is a part of, the earliest first. Around
/// them there is nothing, for those next to them in the same lanes.
type Row = [f32; LENGTH + 2 * (LANES - 1)];

pub struct Dsd {
    source: Box<dyn MediaSource>,
    header: Header,
    format: Format,
    /// Bytes of a channel for one sample of PCM.
    step: u64,
    /// For each place of a byte within a step, and each byte.
    filter: Vec<[Row; 256]>,
    /// Of each channel, from byte `at` of the music; there is silence before.
    held: Vec<Vec<u8>>,
    at: i64,
    /// Bytes of each channel, and samples of PCM in them.
    bytes: u64,
    frames: u64,
    next: u64,
}

fn bytes<const N: usize>(source: &mut dyn MediaSource) -> Result<[u8; N]> {
    let mut b = [0; N];
    source.read_exact(&mut b).map_err(read)?;
    Ok(b)
}

fn skip(source: &mut dyn MediaSource, n: u64) -> Result<()> {
    let n = i64::try_from(n).map_err(|_| Error::Unsupported)?;
    source.seek(SeekFrom::Current(n)).map_err(read)?;
    Ok(())
}

/// Sony's format. Numbers have the low byte first, sizes count the whole chunk.
fn dsf(source: &mut dyn MediaSource) -> Result<Header> {
    let size = u64::from_le_bytes(bytes(source)?);
    skip(source, size.saturating_sub(12))?;
    let mut format = None;
    for _ in 0..16 {
        let id: [u8; 4] = bytes(source)?;
        let size = u64::from_le_bytes(bytes(source)?).saturating_sub(12);
        match (&id, &format) {
            (b"fmt ", _) if (40..=MAX_HEADER).contains(&size) => {
                let b: [u8; 40] = bytes(source)?;
                let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
                let samples = u64::from(u32_at(24)) | u64::from(u32_at(28)) << 32;
                if u32_at(4) != 0 {
                    return Err(Error::Unsupported);
                }
                let lsb_first = match u32_at(20) {
                    1 => true,
                    8 => false,
                    _ => return Err(Error::Unsupported),
                };
                format = Some(Header {
                    layout: Layout::Blocks { lsb_first },
                    channels: u32_at(12),
                    rate: u32_at(16),
                    bits: samples,
                    start: 0,
                    piece: u32_at(32).into(),
                });
                skip(source, size - 40)?;
            }
            (b"data", Some(_)) => {
                let start = source.stream_position().map_err(read)?;
                return format.take().map(|f| f.with(start, size)).ok_or(Error::Unsupported)?;
            }
            _ => skip(source, size)?,
        }
    }
    Err(Error::Unsupported)
}

/// Philips' format. Numbers have the high byte first, sizes leave out the
/// twelve bytes of name and size, and an odd one is followed by a byte.
fn dff(source: &mut dyn MediaSource) -> Result<Header> {
    bytes::<8>(source)?;
    if &bytes::<4>(source)? != b"DSD " {
        return Err(Error::Unsupported);
    }
    let (mut rate, mut channels) = (None, None);
    for _ in 0..256 {
        let id: [u8; 4] = bytes(source)?;
        let size = u64::from_be_bytes(bytes(source)?);
        match &id {
            b"PROP" if (4..=MAX_HEADER).contains(&size) => {
                let mut prop = vec![0; size as usize];
                source.read_exact(&mut prop).map_err(read)?;
                skip(source, size % 2)?;
                let mut rest = prop.strip_prefix(b"SND ").unwrap_or_default();
                while let Some((head, data)) = rest.split_at_checked(12) {
                    let size = head[4..].iter().fold(0u64, |n, b| n << 8 | u64::from(*b));
                    let data = data.get(..usize::try_from(size).unwrap_or(usize::MAX)).ok_or(Error::Unsupported)?;
                    match (&head[..4], data) {
                        (b"FS  ", [a, b, c, d, ..]) => rate = Some(u32::from_be_bytes([*a, *b, *c, *d])),
                        (b"CHNL", [a, b, ..]) => channels = Some(u16::from_be_bytes([*a, *b]).into()),
                        // DST, which is DSD compressed.
                        (b"CMPR", kind) if !kind.starts_with(b"DSD ") => return Err(Error::Unsupported),
                        _ => {}
                    }
                    rest = rest.get(12 + data.len() + data.len() % 2..).unwrap_or_default();
                }
            }
            b"DSD " => {
                let (Some(rate), Some(channels)) = (rate, channels) else { return Err(Error::Unsupported) };
                let start = source.stream_position().map_err(read)?;
                return Header { layout: Layout::Bytes, channels, rate, bits: u64::MAX, start, piece: PIECE }.with(start, size);
            }
            _ => skip(source, size.saturating_add(size % 2))?,
        }
    }
    Err(Error::Unsupported)
}

impl Header {
    /// `size` is that of the music, in bytes.
    fn with(self, start: u64, size: u64) -> Result<Header> {
        if !(1..=MAX_CHANNELS).contains(&self.channels) || !(1..=MAX_HEADER).contains(&self.piece) {
            return Err(Error::Unsupported);
        }
        let bits = self.bits.min(size.min(MAX_BYTES) / u64::from(self.channels) * 8);
        Ok(Header { start, bits, ..self })
    }
}

/// The zeroth modified Bessel function, for Kaiser's window.
fn bessel(x: f64) -> f64 {
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..60 {
        term *= (x / 2.0 / f64::from(k)).powi(2);
        sum += term;
    }
    sum
}

/// For one sample of PCM out of `ratio` bits.
fn filter(ratio: usize) -> Vec<[Row; 256]> {
    let taps = LENGTH * ratio;
    let middle = (taps - 1) as f64 / 2.0;
    let mut weights: Vec<f64> = (0..taps).map(|i| {
        // An even number of taps: never 0.
        let t = i as f64 - middle;
        let sinc = (std::f64::consts::TAU * CUTOFF * t / ratio as f64).sin() / t;
        sinc * bessel(KAISER * (1.0 - (t / (middle + 0.5)).powi(2)).sqrt())
    }).collect();
    let sum: f64 = weights.iter().sum();
    weights.iter_mut().for_each(|w| *w /= sum);
    let step = ratio / 8;
    (0..step).map(|place| std::array::from_fn(|byte| std::array::from_fn(|i| {
        // For the earliest sample, the byte is at the end of the filter.
        let Some(back) = (LENGTH + LANES - 2).checked_sub(i).filter(|b| *b < LENGTH) else { return 0.0 };
        let at = (place + step * back) * 8;
        let bits = (0..8).map(|i| if byte >> (7 - i) & 1 == 1 { weights[at + i] } else { -weights[at + i] });
        bits.sum::<f64>() as f32
    }))).collect()
}

impl Dsd {
    /// None if it is neither kind of file. Then the source is where it was.
    pub fn open(source: &mut Option<Box<dyn MediaSource>>) -> Result<Option<Dsd>> {
        let Some(s) = source.as_mut().filter(|s| s.is_seekable()) else { return Ok(None) };
        let mut id = vec![];
        s.as_mut().take(4).read_to_end(&mut id).map_err(read)?;
        let header = match &id[..] {
            b"DSD " => dsf(s.as_mut())?,
            b"FRM8" => dff(s.as_mut())?,
            _ => {
                s.seek(SeekFrom::Start(0)).map_err(read)?;
                return Ok(None);
            }
        };
        let rate = if header.rate % 44_100 == 0 { 176_400 } else { 192_000 };
        let ratio = header.rate / rate;
        if header.rate % rate != 0 || !(16..=256).contains(&ratio) || !ratio.is_power_of_two() {
            return Err(Error::Unsupported);
        }
        Ok(source.take().map(|source| Dsd {
            source,
            format: Format { rate, channels: header.channels, bits: 24 },
            step: u64::from(ratio / 8),
            filter: filter(ratio as usize),
            held: vec![vec![]; header.channels as usize],
            at: 0,
            bytes: header.bits.div_ceil(8),
            frames: header.bits / u64::from(ratio),
            next: 0,
            header,
        }))
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn duration_ms(&self) -> u64 {
        (u128::from(self.header.bits) * 1000 / u128::from(self.header.rate)) as u64
    }

    /// The first byte under the filter for a sample of PCM: as many on each
    /// side of the bits it stands for, so nothing is late.
    fn first(&self, frame: u64) -> i64 {
        (frame * self.step + self.step / 2) as i64 - self.width() / 2
    }

    /// Bytes under the filter.
    fn width(&self) -> i64 {
        LENGTH as i64 * self.step as i64
    }

    pub fn seek(&mut self, to_ms: u64) {
        let frame = u128::from(to_ms) * u128::from(self.format.rate) / 1000;
        self.next = frame.min(self.frames.into()) as u64;
        self.held.iter_mut().for_each(Vec::clear);
        self.at = self.first(self.next);
    }

    /// Have everything from byte `from` up to `to`.
    fn fetch(&mut self, from: i64, to: i64) -> Result<()> {
        let old = (from - self.at).clamp(0, self.held[0].len() as i64) as usize;
        self.held.iter_mut().for_each(|h| drop(h.drain(..old)));
        self.at += old as i64;
        if self.held[0].is_empty() {
            self.at = from;
        }
        loop {
            let end = self.at + self.held[0].len() as i64;
            if end >= to {
                return Ok(());
            }
            let silence = if end < 0 { -end } else if end as u64 >= self.bytes { to - end } else { 0 };
            if silence > 0 {
                self.held.iter_mut().for_each(|h| h.resize(h.len() + silence as usize, IDLE));
            } else {
                self.piece(end as u64)?;
            }
        }
    }

    /// Read the piece of the file with byte `at` in it, from there on.
    fn piece(&mut self, at: u64) -> Result<()> {
        let (size, channels) = (self.header.piece, u64::from(self.header.channels));
        let first = at / size * size;
        // The last one of a DFF file is shorter.
        let size = if self.header.layout == Layout::Bytes { size.min(self.bytes - first) } else { size };
        let wanted = size * channels;
        let mut data = Vec::with_capacity(wanted as usize);
        self.source.seek(SeekFrom::Start(self.header.start + first * channels)).map_err(read)?;
        match self.source.as_mut().take(wanted).read_to_end(&mut data) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {}
            Err(e) => return Err(read(e)),
        }
        let whole = match self.header.layout {
            Layout::Bytes => data.len() as u64 / channels,
            // Without all channels, a block is of no use.
            Layout::Blocks { .. } => if data.len() as u64 == wanted { size } else { 0 },
        };
        if whole < size {
            // Cut off: it ends where it ends.
            self.bytes = first + whole;
            self.frames = self.frames.min(self.bytes / self.step);
        }
        let range = (at - first) as usize..whole.min(self.bytes - first) as usize;
        if range.is_empty() {
            return Ok(());
        }
        for (c, held) in self.held.iter_mut().enumerate() {
            match self.header.layout {
                Layout::Bytes => held.extend(data.iter().skip(c).step_by(channels as usize).skip(range.start).take(range.len())),
                Layout::Blocks { lsb_first } => {
                    let block = &data[c * size as usize..][range.clone()];
                    if lsb_first { held.extend(block.iter().map(|b| b.reverse_bits())) } else { held.extend(block) }
                }
            }
        }
        Ok(())
    }

    pub fn next(&mut self) -> Result<Option<Block>> {
        let frames = FRAMES.min(self.frames - self.next);
        if frames == 0 {
            return Ok(None);
        }
        let whole = frames.next_multiple_of(LANES as u64);
        self.fetch(self.first(self.next), self.first(self.next + whole - 1) + self.width())?;
        // Less, if the file turned out to be shorter.
        let frames = frames.min(self.frames.saturating_sub(self.next)) as usize;
        if frames == 0 {
            self.next = self.frames;
            return Ok(None);
        }
        let channels = self.held.len();
        let mut samples = vec![0; frames * channels];
        for (c, held) in self.held.iter().enumerate() {
            let step = self.step as usize;
            let out = samples[c..].chunks_mut(LANES * channels);
            let windows = held.windows((LENGTH + LANES - 1) * step).step_by(LANES * step);
            for (out, window) in out.zip(windows) {
                let mut sums = [0f32; LANES];
                for (i, bytes) in window.chunks_exact(step).enumerate() {
                    let from = LENGTH + LANES - 2 - i;
                    for (table, byte) in self.filter.iter().zip(bytes) {
                        let parts = &table[usize::from(*byte)][from..from + LANES];
                        sums.iter_mut().zip(parts).for_each(|(sum, part)| *sum += part);
                    }
                }
                out.iter_mut().step_by(channels).zip(sums).for_each(|(out, sum)| *out = super::sample(sum));
            }
        }
        self.next += frames as u64;
        Ok(Some(Block { format: self.format, samples }))
    }
}
