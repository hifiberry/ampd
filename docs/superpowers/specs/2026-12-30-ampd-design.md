# ampd: design

Status: approved 2026-12-30

Marks: **[decided]** by the owner, **[proposal]** filled in here and open to
correction. Unmarked statements are facts, checked in code or by a test.

## Intent

A new music player daemon in Rust that replaces MPD in HiFiBerryOS
**[decided]**. Two reasons: MPD brings many libraries HiFiBerryOS does not
need, and we want a new code base of our own **[decided]**.

## Goals

1. AudioControl (`acr`), the web interface and common MPD apps keep working
   **[decided]**.
2. `acr` reads the music library from ampd on demand, without the MPD protocol
   and without a second copy in memory **[decided]**.
3. Playable soon after start: connections are accepted and the queue is
   restored before any scan, network or mount is ready **[proposal]**.
4. Light with a library of 200,000 songs on a device with 1 GB **[proposal]**.

## Non-goals

- Full MPD compatibility: no partitions, client-to-client messages, multiple
  outputs or outputs other than ALSA **[decided]**, as part of choosing
  "common MPD apps".
- WMA, APE, WavPack and tracker files **[decided]**. DSD comes later
  **[decided]**; since 0.2.0 it is turned into PCM.
- Fetching metadata from the internet. `acr` keeps doing that.

## Anti-goals

- **A volume of its own.** Volume is global in HiFiBerryOS **[decided]**. ampd
  drives the system's ALSA mixer control and has no software volume. If the
  control is missing, volume commands fail; they never fall back.
- Music that silently disappears. A file ampd cannot play stays in the library
  and the reason is logged.
- Ported MPD code. MPD is GPL; ampd is MIT **[proposal]**.

## Approaches

How `acr` reads the library:

- **A local HTTP interface in ampd: proposed.** Same style as the API of `aas`,
  easy to test, no shared build. Costs one local request per query.
- `acr` opens ampd's database file: fastest, but ties `acr` to the table
  layout, so the two could no longer be updated separately.
- ampd as a Rust library inside `acr`: no request at all, but both would have
  to be built and restarted together.

Where ampd keeps the library:

- **SQLite: proposed.** Queries run from disk with a small, fixed cache, so
  memory does not grow with the library. It is a C library, and `acr` already
  ships it. It is the one planned C dependency besides ALSA.
- In memory with a file, as MPD does: simple, but memory grows with the library.
- A database in pure Rust: we would write sorting and search ourselves.

## Parts

One daemon, one binary. Each part can be tested without the others.

| Part | Job |
|---|---|
| `protocol` | parse MPD commands, format replies; no I/O |
| `server` | port 6600 and a local socket, permissions, `idle` |
| `queue` | songs, order, random, repeat, single, consume; no I/O |
| `library` | scan, tags, SQLite, search, change counters |
| `api` | the library interface for `acr` |
| `source` | files, HTTP(S), ICY titles, HLS |
| `decode` | Symphonia, plus the AAC and Opus decoders below |
| `player` | decoding ahead, gapless change, ReplayGain, seek |
| `output` | ALSA; a null output for tests |
| `state` | queue, position and modes across restarts |

Playback runs in its own threads. A slow scan, client or network read must not
interrupt it.

## Library interface

HTTP and JSON on 127.0.0.1 only **[proposal]**. Not reachable from the network,
like the API of `aas`.

What `acr` does today: it loads every album, artist and track over the MPD
protocol into its own maps, then writes looked-up genres, artist images,
biographies and artist splits into them. With 202,393 songs that took 720 s and
255 to 370 MB, by the figures recorded in its `Cargo.toml`. So ampd has to take
the written data as well, or `acr` would still need its copy.

| Request | Answer |
|---|---|
| `GET /library` | counts, scan state, version and generation |
| `GET /albums`, `GET /artists` | lists; filters: artist, genre, text; sorted; paged |
| `GET /albums/{id}`, `GET /artists/{id}` | one entry; an album with its tracks |
| `GET /tracks` | tracks by album, path or text; paged |
| `GET /genres` | genres with counts |
| `GET /albums/{id}/cover`, `GET /tracks/{id}/cover` | the image |
| `POST /library/update` | start a scan |
| `POST /enrichment` | a batch of artist details, splits and album genres |
| `GET /events` | WebSocket: library changed, scan progress |

