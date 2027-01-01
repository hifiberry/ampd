//! What each command does.

use super::*;
use crate::library::{Entry, Filter, Sort, Tag, Track};
use crate::player::{State, Status};
use crate::protocol::{boolean, filter, iso, number, range, seconds, tag, Result};
use crate::queue::{self, Item, Mode, Modes};
use crate::replay_gain;
use std::ops::Range;

impl From<queue::Error> for Ack {
    fn from(e: queue::Error) -> Ack {
        let code = match e {
            queue::Error::BadPosition => Code::Argument,
            queue::Error::NoSuchId => Code::NoExist,
            queue::Error::Full => Code::TooLarge,
            queue::Error::NotSeekable => Code::PlayerSync,
        };
        Ack::new(code, e.to_string())
    }
}
impl From<crate::library::Error> for Ack {
    fn from(e: crate::library::Error) -> Ack {
        log::error!("library: {e}");
        Ack::new(Code::System, e.to_string())
    }
}

const NONE: Permissions = Permissions::NONE;
const READ: Permissions = Permissions::READ;
const ADD: Permissions = Permissions::ADD;
const PLAYER: Permissions = Permissions::PLAYER;
const CONTROL: Permissions = Permissions::CONTROL;
const ADMIN: Permissions = Permissions::ADMIN;
const ANY: usize = usize::MAX;

/// Name, permission needed, fewest and most arguments.
const COMMANDS: &[(&str, Permissions, usize, usize)] = &[
    ("add", ADD, 1, 2),
    ("addid", ADD, 1, 2),
    ("albumart", READ, 2, 2),
    ("binarylimit", NONE, 1, 1),
    ("clear", PLAYER, 0, 0),
    ("clearerror", PLAYER, 0, 0),
    ("close", NONE, 0, 0),
    ("commands", NONE, 0, 0),
    ("config", ADMIN, 0, 0),
    ("consume", PLAYER, 1, 1),
    ("count", READ, 1, ANY),
    ("currentsong", READ, 0, 0),
    ("decoders", READ, 0, 0),
    ("delete", PLAYER, 1, 1),
    ("deleteid", PLAYER, 1, 1),
    ("find", READ, 1, ANY),
    ("findadd", ADD, 1, ANY),
    ("getvol", READ, 0, 0),
    ("kill", ADMIN, 0, 0),
    ("list", READ, 1, ANY),
    ("listall", READ, 0, 1),
    ("listallinfo", READ, 0, 1),
    ("listpartitions", READ, 0, 0),
    ("listplaylist", READ, 1, 2),
    ("listplaylistinfo", READ, 1, 2),
    ("listplaylists", READ, 0, 0),
    ("load", ADD, 1, 3),
    ("lsinfo", READ, 0, 1),
    ("move", PLAYER, 2, 2),
    ("moveid", PLAYER, 2, 2),
    ("next", PLAYER, 0, 0),
    ("notcommands", NONE, 0, 0),
    ("outputs", READ, 0, 0),
    ("password", NONE, 1, 1),
    ("pause", PLAYER, 0, 1),
    ("ping", NONE, 0, 0),
    ("play", PLAYER, 0, 1),
    ("playid", PLAYER, 0, 1),
    ("playlistadd", CONTROL, 2, 3),
    ("playlistclear", CONTROL, 1, 1),
    ("playlistdelete", CONTROL, 2, 2),
    ("playlistfind", READ, 1, ANY),
    ("playlistid", READ, 0, 1),
    ("playlistinfo", READ, 0, 1),
    ("playlistlength", READ, 1, 1),
    ("playlistmove", CONTROL, 3, 3),
    ("playlistsearch", READ, 1, ANY),
    ("plchanges", READ, 1, 2),
    ("plchangesposid", READ, 1, 2),
    ("previous", PLAYER, 0, 0),
    ("random", PLAYER, 1, 1),
    ("readpicture", READ, 2, 2),
    ("repeat", PLAYER, 1, 1),
    ("replay_gain_mode", PLAYER, 1, 1),
    ("replay_gain_status", READ, 0, 0),
    ("rename", CONTROL, 2, 2),
    ("rescan", CONTROL, 0, 1),
    ("rm", CONTROL, 1, 1),
    ("save", CONTROL, 1, 2),
    ("search", READ, 1, ANY),
    ("searchadd", ADD, 1, ANY),
    ("searchaddpl", CONTROL, 2, ANY),
    ("searchcount", READ, 1, ANY),
    ("seek", PLAYER, 2, 2),
    ("seekcur", PLAYER, 1, 1),
    ("seekid", PLAYER, 2, 2),
    ("setvol", PLAYER, 1, 1),
    ("shuffle", PLAYER, 0, 1),
    ("single", PLAYER, 1, 1),
    ("stats", READ, 0, 0),
    ("status", READ, 0, 0),
    ("sticker", ADMIN, 3, 7),
    ("stop", PLAYER, 0, 0),
    ("swap", PLAYER, 2, 2),
    ("swapid", PLAYER, 2, 2),
    ("tagtypes", NONE, 0, ANY),
    ("update", CONTROL, 0, 1),
    ("urlhandlers", READ, 0, 0),
    ("volume", PLAYER, 1, 1),
];

