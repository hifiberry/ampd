//! An output that takes samples at the speed they would play, and drops them.

use super::{Output, Result};
use crate::decode::Format;
use std::time::{Duration, Instant};

const BUFFER: Duration = Duration::from_millis(200);

#[derive(Default)]
pub struct Null {
    format: Option<Format>,
    /// When everything written so far would have been heard.
    until: Option<Instant>,
}

impl Null {
    fn left(&self) -> Duration {
        self.until.map_or(Duration::ZERO, |u| u.saturating_duration_since(Instant::now()))
    }
}

impl Output for Null {
    fn open(&mut self, format: Format) -> Result<()> {
        self.format = Some(format);
        Ok(())
    }
    fn write(&mut self, samples: &[i32]) -> Result<()> {
        let Some(f) = self.format else { return Ok(()) };
        let length = Duration::from_secs_f64(samples.len() as f64 / (f64::from(f.rate) * f64::from(f.channels)).max(1.0));
        let now = Instant::now();
        self.until = Some(self.until.map_or(now, |u| u.max(now)) + length);
        std::thread::sleep(self.left().saturating_sub(BUFFER));
        Ok(())
    }
    fn delay(&mut self) -> u64 {
        self.format.map_or(0, |f| (self.left().as_secs_f64() * f64::from(f.rate)) as u64)
    }
    fn pause(&mut self, _pause: bool) -> Result<()> {
        Ok(())
    }
    fn discard(&mut self) {
        self.until = None;
    }
    fn drain(&mut self) {
        std::thread::sleep(self.left());
    }
    fn close(&mut self) {
        self.until = None;
    }
}
