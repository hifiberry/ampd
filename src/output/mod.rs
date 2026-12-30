//! Where samples go.

#[cfg(feature = "alsa-output")]
pub mod alsa;
mod null;
pub mod scale;

pub use null::Null;

use crate::decode::Format;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Error(pub String);
pub type Result<T> = std::result::Result<T, Error>;

/// A sound device. Used by one thread; every call but `write` and `drain`
/// returns at once.
pub trait Output: Send {
    /// Get ready for samples of this format. Called again when it changes.
    fn open(&mut self, format: Format) -> Result<()>;
    /// Blocks until the device has taken all of them.
    fn write(&mut self, samples: &[i32]) -> Result<()>;
    /// Frames taken but not heard yet.
    fn delay(&mut self) -> u64;
    fn pause(&mut self, pause: bool) -> Result<()>;
    /// Forget what was not heard yet.
    fn discard(&mut self);
    /// Wait until everything was heard.
    fn drain(&mut self);
    fn close(&mut self);
}

/// The volume of the whole system. ampd has none of its own.
pub trait Mixer: Send + Sync {
    /// In percent; None while the control cannot be read.
    fn volume(&self) -> Option<u8>;
    fn set_volume(&self, percent: u8) -> Result<()>;
    /// Call `f` whenever anyone changed the volume.
    fn on_change(&self, f: Box<dyn Fn() + Send>);
}
