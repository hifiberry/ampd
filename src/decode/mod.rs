//! From bytes to samples.
//!
//! Symphonia takes the containers apart and decodes most formats. AAC goes to
//! rusty_aac, because Symphonia leaves out the high half of HE-AAC, Opus to
//! ruopus, and AC-3 and E-AC-3 to filmcraft-ac3. Of Dolby Atmos in E-AC-3 that
//! is the 5.1 mix every such file has. Samples are 32 bit and fill the range
//! from the top, so whole-number formats pass through unchanged. DSD is turned
//! into PCM here, see [`dsd`].

mod dsd;
mod mp4;

use filmcraft_ac3::Decoder as Ac3Decoder;
use rusty_aac::AacDecoder;
use ruopus::OpusDecoder;
use std::error::Error as StdError;
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_AC3, CODEC_ID_EAC3, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not a format ampd can play")]
    Unsupported,
    #[error("cannot read the music: {0}")]
    Read(Box<dyn StdError + Send + Sync>),
}
pub type Result<T> = std::result::Result<T, Error>;

fn read(e: impl Into<Box<dyn StdError + Send + Sync>>) -> Error {
    Error::Read(e.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u32,
    /// Of the source; samples are always handed out with 32.
    pub bits: u32,
}

/// Interleaved samples.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub format: Format,
    pub samples: Vec<i32>,
}

enum Codec {
    Symphonia(Box<dyn AudioDecoder>),
    Aac(Box<AacDecoder>),
    Opus(Box<OpusDecoder>, u32),
    Ac3(Box<Ac3Decoder>),
}

/// Damaged packets in a row after which a song is given up.
const MAX_BAD_PACKETS: u32 = 50;

/// What a device could play. Anything else is damage, and would cost memory.
const MAX_RATE: u32 = 768_000;
const MAX_CHANNELS: u32 = 8;

/// A lossy decoder starting in the middle needs a moment to be right, so a
/// seek goes this much further back and leaves the start out.
const PREROLL_MS: u64 = 120;

pub struct Decoder(Kind);

enum Kind {
    Packets(Box<Packets>),
    Dsd(Box<dsd::Dsd>),
}

/// Every format whose files hold packets, or samples of PCM.
struct Packets {
    reader: Box<dyn FormatReader>,
    codec: Codec,
    params: AudioCodecParameters,
    track: u32,
    time_base: Option<TimeBase>,
    format: Format,
    duration_ms: Option<u64>,
    /// Decoded for the format, or ahead of a seek; handed out first.
    pending: Option<Block>,
    /// The time stamp of the first frame that is music, not padding.
    start: i64,
    /// Leave out what is before this time stamp, at the start and after a seek.
    from: Option<i64>,
    /// Leave out what is after this one.
    end: Option<i64>,
    bad: u32,
}

/// All that one packet holds: E-AC-3 may put several short frames in it, and
/// frames with more channels than 5.1, which the decoder passes over.
fn decode_ac3(decoder: &mut Ac3Decoder, mut data: &[u8]) -> filmcraft_ac3::Result<(u32, u32, Vec<i32>)> {
    let (mut rate, mut width, mut samples) = (0, 0, Vec::new());
    while !data.is_empty() {
        let size = filmcraft_ac3::parse_header(data)?.frame_bytes;
        let frame = decoder.decode(data)?;
        data = data.get(size..).unwrap_or_default();
        let Some(first) = frame.channels.first() else { continue };
        if width != 0 && (rate, width) != (frame.header.sample_rate, frame.channels.len()) {
            return Err(filmcraft_ac3::Error::Invalid("the format changes within a packet"));
        }
        (rate, width) = (frame.header.sample_rate, frame.channels.len());
        for i in 0..first.len() {
            samples.extend(frame.channels.iter().map(|c| sample(c[i])));
        }
    }
    Ok((rate, width as u32, samples))
}

fn sample(s: f32) -> i32 {
    // `as` limits what is out of range.
    (f64::from(s) * 2_147_483_648.0) as i32
}

fn to_i32(samples: &[f32]) -> Vec<i32> {
    samples.iter().map(|s| sample(*s)).collect()
}

impl Codec {
    fn new(p: &AudioCodecParameters) -> Result<Codec> {
        let channels = p.channels.as_ref().map_or(2, |c| c.count());
        match p.codec {
            CODEC_ID_AAC => {
                let config = match &p.extra_data {
                    Some(data) if data.len() >= 2 => data.to_vec(),
                    // A bare stream has no configuration: AAC-LC, and the
                    // decoder finds out about HE-AAC by itself.
                    _ => {
                        let rate = p.sample_rate.and_then(rusty_aac::sf_index_for_rate).ok_or(Error::Unsupported)?;
                        vec![(2 << 3) | (rate >> 1), (rate << 7) | ((channels as u8) << 3)]
                    }
                };
                Ok(Codec::Aac(Box::new(AacDecoder::with_config_bytes(&config).map_err(|e| read(e.to_string()))?)))
            }
            CODEC_ID_OPUS => {
                let decoder = OpusDecoder::try_with_rate(48_000, channels).map_err(|_| Error::Unsupported)?;
                Ok(Codec::Opus(Box::new(decoder), channels as u32))
            }
            CODEC_ID_AC3 | CODEC_ID_EAC3 => Ok(Codec::Ac3(Box::default())),
            _ => symphonia::default::get_codecs()
                .make_audio_decoder(p, &AudioDecoderOptions::default())
                .map(Codec::Symphonia)
                .map_err(|_| Error::Unsupported),
        }
    }

