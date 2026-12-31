//! Clients of the MPD protocol: connections, permissions and `idle`.

mod commands;
mod playlists;
mod stickers;

use crate::library::{Event, Image, Library};
use crate::output::Mixer;
use crate::player::{Change, Player};
use crate::protocol::{words, Ack, Code};
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::timeout;
use socket2::{Domain, SockRef, Socket, TcpKeepalive, Type};
use tokio::sync::{broadcast, mpsc, Notify};

/// The version of the protocol, not of ampd.
const GREETING: &[u8] = b"OK MPD 0.24.0\n";
const MAX_CLIENTS: usize = 100;
/// Some places are kept for this device, whose user interface needs them.
const MAX_REMOTE: usize = 80;
const MAX_PER_ADDRESS: usize = 25;
/// Of one line or one command list.
const MAX_INPUT: usize = 2 * 1024 * 1024;
/// A list may be longer, as each command also counts what it takes to keep it.
const MAX_LIST: usize = 4 * 1024 * 1024;
const PER_COMMAND: usize = 48;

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
    /// A client that says or takes nothing for this long is gone, unless it
    /// waits in `idle`.
    pub patience: Duration,
}

impl Default for Access {
    fn default() -> Access {
        Access { passwords: Vec::new(), default: Permissions::ALL, patience: Duration::from_secs(60) }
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
    clients: Arc<Mutex<HashMap<IpAddr, usize>>>,
    forwarding: AtomicBool,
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
            clients: Arc::default(),
            forwarding: AtomicBool::new(false),
            kill: Notify::new(),
            started: Instant::now(),
            updates: 0.into(),
        }))
    }

    /// Serve clients until one of them sends `kill`.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> std::io::Result<()> {
        // Once, however many addresses are served.
        if !self.forwarding.swap(true, Ordering::SeqCst) {
            tokio::spawn(self.clone().forward());
        }
        loop {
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
            let ip = peer.ip().to_canonical();
            let Some(place) = Place::take(&self.clients, ip) else {
                log::warn!("too many clients are connected; one more was turned away");
                continue;
            };
            let _ = stream.set_nodelay(true);
            // Tells of phones that left while they wait in `idle`.
            let probe = TcpKeepalive::new().with_time(Duration::from_secs(120)).with_interval(Duration::from_secs(30)).with_retries(4);
            let _ = SockRef::from(&stream).set_tcp_keepalive(&probe);
            let server = self.clone();
            tokio::spawn(async move {
                let (read, write) = stream.into_split();
                if let Err(e) = server.client(BufReader::new(read), write, ip.is_loopback()).await {
                    log::debug!("client {peer}: {e}");
                }
                drop(place);
            });
        }
    }

    /// Turn what the parts announce into names clients know.
    async fn forward(self: Arc<Self>) {
        let (mut player, mut library) = (self.player.subscribe(), self.lib.subscribe());
        // Clients read everything again for "database": once a scan is enough.
        let (mut scanning, mut counted, mut found) = (self.lib.is_scanning(), false, false);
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
                    Ok(Event::Scan(scan)) if scan.running => {
                        // All songs are listed; their tags may take hours.
                        if scan.counted && !std::mem::replace(&mut counted, true) && std::mem::take(&mut found) {
                            let _ = self.changes.send(subsystem("database").unwrap_or_default());
                        }
                        // Told about once, not at every step.
                        if std::mem::replace(&mut scanning, true) {
                            continue;
                        }
                        "update"
                    }
                    Ok(Event::Scan(_)) => {
                        (scanning, counted) = (false, false);
                        if std::mem::take(&mut found) {
                            let _ = self.changes.send(subsystem("database").unwrap_or_default());
                        }
                        "update"
                    }
                    Ok(Event::Checked) => "database",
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
        let mut client = Client {
            permissions: self.access.default, local, binary_limit: 8192, tags: Tags::default(), close: false, cover: None,
        };
        let patience = self.access.patience;
        write(&mut output, GREETING, patience).await?;
        let mut line = Vec::new();
        let mut list: Option<List> = None;
        loop {
            line.clear();
            match timeout(patience, read_line(&mut input, &mut line)).await {
                Ok(Ok(true)) => {}
                _ => return Ok(()),
            }
            // No command starts like this, but every request of a browser
            // does. What follows it is up to whoever wrote the page.
            if line.first().is_some_and(u8::is_ascii_uppercase) {
                log::warn!("a web browser was turned away");
                return Ok(());
            }
            let text = String::from_utf8_lossy(&line).into_owned();
            let word = text.trim();

            if let Some(open) = &mut list {
                if word != "command_list_end" {
                    open.size += text.len() + PER_COMMAND;
                    if open.size > MAX_LIST {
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
                        write(&mut output, ack.line(0, "idle").as_bytes(), patience).await?;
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
                        write(&mut output, (reply + "OK\n").as_bytes(), patience).await?;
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
                            write(&mut output, b"OK\n", patience).await?;
                            break;
                        }
                    }
                }
                continue;
            } else if word == "noidle" {
                // It crossed with our answer to idle, which was the reply.
                continue;
            } else if word.is_empty() {
                write(&mut output, Ack::new(Code::Unknown, "No command given").line(0, "").as_bytes(), patience).await?;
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
                write(&mut output, &chunk, patience).await?;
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

/// A place among the clients, given back when dropped.
struct Place(Arc<Mutex<HashMap<IpAddr, usize>>>, IpAddr);

impl Place {
    fn take(places: &Arc<Mutex<HashMap<IpAddr, usize>>>, ip: IpAddr) -> Option<Place> {
        let mut taken = places.lock().unwrap_or_else(|e| e.into_inner());
        let remote: usize = taken.iter().filter(|(ip, _)| !ip.is_loopback()).map(|(_, n)| n).sum();
        let own = taken.get(&ip).copied().unwrap_or(0);
        if taken.values().sum::<usize>() >= MAX_CLIENTS || (!ip.is_loopback() && (remote >= MAX_REMOTE || own >= MAX_PER_ADDRESS)) {
            return None;
        }
        taken.insert(ip, own + 1);
        Some(Place(places.clone(), ip))
    }
}
impl Drop for Place {
    fn drop(&mut self) {
        let mut taken = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = taken.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                taken.remove(&self.1);
            }
        }
    }
}

/// Listen on an address. `both`: IPv4 has a listener of its own, which an
/// IPv6 one for all addresses would get in the way of.
pub fn listen(address: SocketAddr, both: bool) -> std::io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    if address.is_ipv6() {
        socket.set_only_v6(both)?;
    }
    socket.bind(&address.into())?;
    socket.listen(128)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

async fn write(output: &mut (impl AsyncWrite + Unpin), data: &[u8], patience: Duration) -> std::io::Result<()> {
    timeout(patience, output.write_all(data)).await?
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
    /// A picture that is being fetched, and the command that asks for it.
    cover: Option<(String, Image)>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_can_take_every_place() {
        let places = Arc::default();
        let take = |ip: &str, n: usize| (0..n).map_while(|_| Place::take(&places, ip.parse().unwrap())).collect::<Vec<_>>();
        let one = take("192.0.2.1", 100);
        assert_eq!(one.len(), 25);
        let others: Vec<_> = (2..9).flat_map(|i| take(&format!("192.0.2.{i}"), 100)).collect();
        assert_eq!(one.len() + others.len(), 80);
        assert_eq!(take("127.0.0.1", 100).len(), 20);
        drop(one);
        assert_eq!(take("192.0.2.1", 100).len(), 25);
    }
}
