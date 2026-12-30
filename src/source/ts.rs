//! Takes the sound out of an MPEG transport stream, the older wrapping of HLS.

const PACKET: usize = 188;

#[derive(Default)]
pub struct Demuxer {
    /// A packet that is not complete yet.
    rest: Vec<u8>,
    map: Option<u16>,
    sound: Option<(u16, &'static str)>,
}

impl Demuxer {
    pub fn is_ts(data: &[u8]) -> bool {
        data.first() == Some(&0x47) && data.get(PACKET).is_none_or(|b| *b == 0x47)
    }

    /// The file extension of what is inside, once it is known.
    pub fn kind(&self) -> Option<&'static str> {
        self.sound.map(|(_, kind)| kind)
    }

    /// The sound in this data.
    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        self.rest.extend(data);
        let all = std::mem::take(&mut self.rest);
        let mut at = 0;
        while at + PACKET <= all.len() {
            if all[at] != 0x47 {
                at += 1;
                continue;
            }
            self.packet(&all[at..at + PACKET], &mut out);
            at += PACKET;
        }
        self.rest = all[at..].to_vec();
        out
    }

    fn packet(&mut self, p: &[u8], out: &mut Vec<u8>) -> Option<()> {
        let id = u16::from(p[1] & 0x1f) << 8 | u16::from(p[2]);
        let start = p[1] & 0x40 != 0;
        // Bit 5: something stands before the content. Bit 4: there is content.
        let at = if p[3] & 0x20 != 0 { 5 + usize::from(p[4]) } else { 4 };
        let content = p.get(at..).filter(|_| p[3] & 0x10 != 0)?;
        if id == 0 && start {
            // The programs. The first that is one, not the network's data.
            let section = section(content)?;
            let program = section.get(8..section.len().checked_sub(4)?)?.as_chunks::<4>().0.iter().find(|c| c[..2] != [0, 0])?;
            self.map = Some(u16::from(program[2] & 0x1f) << 8 | u16::from(program[3]));
        } else if Some(id) == self.map && start {
            let section = section(content)?;
            let end = section.len().checked_sub(4)?;
            let mut at = 12 + (usize::from(*section.get(10)? & 0x0f) << 8 | usize::from(*section.get(11)?));
            while at + 5 <= end {
                let kind = match section[at] {
                    0x0f => Some("aac"),
                    0x03 | 0x04 => Some("mp3"),
                    _ => None,
                };
                if let Some(kind) = kind {
                    self.sound = Some((u16::from(section[at + 1] & 0x1f) << 8 | u16::from(section[at + 2]), kind));
                    break;
                }
                at += 5 + (usize::from(section[at + 3] & 0x0f) << 8 | usize::from(section[at + 4]));
            }
        } else if self.sound.is_some_and(|(sound, _)| sound == id) {
            let skip = if start && content.starts_with(&[0, 0, 1]) { 9 + usize::from(*content.get(8)?) } else { 0 };
            out.extend(content.get(skip..)?);
        }
        Some(())
    }
}

/// A table that fits into its packet, as those with one program do.
fn section(content: &[u8]) -> Option<&[u8]> {
    let table = content.get(1 + usize::from(*content.first()?)..)?;
    let length = usize::from(*table.get(1)? & 0x0f) << 8 | usize::from(*table.get(2)?);
    table.get(..3 + length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sound_comes_out_as_it_went_in() {
        let ts = include_bytes!("../../tests/fixtures/tone.ts");
        assert!(Demuxer::is_ts(ts));
        let mut whole = Demuxer::default();
        let sound = whole.feed(ts);
        assert_eq!(whole.kind(), Some("aac"));
        assert_eq!(sound[..2], [0xff, 0xf1], "the start of an AAC frame");
        // Each frame says how long it is: walking them must end at the end.
        let (mut at, mut frames) = (0, 0);
        while at < sound.len() {
            assert_eq!(sound[at], 0xff, "frame {frames}");
            at += usize::from(sound[at + 3] & 3) << 11 | usize::from(sound[at + 4]) << 3 | usize::from(sound[at + 5]) >> 5;
            frames += 1;
        }
        assert_eq!(at, sound.len());
        assert!(frames >= 22);
        for size in [1, 100, 187, 189, 1000] {
            let mut parts = Demuxer::default();
            assert_eq!(ts.chunks(size).flat_map(|c| parts.feed(c)).collect::<Vec<_>>(), sound);
        }
    }

    #[test]
    fn nonsense_does_no_harm() {
        let mut seed = 1u32;
        let noise: Vec<u8> = (0..200_000).map(|i| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if i % PACKET == 0 { 0x47 } else if i % PACKET < 3 { (seed >> 24) as u8 & 0x40 } else { (seed >> 24) as u8 }
        }).collect();
        Demuxer::default().feed(&noise);
    }
}
