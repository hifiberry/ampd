//! What is kept over a restart: the queue and where it was.

use crate::player::{Player, Saved};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

/// Changes come in bursts, and each save wears the SD card.
const QUIET: Duration = Duration::from_secs(5);

/// A damaged file is no reason not to start: begin with an empty queue.
pub fn load(path: &Path) -> Option<Saved> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::error!("{}: {e}", path.display());
            return None;
        }
    };
    serde_json::from_slice(&text).inspect_err(|e| log::error!("{}: {e}; starting with an empty queue", path.display())).ok()
}

/// Replaces the file in one step, so a power cut leaves the old or the new.
pub fn store(path: &Path, saved: &Saved) -> std::io::Result<()> {
    let new = path.with_extension("new");
    let mut file = std::fs::File::create(&new)?;
    file.write_all(&serde_json::to_vec(saved)?)?;
    file.sync_all()?;
    std::fs::rename(new, path)
}

/// Save after every change, once it is quiet.
pub async fn keep(player: Arc<Player>, path: std::path::PathBuf) {
    let mut changes = player.subscribe();
    while !matches!(changes.recv().await, Err(RecvError::Closed)) {
        while let Ok(more) = tokio::time::timeout(QUIET, changes.recv()).await {
            if matches!(more, Err(RecvError::Closed)) {
                return;
            }
        }
        let (player, to) = (player.clone(), path.clone());
        let saved = tokio::task::spawn_blocking(move || store(&to, &player.save())).await;
        if let Ok(Err(e)) = saved {
            log::error!("{}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_stored_is_loaded_and_damage_is_survived() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        assert!(load(&path).is_none());
        store(&path, &Saved { songs: vec!["a/b.flac".into()], current: Some(0), ..Default::default() }).unwrap();
        assert_eq!(load(&path).unwrap().songs, ["a/b.flac"]);
        std::fs::write(&path, "{\"songs\": [\"a").unwrap();
        assert!(load(&path).is_none());
    }
}