fn no_such_song() -> Ack {
    Ack::new(Code::NoExist, "No such song")
}
fn no_such_directory() -> Ack {
    Ack::new(Code::NoExist, "No such directory")
}
fn too_large(n: &str) -> Ack {
    Ack::argument(format!("Number too large: {n}"))
}

fn mode(s: &str) -> Result<Mode> {
    if s == "oneshot" { Ok(Mode::Oneshot) } else { boolean(s).map(|on| if on { Mode::On } else { Mode::Off }) }
}
fn show(mode: Mode) -> &'static str {
    match mode {
        Mode::Off => "0",
        Mode::On => "1",
        Mode::Oneshot => "oneshot",
    }
}

/// A range within a list, or an error if it starts outside.
fn within(range: Range<usize>, len: usize) -> Result<Range<usize>> {
    let single = range.end == range.start.wrapping_add(1);
    if range.start > len || (single && range.start == len) {
        return Err(queue::Error::BadPosition.into());
    }
    Ok(range.start..range.end.min(len))
}

/// `+N` and `-N` count from the current song: after and before it.
fn position(s: &str, status: &Status) -> Result<usize> {
    let current = || status.song.map(|(at, _)| at).ok_or_else(|| Ack::new(Code::PlayerSync, "No current song"));
    let at = match s.split_at_checked(1) {
        Some(("+", n)) => (current()? + 1).saturating_add(number::<u32>(n)? as usize),
        Some(("-", n)) => current()?.checked_sub(number::<u32>(n)? as usize).ok_or_else(|| too_large(s))?,
        _ => number::<u32>(s)? as usize,
    };
    if at > status.queue_length { Err(too_large(s)) } else { Ok(at) }
}

struct Search {
    filter: Filter,
    sort: (Sort, bool),
    window: Range<usize>,
    position: Option<String>,
}

/// The arguments of `find` and its relatives: a filter, then options.
fn search(mut args: &[String], fold: bool) -> Result<Search> {
    let (mut sort, mut window, mut position) = ((Sort::Path, false), 0..usize::MAX, None);
    while let [rest @ .., name, value] = args {
        // An odd number means the option's name is a tag's value.
        match name.as_str() {
            "window" => window = range(value)?,
            "position" => position = Some(value.clone()),
            "sort" => {
                let (key, down) = value.strip_prefix('-').map_or((value.as_str(), false), |k| (k, true));
                let key = if key.eq_ignore_ascii_case("last-modified") { Sort::Modified } else { Sort::Tag(tag(key)?) };
                sort = (key, down);
            }
            _ => break,
        }
        args = rest;
    }
    Ok(Search { filter: filter(args, fold)?, sort, window, position })
}

impl Server {
    /// Run a command. Returns its name as errors give it, which is empty for
    /// one that does not exist.
    pub(super) fn command(&self, words: &[String], client: &mut Client, out: &mut Out) -> (String, Result<()>) {
        let Some((name, args)) = words.split_first() else {
            return (String::new(), Err(Ack::new(Code::Unknown, "No command given")));
        };
        let Some((_, needed, least, most)) = COMMANDS.iter().find(|c| c.0 == name) else {
            return (String::new(), Err(Ack::new(Code::Unknown, format!("unknown command \"{name}\""))));
        };
        if !matches!(name.as_str(), "albumart" | "readpicture") {
            client.cover = None;
        }
        let result = if !client.permissions.contains(*needed) {
            Err(Ack::new(Code::Permission, format!("you don't have permission for \"{name}\"")))
        } else if args.len() < *least {
            Err(Ack::argument(format!("too few arguments for \"{name}\"")))
        } else if args.len() > *most {
            Err(Ack::argument(format!("too many arguments for \"{name}\"")))
        } else {
            self.run(name, args, client, out)
        };
        (name.clone(), result)
    }