- **Lists carry no tracks**, only counts, so listing all albums stays small.
  Large answers are streamed from the database, never built in memory first.
- **Ids are stable** across restarts and rescans: albums from album artist,
  album name and folder; artists from the name.
- **Two counters.** The *version* changes with anything visible and works as an
  ETag. The *generation* changes only on a full rebuild. `POST /enrichment`
  names a generation and is refused if it is out of date. These are the rules
  `acr` already uses.
- **Enrichment is stored apart from file tags**, so a rescan does not lose it
  and it can be removed without reading the files again.
- **Artist separators** and the split rules move to ampd: a split at the
  separators first, corrected later by enrichment, as in `acr` today.
- Deleting albums and tracks stays off by default, as it is in `acr`.

In `acr` this needs a second library backend behind its existing
`LibraryInterface`. Several of the default methods there fetch all albums and
filter them; that backend has to replace those with queries. Playback control
can stay on the MPD protocol. The change to `acr` is a separate step and needs
the owner's go-ahead. Until then `acr` works with ampd over the MPD protocol.

## MPD protocol

Version 1 covers the commands `acr` uses, then those of common apps: browsing,
`find`, `search` and `list` with filter expressions, saved playlists, queue
editing with ids and ranges, `plchanges`, `idle`, command lists, `albumart`,
`readpicture`, stickers, `replay_gain_mode`, `outputs`. `acr` also sends `config`
over TCP to find the music folder; ampd answers that for local clients.

Apps to test with **[proposal]**: `mpc`, ncmpcpp, M.A.L.P. on Android
and one iOS client.

## Formats

| Format | Decoder | Checked |
|---|---|---|
| FLAC, MP3, Vorbis, WAV, ALAC, AIFF | Symphonia 0.6 | not yet |
| AAC, HE-AAC | `rusty_aac` 2.3 | 8 of 8 live stations match FFmpeg (correlation 0.99999 or better) |
| Opus | `ruopus` 0.2 | matches libopus at 24, 64 and 160 kbit/s (0.99998) |
| DSD (DSF, DFF) | own filter | to PCM, 176.4 or 192 kHz; DST is refused |
| AC-3, E-AC-3 | `filmcraft-ac3` 0.9 | two songs in 5.1 match FFmpeg (0.999 or better) |

`syom`, the other AAC candidate, failed on 5 of the same 8 stations. Symphonia
decodes only the basic layer of HE-AAC. The recordings were 44.1 kHz stereo; it
was not checked which of them use parametric stereo. Speed was measured only on
a workstation, so a Pi 3 is still to be measured. Both chosen decoders are
young, so they sit behind our own interface and can be replaced.

## Output

ALSA `default`, which reaches both `aas` and PipeWire. The device is opened at
the file's own rate and format, and samples are not changed unless ReplayGain is
on or the device refuses the format. After next, previous or seek, ampd must not
wait on the ALSA poll descriptor alone: PipeWire's plugin never signals it again
after a drop, which froze MPD (hifiberry-os#646).

## Package

`hifiberry-ampd`, a systemd user unit like today's, installable instead of
`hifiberry-mpd` and never beside it. It uses the same music folder and
playlists, and reads the settings it knows from the existing `mpd.conf`.
MPD stays the default until ampd is proven **[proposal]**.

## Order of work

1. Library: scan, database and the interface for `acr`.
2. Queue, player and ALSA output for local files.
3. The MPD commands `acr` uses. First trial on a device with `acr` unchanged.
4. Radio: HTTP, ICY titles, HE-AAC, HLS.
5. The `acr` library backend, then measuring memory and load time again.
6. The remaining MPD commands, tested with the apps above.
7. Package, and a trial on the small image.

## Testing

Tests first. Protocol tests run against ampd and, as a cross-check, against a
real MPD. Audio tests compare decoded samples with FFmpeg. A generated library
of 200,000 songs checks memory and query time. On a device: start time, gapless,
skipping and seeking on both `aas` and PipeWire, and a pulled network cable.

## Open

- Where the repository lives: public on GitHub or private.
- Memory and speed targets on a Pi 3, after the first measurement.

## Left to the builder

Table layout, port of the library interface, buffer sizes, thread layout and
file names.