    /// None for a packet that is damaged. Frames the encoder added are cut.
    fn decode(&mut self, packet: &Packet, bits: u32) -> Option<Block> {
        let (rate, channels, mut samples) = match self {
            Codec::Symphonia(decoder) => match decoder.decode(packet) {
                Ok(buffer) => {
                    let mut samples = Vec::new();
                    buffer.copy_to_vec_interleaved(&mut samples);
                    let spec = buffer.spec();
                    let format = Format { rate: spec.rate(), channels: spec.channels().count() as u32, bits };
                    // Symphonia has cut it already.
                    return Some(Block { format, samples });
                }
                // Whatever it says, the file was read: only this packet is bad.
                Err(e) => {
                    log::debug!("damaged packet: {e}");
                    return None;
                }
            },
            Codec::Aac(decoder) => match decoder.decode(&packet.data, None) {
                Ok(audio) => (audio.sample_rate, u32::from(audio.channels), to_i32(&audio.samples)),
                Err(e) => {
                    log::debug!("damaged packet: {e}");
                    return None;
                }
            },
            Codec::Opus(decoder, channels) => match decoder.decode_packet(&packet.data) {
                Ok(samples) => (48_000, *channels, to_i32(&samples)),
                Err(e) => {
                    log::debug!("damaged packet: {e:?}");
                    return None;
                }
            },
            Codec::Ac3(decoder) => match decode_ac3(decoder, &packet.data) {
                Ok(decoded) => decoded,
                Err(e) => {
                    log::debug!("damaged packet: {e}");
                    return None;
                }
            },
        };
        let width = channels.max(1) as usize;
        let end = samples.len().saturating_sub(packet.trim_end.get() as usize * width);
        samples.truncate(end);
        samples.drain(..(packet.trim_start.get() as usize * width).min(end));
        Some(Block { format: Format { rate, channels, bits }, samples })
    }
}

impl Decoder {
    /// `extension` helps to tell the format; the content decides.
    pub fn open(source: Box<dyn MediaSource>, extension: Option<&str>) -> Result<Decoder> {
        let mut source = Some(source);
        let kind = match (dsd::Dsd::open(&mut source)?, source) {
            (Some(dsd), _) => Kind::Dsd(Box::new(dsd)),
            (None, Some(source)) => Kind::Packets(Box::new(Packets::open(source, extension)?)),
            (None, None) => return Err(Error::Unsupported),
        };
        Ok(Decoder(kind))
    }

    pub fn format(&self) -> Format {
        match &self.0 {
            Kind::Packets(p) => p.format,
            Kind::Dsd(d) => d.format(),
        }
    }

    /// None if the source does not say, such as a radio station.
    pub fn duration_ms(&self) -> Option<u64> {
        match &self.0 {
            Kind::Packets(p) => p.duration_ms,
            Kind::Dsd(d) => Some(d.duration_ms()),
        }
    }

    /// The next samples, or None at the end.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Block>> {
        match &mut self.0 {
            Kind::Packets(p) => p.next(),
            Kind::Dsd(d) => d.next(),
        }
    }

    pub fn seek(&mut self, to_ms: u64) -> Result<()> {
        match &mut self.0 {
            Kind::Packets(p) => p.seek(to_ms),
            Kind::Dsd(d) => {
                d.seek(to_ms);
                Ok(())
            }
        }
    }
}

impl Packets {
    fn open(mut source: Box<dyn MediaSource>, extension: Option<&str>) -> Result<Packets> {
        let mut hint = Hint::new();
        if let Some(e) = extension {
            hint.with_extension(e);
        }
        let is_mp4 = extension.is_some_and(|e| ["m4a", "m4b", "mp4"].iter().any(|m| m.eq_ignore_ascii_case(e)));
        let mp4 = if is_mp4 && source.is_seekable() { mp4::music(&mut source).map_err(read)? } else { None };
        let stream = MediaSourceStream::new(source, Default::default());
        let reader = symphonia::default::get_probe()
            .probe(&hint, stream, FormatOptions::default(), MetadataOptions::default())
            .map_err(|e| match e {
                SymphoniaError::Unsupported(_) => Error::Unsupported,
                e => read(e),
            })?;
        let track = reader.default_track(TrackType::Audio).ok_or(Error::Unsupported)?;
        let params = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or(Error::Unsupported)?.clone();
        let length = match mp4 {
            Some(mp4::Music { start, end: Some(end) }) => u64::try_from(end - start).ok(),
            _ => track.duration.map(|d| d.get()),
        };
        let duration_ms = track.time_base.zip(length)
            .map(|(base, d)| u128::from(d) * 1000 * u128::from(base.numer.get()) / u128::from(base.denom.get()))
            .map(|ms| ms as u64);
        let start = match (params.codec, mp4) {
            (_, Some(m)) => m.start,
            (CODEC_ID_OPUS, None) => track.delay.unwrap_or(0).into(),
            // Symphonia has cut it, and counts time from the music.
            _ => 0,
        };
        let mut decoder = Packets {
            track: track.id,
            time_base: track.time_base,
            start,
            from: (start > 0).then_some(start),
            end: mp4.and_then(|m| m.end),
            codec: Codec::new(&params)?,
            format: Format { rate: 0, channels: 0, bits: params.bits_per_sample.unwrap_or(16) },
            params,
            reader,
            duration_ms,
            pending: None,
            bad: 0,
        };
        // Only decoded audio tells the format for certain: HE-AAC has twice
        // the rate its container says.
        let first = decoder.next()?.ok_or(Error::Unsupported)?;
        decoder.format = first.format;
        decoder.pending = Some(first);
        Ok(decoder)
    }

