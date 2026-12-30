use ampd::config::{self, Settings};
use ampd::library::{Config, Library};
use ampd::output::{Mixer, Null, Output};
use ampd::player::{Player, State};
use ampd::server::{listen, Server};
use ampd::source::{self, Cancel};
use ampd::state;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage: ampd [--music-dir DIR] [--db FILE] [--api ADDRESS:PORT]
            [--config FILE] [--port PORT] [--mixer DEVICE CONTROL]
            [--output alsa|null]

  --music-dir  the music folder       (/var/lib/mpd/music)
  --db         the library database   (/var/lib/ampd/library.db)
  --api        the library interface  (127.0.0.1:6601); loopback addresses only
  --config     an mpd.conf to take settings from
  --port       the port for the MPD protocol, instead of the configured one
  --mixer      the ALSA mixer control for the volume, instead of the configured one
  --output     null plays nothing, at the right speed";

struct Args {
    music_dir: Option<PathBuf>,
    db: PathBuf,
    api: SocketAddr,
    config: Option<PathBuf>,
    port: Option<u16>,
    mixer: Option<(String, String)>,
    silent: bool,
}

fn args(mut given: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        music_dir: None,
        db: "/var/lib/ampd/library.db".into(),
        api: SocketAddr::from(([127, 0, 0, 1], 6601)),
        config: None,
        port: None,
        mixer: None,
        silent: false,
    };
    while let Some(name) = given.next() {
        let mut value = || given.next().ok_or(format!("{name} needs a value"));
        match name.as_str() {
            "--music-dir" => args.music_dir = Some(value()?.into()),
            "--db" => args.db = value()?.into(),
            "--api" => {
                let text = value()?;
                args.api = text.parse().map_err(|_| format!("not an address with a port: {text}"))?;
                if !args.api.ip().is_loopback() {
                    return Err(format!("{text}: the library interface has no login and stays on this device"));
                }
            }
            "--config" => args.config = Some(value()?.into()),
            "--port" => {
                let text = value()?;
                args.port = Some(text.parse().map_err(|_| format!("not a port: {text}"))?);
            }
            "--mixer" => args.mixer = Some((value()?, value()?)),
            "--output" => match value()?.as_str() {
                "alsa" => args.silent = false,
                "null" => args.silent = true,
                other => return Err(format!("unknown output {other}")),
            },
            _ => return Err(format!("unknown option {name}\n\n{USAGE}")),
        }
    }
    Ok(args)
}

impl Args {
    /// What is given on the command line wins over the file.
    fn change(&self, settings: &mut Settings) {
        if let Some(port) = self.port {
            settings.listen.iter_mut().for_each(|a| a.set_port(port));
        }
        if let Some((device, control)) = &self.mixer {
            settings.mixer_device = device.clone();
            settings.mixer_control = Some(control.clone());
        }
    }
}

type Sound = (Box<dyn Output>, Option<Arc<dyn Mixer>>);

#[cfg(feature = "alsa-output")]
fn sound(silent: bool, settings: &Settings) -> Result<Sound, String> {
    if silent {
        return Ok((Box::new(Null::default()), None));
    }
    let mixer = settings.mixer_control.as_ref().map(|control| -> Arc<dyn Mixer> {
        ampd::output::alsa::Control::new(&settings.mixer_device, control)
    });
    Ok((Box::new(ampd::output::alsa::Alsa::new(&settings.device)), mixer))
}

#[cfg(not(feature = "alsa-output"))]
fn sound(silent: bool, _settings: &Settings) -> Result<Sound, String> {
    if silent {
        return Ok((Box::new(Null::default()), None));
    }
    Err("this ampd was built without ALSA; use --output null".into())
}

async fn damaged(lib: &Library) {
    while !lib.is_damaged() {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let mut settings = match &args.config {
        Some(file) => {
            let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
            config::parse(&text).map_err(|e| format!("{}: {e}", file.display()))?
        }
        None => Settings::default(),
    };
    args.change(&mut settings);
    let music_dir = args.music_dir.or(settings.music_dir.clone()).unwrap_or_else(|| "/var/lib/mpd/music".into());
    if let Some(dir) = args.db.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let (output, mixer) = sound(args.silent, &settings)?;
    let lib = Arc::new(Library::open(Config::new(&music_dir, &args.db))?);
    let player = Arc::new(Player::new(Arc::new(move |uri: &str, cancel: &Cancel| source::open(&music_dir, uri, cancel)), output));
    player.set_replay_gain(settings.replay_gain);
    let playlists = settings.playlist_dir.clone().unwrap_or_else(|| args.db.with_file_name("playlists"));
    let server = Server::new(lib.clone(), player.clone(), mixer, settings.access, playlists, &args.db.with_file_name("stickers.db"))?;

    let state_file = args.db.with_file_name("state.json");
    if let Some(mut saved) = state::load(&state_file) {
        if settings.restore_paused && saved.state == State::Play {
            saved.state = State::Pause;
        }
        player.restore(saved);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    runtime.block_on(async {
        let api = tokio::net::TcpListener::bind(args.api).await?;
        log::info!("library interface on {}", args.api);
        tokio::spawn(state::keep(player.clone(), state_file.clone()));
        let mut clients = tokio::task::JoinSet::new();
        let both = settings.listen.iter().any(|a| a.is_ipv4());
        for address in &settings.listen {
            let listener = listen(*address, both).map_err(|e| format!("{address}: {e}"))?;
            log::info!("MPD protocol on {address}");
            clients.spawn(server.clone().serve(listener));
        }
        // What the last scan found is served while this one runs.
        lib.request_scan();
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = ampd::api::serve(api, lib.clone()) => result?,
            // The service is started again, and with that comes a new library.
            _ = damaged(&lib) => return Err("the library was damaged".into()),
            Some(result) = clients.join_next() => result??,
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })?;
    if let Err(e) = state::store(&state_file, &player.save()) {
        log::error!("{}: {e}", state_file.display());
    }
    player.stop();
    // Do not wait for a running scan: a commit is all or nothing.
    runtime.shutdown_background();
    Ok(())
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,symphonia=error")).init();
    let args = match args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("ampd: {e}");
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interface_cannot_be_opened_to_the_network() {
        let parse = |a: &[&str]| args(a.iter().map(|s| s.to_string()));
        assert!(parse(&["--api", "0.0.0.0:6601"]).is_err());
        assert!(parse(&["--api", "[::1]:7000"]).is_ok());
        assert!(parse(&["--db"]).is_err());
        assert!(parse(&["--dbb", "x"]).is_err());
    }

    /// The start script finds the sound card; mpd.conf may name an old one.
    #[test]
    fn the_mixer_can_be_given_and_wins_over_the_file() {
        let given = |list: &[&str]| {
            let mut settings = config::parse("audio_output {\ntype \"alsa\"\nmixer_type \"none\"\n}").unwrap();
            args(list.iter().map(|s| s.to_string())).unwrap().change(&mut settings);
            (settings.mixer_device, settings.mixer_control)
        };
        assert_eq!(given(&[]).1, None);
        assert_eq!(given(&["--mixer", "hw:1", "Digital"]), ("hw:1".into(), Some("Digital".into())));
        assert!(args(["--mixer", "hw:1"].iter().map(|s| s.to_string())).is_err());
    }
}