    fn run(&self, name: &str, args: &[String], client: &mut Client, out: &mut Out) -> Result<()> {
        let arg = |at: usize| args.get(at).map(String::as_str);
        let first = arg(0).unwrap_or_default();
        let second = arg(1).unwrap_or_default();
        let player = &self.player;
        match name {
            "ping" => {}
            "close" => client.close = true,
            "kill" => {
                log::info!("a client ended ampd");
                self.kill.notify_one();
                client.close = true;
            }
            "password" => {
                let known = self.access.passwords.iter().find(|(p, _)| p == first);
                client.permissions = known.ok_or_else(|| Ack::new(Code::Password, "incorrect password"))?.1;
            }
            "commands" | "notcommands" => {
                for (command, needed, ..) in COMMANDS {
                    if client.permissions.contains(*needed) == (name == "commands") {
                        out.pair("command", command);
                    }
                }
            }
            "config" => {
                if !client.local {
                    return Err(Ack::new(Code::Permission, "Command only permitted to local clients"));
                }
                out.pair("music_directory", self.lib.music_dir().display());
            }
            "binarylimit" => {
                client.binary_limit = match number::<u32>(first)? as usize {
                    n if n < 64 => return Err(Ack::argument("Value too small")),
                    n => n.min(1024 * 1024),
                }
            }
            "tagtypes" => tag_types(args, client, out)?,
            "urlhandlers" => out.push("handler: http://\nhandler: https://\n"),
            "decoders" => {
                for (plugin, suffixes, types) in DECODERS {
                    out.pair("plugin", plugin);
                    suffixes.iter().for_each(|s| out.pair("suffix", s));
                    types.iter().for_each(|t| out.pair("mime_type", t));
                }
            }
            "outputs" => out.push("outputid: 0\noutputname: default\nplugin: alsa\noutputenabled: 1\n"),
            "listpartitions" => out.pair("partition", "default"),
            "replay_gain_status" => out.pair("replay_gain_mode", player.replay_gain().mode.name()),
            "replay_gain_mode" => {
                let mode = replay_gain::Mode::parse(first).ok_or_else(|| Ack::argument("Unrecognized replay gain mode"))?;
                player.set_replay_gain(replay_gain::Settings { mode, ..player.replay_gain() });
            }
            "sticker" => {
                let (lines, changed) = self.stickers.command(args, |uri| Ok(self.lib.song(uri)?.is_some()))?;
                lines.iter().for_each(|(key, value)| out.pair(key, value));
                if changed {
                    self.tell("sticker");
                }
            }

            "listplaylists" => self.playlist_names(out),
            "listplaylist" | "listplaylistinfo" => {
                let songs = self.playlists.read(first)?;
                let range = within(arg(1).map_or(Ok(0..usize::MAX), range)?, songs.len())?;
                for uri in &songs[range] {
                    match self.lib.song(uri)?.filter(|_| name == "listplaylistinfo") {
                        Some(track) => song(&track, client, out),
                        None => out.pair("file", uri),
                    }
                }
            }
            "playlistlength" => {
                let songs = self.playlists.read(first)?;
                let mut length = 0;
                for uri in &songs {
                    length += self.lib.song(uri)?.map_or(0, |t| t.duration_ms);
                }
                out.pair("songs", songs.len());
                out.pair("playtime", length.div_ceil(1000));
            }
            "load" => {
                let songs = if first.contains("://") {
                    address(first)?;
                    vec![first.to_string()]
                } else {
                    let songs = self.playlists.read(first)?;
                    let range = within(arg(1).map_or(Ok(0..usize::MAX), range)?, songs.len())?;
                    self.playable(&songs[range])?
                };
                self.insert(songs, arg(2))?;
            }
            "save" => {
                let mut songs = player.queue(|q| q.items().iter().map(|i| i.uri.clone()).collect::<Vec<_>>());
                let exists = self.playlists.exists(first)?;
                match second {
                    "" | "create" if exists => return Err(Ack::new(Code::Exist, "Playlist already exists")),
                    "append" | "replace" if !exists => return Err(Ack::new(Code::NoExist, "No such playlist")),
                    "append" => songs.splice(0..0, self.playlists.read(first)?).for_each(drop),
                    "" | "create" | "replace" => {}
                    _ => return Err(Ack::argument("Unrecognized save mode, expected one of 'create', 'append', 'replace'")),
                }
                self.keep_playlist(first, &songs)?;
            }
            "playlistadd" | "searchaddpl" => {
                let more = if name == "searchaddpl" {
                    let q = search(&args[1..], true)?;
                    self.found(&q)?
                } else if second.contains("://") {
                    address(second)?;
                    vec![second.to_string()]
                } else {
                    let songs = self.lib.paths(second.trim_matches('/'))?;
                    if songs.is_empty() {
                        return Err(no_such_directory());
                    }
                    songs
                };
                let mut songs = if self.playlists.exists(first)? { self.playlists.read(first)? } else { Vec::new() };
                let at = match arg(2).filter(|_| name == "playlistadd") {
                    Some(at) => number::<u32>(at)? as usize,
                    None => songs.len(),
                };
                if at > songs.len() {
                    return Err(queue::Error::BadPosition.into());
                }
                songs.splice(at..at, more);
                self.keep_playlist(first, &songs)?;
            }
            "playlistclear" => self.keep_playlist(first, &[])?,
            "playlistdelete" => {
                let mut songs = self.playlists.read(first)?;
                songs.drain(within(range(second)?, songs.len())?);
                self.keep_playlist(first, &songs)?;
            }
            "playlistmove" => {
                let mut songs = self.playlists.read(first)?;
                let from = within(range(second)?, songs.len())?;
                let to = number::<u32>(&args[2])? as usize;
                let moved: Vec<String> = songs.drain(from).collect();
                if to > songs.len() {
                    return Err(queue::Error::BadPosition.into());
                }
                songs.splice(to..to, moved);
                self.keep_playlist(first, &songs)?;
            }
            "rename" => {
                self.playlists.rename(first, second)?;
                self.tell("stored_playlist");
            }
            "rm" => {
                self.playlists.remove(first)?;
                self.tell("stored_playlist");
            }

            "status" => self.status(out),
            "stats" => {
                let status = self.lib.status()?;
                let artists = self.lib.values(&[Tag::Artist], &Filter::And(vec![]))?;
                let (songs, length) = self.lib.count(&Filter::And(vec![]))?;
                out.pair("artists", artists.iter().filter(|a| !a[0].is_empty()).count());
                // Clients know albums from tags alone.
                out.pair("albums", status.albums.saturating_sub(self.lib.unknown_albums()?));
                out.pair("songs", songs);
                out.pair("uptime", self.started.elapsed().as_secs());
                out.pair("db_playtime", length.div_ceil(1000));
                out.pair("playtime", player.played_ms() / 1000);
                out.pair("db_update", self.lib.updated());
            }
            "clearerror" => player.clear_error(),

            "play" | "playid" => {
                let id = match arg(0) {
                    None | Some("-1") => None,
                    Some(n) if name == "play" => Some(self.id_at(number::<u32>(n)? as usize)?),
                    Some(n) => Some(number(n)?),
                };
                player.play(id)?;
            }
            "pause" => match arg(0) {
                Some(on) => player.pause(boolean(on)?),
                None => player.pause(player.status().state == State::Play),
            },
            "stop" => player.stop(),
            "next" | "previous" => {
                self.playing()?;
                if name == "next" { player.next()? } else { player.previous()? }
            }
            "seek" => player.seek(Some(self.id_at(number::<u32>(first)? as usize)?), time(second)?)?,
            "seekid" => player.seek(Some(number(first)?), time(second)?)?,
            "seekcur" => {
                let status = self.playing()?;
                let offset = seconds(first)?;
                let to = if first.starts_with(['+', '-']) { status.elapsed_ms as i64 + offset } else { offset };
                player.seek(None, to.max(0) as u64)?;
            }
            "random" => self.modes(|m, on| m.random = on, boolean(first)?),
            "repeat" => self.modes(|m, on| m.repeat = on, boolean(first)?),
            "single" => self.modes(|m, to| m.single = to, mode(first)?),
            "consume" => self.modes(|m, to| m.consume = to, mode(first)?),
            "setvol" | "volume" | "getvol" => self.volume(name, first, out)?,

            "add" => {
                if first.contains("://") {
                    address(first)?;
                    self.insert(vec![first.into()], arg(1))?;
                    return Ok(());
                }
                let songs = self.lib.paths(first.trim_matches('/'))?;
                if songs.is_empty() && !first.trim_matches('/').is_empty() {
                    return Err(no_such_directory());
                }
                self.insert(songs, arg(1))?;
            }
            "addid" => {
                if first.contains("://") {
                    address(first)?;
                } else if self.lib.song(first)?.is_none() {
                    return Err(no_such_song());
                }
                out.pair("Id", self.insert(vec![first.into()], arg(1))?);
            }
            "findadd" | "searchadd" => {
                let q = search(args, name == "searchadd")?;
                self.insert(self.found(&q)?, q.position.as_deref())?;
            }
            "clear" => player.edit(|q| {
                q.clear();
                Ok(())
            })?,
            "delete" => {
                let range = range(first)?;
                player.edit(|q| Ok(within(range, q.items().len()).map(|r| q.remove(r))))???;
            }
            "deleteid" => {
                let id = number(first)?;
                player.edit(|q| q.position(id).and_then(|at| q.remove(at..at + 1)))?;
            }
            "move" | "moveid" => {
                let from = match name {
                    "move" => within(range(first)?, player.queue(|q| q.items().len()))?,
                    _ => {
                        let at = player.queue(|q| Ok::<_, Ack>(q.position(number(first)?)?))?;
                        at..at + 1
                    }
                };
                let status = player.status();
                let mut to = position(second, &status)?;
                if second.starts_with(['+', '-']) && status.song.is_some_and(|(at, _)| from.contains(&at)) {
                    return Err(Ack::argument("Cannot move current song relative to itself"));
                }
                // Relative to the current song as it is without the moved ones.
                if second.starts_with(['+', '-']) && from.end <= to {
                    to -= from.len();
                }
                player.edit(|q| q.move_to(from, to)).map_err(|_| too_large(second))?;
            }
            "swap" => {
                let (a, b) = (number::<u32>(first)? as usize, number::<u32>(second)? as usize);
                player.edit(|q| q.swap(a, b))?;
            }
            "swapid" => {
                let (a, b) = (number(first)?, number(second)?);
                player.edit(|q| q.swap(q.position(a)?, q.position(b)?))?;
            }
            "shuffle" => {
                let range = arg(0).map_or(Ok(0..usize::MAX), range)?;
                player.edit(|q| Ok(within(range, q.items().len()).map(|r| q.shuffle(r))))???;
            }

            "currentsong" => {
                let current = player.queue(|q| q.current().map(|(at, i)| (at, i.clone())));
                self.queue_songs(current.into_iter(), client, out)?;
            }
            "playlistinfo" => {
                let range = arg(0).map_or(Ok(0..usize::MAX), range)?;
                let items = player.queue(|q| within(range, q.items().len()).map(|r| self.slice(q.items(), r)))?;
                self.queue_songs(items.into_iter(), client, out)?;
            }
            "playlistid" => {
                let items = match arg(0) {
                    Some(id) => {
                        let id = number(id)?;
                        player.queue(|q| q.position(id).map(|at| self.slice(q.items(), at..at + 1)))?
                    }
                    None => player.queue(|q| self.slice(q.items(), 0..q.items().len())),
                };
                self.queue_songs(items.into_iter(), client, out)?;
            }
            "plchanges" | "plchangesposid" => {
                let since: u32 = number(first)?;
                let range = arg(1).map_or(Ok(0..usize::MAX), range)?;
                let changed: Vec<(usize, Item)> = player.queue(|q| {
                    // A version from before a restart says nothing about now.
                    let all = since > q.version();
                    let range = within(range, q.items().len())?;
                    let mut items = self.slice(q.items(), range);
                    items.retain(|(_, i)| all || i.changed > since);
                    Ok::<_, Ack>(items)
                })?;
                if name == "plchanges" {
                    self.queue_songs(changed.into_iter(), client, out)?;
                } else {
                    for (at, item) in changed {
                        out.pair("cpos", at);
                        out.pair("Id", item.id);
                    }
                }
            }

            "playlistfind" | "playlistsearch" => {
                let q = search(args, name == "playlistsearch")?;
                let found: std::collections::HashSet<String> = self.found(&Search { window: 0..usize::MAX, ..q })?.into_iter().collect();
                let mut items = player.queue(|q| self.slice(q.items(), 0..q.items().len()));
                items.retain(|(_, i)| found.contains(&i.uri));
                self.queue_songs(items.into_iter().skip(q.window.start).take(q.window.len()), client, out)?;
            }
            "find" | "search" => {
                let q = search(args, name == "search")?;
                self.lib.each_song(&q.filter, q.sort, q.window, &mut |t| {
                    song(&t, client, out);
                    !out.gone
                })?;
            }
            "count" | "searchcount" => {
                let (songs, length) = self.lib.count(&filter(args, name == "searchcount")?)?;
                out.pair("songs", songs);
                out.pair("playtime", length.div_ceil(1000));
            }
            "list" => self.list(args, out)?,
            "lsinfo" => {
                let path = first.trim_matches('/');
                if let Some(track) = self.lib.song(path)? {
                    song(&track, client, out);
                    return Ok(());
                }
                for entry in self.lib.folder(path)?.ok_or_else(no_such_directory)? {
                    match entry {
                        Entry::Folder(f) => out.pair("directory", f),
                        Entry::Song(s) => {
                            if let Some(track) = self.lib.song(&s)? {
                                song(&track, client, out);
                            }
                        }
                    }
                }
                // Older clients look for playlists here.
                if path.is_empty() {
                    self.playlist_names(out);
                }
            }
            "listall" | "listallinfo" => {
                let base = first.trim_matches('/');
                let mut folder = String::new();
                let mut any = base.is_empty();
                self.lib.each_song(&Filter::Base(base.into()), (Sort::Path, false), 0..usize::MAX, &mut |t| {
                    any = true;
                    folders(&mut folder, &t.path, base, out);
                    if name == "listall" { out.pair("file", &t.path) } else { song(&t, client, out) }
                    !out.gone
                })?;
                if !any {
                    return Err(no_such_directory());
                }
            }
            "albumart" | "readpicture" => {
                let offset = number::<u32>(second)? as usize;
                // It is asked for in small pieces, one after the other.
                let key = format!("{name} {first}");
                let kept = client.cover.take().filter(|(k, _)| *k == key).map(|(_, image)| image);
                let track = if kept.is_some() { None } else { self.lib.song(first)? };
                let image = match (name, &track) {
                    _ if kept.is_some() => kept,
                    ("albumart", Some(t)) => self.lib.folder_cover(&t.path),
                    ("readpicture", Some(t)) => self.lib.embedded_cover(&t.path),
                    ("readpicture", None) => return Err(no_such_song()),
                    _ => None,
                };
                let Some(image) = image else {
                    return if name == "readpicture" { Ok(()) } else { Err(Ack::new(Code::NoExist, "No file exists")) };
                };
                if offset > image.data.len() {
                    return Err(Ack::argument("Offset too large"));
                }
                out.pair("size", image.data.len());
                if name == "readpicture" {
                    out.pair("type", &image.mime);
                }
                let piece = &image.data[offset..image.data.len().min(offset + client.binary_limit)];
                out.pair("binary", piece.len());
                out.bytes(piece);
                out.push("\n");
                if offset + piece.len() < image.data.len() {
                    client.cover = Some((key, image));
                }
            }
            "update" | "rescan" => {
                if name == "rescan" {
                    self.lib.forget_times()?;
                }
                // The whole library either way: unchanged files cost little.
                self.lib.request_scan();
                out.pair("updating_db", self.updates.fetch_add(1, Ordering::Relaxed) + 1);
            }
            _ => return Err(Ack::new(Code::System, "this command was forgotten")),
        }
        Ok(())
    }

