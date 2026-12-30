//! Taking in what a client looked up: artist details, splits, album genres.
//! What replaces what follows audiocontrol, whose sweep sends it.

use super::split::normalise_claim;
use super::text::pack;
use super::{db, *};
use rusqlite::{params, OptionalExtension};

impl Library {
    /// All of the batch or, on an error, none of it. Names and ids the library
    /// does not have are skipped.
    pub fn apply(&self, batch: &EnrichmentBatch) -> std::result::Result<Applied, ApplyError> {
        let mut writer = self.writer();
        let tx = writer.transaction()?;
        let (_, current) = db::tokens(&tx)?;
        if batch.library_generation.as_ref().is_some_and(|g| *g != current) {
            return Err(ApplyError::Stale { current });
        }
        let mut applied = Applied::default();

        // Splits first: one may create the artist its own details belong to.
        for claim in &batch.artists {
            let Some(parts) = claim.split_into.as_deref().and_then(normalise_claim) else { continue };
            let parts = pack(&parts);
            let albums: Vec<(i64, String)> = tx
                .prepare_cached("SELECT id, artists FROM album WHERE artist_raw = ?")?
                .query_map([&claim.name], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            if albums.is_empty() {
                continue;
            }
            tx.execute("INSERT OR REPLACE INTO artist_split VALUES(?,?)", [&claim.name, &parts])?;
            for (id, _) in albums.iter().filter(|(_, artists)| *artists != parts) {
                applied.artists += db::refresh_album(&tx, *id, &self.config.separators)?;
                applied.albums += 1;
            }
        }
        if applied.albums > 0 {
            applied.artists += db::drop_unused_artists(&tx)?;
        }

        for incoming in &batch.albums {
            let stored: Option<String> = tx
                .prepare_cached("SELECT genres FROM album WHERE id = ?")?
                .query_row([incoming.id.0], |r| r.get(0))
                .optional()?;
            let Some(stored) = stored else { continue };
            let mut old: Vec<String> = serde_json::from_str(&stored).unwrap_or_default();
            let mut new = incoming.genres.clone();
            old.sort_unstable();
            new.sort_unstable();
            if new.is_empty() || old == new {
                continue;
            }
            tx.execute("INSERT OR REPLACE INTO album_info VALUES(?,?)", params![incoming.id.0, pack(&incoming.genres)])?;
            tx.execute("UPDATE album SET genres = ? WHERE id = ?", params![db::json(&incoming.genres), incoming.id.0])?;
            applied.albums += 1;
        }

        for a in &batch.artists {
            let known: bool = tx
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM artist WHERE name = ?)")?
                .query_row([&a.name], |r| r.get(0))?;
            if !known {
                continue;
            }
            let meta = ArtistMeta {
                mbid: a.mbid.clone(),
                genres: a.genres.clone(),
                thumb_url: a.thumb_url.clone(),
                banner_url: a.banner_url.clone(),
                biography: a.biography.clone(),
                biography_source: a.biography_source.clone(),
            };
            // Several artists share the name and nothing was found for it:
            // there are no details, rather than empty ones.
            let meta = (!a.is_multi || meta != ArtistMeta::default())
                .then(|| serde_json::to_string(&meta).expect("strings are always valid JSON"));
            let stored: Option<(bool, Option<String>)> = tx
                .prepare_cached("SELECT is_multi, meta FROM artist_info WHERE name = ?")?
                .query_row([&a.name], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let stored = stored.unwrap_or_else(|| {
                (false, Some(serde_json::to_string(&ArtistMeta::default()).expect("valid JSON")))
            });
            if stored != (a.is_multi, meta.clone()) {
                tx.execute("INSERT OR REPLACE INTO artist_info VALUES(?,?,?)", params![a.name, a.is_multi, meta])?;
                applied.artists += 1;
            }
        }

        let changed = applied.albums + applied.artists > 0;
        if changed {
            db::bump(&tx)?;
        }
        let (version, generation) = db::tokens(&tx)?;
        tx.commit()?;
        drop(writer);
        if changed {
            self.announce(version.clone(), generation);
        }
        applied.library_version = version;
        Ok(applied)
    }
}
