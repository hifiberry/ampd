mod common;
use ampd::library::*;
use common::*;
use lofty::tag::ItemKey;
use std::fs;

fn names(albums: &[Album]) -> Vec<&str> {
    albums.iter().map(|a| a.name.as_str()).collect()
}
fn all_albums(lib: &Library) -> Vec<Album> {
    lib.albums(&AlbumQuery::default()).unwrap()
}
fn artist_names(lib: &Library) -> Vec<String> {
    lib.artists(&ArtistQuery::default()).unwrap().into_iter().map(|a| a.name).collect()
}
fn summary(name: &str) -> ArtistSummary {
    ArtistSummary { name: name.into(), ..Default::default() }
}

#[test]
fn every_supported_format_is_read_with_its_tags() {
    for ext in ["flac", "mp3", "ogg", "opus", "m4a"] {
        let m = Music::new();
        fs::copy(fixture(&format!("tone.{ext}")), m.dir().join(format!("a.{ext}"))).unwrap();
        let lib = m.scanned();
        let t = &lib.tracks(&TrackQuery::default()).unwrap()[0];
        assert_eq!(t.title.as_deref(), Some("Tone"), "{ext}");
        assert_eq!(t.artists, ["Singer"], "{ext}");
        assert_eq!(t.album_artists, ["Band"], "{ext}");
        assert_eq!(t.album.as_deref(), Some("Tones"), "{ext}");
        assert_eq!((t.track, t.disc), (Some(3), Some(1)), "{ext}");
        assert_eq!(t.genres, ["Rock"], "{ext}");
        assert_eq!(t.date.as_deref(), Some("1999"), "{ext}");
        assert!((450..650).contains(&t.duration_ms), "{ext}: {}", t.duration_ms);
        assert!(t.playable, "{ext}");
    }
}

#[test]
fn a_file_we_cannot_play_is_listed_and_marked() {
    let m = Music::new();
    fs::write(m.dir().join("old.wma"), b"not really").unwrap();
    fs::write(m.dir().join("notes.txt"), b"text").unwrap();
    let lib = m.scanned();
    let t = lib.tracks(&TrackQuery::default()).unwrap();
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].path, "old.wma");
    assert!(!t[0].playable);
}

#[test]
fn a_damaged_file_does_not_stop_the_scan() {
    let m = Music::new();
    fs::write(m.dir().join("bad.flac"), b"fLaC garbage").unwrap();
    m.track("a/1.flac", "Good", "X", "t", 1);
    let lib = m.scanned();
    assert_eq!(lib.status().unwrap().tracks, 2);
}

#[test]
fn discs_in_subfolders_are_one_album_in_disc_order() {
    let m = Music::new();
    for (p, disc, title) in [("X/Live/CD2/1.flac", "2", "second"), ("X/Live/CD1/1.flac", "1", "first")] {
        m.song(p, &[(ItemKey::AlbumTitle, "Live"), (ItemKey::AlbumArtist, "X"), (ItemKey::TrackTitle, title),
            (ItemKey::DiscNumber, disc), (ItemKey::TrackNumber, "1")]);
    }
    let lib = m.scanned();
    let albums = all_albums(&lib);
    assert_eq!(albums.len(), 1);
    let detail = lib.album(albums[0].id).unwrap().unwrap();
    let titles: Vec<_> = detail.tracks.iter().map(|t| t.title.clone().unwrap()).collect();
    assert_eq!(titles, ["first", "second"]);
}

#[test]
fn albums_sharing_a_name_are_kept_apart() {
    let m = Music::new();
    m.track("A/Best/1.flac", "Greatest Hits", "A", "t", 1);
    m.track("B/Best/1.flac", "Greatest Hits", "B", "t", 1);
    assert_eq!(all_albums(&m.scanned()).len(), 2);
}

#[test]
fn an_untagged_compilation_is_one_album_by_various_artists() {
    let m = Music::new();
    for (i, a) in ["A", "B"].iter().enumerate() {
        m.song(&format!("mix/{i}.flac"), &[(ItemKey::AlbumTitle, "Mix"), (ItemKey::TrackArtist, a)]);
    }
    let lib = m.scanned();
    let albums = all_albums(&lib);
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].artists, ["Various Artists"]);
}