    fn tell(&self, name: &str) {
        let _ = self.changes.send(subsystem(name).unwrap_or_default());
    }

    fn keep_playlist(&self, name: &str, songs: &[String]) -> Result<()> {
        if songs.len() > queue::MAX_LENGTH {
            return Err(queue::Error::Full.into());
        }
        self.playlists.write(name, songs)?;
        self.tell("stored_playlist");
        Ok(())
    }

    fn playlist_names(&self, out: &mut Out) {
        for (name, changed) in self.playlists.list() {
            out.pair("playlist", name);
            out.pair("Last-Modified", iso(changed));
        }
    }

    /// Of what a playlist names, songs of the library and addresses.
    fn playable(&self, songs: &[String]) -> Result<Vec<String>> {
        let mut found = Vec::with_capacity(songs.len());
        for uri in songs {
            if if uri.contains("://") { address(uri).is_ok() } else { self.lib.song(uri)?.is_some() } {
                found.push(uri.clone());
            } else {
                log::warn!("a playlist names {uri}, which is not in the library");
            }
        }
        Ok(found)
    }

    fn found(&self, q: &Search) -> Result<Vec<String>> {
        let mut songs = Vec::new();
        self.lib.each_song(&q.filter, q.sort, q.window.clone(), &mut |t| {
            songs.push(t.path);
            true
        })?;
        Ok(songs)
    }

