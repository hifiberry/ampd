//! Clients of the MPD protocol: connections, permissions and `idle`.

mod commands;
mod playlists;
mod stickers;

use crate::library::{Event, Library};
use crate::output::Mixer;
use crate::player::{Change, Player};
use crate::protocol::{words, Ack, Code};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, Notify, Semaphore};

/// The version of the protocol, not of ampd.
const GREETING: &[u8] = b"OK MPD 0.24.0\n";
const MAX_CLIENTS: usize = 100;
/// Of one line or one command list.
const MAX_INPUT: usize = 2 * 1024 * 1024;
/// A client that takes nothing for this long is gone.
const PATIENCE: Duration = Duration::from_secs(60);

/// What a client may do, as bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions(u8);

impl Permissions {
    pub const NONE: Permissions = Permissions(0);
    pub const READ: Permissions = Permissions(1);
    pub const ADD: Permissions = Permissions(2);
    pub const PLAYER: Permissions = Permissions(4);
    pub const CONTROL: Permissions = Permissions(8);
    pub const ADMIN: Permissions = Permissions(16);
    pub const ALL: Permissions = Permissions(31);

    pub fn contains(self, other: Permissions) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Who may do what.
#[derive(Debug, Clone)]
pub struct Access {
    pub passwords: Vec<(String, Permissions)>,
    pub default: Permissions,
}

impl Default for Access {
    fn default() -> Access {
        Access { passwords: Vec::new(), default: Permissions::ALL }
    }
}

impl Access {
    /// A list as in mpd.conf: `read,add,control`. Control includes player.
    pub fn parse(list: &str) -> Result<Permissions, String> {
        list.split(',').map(str::trim).filter(|p| !p.is_empty()).try_fold(Permissions::NONE, |all, name| {
            let one = match name {
                "read" => Permissions::READ,
                "add" => Permissions::ADD,
                "player" => Permissions::PLAYER,
                "control" => Permissions(Permissions::CONTROL.0 | Permissions::PLAYER.0),
                "admin" => Permissions::ADMIN,
                _ => return Err(format!("unknown permission {name:?}")),
            };
            Ok(Permissions(all.0 | one.0))
        })
    }
}

/// What `idle` can wait for, as bits. Those ampd never reports are accepted.
const SUBSYSTEMS: [&str; 14] = ["database", "update", "stored_playlist", "playlist", "player", "mixer", "output", "options",
    "partition", "sticker", "subscription", "message", "neighbor", "mount"];
type Subsystems = u16;

fn subsystem(name: &str) -> Option<Subsystems> {
    SUBSYSTEMS.iter().position(|s| *s == name).map(|at| 1 << at)
}

pub struct Server {
    lib: Arc<Library>,
    player: Arc<Player>,
    mixer: Option<Arc<dyn Mixer>>,
    access: Access,
    playlists: playlists::Playlists,
    stickers: stickers::Stickers,
    changes: broadcast::Sender<Subsystems>,
    clients: Arc<Semaphore>,
    kill: Notify,
    started: Instant,
    updates: std::sync::atomic::AtomicU32,
}

impl Server {
    pub fn new(lib: Arc<Library>, player: Arc<Player>, mixer: Option<Arc<dyn Mixer>>, access: Access,
        playlists: PathBuf, stickers: &Path) -> rusqlite::Result<Arc<Server>> {
        let changes = broadcast::channel(256).0;
        if let Some(mixer) = &mixer {
            let changes = changes.clone();
            mixer.on_change(Box::new(move || drop(changes.send(subsystem("mixer").unwrap_or_default()))));
        }
        let playlists = playlists::Playlists::new(playlists, lib.music_dir());
        Ok(Arc::new(Server {
            lib,
            player,
            mixer,
            access,
            playlists,
            stickers: stickers::Stickers::open(stickers)?,
            changes,
            clients: Arc::new(Semaphore::new(MAX_CLIENTS)),
            kill: Notify::new(),
            started: Instant::now(),
            updates: 0.into(),
        }))
    }