#[test]
fn ids_survive_a_new_database() {
    let m = Music::new();
    m.track("A/B/1.flac", "B", "A", "t", 1);
    let first = all_albums(&m.scanned())[0].id;
    fs::remove_file(m.tmp.path().join("library.db")).unwrap();
    let lib = m.scanned();
    assert_eq!(all_albums(&lib)[0].id, first);
}

#[test]
fn a_second_scan_reads_nothing_and_leaves_the_version() {
    let m = Music::new();
    m.track("A/B/1.flac", "B", "A", "t", 1);
    let lib = m.scanned();
    let v = lib.status().unwrap().version;
    let r = lib.scan().unwrap();
    assert_eq!((r.added, r.updated, r.removed), (0, 0, 0));
    assert_eq!(lib.status().unwrap().version, v);
}

#[test]
fn a_changed_file_moves_to_its_new_album() {
    let m = Music::new();
    let p = m.track("A/B/1.flac", "Old", "A", "t", 1);
    let lib = m.scanned();
    let v = lib.status().unwrap().version;
    retag(&p, &[(ItemKey::AlbumTitle, "A much longer new name"), (ItemKey::AlbumArtist, "Z")]);
    fs::File::options().write(true).open(&p).unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5)).unwrap();
    assert_eq!(lib.scan().unwrap().updated, 1);
    assert_eq!(names(&all_albums(&lib)), ["A much longer new name"]);
    let found = |t: &str| lib.tracks(&TrackQuery { text: Some(t.into()), ..Default::default() }).unwrap().len();
    assert_eq!((found("old"), found("longer")), (0, 1), "the search index follows");
    assert_eq!(artist_names(&lib), ["Z"]);
    assert_ne!(lib.status().unwrap().version, v);
}

#[test]
fn a_deleted_file_takes_its_album_and_artist_with_it() {
    let m = Music::new();
    let p = m.track("A/B/1.flac", "B", "A", "t", 1);
    m.track("C/D/1.flac", "D", "C", "t", 1);
    let lib = m.scanned();
    fs::remove_file(p).unwrap();
    assert_eq!(lib.scan().unwrap().removed, 1);
    assert_eq!(names(&all_albums(&lib)), ["D"]);
    assert_eq!(artist_names(&lib), ["C"]);
    assert!(lib.tracks(&TrackQuery { text: Some("B".into()), ..Default::default() }).unwrap().is_empty());
}

/// Network shares are linked into the music folder. When one is not mounted its
/// link leads nowhere or to an empty folder; that is not a deleted collection.
#[test]
fn an_unmounted_share_keeps_its_songs() {
    let m = Music::new();
    let share = m.tmp.path().join("share");
    fs::create_dir(&share).unwrap();
    m.track("tmp.flac", "B", "A", "t", 1);
    fs::rename(m.dir().join("tmp.flac"), share.join("1.flac")).unwrap();
    std::os::unix::fs::symlink(&share, m.dir().join("nas")).unwrap();
    let lib = m.scanned();
    assert_eq!(lib.status().unwrap().tracks, 1);

    fs::rename(share.join("1.flac"), m.tmp.path().join("away.flac")).unwrap();
    let r = lib.scan().unwrap();
    assert_eq!((r.removed, r.unavailable.clone()), (0, vec!["nas".to_string()]), "empty mount point");
    fs::remove_dir(&share).unwrap();
    assert_eq!(lib.scan().unwrap().removed, 0, "dangling link");
    assert_eq!(lib.status().unwrap().tracks, 1);

    fs::remove_file(m.dir().join("nas")).unwrap();
    assert_eq!(lib.scan().unwrap().removed, 1, "the link itself was removed");
}

#[test]
fn a_missing_music_folder_is_an_error_and_deletes_nothing() {
    let m = Music::new();
    m.track("A/B/1.flac", "B", "A", "t", 1);
    let lib = m.scanned();
    fs::rename(m.dir(), m.tmp.path().join("elsewhere")).unwrap();
    assert!(lib.scan().is_err());
    assert_eq!(lib.status().unwrap().tracks, 1);
}

#[test]
fn a_link_back_to_its_own_folder_ends() {
    let m = Music::new();
    m.track("A/B/1.flac", "B", "A", "t", 1);
    std::os::unix::fs::symlink(m.dir(), m.dir().join("A/loop")).unwrap();
    assert_eq!(m.scanned().status().unwrap().tracks, 1);
}