    fn slice(&self, items: &[Item], range: Range<usize>) -> Vec<(usize, Item)> {
        range.clone().zip(items[range].iter().cloned()).collect()
    }

    fn id_at(&self, position: usize) -> Result<u32> {
        self.player.queue(|q| q.items().get(position).map(|i| i.id)).ok_or_else(|| queue::Error::BadPosition.into())
    }

    fn playing(&self) -> Result<Status> {
        let status = self.player.status();
        if status.state == State::Stop { Err(Ack::new(Code::PlayerSync, "Not playing")) } else { Ok(status) }
    }

    fn modes<T>(&self, set: impl FnOnce(&mut Modes, T), to: T) {
        let _ = self.player.edit(|q| {
            let mut modes = q.modes();
            set(&mut modes, to);
            q.set_modes(modes);
            Ok(())
        });
    }

    fn insert(&self, songs: Vec<String>, at: Option<&str>) -> Result<u32> {
        let at = at.map(|p| position(p, &self.player.status())).transpose()?;
        Ok(self.player.edit(|q| q.insert(songs, at))?)
    }

    fn volume(&self, name: &str, arg: &str, out: &mut Out) -> Result<()> {
        let now = self.mixer.as_ref().and_then(|m| m.volume());
        if name == "getvol" {
            if let Some(volume) = now {
                out.pair("volume", volume);
            }
            return Ok(());
        }
        let failed = || Ack::new(Code::System, "problems setting volume");
        let to = if name == "setvol" {
            let to: u32 = number(arg)?;
            if to > 100 {
                return Err(too_large(arg));
            }
            to as u8
        } else {
            let by: i32 = number(arg)?;
            if !(-100..=100).contains(&by) {
                return Err(too_large(arg));
            }
            (i32::from(now.ok_or_else(failed)?) + by).clamp(0, 100) as u8
        };
        let mixer = self.mixer.as_ref().ok_or_else(failed)?;
        mixer.set_volume(to).map_err(|e| {
            log::error!("volume: {e}");
            failed()
        })
    }