    /// Serve clients until one of them sends `kill`.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> std::io::Result<()> {
        let forward = tokio::spawn(self.clone().forward());
        let result = loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = self.kill.notified() => break Ok(()),
            };
            let (stream, peer) = match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    // Out of file descriptors, most likely: that passes.
                    log::warn!("cannot accept a client: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            };
            let Ok(permit) = self.clients.clone().try_acquire_owned() else {
                log::warn!("{MAX_CLIENTS} clients are connected; one more was turned away");
                continue;
            };
            let _ = stream.set_nodelay(true);
            let server = self.clone();
            tokio::spawn(async move {
                let (read, write) = stream.into_split();
                if let Err(e) = server.client(BufReader::new(read), write, peer.ip().is_loopback()).await {
                    log::debug!("client {peer}: {e}");
                }
                drop(permit);
            });
        };
        forward.abort();
        result
    }

    /// Turn what the parts announce into names clients know.
    async fn forward(self: Arc<Self>) {
        let (mut player, mut library) = (self.player.subscribe(), self.lib.subscribe());
        // Clients read everything again for "database": once a scan is enough.
        let (mut scanning, mut found) = (self.lib.is_scanning(), false);
        loop {
            let name = tokio::select! {
                change = player.recv() => match change {
                    Ok(Change::Player) => "player",
                    Ok(Change::Queue) => "playlist",
                    Ok(Change::Options) => "options",
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let _ = self.changes.send(Subsystems::MAX);
                        continue;
                    }
                    Err(_) => return,
                },
                event = library.recv() => match event {
                    Ok(Event::Scan { running: true, done }) => {
                        scanning = true;
                        if done > 0 {
                            continue;
                        }
                        "update"
                    }
                    Ok(Event::Scan { running: false, .. }) => {
                        scanning = false;
                        if std::mem::take(&mut found) {
                            let _ = self.changes.send(subsystem("database").unwrap_or_default());
                        }
                        "update"
                    }
                    Ok(Event::Changed { .. }) => {
                        found |= scanning;
                        continue;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        found = true;
                        continue;
                    }
                    Err(_) => return,
                },
            };
            let _ = self.changes.send(subsystem(name).unwrap_or_default());
        }
    }

    async fn client(
        self: Arc<Self>, mut input: BufReader<impl AsyncRead + Unpin>, mut output: impl AsyncWrite + Unpin, local: bool,
    ) -> std::io::Result<()> {
        let mut changes = self.changes.subscribe();
        let mut pending: Subsystems = 0;
        let mut client = Client { permissions: self.access.default, local, binary_limit: 8192, tags: Tags::default(), close: false };
        output.write_all(GREETING).await?;
        let mut line = Vec::new();
        let mut list: Option<List> = None;
        loop {
            line.clear();
            if !read_line(&mut input, &mut line).await? {
                return Ok(());
            }
            let text = String::from_utf8_lossy(&line).into_owned();
            let word = text.trim();

            if let Some(open) = &mut list {
                if word != "command_list_end" {
                    open.size += text.len();
                    if open.size > MAX_INPUT {
                        return Ok(());
                    }
                    open.commands.push(text);
                    continue;
                }
            } else if word == "command_list_begin" || word == "command_list_ok_begin" {
                list = Some(List { commands: Vec::new(), tell: word == "command_list_ok_begin", size: 0 });
                continue;
            } else if word == "idle" || word.starts_with("idle ") {
                let wanted = match idle_mask(&text) {
                    Ok(wanted) => wanted,
                    Err(ack) => {
                        output.write_all(ack.line(0, "idle").as_bytes()).await?;
                        continue;
                    }
                };
                line.clear();
                loop {
                    while let Some(more) = drain(&mut changes) {
                        pending |= more;
                    }
                    let found = pending & wanted;
                    if found != 0 {
                        pending &= !wanted;
                        let mut reply = String::new();
                        for (at, name) in SUBSYSTEMS.iter().enumerate().filter(|(at, _)| found & 1 << at != 0) {
                            let _ = at;
                            reply += &format!("changed: {name}\n");
                        }
                        output.write_all((reply + "OK\n").as_bytes()).await?;
                        break;
                    }
                    tokio::select! {
                        change = changes.recv() => match change {
                            Ok(change) => pending |= change,
                            Err(broadcast::error::RecvError::Lagged(_)) => pending = Subsystems::MAX,
                            Err(_) => return Ok(()),
                        },
                        more = read_line(&mut input, &mut line) => {
                            // Nothing but noidle may follow.
                            if !more? || line.trim_ascii() != b"noidle" {
                                return Ok(());
                            }
                            output.write_all(b"OK\n").await?;
                            break;
                        }
                    }
                }
                continue;
            } else if word == "noidle" {
                // It crossed with our answer to idle, which was the reply.
                continue;
            } else if word.is_empty() {
                output.write_all(Ack::new(Code::Unknown, "No command given").line(0, "").as_bytes()).await?;
                continue;
            }

            let (commands, tell) = match list.take() {
                Some(l) => (l.commands, l.tell),
                None => (vec![text], false),
            };
            // Commands read the database and wait for the player: not here.
            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(2);
            let server = self.clone();
            let mut state = client;
            let work = tokio::task::spawn_blocking(move || {
                let mut out = Out { buf: Vec::new(), tx, gone: false };
                server.execute(&commands, tell, &mut state, &mut out);
                out.flush();
                state
            });
            while let Some(chunk) = rx.recv().await {
                // Returning drops the channel, and with it ends the command.
                tokio::time::timeout(PATIENCE, output.write_all(&chunk)).await??;
            }
            client = work.await.map_err(std::io::Error::other)?;
            if client.close {
                return output.flush().await;
            }
        }
    }

    fn execute(&self, commands: &[String], tell: bool, client: &mut Client, out: &mut Out) {
        for (index, line) in commands.iter().enumerate() {
            let (name, result) = match words(line) {
                Ok(words) => self.command(&words, client, out),
                Err(ack) => (String::new(), Err(ack)),
            };
            if let Err(ack) = result {
                out.push(&ack.line(index, &name));
                return;
            }
            if out.gone || client.close {
                return;
            }
            if tell {
                out.push("list_OK\n");
            }
        }
        out.push("OK\n");
    }
}