#[test]
fn lists_are_sorted_without_regard_to_case_or_accents_and_can_be_paged() {
    let m = Music::new();
    for (i, n) in ["zebra", "Élan", "apple", "Mango"].iter().enumerate() {
        m.track(&format!("{i}/1.flac"), n, "X", "t", 1);
    }
    let lib = m.scanned();
    assert_eq!(names(&all_albums(&lib)), ["apple", "Élan", "Mango", "zebra"]);
    let page = lib.albums(&AlbumQuery { page: Page { offset: 1, limit: Some(2) }, ..Default::default() }).unwrap();
    assert_eq!(names(&page), ["Élan", "Mango"]);
}

#[test]
fn text_filters_ignore_case_and_accents() {
    let m = Music::new();
    m.track("1/1.flac", "Homogenic", "Björk", "Jóga", 1);
    m.track("2/1.flac", "100% Pure", "Other", "Thing", 1);
    let lib = m.scanned();
    let q = |t: &str| lib.albums(&AlbumQuery { text: Some(t.into()), ..Default::default() }).unwrap();
    assert_eq!(names(&q("bjork")), ["Homogenic"]);
    assert_eq!(names(&q("GENIC")), ["Homogenic"]);
    assert_eq!(names(&q("%")), ["100% Pure"], "% is an ordinary character");
    let t = |t: &str| lib.tracks(&TrackQuery { text: Some(t.into()), ..Default::default() }).unwrap().len();
    assert_eq!(t("joga"), 1);
    assert_eq!(t("jo bjo"), 1, "every word may be the start of a word");
    assert_eq!(t("\"' OR *"), 0, "query syntax is not interpreted");
}

#[test]
fn albums_are_found_by_artist_and_by_exact_name() {
    let m = Music::new();
    m.track("1/1.flac", "One", "Simon & Garfunkel", "t", 1);
    m.track("2/1.flac", "Two", "Simon", "t", 1);
    let lib = m.scanned();
    let simon = lib.artists(&ArtistQuery { name: Some("Simon".into()), ..Default::default() }).unwrap();
    assert_eq!(simon[0].album_count, 2);
    let by_id = lib.albums(&AlbumQuery { artist: Some(simon[0].id), ..Default::default() }).unwrap();
    assert_eq!(names(&by_id), ["One", "Two"]);
    let exact = lib.albums(&AlbumQuery { name: Some("Two".into()), artist_name: Some("Simon".into()), ..Default::default() }).unwrap();
    assert_eq!(names(&exact), ["Two"]);
}

#[test]
fn genres_are_counted_and_filter_albums() {
    let m = Music::new();
    for (i, g) in ["Rock", "Rock; Pop", "Jazz"].iter().enumerate() {
        m.song(&format!("{i}/1.flac"), &[(ItemKey::AlbumTitle, &format!("A{i}")), (ItemKey::Genre, g)]);
    }
    let lib = m.scanned();
    let g: Vec<_> = lib.genres().unwrap().into_iter().map(|g| (g.name, g.albums)).collect();
    assert_eq!(g, [("Jazz".to_string(), 1), ("Pop".to_string(), 1), ("Rock".to_string(), 2)]);
    let q = AlbumQuery { genres: vec!["Pop".into(), "Jazz".into()], ..Default::default() };
    assert_eq!(names(&lib.albums(&q).unwrap()), ["A1", "A2"]);
}

#[test]
fn a_split_claim_rejoins_a_wrongly_split_artist_and_survives_a_rescan() {
    let m = Music::new();
    let p = m.track("1/1.flac", "Tarkus", "Emerson, Lake & Palmer", "t", 1);
    let lib = m.scanned();
    assert_eq!(artist_names(&lib), ["Emerson", "Lake", "Palmer"]);

    let elp = "Emerson, Lake & Palmer";
    let batch = EnrichmentBatch {
        artists: vec![ArtistSummary { split_into: Some(vec![elp.into()]), mbid: vec!["m1".into()], ..summary(elp) }],
        ..Default::default()
    };
    let applied = lib.apply(&batch).unwrap();
    assert_eq!((applied.albums, applied.artists), (1, 5), "one created, three removed, one enriched");
    let a = lib.artists(&ArtistQuery::default()).unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].name, elp);
    assert_eq!(a[0].metadata.as_ref().unwrap().mbid, ["m1"]);

    fs::File::options().write(true).open(&p).unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5)).unwrap();
    assert_eq!(lib.scan().unwrap().updated, 1);
    let a = lib.artists(&ArtistQuery::default()).unwrap();
    assert_eq!((a.len(), a[0].metadata.as_ref().unwrap().mbid.len()), (1, 1));
}