    fn next(&mut self) -> Result<Option<Block>> {
        if let Some(block) = self.pending.take() {
            return Ok(Some(block));
        }
        loop {
            let packet = match self.reader.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(None),
                // A file that was cut off ends where it ends.
                Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(SymphoniaError::ResetRequired) => {
                    self.next_stream()?;
                    continue;
                }
                // Damage between packets, as where a station was cut.
                Err(e @ (SymphoniaError::DecodeError(_) | SymphoniaError::Unsupported(_))) => {
                    log::debug!("damaged stream: {e}");
                    self.damaged()?;
                    continue;
                }
                Err(e) => return Err(read(e)),
            };
            if packet.track_id != self.track {
                continue;
            }
            let Some(mut block) = self.codec.decode(&packet, self.format.bits) else {
                self.damaged()?;
                continue;
            };
            self.bad = 0;
            if block.samples.is_empty() {
                continue;
            }
            if !(1..=MAX_RATE).contains(&block.format.rate) || !(1..=MAX_CHANNELS).contains(&block.format.channels) {
                return Err(Error::Unsupported);
            }
            let width = block.format.channels.max(1) as usize;
            let frames = (block.samples.len() / width) as u64;
            let mut cut = 0;
            if let Some(end) = self.end {
                let keep = self.frames(end.saturating_sub(packet.pts.get()), block.format.rate).min(frames);
                block.samples.truncate(keep as usize * width);
            }
            let frames = (block.samples.len() / width) as u64;
            if let Some(from) = self.from {
                cut = self.frames(from.saturating_sub(packet.pts.get()), block.format.rate).min(frames);
                if cut < frames {
                    self.from = None;
                }
            }
            block.samples.drain(..cut as usize * width);
            if !block.samples.is_empty() {
                return Ok(Some(block));
            }
        }
    }

    fn damaged(&mut self) -> Result<()> {
        self.bad += 1;
        if self.bad > MAX_BAD_PACKETS { Err(read("too many damaged packets")) } else { Ok(()) }
    }

    /// An Ogg station starts a new stream with each song, and its clock anew.
    fn next_stream(&mut self) -> Result<()> {
        // The reader keeps the tags of every song, with their pictures.
        while self.reader.metadata().pop().is_some() {}
        let track = self.reader.default_track(TrackType::Audio).ok_or(Error::Unsupported)?;
        self.params = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or(Error::Unsupported)?.clone();
        (self.track, self.time_base) = (track.id, track.time_base);
        self.start = if self.params.codec == CODEC_ID_OPUS { track.delay.unwrap_or(0).into() } else { 0 };
        self.from = (self.start > 0).then_some(self.start);
        self.end = None;
        self.codec = Codec::new(&self.params)?;
        Ok(())
    }

    /// `ticks` of the track's clock in frames; 0 if negative.
    fn frames(&self, ticks: i64, rate: u32) -> u64 {
        self.time_base.map_or(0, |base| {
            (ticks.max(0) as u128 * u128::from(base.numer.get()) * u128::from(rate) / u128::from(base.denom.get())) as u64
        })
    }

    fn seek(&mut self, to_ms: u64) -> Result<()> {
        let track_id = self.track;
        // Longer than any music, and short enough to calculate with.
        let to_ms = to_ms.min(1 << 40);
        let to = |ms: u64| SeekTo::Time { time: Time::from_millis(ms as i64), track_id: Some(track_id) };
        self.reader.seek(SeekMode::Accurate, to(to_ms.saturating_sub(PREROLL_MS))).map_err(read)?;
        match &mut self.codec {
            Codec::Symphonia(decoder) => decoder.reset(),
            _ => self.codec = Codec::new(&self.params)?,
        }
        self.pending = None;
        self.from = self.time_base.map(|base| {
            self.start + (u128::from(to_ms) * u128::from(base.denom.get()) / (1000 * u128::from(base.numer.get()))) as i64
        });
        Ok(())
    }
}