struct List {
    commands: Vec<String>,
    /// Confirm each command.
    tell: bool,
    size: usize,
}

/// Which tags a client wants to see, as bits of `Tag::ALL`.
#[derive(Clone, Copy)]
struct Tags(u8);
impl Default for Tags {
    fn default() -> Tags {
        Tags(u8::MAX)
    }
}

/// What the server remembers about a connection.
struct Client {
    permissions: Permissions,
    /// On this device.
    local: bool,
    binary_limit: usize,
    tags: Tags,
    close: bool,
}

/// Collects a reply and passes it on in pieces.
struct Out {
    buf: Vec<u8>,
    tx: mpsc::Sender<Vec<u8>>,
    gone: bool,
}

impl Out {
    fn push(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }
    fn bytes(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= 32 * 1024 {
            self.flush();
        }
    }
    /// A value cannot contain a line break, whatever a file's tags say.
    fn pair(&mut self, key: &str, value: impl std::fmt::Display) {
        let value = value.to_string();
        let value = if value.contains(['\n', '\r']) { value.replace(['\n', '\r'], " ") } else { value };
        self.push(&format!("{key}: {value}\n"));
    }
    fn flush(&mut self) {
        let chunk = std::mem::take(&mut self.buf);
        self.gone |= !chunk.is_empty() && self.tx.blocking_send(chunk).is_err();
    }
}

/// Append a line without its end to `line`. False at the end of the input.
/// Can be cancelled: what was read so far stays in `line`.
async fn read_line(input: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>) -> std::io::Result<bool> {
    loop {
        let data = input.fill_buf().await?;
        if data.is_empty() {
            return Ok(false);
        }
        let end = data.iter().position(|b| *b == b'\n');
        let used = end.map_or(data.len(), |at| at + 1);
        line.extend_from_slice(&data[..end.unwrap_or(data.len())]);
        input.consume(used);
        if end.is_some() {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(true);
        }
        if line.len() > MAX_INPUT {
            return Err(std::io::Error::other("the line is too long"));
        }
    }
}

fn idle_mask(line: &str) -> Result<Subsystems, Ack> {
    let words = words(line)?;
    if words.len() == 1 {
        return Ok(Subsystems::MAX);
    }
    words[1..].iter().try_fold(0, |mask, name| {
        subsystem(name).map(|s| mask | s).ok_or_else(|| Ack::argument(format!("Unrecognized idle event: {name}")))
    })
}

/// What was announced since the last look, if anything.
fn drain(changes: &mut broadcast::Receiver<Subsystems>) -> Option<Subsystems> {
    match changes.try_recv() {
        Ok(change) => Some(change),
        Err(broadcast::error::TryRecvError::Lagged(_)) => Some(Subsystems::MAX),
        Err(_) => None,
    }
}
