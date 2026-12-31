//! The start script, with stand-ins for the tools of the system.

use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::Command;

fn tool(dir: &Path, name: &str, text: &str) {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn shares_are_linked_and_the_users_files_are_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let [bin, music, shares, home] = ["bin", "music", "shares", "home"].map(|d| t.join(d));
    for d in [&bin, &music.join("mine"), &music.join("own"), &shares.join("nas one"), &shares.join("mine"), &home.join("etc")] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(music.join("mine/a.flac"), "x").unwrap();
    symlink(shares.join("gone"), music.join("dead")).unwrap();
    symlink("/media/usb/not-plugged-in", music.join("usb")).unwrap();
    symlink(music.join("own"), music.join("alive")).unwrap();
    std::fs::write(home.join("etc/mpd.conf"), format!("music_directory\t\"{}\"\n", music.display())).unwrap();
    let list = format!("printf '%s\\n' '{0}/nas one' '{0}/mine' '{0}/not-mounted'", shares.display());
    tool(&bin, "config-sambamount", &list);
    tool(&bin, "config-soundcard", "case $2 in --hw) echo 1;; *) echo 'Digital Volume';; esac");
    tool(&bin, "id", "echo 0");
    tool(&bin, "ampd", "printf '<%s>' \"$@\"");
    let run = |arg: &[&str]| {
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let out = Command::new("packaging/start-ampd").args(arg).env("PATH", path).env("HOME", &home).env("AMPD_SHARES", &shares)
            .env("AMPD", bin.join("ampd")).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let config = home.join("etc/mpd.conf");
    assert!(run(&[]).ends_with(&format!("<--player-config></etc/audiocontrol/players.d/mpd.json><--config><{}><--mixer><hw:1><Digital Volume>", config.display())));
    assert_eq!(std::fs::read_link(music.join("nas one")).unwrap(), shares.join("nas one"));
    assert!(music.join("mine/a.flac").is_file(), "a folder of the same name is never replaced");
    assert_eq!(std::fs::read_dir(music.join("mine")).unwrap().count(), 1, "nor gets anything put into it");
    assert!(music.join("usb").is_symlink(), "the link of the user, whose disk comes back");
    assert!(!music.join("dead").is_symlink() && music.join("alive").is_symlink());
    assert!(!music.join("not-mounted").is_symlink());

    std::fs::remove_dir(shares.join("nas one")).unwrap();
    assert!(!run(&["--links"]).contains("--config"));
    assert!(!music.join("nas one").is_symlink());

    // Without an answer about the card, what is configured counts.
    for broken in ["exit 1", "case $2 in --hw) echo 1;; esac"] {
        tool(&bin, "config-soundcard", broken);
        assert!(run(&[]).ends_with("mpd.conf>"), "{broken}");
    }
}
