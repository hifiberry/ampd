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
