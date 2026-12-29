//! Backup history: older copies of single-player worlds and multiplayer slots.
//!
//! Every backup is a directory `<id>/` with a `meta.ron` and the backed up files in `data/`.
//! `data/` appears last, so a directory without it is an interrupted backup.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::local_saves::{dir_size, remove_path, rename, staging_path, write_atomic};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum BackupSource {
    SinglePlayer,
    Slot { id: String, name: String },
}

impl BackupSource {
    fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::SinglePlayer, Self::SinglePlayer) => true,
            (Self::Slot { id: a, .. }, Self::Slot { id: b, .. }) => a == b,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupMeta {
    pub name: String,
    pub source: BackupSource,
    /// Automatic backups get pruned, manual ones are kept until the user deletes them.
    pub automatic: bool,
    pub created_secs: u64,
    #[serde(default)]
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub id: String,
    pub meta: BackupMeta,
}

#[derive(Clone)]
pub struct BackupStore {
    dir: PathBuf,
    /// Newest first.
    backups: Vec<Backup>,
}

impl BackupStore {
    pub fn new(dir: PathBuf) -> Self {
        let mut store = Self {
            dir,
            backups: Vec::new(),
        };
        store.load();
        store
    }

    fn load(&mut self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if !self.data_dir(&id).is_dir() {
                if !self.meta_path(&id).exists() {
                    continue; // Not ours.
                }
                info!("Removing incomplete backup {id}");
                let _ = remove_path(&entry.path());
                continue;
            }
            let meta = fs::read_to_string(self.meta_path(&id))
                .ok()
                .and_then(|raw| ron::from_str::<BackupMeta>(&raw).ok());
            match meta {
                Some(meta) => self.backups.push(Backup { id, meta }),
                None => warn!("Ignoring backup {id}: could not read its meta.ron"),
            }
        }
        self.sort();
    }

    fn sort(&mut self) {
        self.backups.sort_by(|a, b| {
            (b.meta.created_secs, id_number(&b.id)).cmp(&(a.meta.created_secs, id_number(&a.id)))
        });
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(id).join("meta.ron")
    }

    pub fn data_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id).join("data")
    }

    pub fn list(&self) -> &[Backup] {
        &self.backups
    }

    pub fn get(&self, id: &str) -> Option<&Backup> {
        self.backups.iter().find(|b| b.id == id)
    }

    pub fn latest(&self, source: &BackupSource) -> Option<&Backup> {
        self.backups.iter().find(|b| b.meta.source.is_same(source))
    }

    /// Creates a backup, letting `fill` populate the (not yet existing) directory it's given.
    pub fn create(
        &mut self,
        name: &str,
        source: BackupSource,
        automatic: bool,
        fill: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<String> {
        self.add(name, source, automatic, |data| {
            let staged = staging_path(data)?;
            fill(&staged)?;
            rename(&staged, data)
        })
    }

    /// Like [`Self::create`], but moves `dir` into the history instead of copying anything.
    pub fn archive(
        &mut self,
        name: &str,
        source: BackupSource,
        automatic: bool,
        dir: &Path,
    ) -> io::Result<String> {
        self.add(name, source, automatic, |data| rename(dir, data))
    }

    fn add(
        &mut self,
        name: &str,
        source: BackupSource,
        automatic: bool,
        put_data: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<String> {
        let created_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let id = (1..)
            .map(|number| format!("{created_secs}_{number}"))
            .find(|id| !self.dir.join(id).exists())
            .expect("range is infinite");
        let entry_dir = self.dir.join(&id);
        fs::create_dir_all(&entry_dir)?;

        let mut meta = BackupMeta {
            name: name.trim().to_string(),
            source,
            automatic,
            created_secs,
            size_bytes: 0,
        };
        let data = self.data_dir(&id);
        if let Err(err) = self.write_meta(&id, &meta).and_then(|()| put_data(&data)) {
            let _ = remove_path(&entry_dir);
            return Err(err);
        }

        meta.size_bytes = dir_size(&data);
        if let Err(err) = self.write_meta(&id, &meta) {
            warn!("Failed to store the size of backup {id}: {err}");
        }
        self.backups.push(Backup {
            id: id.clone(),
            meta,
        });
        self.sort();
        Ok(id)
    }

    fn write_meta(&self, id: &str, meta: &BackupMeta) -> io::Result<()> {
        let raw = ron::ser::to_string_pretty(meta, ron::ser::PrettyConfig::default())
            .map_err(io::Error::other)?;
        write_atomic(&self.meta_path(id), &raw)
    }

    pub fn delete(&mut self, id: &str) -> io::Result<()> {
        if self.get(id).is_none() {
            return Err(io::Error::other("Backup not found"));
        }
        remove_path(&self.dir.join(id))?;
        self.backups.retain(|b| b.id != id);
        Ok(())
    }

    /// Removes the oldest automatic backups of `source` beyond the newest `keep`.
    pub fn prune(&mut self, source: &BackupSource, keep: usize) {
        let excess: Vec<String> = self
            .backups
            .iter()
            .filter(|b| b.meta.automatic && b.meta.source.is_same(source))
            .skip(keep)
            .map(|b| b.id.clone())
            .collect();
        for id in excess {
            if let Err(err) = self.delete(&id) {
                warn!("Failed to prune backup {id}: {err}");
            }
        }
    }
}

/// Orders backups made within the same second.
fn id_number(id: &str) -> u64 {
    id.rsplit('_')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}