#[test]
fn a_malformed_split_claim_is_refused_whole() {
    let m = Music::new();
    m.track("1/1.flac", "One", "A & B", "t", 1);
    let lib = m.scanned();
    let v = lib.status().unwrap().version;
    for parts in [vec!["".to_string(), "Simon".into()], vec!["x".repeat(257)], (0..33).map(|i| i.to_string()).collect(), vec![]] {
        let batch = EnrichmentBatch { artists: vec![ArtistSummary { split_into: Some(parts), ..summary("A & B") }], ..Default::default() };
        lib.apply(&batch).unwrap();
    }
    assert_eq!(artist_names(&lib), ["A", "B"]);
    assert_eq!(lib.status().unwrap().version, v);
}

#[test]
fn enrichment_replaces_what_was_there_and_moves_the_version_only_on_a_change() {
    let m = Music::new();
    m.track("1/1.flac", "One", "A", "t", 1);
    let lib = m.scanned();
    let id = all_albums(&lib)[0].id;
    let batch = EnrichmentBatch {
        artists: vec![ArtistSummary { biography: Some("bio".into()), thumb_url: vec!["u".into()], genres: vec!["Dub".into()], ..summary("A") }, summary("Unknown")],
        albums: vec![AlbumGenres { id, genres: vec!["Ska".into()] }],
        ..Default::default()
    };
    let v0 = lib.status().unwrap().version;
    let applied = lib.apply(&batch).unwrap();
    assert_eq!((applied.artists, applied.albums), (1, 1));
    let v1 = lib.status().unwrap().version;
    assert_ne!(v0, v1);
    assert_eq!(applied.library_version, v1);
    assert_eq!(all_albums(&lib)[0].genres, ["Ska"]);
    let by_genre = ArtistQuery { genres: vec!["Dub".into()], ..Default::default() };
    assert_eq!(lib.artists(&by_genre).unwrap().len(), 1);

    let again = lib.apply(&batch).unwrap();
    assert_eq!((again.artists, again.albums), (0, 0));
    assert_eq!(lib.status().unwrap().version, v1);

    lib.apply(&EnrichmentBatch { artists: vec![summary("A")], ..Default::default() }).unwrap();
    let a = &lib.artists(&ArtistQuery::default()).unwrap()[0];
    assert_eq!(a.metadata.as_ref().unwrap().biography, None);

    lib.apply(&EnrichmentBatch { artists: vec![ArtistSummary { is_multi: true, ..summary("A") }], ..Default::default() }).unwrap();
    let a = &lib.artists(&ArtistQuery::default()).unwrap()[0];
    assert!(a.is_multi && a.metadata.is_none());
}

#[test]
fn a_batch_for_another_generation_is_refused() {
    let m = Music::new();
    m.track("1/1.flac", "One", "A", "t", 1);
    let lib = m.scanned();
    let generation = lib.status().unwrap().generation;
    let mut batch = EnrichmentBatch { library_generation: Some("other".into()), artists: vec![ArtistSummary { mbid: vec!["m".into()], ..summary("A") }], ..Default::default() };
    match lib.apply(&batch) {
        Err(ApplyError::Stale { current }) => assert_eq!(current, generation),
        other => panic!("{other:?}"),
    }
    batch.library_generation = Some(generation);
    assert_eq!(lib.apply(&batch).unwrap().artists, 1);
}

#[test]
fn the_version_and_generation_survive_a_restart() {
    let m = Music::new();
    m.track("1/1.flac", "One", "A", "t", 1);
    let before = m.scanned().status().unwrap();
    let after = m.open().status().unwrap();
    assert_eq!((before.version, before.generation), (after.version, after.generation));
}

#[test]
fn a_damaged_database_is_put_aside_and_rebuilt() {
    let m = Music::new();
    m.track("1/1.flac", "One", "A", "t", 1);
    fs::write(m.tmp.path().join("library.db"), vec![7u8; 9000]).unwrap();
    let lib = m.scanned();
    assert_eq!(lib.status().unwrap().tracks, 1);
    assert!(m.tmp.path().join("library.db.broken").exists());
}

