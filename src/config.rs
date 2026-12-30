//! The settings ampd takes from an existing mpd.conf. What it does not know
//! there it leaves alone.

use crate::server::{Access, Permissions};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Settings {
    pub music_dir: Option<PathBuf>,
    /// Where clients of the MPD protocol connect.
    pub listen: Vec<SocketAddr>,
    pub access: Access,
    /// The ALSA device, and the mixer control for the volume.
    pub device: String,
    pub mixer_device: String,
    pub mixer_control: Option<String>,
    /// Do not start to play by itself after a restart.
    pub restore_paused: bool,
    pub playlist_dir: Option<PathBuf>,
    pub replay_gain: crate::replay_gain::Settings,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            music_dir: None,
            listen: vec![SocketAddr::from((Ipv4Addr::UNSPECIFIED, 6600))],
            access: Access::default(),
            device: "default".into(),
            mixer_device: "default".into(),
            mixer_control: Some("Master".into()),
            restore_paused: false,
            playlist_dir: None,
            replay_gain: Default::default(),
        }
    }
}

/// Splits `name "value"` and tells what is behind the value.
fn setting(line: &str) -> Result<(&str, String), String> {
    let (name, rest) = line.split_once([' ', '\t']).ok_or("a value is missing")?;
    let rest = rest.trim();
    let Some(quoted) = rest.strip_prefix('"') else {
        return Ok((name, rest.split([' ', '\t', '#']).next().unwrap_or_default().into()));
    };
    let mut value = String::new();
    let mut chars = quoted.chars();
    loop {
        match chars.next() {
            Some('\\') => value.extend(chars.next()),
            Some('"') => return Ok((name, value)),
            Some(c) => value.push(c),
            None => return Err("a closing quote is missing".into()),
        }
    }
}

fn address(host: &str, port: u16) -> Result<Option<SocketAddr>, String> {
    let ip = match host {
        "any" => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        // A socket in the file system, which ampd does not offer yet.
        h if h.starts_with(['/', '~', '@', '$']) => return Ok(None),
        h => h.trim_matches(['[', ']']).parse().map_err(|_| format!("not an address: {h}"))?,
    };
    Ok(Some(SocketAddr::new(ip, port)))
}

