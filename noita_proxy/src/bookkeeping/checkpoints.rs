//! Storage for the periodic checkpoints of a save slot.
//!
//! Each one is a directory named after its time (UTC, in seconds), containing `meta.ron` and the
//! same files as a slot directory, except for Noita's own worlds.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tracing::warn;

use super::local_saves::{remove_path, rename, staging_path};

pub const CHECKPOINT_INTERVAL_SECS: u64 = 10 * 60;
/// Checkpoints older than this are deleted once a new one was made. They're not deleted by time
/// alone, so that the last hour of a session is still there when coming back later.
pub const CHECKPOINT_MAX_AGE_SECS: u64 = 60 * 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointMeta {
    /// Seed of the shared world. `None` if we weren't the host, and only have our character.
    pub seed: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub id: u64,
    pub meta: CheckpointMeta,
}

pub struct CheckpointStore {
    root: PathBuf,
    /// Newest first.
    list: Vec<Checkpoint>,
}

impl CheckpointStore {
    pub fn new(root: PathBuf) -> Self {
        let mut list: Vec<_> = fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let id = entry.file_name().to_str()?.parse().ok()?;
                let raw = fs::read_to_string(entry.path().join("meta.ron")).ok()?;
                let meta = ron::from_str(&raw).ok()?;
                Some(Checkpoint { id, meta })
            })
            .collect();
        list.sort_by_key(|c: &Checkpoint| std::cmp::Reverse(c.id));
        Self { root, list }
    }

    pub fn list(&self) -> &[Checkpoint] {
        &self.list
    }

    pub fn dir(&self, id: u64) -> PathBuf {
        self.root.join(id.to_string())
    }

    /// Creates a checkpoint and removes outdated ones. `fill` returns whether there was anything
    /// to store.
    pub fn create(
        &mut self,
        id: u64,
        meta: CheckpointMeta,
        fill: impl FnOnce(&Path) -> io::Result<bool>,
    ) -> io::Result<bool> {
        let dir = self.dir(id);
        let staged = staging_path(&dir)?;
        remove_path(&staged)?;
        fs::create_dir_all(&staged)?;
        let raw = ron::to_string(&meta).map_err(io::Error::other)?;
        let filled = fs::write(staged.join("meta.ron"), raw).and_then(|()| fill(&staged));
        if !matches!(filled, Ok(true)) {
            let _ = remove_path(&staged);
            return filled;
        }
        remove_path(&dir)?;
        rename(&staged, &dir)?;
        self.list.retain(|c| c.id != id);
        self.list.insert(0, Checkpoint { id, meta });
        self.prune(id);
        Ok(true)
    }

    fn prune(&mut self, now_secs: u64) {
        let root = self.root.clone();
        self.list.retain(|c| {
            // Checkpoints from the future are from before a clock correction.
            let keep = c.id <= now_secs && now_secs - c.id <= CHECKPOINT_MAX_AGE_SECS;
            if !keep && let Err(err) = remove_path(&root.join(c.id.to_string())) {
                warn!("Failed to remove checkpoint {}: {err}", c.id);
            }
            keep
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_one_hour() {
        let root = std::env::temp_dir().join(format!("ew_ckpt_store_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut store = CheckpointStore::new(root.clone());
        let fill = |dir: &Path| fs::write(dir.join("x"), "x").map(|()| true);
        for i in 1..=20 {
            assert!(store.create(i * 600, Default::default(), fill).unwrap());
        }
        let ids = |s: &CheckpointStore| s.list().iter().map(|c| c.id / 600).collect::<Vec<_>>();
        assert_eq!(ids(&store), [20, 19, 18, 17, 16, 15, 14]);
        // Nothing to store, and failures, must not affect the existing ones.
        assert!(
            !store
                .create(21 * 600, Default::default(), |_| Ok(false))
                .unwrap()
        );
        assert!(
            store
                .create(21 * 600, Default::default(), |_| Err(io::Error::other("")))
                .is_err()
        );
        let mut store = CheckpointStore::new(root.clone());
        assert_eq!(ids(&store), [20, 19, 18, 17, 16, 15, 14]);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 7);
        // Coming back the next day.
        store.create(200 * 600, Default::default(), fill).unwrap();
        assert_eq!(ids(&store), [200]);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&root);
    }
}
