# To do

What is planned and in which order is in
`docs/superpowers/specs/2026-12-30-ampd-design.md`. This is what was put off.

## Measure on a Raspberry Pi 3

Memory, scan time and CPU load are known from a workstation only. Start:
build with `--features alsa-output` for arm64, then scan a real library.

## Encrypted HLS

`src/source/hls.rs` refuses stations with `EXT-X-KEY` (AES-128) and playlists
with `EXT-X-BYTERANGE`. Needs a station that uses them, to test with.

## Cover art and tags of files on servers

A file over HTTP shows its address only. Its tags are in reach of the decoder.

## Stickers and queue of MPD

Whoever changes from MPD to ampd starts with an empty queue and without the
stickers in `/var/lib/mpd/sticker.sql`. Playlists are taken over. An import
needs the layout of MPD's sticker database, read from a real file.

## The announced name

The package announces ampd with the host name, through a file for Avahi, and
also while ampd is stopped. MPD's package announces the pretty host name.

## Dolby Atmos files

Music shops sell them as E-AC-3 in `.m4a`. ampd has no decoder for it: such a
song is in the library, playing it is an error, and the next one is played. In
a library of 205,825 songs it was about 4,200. The crate `filmcraft-ac3` 0.9.0
(MIT or Apache-2.0, needs Rust 1.95) decoded two of them without an error; the
difference to FFmpeg was at least 30 dB below the sound in every channel. The
format has decoders fill in random noise, so they never match exactly. It gives
the 5.1 mix without the height effects. Missing: the decision to use it, its
place in `src/decode/mp4.rs`, a test file.

## Before the package replaces hifiberry-mpd

The script that checks the images of hifiberry-os asks for `hifiberry-mpd` by
name.
