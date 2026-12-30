//! Carries bytes from a thread that waits for the network to one that must
//! never wait for long.

use std::collections::VecDeque;
use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use symphonia::core::io::MediaSource;

/// About a minute of radio.
const CAPACITY: usize = 1024 * 1024;
/// How soon a cancelled wait is noticed.
const TICK: Duration = Duration::from_millis(50);

/// Tells whoever is loading a song that nobody wants it any more.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    /// Wait, but not after a cancel.
    pub fn sleep(&self, time: Duration) {
        let until = Instant::now() + time;
        while !self.is_cancelled() && Instant::now() < until {
            std::thread::sleep(TICK.min(until.saturating_duration_since(Instant::now())));
        }
    }
    fn check(&self) -> Result<()> {
        // Not Interrupted: that would be tried again.
        if self.is_cancelled() { Err(Error::new(ErrorKind::ConnectionAborted, "no longer wanted")) } else { Ok(()) }
    }
}

/// Run `f` in a thread and wait for it, but not after a cancel. The thread
/// ends by its own timeouts then.
pub fn unless_cancelled<T: Send + 'static>(cancel: &Cancel, f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let (done, result) = mpsc::sync_channel(1);
    std::thread::Builder::new().name("connect".into()).spawn(move || drop(done.send(f())))?;
    loop {
        cancel.check()?;
        match result.recv_timeout(TICK) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Err(Error::other("loading failed")),
        }
    }
}

#[derive(Default)]
struct State {
    data: VecDeque<u8>,
    /// Set when no more data comes: Ok at the regular end.
    end: Option<std::result::Result<(), (ErrorKind, String)>>,
    /// The reader is gone.
    closed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Sender(Arc<Shared>);
pub struct Receiver {
    shared: Arc<Shared>,
    cancel: Cancel,
}

pub fn pipe(cancel: &Cancel) -> (Sender, Receiver) {
    let shared = Arc::new(Shared::default());
    (Sender(shared.clone()), Receiver { shared, cancel: cancel.clone() })
}

impl Sender {
    /// Waits while the pipe is full. False if nobody reads any more.
    pub fn send(&self, data: &[u8]) -> bool {
        let mut state = self.0.lock();
        while state.data.len() >= CAPACITY && !state.closed {
            state = self.0.wake.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.data.extend(data);
        self.0.wake.notify_all();
        !state.closed
    }
    pub fn is_closed(&self) -> bool {
        self.0.lock().closed
    }
    /// Wait, but not longer than the reader is there.
    pub fn sleep(&self, time: Duration) {
        let state = self.0.lock();
        let _ = self.0.wake.wait_timeout_while(state, time, |s| !s.closed);
    }
    pub fn finish(self, result: Result<()>) {
        self.0.lock().end = Some(result.map_err(|e| match e.kind() {
            // A lost line, not the end of the music.
            ErrorKind::UnexpectedEof => (ErrorKind::ConnectionReset, e.to_string()),
            kind => (kind, e.to_string()),
        }));
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.0.lock().end.get_or_insert(Err((ErrorKind::Other, "loading failed".into())));
        self.0.wake.notify_all();
    }
}

impl Read for Receiver {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        let mut state = self.shared.lock();
        loop {
            self.cancel.check()?;
            if !state.data.is_empty() || out.is_empty() {
                let n = state.data.read(out)?;
                self.shared.wake.notify_all();
                return Ok(n);
            }
            match &state.end {
                Some(Ok(())) => return Ok(0),
                Some(Err((kind, e))) => return Err(Error::new(*kind, e.clone())),
                None => state = self.shared.wake.wait_timeout(state, TICK).unwrap_or_else(|e| e.into_inner()).0,
            }
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.wake.notify_all();
    }
}

impl Seek for Receiver {
    fn seek(&mut self, _: SeekFrom) -> Result<u64> {
        Err(Error::new(ErrorKind::Unsupported, "a stream has no other place to go to"))
    }
}

impl MediaSource for Receiver {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}
