//! What a percentage of volume means on a mixer control.
//!
//! The curve alsamixer uses, and audiocontrol too, so that every program
//! shows the same number for the same loudness.

/// Up to this range, steps of decibels sound even enough.
const LINEAR_RANGE: i64 = 2400;
/// ALSA's level for "mute", in hundredths of a decibel.
const MUTE: i64 = -9_999_999;

/// Levels in hundredths of a decibel, or plain steps if the control has none.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scale {
    pub min: i64,
    pub max: i64,
    pub decibels: bool,
}

impl Scale {
    fn linear(&self) -> bool {
        !self.decibels || self.max - self.min <= LINEAR_RANGE
    }

    /// Loudness at the lower end, as a part of that at the upper end.
    fn floor(&self) -> f64 {
        if self.min <= MUTE { 0.0 } else { 10f64.powf((self.min - self.max) as f64 / 6000.0) }
    }

    pub fn percent(&self, level: i64) -> u8 {
        let part = if self.max <= self.min {
            0.0
        } else if self.linear() {
            (level - self.min) as f64 / (self.max - self.min) as f64
        } else {
            let loudness = 10f64.powf((level - self.max) as f64 / 6000.0);
            (loudness - self.floor()) / (1.0 - self.floor())
        };
        (part * 100.0).round().clamp(0.0, 100.0) as u8
    }

    pub fn level(&self, percent: u8) -> i64 {
        match percent {
            0 => self.min,
            100.. => self.max,
            p => {
                let part = f64::from(p) / 100.0;
                if self.linear() {
                    self.min + (part * (self.max - self.min) as f64).round() as i64
                } else {
                    let loudness = part * (1.0 - self.floor()) + self.floor();
                    (6000.0 * loudness.log10()).round() as i64 + self.max
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_is_half_as_loud_not_half_the_decibels() {
        // The control of many HiFiBerry cards: -103.5 to 0 dB, then mute.
        let card = Scale { min: -10350, max: 0, decibels: true };
        assert_eq!((card.level(0), card.level(100)), (-10350, 0));
        assert!((-1800..-1700).contains(&card.level(50)), "{}", card.level(50));
    }

    #[test]
    fn every_percent_reads_back_as_itself() {
        for scale in [
            Scale { min: -10350, max: 0, decibels: true }, Scale { min: MUTE, max: 0, decibels: true },
            Scale { min: -2000, max: 0, decibels: true }, Scale { min: 0, max: 255, decibels: false },
            Scale { min: 0, max: 100, decibels: false },
        ] {
            for p in 0..=100 {
                assert_eq!(scale.percent(scale.level(p)), p, "{scale:?}");
            }
        }
    }

    #[test]
    fn a_control_without_a_range_does_no_harm() {
        let odd = Scale { min: 5, max: 5, decibels: false };
        assert_eq!((odd.percent(5), odd.level(50)), (0, 5));
    }
}
