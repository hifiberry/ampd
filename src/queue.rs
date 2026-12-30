//! The songs to play and which comes next. No I/O and no clock.

use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: u32,
    pub uri: String,
    /// The queue's version when this item or its position last changed.
    pub changed: u32,
}

/// A mode that can also be on for one song only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    On,
    Oneshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Modes {
    pub repeat: bool,
    pub random: bool,
    pub single: Mode,
    pub consume: Mode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("Bad song index")]
    BadPosition,
    #[error("No such song")]
    NoSuchId,
    #[error("Playlist is too large")]
    Full,
    #[error("Not seekable")]
    NotSeekable,
}
pub type Result<T> = std::result::Result<T, Error>;

/// Of all addresses together.
const MAX_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_LENGTH: usize = 100_000;

#[derive(Debug, Default)]
pub struct Queue {
    items: Vec<Item>,
    current: Option<u32>,
    modes: Modes,
    version: u32,
    last_id: u32,
    /// Ids in playing order while random is on, else empty. Between two rounds
    /// the song that ends the first is in front of the whole second round.
    order: Vec<u32>,
}

impl Queue {
    pub fn items(&self) -> &[Item] {
        &self.items
    }
    pub fn version(&self) -> u32 {
        self.version
    }
    pub fn modes(&self) -> Modes {
        self.modes
    }
    pub fn position(&self, id: u32) -> Result<usize> {
        self.items.iter().position(|i| i.id == id).ok_or(Error::NoSuchId)
    }
    pub fn get(&self, id: u32) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }
    /// The song that plays, or was stopped at.
    pub fn current(&self) -> Option<(usize, &Item)> {
        self.items.iter().enumerate().find(|(_, i)| Some(i.id) == self.current)
    }

    /// Mark what changed from position `from` to `to`.
    fn touch(&mut self, range: Range<usize>) {
        self.version = self.version.wrapping_add(1).max(1);
        let (version, len) = (self.version, self.items.len());
        for item in &mut self.items[range.start.min(len)..range.end.min(len)] {
            item.changed = version;
        }
    }

    fn check(&self, range: &Range<usize>) -> Result<()> {
        if range.start > range.end || range.end > self.items.len() { Err(Error::BadPosition) } else { Ok(()) }
    }

    /// Insert before position `at`, or append. Returns the first new id.
    pub fn insert(&mut self, uris: Vec<String>, at: Option<usize>) -> Result<u32> {
        let at = at.unwrap_or(self.items.len());
        self.check(&(at..at))?;
        if self.items.len() + uris.len() > MAX_LENGTH {
            return Err(Error::Full);
        }
        // Paths are short. Whoever sends long addresses could fill the memory.
        if uris.iter().any(|u| u.len() > 500) && self.items.iter().map(|i| &i.uri).chain(&uris).map(String::len).sum::<usize>() > MAX_BYTES {
            return Err(Error::Full);
        }
        let first = self.last_id + 1;
        let new: Vec<Item> = uris.into_iter().map(|uri| {
            self.last_id += 1;
            Item { id: self.last_id, uri, changed: 0 }
        }).collect();
        if new.is_empty() {
            return Ok(first);
        }
        if self.modes.random {
            // Anywhere among the songs still to come.
            let played = self.order.iter().position(|i| Some(*i) == self.current).map_or(0, |p| p + 1);
            let mut rest = self.order.split_off(played);
            rest.extend(new.iter().map(|i| i.id));
            rest.shuffle(&mut rand::rng());
            self.order.append(&mut rest);
        }
        self.items.splice(at..at, new);
        self.touch(at..usize::MAX);
        Ok(first)
    }

    pub fn remove(&mut self, range: Range<usize>) -> Result<()> {
        self.check(&range)?;
        if range.is_empty() {
            return Ok(());
        }
        // Whoever stops at a removed song goes on with the one after it.
        if let Some((at, _)) = self.current().filter(|(at, _)| range.contains(at)) {
            let next = if self.modes.random {
                let from = self.order.iter().position(|i| *i == self.items[at].id).unwrap_or(0);
                self.order[from..].iter().copied().find(|id| !self.items[range.clone()].iter().any(|i| i.id == *id))
            } else {
                self.items.get(range.end).map(|i| i.id)
            };
            self.current = next;
        }
        let gone: std::collections::HashSet<u32> = self.items.drain(range.clone()).map(|i| i.id).collect();
        self.order.retain(|id| !gone.contains(id));
        self.touch(range.start..usize::MAX);
        Ok(())
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.order.clear();
        self.current = None;
        self.touch(0..0);
    }

    /// Move the songs in `range` so that the first is at `to` afterwards.
    pub fn move_to(&mut self, range: Range<usize>, to: usize) -> Result<()> {
        self.check(&range)?;
        if to + range.len() > self.items.len() {
            return Err(Error::BadPosition);
        }
        let moved: Vec<Item> = self.items.drain(range.clone()).collect();
        let end = range.end.max(to + moved.len());
        self.items.splice(to..to, moved);
        self.touch(range.start.min(to)..end);
        Ok(())
    }

    pub fn swap(&mut self, a: usize, b: usize) -> Result<()> {
        if a.max(b) >= self.items.len() {
            return Err(Error::BadPosition);
        }
        self.items.swap(a, b);
        self.touch(a..a + 1);
        self.version = self.version.wrapping_sub(1);
        self.touch(b..b + 1);
        Ok(())
    }

    pub fn shuffle(&mut self, range: Range<usize>) -> Result<()> {
        self.check(&range)?;
        self.items[range.clone()].shuffle(&mut rand::rng());
        self.touch(range);
        Ok(())
    }

    pub fn set_modes(&mut self, modes: Modes) {
        let before = std::mem::replace(&mut self.modes, modes);
        if modes.random && !before.random {
            self.reorder();
        } else if modes.random && !modes.repeat && self.order.len() > self.items.len() {
            // The next round was decided already, and is not wanted any more:
            // this song is the last.
            let last = self.order.remove(0);
            self.order.retain(|i| *i != last);
            self.order.push(last);
        } else if !modes.random {
            self.order.clear();
        }
    }

    /// A new random order that starts with the current song.
    fn reorder(&mut self) {
        self.order = self.items.iter().map(|i| i.id).collect();
        self.order.shuffle(&mut rand::rng());
        if let Some(at) = self.order.iter().position(|i| Some(*i) == self.current) {
            self.order.swap(0, at);
        }
    }

    /// Make a song the current one because it was asked for.
    pub fn select(&mut self, id: u32) -> Result<()> {
        self.position(id)?;
        self.current = Some(id);
        if self.modes.random {
            // Everything else is still to come.
            self.reorder();
        }
        Ok(())
    }

    /// The song to start with when none is current.
    pub fn first(&self) -> Option<u32> {
        if self.modes.random { self.order.first().copied() } else { self.items.first().map(|i| i.id) }
    }

    fn step(&mut self) -> Option<u32> {
        let current = self.current?;
        if self.modes.random {
            let at = self.order.iter().position(|i| *i == current)?;
            if let Some(next) = self.order.get(at + 1) {
                return Some(*next);
            }
            if !self.modes.repeat {
                return None;
            }
            // Asking again must give the same answer, so the next round is
            // decided now and the current song stays in front of it.
            self.order.shuffle(&mut rand::rng());
            if self.order.len() > 1 && self.order[0] == current {
                self.order.swap(0, at);
            }
            self.order.insert(0, current);
            return Some(self.order[1]);
        }
        let at = self.position(current).ok()?;
        match self.items.get(at + 1) {
            Some(next) => Some(next.id),
            None if self.modes.repeat => self.items.first().map(|i| i.id),
            None => None,
        }
    }

    /// What follows when the current song ends by itself. Asking changes
    /// nothing one could see.
    pub fn upcoming(&mut self) -> Option<u32> {
        match (self.modes.single, self.modes.repeat) {
            (Mode::Off, _) => {
                let next = self.step();
                // Consumed songs do not come again.
                next.filter(|n| self.modes.consume == Mode::Off || Some(*n) != self.current)
            }
            (_, true) if self.modes.consume == Mode::Off => self.current,
            _ => None,
        }
    }

    /// What "next" goes to: a wish to hear another song, so single is ignored.
    pub fn following(&mut self) -> Option<u32> {
        let next = self.step();
        next.filter(|n| self.modes.consume == Mode::Off || Some(*n) != self.current)
    }

    pub fn previous(&self) -> Option<u32> {
        let current = self.current?;
        if self.modes.random {
            let at = self.order.iter().position(|i| *i == current)?;
            return Some(self.order[at.saturating_sub(1)]);
        }
        let at = self.position(current).ok()?;
        match at.checked_sub(1) {
            Some(before) => Some(self.items[before].id),
            None if self.modes.repeat => self.items.last().map(|i| i.id),
            None => Some(current),
        }
    }

    /// The current song was played and `next` follows; None at the end.
    /// Returns true if a mode switched itself off.
    pub fn advance(&mut self, next: Option<u32>) -> bool {
        let done = std::mem::replace(&mut self.current, next);
        if self.order.len() > self.items.len() && self.order.get(1).copied() == next {
            self.order.remove(0);
        }
        if self.modes.consume != Mode::Off
            && let Some(at) = done.filter(|d| Some(*d) != next).and_then(|d| self.position(d).ok()) {
                let _ = self.remove(at..at + 1);
            }
        let before = self.modes;
        for mode in [&mut self.modes.single, &mut self.modes.consume] {
            if *mode == Mode::Oneshot {
                *mode = Mode::Off;
            }
        }
        before != self.modes
    }

    /// Restore what a former run saved.
    pub fn restore(&mut self, uris: Vec<String>, current: Option<usize>, modes: Modes) {
        self.clear();
        let _ = self.insert(uris, None);
        self.current = current.and_then(|at| self.items.get(at)).map(|i| i.id);
        self.set_modes(modes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(n: usize, modes: Modes) -> Queue {
        let mut q = Queue::default();
        q.insert((0..n).map(|i| i.to_string()).collect(), None).unwrap();
        q.set_modes(modes);
        q
    }
    #[test]
    fn the_round_in_progress_is_the_last_without_repeat() {
        let on = Modes { random: true, repeat: true, ..Default::default() };
        let mut q = queue(4, on);
        assert_eq!(play(&mut q, 4).len(), 4);
        assert!(q.upcoming().is_some());
        q.set_modes(Modes { repeat: false, ..on });
        assert_eq!(q.upcoming(), None);
        q.set_modes(on);
        assert!(q.upcoming().is_some_and(|n| Some(n) != q.current));
        assert_eq!(q.order.len(), 5);
    }
    fn uris(q: &Queue) -> String {
        q.items().iter().map(|i| i.uri.as_str()).collect()
    }
    /// Play to the end or for `max` songs, as the player does.
    fn play(q: &mut Queue, max: usize) -> String {
        let mut out = String::new();
        if q.current().is_none() {
            q.current = q.first();
        }
        while let Some(uri) = q.current().map(|(_, i)| i.uri.clone()) {
            out += &uri;
            if out.len() == max {
                break;
            }
            let next = q.upcoming();
            assert_eq!(q.upcoming(), next, "asking twice gives the same answer");
            q.advance(next);
        }
        out
    }

    #[test]
    fn plays_in_order_and_repeats() {
        assert_eq!(play(&mut queue(3, Modes::default()), 9), "012");
        assert_eq!(play(&mut queue(3, Modes { repeat: true, ..Default::default() }), 7), "0120120");
    }

    #[test]
    fn single_stops_after_the_song_or_repeats_it() {
        let single = Modes { single: Mode::On, ..Default::default() };
        assert_eq!(play(&mut queue(3, single), 9), "0");
        assert_eq!(play(&mut queue(3, Modes { repeat: true, ..single }), 4), "0000");
        let once = Modes { single: Mode::Oneshot, repeat: true, ..Default::default() };
        assert_eq!(play(&mut queue(3, once), 5), "00120");
    }

    #[test]
    fn next_ignores_single() {
        let mut q = queue(3, Modes { single: Mode::On, repeat: true, ..Default::default() });
        q.select(1).unwrap();
        assert_eq!(q.following(), Some(2));
    }

    #[test]
    fn consume_removes_what_was_played() {
        let mut q = queue(3, Modes { consume: Mode::On, repeat: true, ..Default::default() });
        assert_eq!(play(&mut q, 9), "012");
        assert!(q.items().is_empty());
    }

    #[test]
    fn random_plays_every_song_once_per_round() {
        let mut q = queue(8, Modes { random: true, repeat: true, ..Default::default() });
        let heard = play(&mut q, 16);
        for round in [&heard[..8], &heard[8..]] {
            let mut songs: Vec<char> = round.chars().collect();
            songs.sort_unstable();
            songs.dedup();
            assert_eq!(songs.len(), 8, "{heard}");
        }
    }

    #[test]
    fn a_song_added_during_random_still_comes_once() {
        for _ in 0..20 {
            let mut q = queue(4, Modes { random: true, ..Default::default() });
            let start = play(&mut q, 2);
            q.insert(vec!["x".into()], Some(0)).unwrap();
            let rest = play(&mut q, 9);
            assert_eq!(rest.len(), 4, "{start} {rest}");
            assert!(rest.contains('x'));
        }
    }

    #[test]
    fn editing_keeps_the_current_song() {
        let mut q = queue(5, Modes::default());
        q.select(3).unwrap();
        q.move_to(0..2, 3).unwrap();
        assert_eq!(uris(&q), "23401");
        assert_eq!(q.current().unwrap().0, 0);
        q.swap(0, 4).unwrap();
        assert_eq!((uris(&q).as_str(), q.current().unwrap().0), ("13402", 4));
        q.insert(vec!["a".into()], Some(0)).unwrap();
        assert_eq!(q.current().unwrap().0, 5);
        q.remove(5..6).unwrap();
        assert!(q.current().is_none(), "nothing after the last song");
        q.select(q.items()[1].id).unwrap();
        q.remove(1..3).unwrap();
        assert_eq!(q.current().unwrap().1.uri, "4", "the one after the removed songs");
    }

    #[test]
    fn wrong_positions_change_nothing() {
        let mut q = queue(3, Modes::default());
        let v = q.version();
        assert_eq!(q.insert(vec!["x".into()], Some(4)), Err(Error::BadPosition));
        assert_eq!(q.remove(2..4), Err(Error::BadPosition));
        assert_eq!(q.move_to(0..2, 2), Err(Error::BadPosition));
        assert_eq!(q.swap(0, 3), Err(Error::BadPosition));
        assert_eq!(q.select(99), Err(Error::NoSuchId));
        assert_eq!((uris(&q).as_str(), q.version()), ("012", v));
    }

    #[test]
    fn only_what_moved_counts_as_changed() {
        let mut q = queue(5, Modes::default());
        let changed = |q: &Queue, v: u32| -> Vec<usize> {
            q.items().iter().enumerate().filter(|(_, i)| i.changed > v).map(|(at, _)| at).collect()
        };
        let v = q.version();
        q.swap(1, 3).unwrap();
        assert_eq!(changed(&q, v), [1, 3]);
        let v = q.version();
        q.move_to(3..4, 1).unwrap();
        assert_eq!(changed(&q, v), [1, 2, 3]);
        let v = q.version();
        q.remove(3..4).unwrap();
        assert_eq!(changed(&q, v), [3]);
    }
}