#[test]
fn a_cover_comes_from_the_folder_first_then_from_the_file() {
    let m = Music::new();
    m.track("1/1.flac", "Folder", "A", "t", 1);
    fs::write(m.dir().join("1/Folder.JPG"), b"\xff\xd8\xfffolder").unwrap();
    fs::create_dir(m.dir().join("2")).unwrap();
    fs::copy(fixture("tone.mp3"), m.dir().join("2/1.mp3")).unwrap();
    m.track("3/1.flac", "None", "A", "t", 1);
    let lib = m.scanned();
    let id = |n: &str| all_albums(&lib).into_iter().find(|a| a.name == n).unwrap().id;
    let c = lib.album_cover(id("Folder")).unwrap().unwrap();
    assert_eq!((c.mime.as_str(), &c.data[..]), ("image/jpeg", &b"\xff\xd8\xfffolder"[..]));
    let c = lib.album_cover(id("Tones")).unwrap().unwrap();
    assert_eq!(c.data, fs::read(fixture("cover.jpg")).unwrap());
    assert!(lib.album_cover(id("None")).unwrap().is_none());
}

#[test]
fn a_scan_reports_progress_and_the_change() {
    let m = Music::new();
    m.track("1/1.flac", "One", "A", "t", 1);
    let lib = m.open();
    let mut rx = lib.subscribe();
    lib.scan().unwrap();
    let mut seen = vec![];
    while let Ok(e) = rx.try_recv() { seen.push(e); }
    assert!(matches!(seen.first(), Some(Event::Scan(s)) if s.running), "{seen:?}");
    assert!(seen.iter().any(|e| matches!(e, Event::Changed { .. })));
    let Some(Event::Scan(end)) = seen.last() else { panic!("{seen:?}") };
    let last = end.last.as_ref().unwrap();
    assert!(!end.running && last.error.is_none());
    assert_eq!(last.report.added, 1);
}

