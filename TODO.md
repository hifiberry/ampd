# To do

What is planned and in which order is in
`docs/superpowers/specs/2026-12-30-ampd-design.md`. This is what was put off.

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

## Before the package replaces hifiberry-mpd

The script that checks the images of hifiberry-os asks for `hifiberry-mpd` by
name.

`hbos-minimal` and `hbos-full` have to be released in version 0.17 first. With
0.16, installing ampd removes them.

hifiberry-mpd has to start when it is installed in place of ampd. Until then
it starts with the next reboot. Its package is `packages/mpd` in hifiberry-os:
`debian/postinst` only restarts an MPD that already runs.