pub fn parse(text: &str) -> Result<Settings, String> {
    let mut settings = Settings::default();
    let (mut hosts, mut port) = (Vec::new(), 6600);
    let (mut passwords, mut default) = (Vec::new(), None);
    // The kind of the block a line is in, and what was set there.
    let mut block: Option<(String, Vec<(String, String)>)> = None;
    let mut have_output = false;
    let mut patience = Access::default().patience;
    for (number, line) in text.lines().enumerate() {
        let failed = |e: String| format!("line {}: {e}", number + 1);
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((kind, values)) = &mut block {
            if line.starts_with('}') {
                let get = |name: &str| values.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
                if kind == "audio_output" && !have_output && get("type").as_deref() == Some("alsa") {
                    have_output = true;
                    settings.device = get("device").unwrap_or(settings.device);
                    settings.mixer_device = get("mixer_device").unwrap_or(settings.mixer_device);
                    settings.mixer_control = match get("mixer_type").as_deref() {
                        Some("none" | "null") => None,
                        // Volume is the system's in every case.
                        _ => get("mixer_control").or(settings.mixer_control),
                    };
                }
                block = None;
            } else {
                let (name, value) = setting(line).map_err(failed)?;
                values.push((name.into(), value));
            }
            continue;
        }
        if let Some(kind) = line.strip_suffix('{') {
            block = Some((kind.trim().into(), Vec::new()));
            continue;
        }
        let (name, value) = setting(line).map_err(failed)?;
        match name {
            "music_directory" => settings.music_dir = Some(value.into()),
            "bind_to_address" => hosts.push(value),
            "port" => port = value.parse().map_err(|_| failed(format!("not a port: {value}")))?,
            "password" => {
                let (password, list) = value.rsplit_once('@').ok_or_else(|| failed("password needs the form \"PASSWORD@PERMISSIONS\"".into()))?;
                passwords.push((password.to_string(), Access::parse(list).map_err(failed)?));
            }
            "connection_timeout" => {
                let seconds: u64 = value.parse().map_err(|_| failed(format!("not a number of seconds: {value}")))?;
                patience = Duration::from_secs(seconds.max(1));
            }
            "playlist_directory" => settings.playlist_dir = Some(value.into()),
            "replaygain" => {
                settings.replay_gain.mode = crate::replay_gain::Mode::parse(&value).ok_or_else(|| failed(format!("not a ReplayGain mode: {value}")))?;
            }
            "replaygain_preamp" | "replaygain_missing_preamp" => {
                let decibels = value.parse().ok().filter(|d: &f64| d.abs() <= 15.0).ok_or_else(|| failed(format!("not -15 to 15 dB: {value}")))?;
                let missing = name == "replaygain_missing_preamp";
                *(if missing { &mut settings.replay_gain.missing_preamp } else { &mut settings.replay_gain.preamp }) = decibels;
            }
            "restore_paused" => settings.restore_paused = matches!(value.as_str(), "yes" | "true" | "1"),
            "default_permissions" => default = Some(Access::parse(&value).map_err(failed)?),
            _ => {}
        }
    }
    if block.is_some() {
        return Err("a closing brace is missing".into());
    }
    if !hosts.is_empty() {
        settings.listen = Vec::new();
        for host in &hosts {
            match address(host, port)? {
                Some(a) => settings.listen.push(a),
                None => log::warn!("{host}: sockets in the file system are not supported yet"),
            }
        }
    } else {
        settings.listen[0].set_port(port);
    }
    // Who sets a password means to keep others out.
    let open = if passwords.is_empty() { Permissions::ALL } else { Permissions::NONE };
    settings.access = Access { passwords, default: default.unwrap_or(open), patience };
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_ampd_knows_is_read_and_the_rest_is_left_alone() {
        let s = parse(r#"
            # a comment
            music_directory   "/data/My \"Music\""
            bind_to_address "localhost"
            bind_to_address "::1"
            bind_to_address "/run/mpd/socket"
            port "6601"   # another comment
            password "pa@ss@read,add"
            default_permissions "read"
            zeroconf_name "Player"
            replaygain "album"
            connection_timeout "20"
            replaygain_preamp "-3"
            input {
                plugin "curl"
            }
            audio_output {
                type "httpd"
                device "no"
            }
            audio_output {
                type          "alsa"
                name "x"
                device "hw:1"
                mixer_control "Digital"
            }
        "#).unwrap();
        assert_eq!(s.music_dir.unwrap().to_str(), Some("/data/My \"Music\""));
        assert_eq!(s.listen, ["127.0.0.1:6601".parse().unwrap(), "[::1]:6601".parse().unwrap()]);
        assert_eq!(s.access.passwords, [("pa@ss".to_string(), Access::parse("read,add").unwrap())]);
        assert_eq!(s.access.default, Permissions::READ);
        assert_eq!(s.access.patience, Duration::from_secs(20));
        assert_eq!((s.replay_gain.mode.name(), s.replay_gain.preamp), ("album", -3.0));
        assert_eq!((s.device.as_str(), s.mixer_control.as_deref()), ("hw:1", Some("Digital")));
    }

    #[test]
    fn a_password_alone_closes_the_door() {
        assert_eq!(parse("password \"x@read\"").unwrap().access.default, Permissions::NONE);
        assert_eq!(parse("").unwrap().access.default, Permissions::ALL);
    }

    /// Starting with other permissions than meant would be worse than not.
    #[test]
    fn mistakes_that_matter_are_errors() {
        for bad in ["password \"x\"", "default_permissions \"raed\"", "port \"x\"", "bind_to_address \"example\"",
            "audio_output {", "music_directory \"/x"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
