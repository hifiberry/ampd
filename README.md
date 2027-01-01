# ampd

A music player daemon in Rust that speaks the MPD protocol, made for
HiFiBerryOS. Work in progress: see the
[design](docs/superpowers/specs/2026-12-30-ampd-design.md) for what is planned.

Works today:

- the music library: scanning, SQLite, search
- the [library interface](docs/library-api.md), local HTTP for audiocontrol
- gapless playback of local FLAC, MP3, AAC, ALAC, Vorbis, Opus, WAV and AIFF
  files through ALSA, and of AC-3 and E-AC-3 in MP4. Dolby Atmos plays as the
  5.1 mix in the file, without the height effects
- DSD from DSF and DFF files, turned into PCM with 176.4 or 192 kHz. Not DST,
  the compressed kind of DFF
- radio and files over HTTP and HTTPS: MP3, AAC and HE-AAC, Ogg (Vorbis, Opus,
  FLAC), HLS, M3U and PLS playlists, station names and titles. A lost station
  is called again
- the MPD protocol as far as audiocontrol needs it: queue, playback, `idle`,
  `find`, `search` and `list` with filters, browsing, cover art. Settings are
  read from an existing `mpd.conf` with `--config`

Saved playlists (M3U files), stickers and ReplayGain work as clients of MPD
expect.

Not yet: encrypted HLS, crossfade.

## Package

    packaging/build-deb.sh arm64

builds `hifiberry-ampd` in a container and puts it into `out/`. It is installed
instead of `hifiberry-mpd` and uses the same music folder, playlists and
`~/etc/mpd.conf`. The start script links mounted network shares into the music
folder and passes the sound card's mixer to ampd; it does not change the file.

Volume belongs to the system: ampd drives an ALSA mixer control (`Master`) and
has no volume of its own. Without the control, volume commands fail.

## Build and test

Rust 1.95 or newer and a C compiler, for the bundled SQLite.

```sh
cargo test
cargo run --release -- --music-dir ~/Music --db /tmp/library.db --output null
curl 'http://127.0.0.1:6601/albums?limit=5'
```

Sound needs `--features alsa-output` and the ALSA headers (`libasound2-dev`).
Without them there is only `--output null`, which plays nothing at the right
speed.

`tests/fixtures/make.sh` regenerates the audio files the tests use.

## Size

200,000 songs, 16,667 albums, on four cores of a workstation: 23 MB of memory
at most during the first scan, 15 MB when started again, all albums as JSON in
16 ms, a search in 3 ms. The files were generated and hold tags but no audio,
so scan times say nothing about real music.

A Raspberry Pi 4 with 205,825 songs on a network share, started from a USB
stick:

| | Time |
|---|---|
| First scan: all songs listed by the names of their files | 10 min |
| First scan: all tags read | 4 h 41 min |
| Scan after a start, nothing changed | 13 s |
| Scan that looks into every folder | 5 to 9 min |

It used 20 to 41 MB of memory. Over a network, reading tags takes as long as
the server takes to open a file.

Over the MPD protocol, the way audiocontrol reads everything (windows of 5,000
songs) takes 1.35 s for the same library, with 29 MB of memory at most.
