# ampd

A music player daemon in Rust that speaks the MPD protocol, made for
HiFiBerryOS. Work in progress: see the
[design](docs/superpowers/specs/2026-12-30-ampd-design.md) for what is planned.

Works today:

- the music library: scanning, SQLite, search
- the [library interface](docs/library-api.md), local HTTP for audiocontrol

## Build and test

Rust 1.89 or newer and a C compiler, for the bundled SQLite.

```sh
cargo test
cargo run --release -- --music-dir ~/Music --db /tmp/library.db
curl 'http://127.0.0.1:6601/albums?limit=5'
```

`tests/fixtures/make.sh` regenerates the audio files the tests use.

## Size

200,000 songs, 16,667 albums, on four cores of a workstation: 23 MB of memory
at most during the first scan, 15 MB when started again, all albums as JSON in
16 ms, a search in 3 ms. The files were generated and hold tags but no audio,
so scan times say nothing about real music. Not yet measured on a Raspberry Pi.