    fn status(&self, out: &mut Out) {
        let s = self.player.status();
        match self.mixer.as_ref().and_then(|m| m.volume()) {
            Some(volume) => out.pair("volume", volume),
            // Some clients take a missing line for volume 0.
            None => out.pair("volume", -1),
        }
        out.pair("repeat", u8::from(s.modes.repeat));
        out.pair("random", u8::from(s.modes.random));
        out.pair("single", show(s.modes.single));
        out.pair("consume", show(s.modes.consume));
        out.pair("partition", "default");
        out.pair("playlist", s.queue_version);
        out.pair("playlistlength", s.queue_length);
        out.pair("mixrampdb", 0);
        out.pair("state", match s.state {
            State::Stop => "stop",
            State::Play => "play",
            State::Pause => "pause",
        });
        if let Some((at, id)) = s.song {
            out.pair("song", at);
            out.pair("songid", id);
        }
        if s.state != State::Stop {
            // The length is known from the library before the file is open.
            let known = || self.player.queue(|q| q.current().map(|(_, i)| i.uri.clone()))
                .and_then(|uri| self.lib.song(&uri).ok()?).map(|t| t.duration_ms);
            let duration = s.duration_ms.or_else(known);
            out.pair("time", format!("{}:{}", s.elapsed_ms / 1000, (duration.unwrap_or(0) + 500) / 1000));
            out.pair("elapsed", decimal(s.elapsed_ms));
            if let Some(d) = duration {
                out.pair("duration", decimal(d));
            }
            if let Some(f) = s.format {
                out.pair("audio", format!("{}:{}:{}", f.rate, f.bits, f.channels));
            }
        }
        if let Some((at, id)) = s.next {
            out.pair("nextsong", at);
            out.pair("nextsongid", id);
        }
        if self.lib.is_scanning() {
            out.pair("updating_db", self.updates.load(Ordering::Relaxed).max(1));
        }
        if let Some(e) = s.error {
            out.pair("error", e);
        }
    }

