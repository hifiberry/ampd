use ampd::library::{Config, Library};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage: ampd [--music-dir DIR] [--db FILE] [--api ADDRESS:PORT]

  --music-dir  the music folder       (/var/lib/mpd/music)
  --db         the library database   (/var/lib/ampd/library.db)
  --api        the library interface  (127.0.0.1:6601); loopback addresses only";

struct Args {
    music_dir: PathBuf,
    db: PathBuf,
    api: SocketAddr,
}

fn args(mut given: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        music_dir: "/var/lib/mpd/music".into(),
        db: "/var/lib/ampd/library.db".into(),
        api: SocketAddr::from(([127, 0, 0, 1], 6601)),
    };
    while let Some(name) = given.next() {
        let mut value = || given.next().ok_or(format!("{name} needs a value"));
        match name.as_str() {
            "--music-dir" => args.music_dir = value()?.into(),
            "--db" => args.db = value()?.into(),
            "--api" => {
                let text = value()?;
                args.api = text.parse().map_err(|_| format!("not an address with a port: {text}"))?;
                if !args.api.ip().is_loopback() {
                    return Err(format!("{text}: the library interface has no login and stays on this device"));
                }
            }
            _ => return Err(format!("unknown option {name}\n\n{USAGE}")),
        }
    }
    Ok(args)
}

fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(dir) = args.db.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lib = Arc::new(Library::open(Config::new(args.music_dir, args.db))?);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(args.api).await?;
        log::info!("library interface on {}", args.api);
        // What the last scan found is served while this one runs.
        lib.request_scan();
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = ampd::api::serve(listener, lib) => result,
            _ = terminate.recv() => Ok(()),
            _ = tokio::signal::ctrl_c() => Ok(()),
        }
    })?;
    // Do not wait for a running scan: a commit is all or nothing.
    runtime.shutdown_background();
    Ok(())
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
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
}