#[test]
fn a_running_scan_says_what_it_does_and_how_far_it_is() {
    let m = Music::new();
    for i in 0..9 {
        m.track(&format!("a/{i}.flac"), "Gold", "ABBA", &format!("Song {i}"), 1);
    }
    let lib = std::sync::Arc::new(m.open());
    m.track("slow.flac", "Gold", "ABBA", "Slow", 1);
    // Storing the tags takes a second, for a look at what is reported.
    rusqlite::Connection::open(m.tmp.path().join("library.db")).unwrap().execute_batch("CREATE TABLE junk(x);
        CREATE TRIGGER slow AFTER UPDATE ON song WHEN new.path = 'slow.flac' BEGIN
        INSERT INTO junk WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<4000000) SELECT max(x) FROM c; END;").unwrap();
    let scan = std::thread::spawn({ let lib = lib.clone(); move || lib.scan().unwrap() });
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let shown = loop {
        let shown = lib.scan_progress();
        if shown.counted && shown.read == 10 { break shown; }
        assert!(std::time::Instant::now() < until, "{shown:?}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert!(shown.running && shown.started.is_some());
    assert_eq!((shown.files_found, shown.to_read, shown.percent, shown.remaining_s), (10, 10, Some(100.0), Some(0)));
    let song = shown.song.unwrap();
    assert_eq!((song.artist.as_deref(), song.album.as_deref()), (Some("ABBA"), Some("Gold")));
    assert!(song.title.is_some() && song.path.ends_with(".flac"));
    assert_eq!(scan.join().unwrap().added, 10);
    assert_eq!(lib.scan_progress().last.unwrap().report.added, 10);
    assert!(!m.tmp.path().join("library.db.scan").exists());
}

/// The threads of a scan feed each other. If the writer stops, all must.
#[test]
fn a_scan_that_cannot_write_ends_with_the_error() {
    let m = Music::new();
    for i in 0..1500 {
        fs::write(m.dir().join(format!("{i}.wma")), b"").unwrap();
    }
    let lib = std::sync::Arc::new(m.open());
    rusqlite::Connection::open(m.tmp.path().join("library.db")).unwrap()
        .execute_batch("CREATE TRIGGER full BEFORE INSERT ON song BEGIN SELECT RAISE(ABORT, 'disk full'); END").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let scanner = lib.clone();
    std::thread::spawn(move || tx.send(scanner.scan().map_err(|e| e.to_string())));
    let result = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the scan hangs");
    assert!(result.unwrap_err().contains("disk full"));
    assert!(lib.scan_progress().last.unwrap().error.unwrap().contains("disk full"));
    assert!(!lib.is_scanning());
}

/// A share that stalls must not cost the tags for good.
#[test]
fn a_file_that_could_not_be_read_is_tried_again() {
    use std::os::unix::fs::PermissionsExt;
    let m = Music::new();
    let files = [m.track("a/1.flac", "Gold", "ABBA", "One", 1), m.track("a/2.flac", "Gold", "ABBA", "Two", 2)];
    let mode = |f: &std::path::Path, mode| std::fs::set_permissions(f, std::fs::Permissions::from_mode(mode)).unwrap();
    mode(&files[0], 0);
    let lib = m.scanned();
    let title = |path: &str| lib.song(path).unwrap().unwrap().title;
    assert_eq!((title("a/1.flac").as_deref(), title("a/2.flac").as_deref()), (Some("1"), Some("Two")), "listed by its name");
    mode(&files[0], 0o644);
    lib.scan().unwrap();
    assert_eq!(title("a/1.flac").as_deref(), Some("One"));

    // A song we know keeps what we know.
    m.track("a/2.flac", "Gold", "ABBA", "Changed title", 2);
    mode(&files[1], 0);
    lib.scan().unwrap();
    assert_eq!(title("a/2.flac").as_deref(), Some("Two"));
    mode(&files[1], 0o644);
    lib.scan().unwrap();
    assert_eq!(title("a/2.flac").as_deref(), Some("Changed title"));
}

#[test]
fn a_share_that_goes_away_during_a_scan_keeps_its_songs() {
    let m = Music::new();
    let share = m.tmp.path().join("share");
    for i in 0..1500 {
        let dir = share.join(format!("artist{i:04}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(fixture("tone.flac"), dir.join("1.flac")).unwrap();
    }
    std::os::unix::fs::symlink(&share, m.dir().join("nas")).unwrap();
    let lib = m.scanned();
    let away = m.tmp.path().join("away");
    for wait in [500, 1500, 3000, 5000, 8000, 12000] {
        std::thread::scope(|s| {
            let scan = s.spawn(|| lib.scan().unwrap());
            std::thread::sleep(std::time::Duration::from_micros(wait));
            std::fs::rename(&share, &away).unwrap();
            std::fs::create_dir(&share).unwrap();
            scan.join().unwrap()
        });
        assert_eq!(lib.status().unwrap().tracks, 1500, "gone after {wait} us");
        std::fs::remove_dir(&share).unwrap();
        std::fs::rename(&away, &share).unwrap();
    }
    std::fs::remove_dir_all(share.join("artist0007")).unwrap();
    assert_eq!(lib.scan().unwrap().removed, 1, "what is deleted goes");
}

/// Damage in later pages shows only when they are read.
#[test]
fn a_database_damaged_inside_is_rebuilt_at_the_next_start() {
    let m = Music::new();
    (0..60).for_each(|i| drop(m.track(&format!("a{i}/1.flac"), &format!("Album {i}"), "ABBA", "One", 1)));
    drop(m.scanned());
    let db = m.tmp.path().join("library.db");
    rusqlite::Connection::open(&db).unwrap().query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
    let mut bytes = std::fs::read(&db).unwrap();
    // What is read at the start stays whole; damage there is dealt with there.
    let read_first = |page: &[u8]| page.windows(12).any(|w| w == b"separators[\"");
    let damaged = bytes[8192..].chunks_mut(4096).filter(|page| !read_first(page)).map(|page| page.fill(0xAA)).count();
    assert_eq!(damaged, bytes.len() / 4096 - 3);
    std::fs::write(&db, bytes).unwrap();
    let lib = m.open();
    assert!(lib.scan().is_err());
    assert!(lib.is_damaged());
    drop(lib);
    let lib = m.scanned();
    assert!(!lib.is_damaged());
    assert_eq!(lib.status().unwrap().tracks, 60);
    drop(lib);

    rusqlite::Connection::open(&db).unwrap().query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
    let mut bytes = std::fs::read(&db).unwrap();
    bytes[8192..].fill(0xAA);
    std::fs::write(&db, bytes).unwrap();
    assert_eq!(m.scanned().status().unwrap().tracks, 60);
}

/// Running out of stack would end the program, and again at the next scan.
#[test]
fn a_deeply_nested_file_does_not_stop_the_scan() {
    let m = Music::new();
    for (kind, extra) in [("moov", 0), ("trak", 0), ("udta", 0), ("meta", 4), ("ilst", 0), ("moof", 0)] {
        let n = 50_000u32;
        let mut file = b"\0\0\0\x10ftypM4A \0\0\0\0".to_vec();
        for i in 0..n {
            // The tags are looked for inside these three.
            let kind = match i { 0 => "moov", 1 if kind != "trak" => "udta", 2 if kind == "ilst" => "meta", _ => kind };
            file.extend(((n - i) * (8 + extra)).to_be_bytes());
            file.extend(kind.as_bytes());
            file.resize(file.len() + extra as usize, 0);
        }
        fs::write(m.dir().join(format!("{kind}.m4a")), file).unwrap();
    }
    m.track("a/1.flac", "Good", "X", "t", 1);
    assert_eq!(m.scanned().status().unwrap().tracks, 7);
}

#[test]
fn songs_without_an_album_are_still_found_through_one() {
    let m = Music::new();
    m.song("loose/a.flac", &[(ItemKey::TrackTitle, "a"), (ItemKey::TrackArtist, "Ann")]);
    m.song("loose/b.flac", &[(ItemKey::TrackTitle, "b"), (ItemKey::TrackArtist, "Bob")]);
    m.song("loose/c.flac", &[(ItemKey::TrackTitle, "c"), (ItemKey::TrackArtist, "Bob")]);
    fs::write(m.dir().join("loose/bad.flac"), b"fLaC garbage").unwrap();
    let lib = m.scanned();
    let albums = all_albums(&lib);
    let mut seen: Vec<_> = albums.iter().map(|a| (a.name.as_str(), a.artists[0].as_str(), a.track_count)).collect();
    seen.sort();
    assert_eq!(seen, [("Unknown Album", "Ann", 1), ("Unknown Album", "Bob", 2), ("Unknown Album", "Unknown Artist", 1)]);
    // The songs do not claim a tag they do not have.
    assert!(lib.tracks(&TrackQuery::default()).unwrap().iter().all(|t| t.album.is_none()));
}

#[test]
fn other_separators_split_the_artists_again_without_a_scan() {
    let m = Music::new();
    m.track("1/1.flac", "One", "Simon & Garfunkel", "t", 1);
    let before = m.scanned().status().unwrap();
    let config = || Config {
        separators: vec![",".into()],
        ..Config::new(m.dir(), m.tmp.path().join("library.db"))
    };
    let lib = Library::open(config()).unwrap();
    assert_eq!(artist_names(&lib), ["Simon & Garfunkel"]);
    let after = lib.status().unwrap();
    assert_ne!(before.version, after.version);
    assert_eq!(before.generation, after.generation);
    drop(lib);
    assert_eq!(Library::open(config()).unwrap().status().unwrap().version, after.version, "only once");
}

/// A list of ten thousand artists with their biographies is megabytes.
#[test]
fn an_artist_has_its_biography_and_a_list_of_artists_does_not() {
    let m = Music::new();
    m.track("1/1.flac", "One", "A", "t", 1);
    m.track("2/1.flac", "Two", "B", "t", 1);
    let lib = m.scanned();
    let a = ArtistSummary { biography: Some("bio".into()), mbid: vec!["m1".into()], ..summary("A") };
    lib.apply(&EnrichmentBatch { artists: vec![a], ..Default::default() }).unwrap();
    let found = lib.artists(&ArtistQuery { mbid: Some("m1".into()), ..Default::default() }).unwrap();
    assert_eq!(found.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["A"]);
    let meta = found[0].metadata.as_ref().unwrap();
    assert_eq!((meta.mbid.len(), meta.biography.as_ref()), (1, None));
    let whole = lib.artist(found[0].id).unwrap().unwrap();
    assert_eq!(whole.metadata.unwrap().biography.as_deref(), Some("bio"));
}

/// Reading the tags of a large share takes hours, listing it minutes.
#[test]
fn a_first_scan_lists_everything_by_name_before_it_reads_a_tag() {
    let m = Music::new();
    let share = m.tmp.path().join("share");
    fs::create_dir(&share).unwrap();
    std::os::unix::fs::symlink(&share, m.dir().join("nas")).unwrap();
    for i in 0..700 {
        m.track(&format!("nas/Artist {}/[1999] Album {i} [12345678]/01 - Name.flac", i % 90), "Tagged", "Tagged artist", "Tagged", 9);
    }
    let lib = m.open();
    let db = rusqlite::Connection::open(m.tmp.path().join("library.db")).unwrap();
    db.execute_batch("CREATE TABLE log(title, artist, album, date, track);
        CREATE TRIGGER a AFTER INSERT ON song BEGIN INSERT INTO log VALUES(new.title, new.artist, new.album, new.date, new.track); END;
        CREATE TRIGGER b AFTER UPDATE ON song BEGIN INSERT INTO log VALUES(new.title, new.artist, new.album, new.date, new.track); END;").unwrap();
    assert_eq!(lib.scan().unwrap(), ScanReport { added: 700, ..Default::default() });
    let written: Vec<[String; 2]> = db.prepare("SELECT title, concat_ws('/', artist, album, date, track) FROM log ORDER BY rowid").unwrap()
        .query_map([], |r| Ok([r.get(0)?, r.get(1)?])).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(written.len(), 1400);
    assert_eq!(written[0], ["Name", "Artist 0/Album 0/1999/1"]);
    assert!(written[..700].iter().all(|w| w[0] == "Name") && written[700..].iter().all(|w| w[0] == "Tagged"));
    assert_eq!(artist_names(&lib), ["Tagged artist"], "nothing of the guess is left");
    assert!(all_albums(&lib).iter().all(|a| a.name == "Tagged"));
    assert_eq!(lib.scan().unwrap(), ScanReport::default());
}

/// Somebody installs the player first and connects the share later.
#[test]
fn a_share_added_later_is_listed_before_its_tags_are_read() {
    let m = Music::new();
    m.track("local/1.flac", "b", "a", "Tagged", 1);
    let lib = m.scanned();
    for i in 0..1500 {
        m.track(&format!("nas/{i:04}/1.flac"), "b", "a", "Tagged", 1);
    }
    let db = rusqlite::Connection::open(m.tmp.path().join("library.db")).unwrap();
    // Storing is slow, so that reading could overtake the listing.
    db.execute_batch("CREATE TABLE log(title); CREATE TABLE junk(x);
        CREATE TRIGGER a AFTER INSERT ON song BEGIN INSERT INTO log VALUES(new.title);
        INSERT INTO junk WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<2000) SELECT max(x) FROM c; END;
        CREATE TRIGGER b AFTER UPDATE ON song BEGIN INSERT INTO log VALUES(new.title); END;").unwrap();
    lib.scan().unwrap();
    let early: i64 = db.query_row("SELECT count(*) FROM log WHERE title = 'Tagged' AND rowid < (SELECT max(rowid) FROM log WHERE title <> 'Tagged')", [], |r| r.get(0)).unwrap();
    assert!(early < 600, "{early} tags were read before all songs were listed");
}

#[test]
fn the_end_of_the_listing_is_told_when_all_songs_are_stored() {
    let m = Music::new();
    for i in 0..1700 {
        let dir = m.dir().join(format!("{:02}", i / 50));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{i}.wma")), "").unwrap();
    }
    let lib = m.open();
    let db = rusqlite::Connection::open(m.tmp.path().join("library.db")).unwrap();
    db.execute_batch("CREATE TABLE junk(x); CREATE TRIGGER slow AFTER INSERT ON song BEGIN
        INSERT INTO junk WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<2000) SELECT max(x) FROM c; END;").unwrap();
    std::thread::scope(|s| {
        let scan = s.spawn(|| lib.scan().unwrap());
        while !lib.scan_progress().counted && !scan.is_finished() {
            std::thread::yield_now();
        }
        assert_eq!(lib.status().unwrap().tracks, 1700);
    });
}

/// A share that is away for a moment has not lost its songs.
#[test]
fn a_share_that_flickers_during_a_scan_keeps_its_songs() {
    let m = Music::new();
    let (share, away) = (m.tmp.path().join("share"), m.tmp.path().join("away"));
    fs::create_dir_all(share.join("d")).unwrap();
    for i in 0..3000 {
        fs::write(share.join(format!("d/{i}.wma")), "").unwrap();
    }
    std::os::unix::fs::symlink(&share, m.dir().join("nas")).unwrap();
    let lib = m.scanned();
    for i in 0..40u64 {
        std::thread::scope(|s| {
            let scan = s.spawn(|| lib.scan().unwrap());
            std::thread::sleep(std::time::Duration::from_micros(500 + i * 100));
            fs::rename(&share, &away).unwrap();
            std::thread::sleep(std::time::Duration::from_micros(300));
            fs::rename(&away, &share).unwrap();
            assert_eq!(scan.join().unwrap().removed, 0);
        });
    }
}