    fn queue_songs(&self, items: impl Iterator<Item = (usize, Item)>, client: &Client, out: &mut Out) -> Result<()> {
        // Only the station that plays has told its name.
        let status = self.player.status();
        let playing = status.song.zip(status.stream).map(|((_, id), tags)| (id, tags));
        for (at, item) in items {
            match self.lib.song(&item.uri)? {
                Some(track) => song(&track, client, out),
                None => {
                    out.pair("file", &item.uri);
                    if let Some(tags) = playing.as_ref().filter(|(id, _)| *id == item.id).map(|(_, tags)| tags) {
                        tags.title.iter().for_each(|t| out.pair("Title", t));
                        tags.name.iter().for_each(|n| out.pair("Name", n));
                    }
                }
            }
            out.pair("Pos", at);
            out.pair("Id", item.id);
            if out.gone {
                break;
            }
        }
        Ok(())
    }

    /// `list TAG [FILTER] [group TAG]...`
    fn list(&self, mut args: &[String], out: &mut Out) -> Result<()> {
        let wanted = tag(&args[0])?;
        args = &args[1..];
        let mut groups = Vec::new();
        while let [rest @ .., word, name] = args {
            if word != "group" {
                break;
            }
            let group = tag(name)?;
            if group == wanted || groups.contains(&group) {
                return Err(Ack::argument("Conflicting group"));
            }
            groups.insert(0, group);
            args = rest;
        }
        let filter = match args {
            // The oldest form: the albums of an artist.
            [artist] if !artist.starts_with('(') => {
                if wanted != Tag::Album {
                    return Err(Ack::argument("should be \"Album\" for 3 arguments"));
                }
                filter(&["artist".into(), artist.clone()], false)?
            }
            _ => filter(args, false)?,
        };
        groups.push(wanted);
        let mut last: Vec<String> = Vec::new();
        for row in self.lib.values(&groups, &filter)? {
            // A group is named again when it or one before it changes.
            let from = row.iter().zip(&last).position(|(a, b)| a != b).unwrap_or(0).min(row.len() - 1);
            for (tag, value) in groups.iter().zip(&row).skip(from) {
                out.pair(tag.name(), value);
            }
            last = row;
            if out.gone {
                break;
            }
        }
        Ok(())
    }
}

const DECODERS: &[(&str, &[&str], &[&str])] = &[
    ("flac", &["flac"], &["audio/flac"]),
    ("mp3", &["mp3"], &["audio/mpeg"]),
    ("aac", &["aac", "m4a", "m4b", "mp4"], &["audio/aac", "audio/aacp", "audio/mp4"]),
    ("ac3", &["m4a", "mp4"], &["audio/ac3", "audio/eac3"]),
    ("vorbis", &["ogg", "oga"], &["audio/ogg", "audio/vorbis"]),
    ("opus", &["opus"], &["audio/opus"]),
    ("pcm", &["wav", "aif", "aiff"], &["audio/wav", "audio/aiff"]),
    ("dsf", &["dsf"], &["audio/x-dsf"]),
    ("dff", &["dff"], &["audio/x-dff"]),
];

