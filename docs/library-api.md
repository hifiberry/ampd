# Library interface

HTTP and JSON for programs on the same device, on `127.0.0.1:6601`
(`--api`). There is no login, so it listens on loopback addresses only and
answers only requests whose `Host` is `localhost`, `127.0.0.1` or `[::1]`.

Ask for what you need when you need it. There is no reason to keep a copy.

| Request | Answer |
|---|---|
| `GET /library` | counts, `scanning`, `version`, `generation` |
| `GET /library/scan` | what the running scan does and how far it is |
| `GET /albums` | `{"version", "albums": [...]}`, by name, without tracks |
| `GET /albums/{id}` | the album with its `tracks` in playing order |
| `GET /artists`, `GET /artists/{id}` | album artists with `album_count` and `metadata`; the biography only with one artist |
| `GET /tracks`, `GET /tracks/{id}` | songs, by path |
| `GET /genres` | genres with the number of albums |
| `GET /albums/{id}/cover`, `GET /tracks/{id}/cover` | the image; 404 if there is none, 500 if the music cannot be read |
| `POST /library/update` | 202; looks for new, changed and removed files |
| `POST /enrichment` | stores details that were looked up elsewhere |
| `GET /events` | WebSocket |

## Filters

All that are given have to match. An unknown parameter is an error (400).

| List | Parameters |
|---|---|
| `/albums` | `artist` (id), `artist_name`, `name` (both exact), `genre`, `text` |
| `/artists` | `name` (exact), `mbid`, `genre` (of the looked-up details), `text` |
| `/tracks` | `album` (id), `path`, `text` |
| all | `offset`, `limit` |

`genre` may be repeated; one of them has to match. `text` ignores case and
accents: for albums and artists it is any part of the name, for tracks every
word is the start of a word in title, artist or album.

## Ids

Ids are strings and stay the same across rescans and new databases: an artist's
comes from the name, an album's from album artist, name and folder. Songs that
name no album are in one called "Unknown Album" per artist and folder; their
own `album` stays null. The id of a
track is only good until the database is rebuilt; its `path` is the lasting name.

## Has anything changed?

- `version` changes with anything a client can see. It is also the `ETag` of
  the lists: send it as `If-None-Match` and an unchanged list is a 304.
- `generation` changes when the library was rebuilt from nothing, which loses
  what was stored with `/enrichment`.

Compare both for equality only. `/events` sends the current state first, then:

```json
{"type": "changed", "version": "...", "generation": "..."}
{"type": "scan", "running": true, "percent": 5.8, ...}
```

## The scan

`GET /library/scan` answers at any time. `/events` sends the same with
`"type": "scan"` at the start of a scan, about every three seconds and at its
end.

```json
{
  "running": true, "started": 1798693980, "elapsed_s": 1140,
  "files_found": 212135, "counted": true,
  "to_read": 212135, "read": 12497, "unreadable": 0,
  "percent": 5.8, "remaining_s": 16740,
  "folder": null,
  "reading": ["ABBA/Gold/02 Knowing Me.flac"],
  "song": {"path": "ABBA/Gold/01 Dancing Queen.flac", "title": "Dancing Queen",
           "artist": "ABBA", "album": "Gold"},
  "last": null
}
```

- A scan looks only into folders whose time has changed since the last one,
  which adding, deleting and renaming files does. Then ampd checks all files,
  for tags written without a change to the folder: after every requested scan,
  and once a day after a start. The check is not reported here and ends when a
  scan is requested. If it finds something, `changed` is sent as always, and
  `checked` at its end. If it finds more than 500 files to read, a scan that is
  reported takes its place.
- Folders with files changed in the last ten minutes, with links, or on a FAT
  disk are always looked into.
- The first scan looks through all folders (`folder` is the one it is in) and at the
  same time reads the tags of the new and changed files: `read` of `to_read`.
  `counted` is true once all folders are done and the numbers are final.
- A new song is in the library as soon as its file is found. Until its tags are
  read, artist, album, title, track and year are what the names of the file and
  its folders say. The first scan lists all songs like this before it reads any
  tags. An album whose tags differ from its folder gets another id with them.
- `percent` is about all files, `remaining_s` follows the pace of the last five
  minutes. Both are null while they cannot be known: the total is only known
  once `counted`, or from the last complete scan.
- `reading` are the files being read now, `song` is the one read last.
- `last` is how the last scan since the start of ampd ended: `finished`,
  `took_s`, `added`, `updated`, `removed`, `unavailable` (folders that could not
  be read; their songs were kept) and `error`, if it was broken off.

## Enrichment

```json
{
  "library_generation": "...",
  "artists": [{"name": "Emerson, Lake & Palmer", "split_into": ["Emerson, Lake & Palmer"],
               "mbid": [], "is_multi": false, "genres": [], "thumb_url": [],
               "banner_url": [], "biography": null, "biography_source": null}],
  "albums": [{"id": "...", "genres": ["Progressive Rock"]}]
}
```

- The fields of an artist replace what was stored. Unknown artists and albums
  are skipped. Empty album genres change nothing.
- `split_into` corrects how the album artist tagged as `name` was split. It is
  kept for files added later. A malformed claim is ignored as a whole.
- With a `library_generation` that is not current nothing is stored: 409.
- The answer counts what changed and has the new `library_version`.

Everything stored this way is kept apart from the file tags and survives scans.