/// Only the network: a file outside the library is nobody's business.
fn address(uri: &str) -> Result<()> {
    if uri.len() > 8192 {
        return Err(Ack::argument("The address is too long"));
    }
    if crate::source::is_url(uri) { Ok(()) } else { Err(Ack::argument("Unsupported URI scheme")) }
}

fn time(s: &str) -> Result<u64> {
    u64::try_from(seconds(s)?).map_err(|_| Ack::argument(format!("Negative value not allowed: {s}")))
}

fn decimal(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// Name the folders on the way to `path` that were not named yet.
fn folders(last: &mut String, path: &str, base: &str, out: &mut Out) {
    let folder = path.rsplit_once('/').map_or("", |(f, _)| f);
    if folder == last || path == base {
        return;
    }
    let ends = folder.match_indices('/').map(|(at, _)| at).chain([folder.len()]);
    for one in ends.map(|end| &folder[..end]) {
        let named = *last == one || last.strip_prefix(one).is_some_and(|r| r.starts_with('/'));
        let above = base.strip_prefix(one).is_some_and(|r| r.starts_with('/'));
        if !named && !above && !one.is_empty() {
            out.pair("directory", one);
        }
    }
    *last = folder.to_string();
}

/// Of a file, as MPD writes it.
fn format_name(rate: u32, bits: Option<u32>, channels: u32) -> String {
    match bits {
        Some(1) if rate.is_multiple_of(44_100) => format!("dsd{}:{channels}", rate / 44_100),
        // Counted in bytes.
        Some(1) => format!("{}:dsd:{channels}", rate / 8),
        Some(bits) => format!("{rate}:{bits}:{channels}"),
        // Lossy formats have no bits: MPD calls their samples floating point.
        None => format!("{rate}:f:{channels}"),
    }
}

fn song(t: &Track, client: &Client, out: &mut Out) {
    out.pair("file", &t.path);
    out.pair("Last-Modified", iso(t.modified));
    if let (Some(rate), Some(channels)) = (t.sample_rate, t.channels) {
        out.pair("Format", format_name(rate, t.bits, channels));
    }
    let one = |v: &Option<String>| v.iter().cloned().collect::<Vec<_>>();
    let number = |v: Option<u32>| v.iter().map(u32::to_string).collect::<Vec<_>>();
    for tag in [Tag::Title, Tag::Album, Tag::Artist, Tag::AlbumArtist, Tag::Track, Tag::Disc, Tag::Genre, Tag::Date] {
        if !client.tags.shows(tag) {
            continue;
        }
        let values = match tag {
            Tag::Title => one(&t.title),
            Tag::Album => one(&t.album),
            Tag::Artist => t.artists.clone(),
            Tag::AlbumArtist => t.album_artists.clone(),
            Tag::Track => number(t.track),
            Tag::Disc => number(t.disc),
            Tag::Genre => t.genres.clone(),
            _ => one(&t.date),
        };
        values.iter().for_each(|v| out.pair(tag.name(), v));
    }
    out.pair("Time", (t.duration_ms + 500) / 1000);
    out.pair("duration", decimal(t.duration_ms));
}

impl Tags {
    fn bit(tag: Tag) -> u8 {
        Tag::ALL.iter().position(|t| *t == tag).map_or(0, |at| 1 << at)
    }
    fn shows(self, tag: Tag) -> bool {
        self.0 & Tags::bit(tag) != 0
    }
}

fn tag_types(args: &[String], client: &mut Client, out: &mut Out) -> Result<()> {
    // Tags ampd does not keep are named by clients too, and never shown.
    let bits = |names: &[String]| names.iter().filter_map(|n| Tag::parse(n)).fold(0, |b, t| b | Tags::bit(t));
    match args.split_first() {
        None => Tag::ALL.iter().filter(|t| client.tags.shows(**t)).for_each(|t| out.pair("tagtype", t.name())),
        Some((what, names)) => match what.as_str() {
            "all" => client.tags = Tags::default(),
            "clear" => client.tags = Tags(0),
            "enable" => client.tags.0 |= bits(names),
            "disable" => client.tags.0 &= !bits(names),
            "reset" => client.tags = Tags(bits(names)),
            "available" => Tag::ALL.iter().for_each(|t| out.pair("tagtype", t.name())),
            _ => return Err(Ack::argument("Unknown sub command")),
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_read_as_mpd_writes_them() {
        for (rate, bits, wanted) in [(44_100, Some(16), "44100:16:2"), (44_100, None, "44100:f:2"), (2_822_400, Some(1), "dsd64:2"),
            (11_289_600, Some(1), "dsd256:2"), (3_072_000, Some(1), "384000:dsd:2")] {
            assert_eq!(format_name(rate, bits, 2), wanted);
        }
    }
}
