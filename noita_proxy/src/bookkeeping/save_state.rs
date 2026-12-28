use std::{
    collections::HashSet,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{self, AtomicBool},
    },
    time::UNIX_EPOCH,
};

use tracing::{error, info, warn};

use super::local_saves::rename;
use crate::net::RunInfo;

pub const PLAYER_BACKUP: &str = "player_backup.dat";
pub const PLAYER_BACKUP_META: &str = "player_backup.meta";

pub trait SaveStateEntry: bitcode::Encode + bitcode::DecodeOwned {
    const FILENAME: &'static str;
}

#[derive(Debug, Clone, Default)]
pub struct PlayerBackupMeta {
    pub seq: u32,
    pub proxy_seed: u64,
    pub world_num: u32,
}

struct SaveStateInner {
    game_started: AtomicBool,
    /// Entries whose file exists but couldn't be loaded, so it must not be overwritten.
    unreadable: Mutex<HashSet<&'static str>>,
}

pub(crate) fn file_name<D: SaveStateEntry>() -> String {
    format!("{}.bit", D::FILENAME)
}

pub(crate) fn encode_entry<D: SaveStateEntry>(data: &D) -> Vec<u8> {
    lz4_flex::compress_prepend_size(&bitcode::encode(data))
}

/// Returns `None` if the file doesn't exist, and an error if there is one that can't be loaded.
pub(crate) fn read_entry<D: SaveStateEntry>(path: &Path) -> io::Result<Option<D>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let data = lz4_flex::decompress_size_prepended(&data).map_err(io::Error::other)?;
    bitcode::decode(&data).map(Some).map_err(io::Error::other)
}

/// Makes sure that there's always either the old or the new version of the file, even if we crash
/// or lose power.
fn write_synced(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    rename(&tmp, path)
}

/// Moves a damaged file out of the way without losing it.
fn set_aside(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let target = (1..)
        .map(|n| path.with_extension(format!("damaged{n}")))
        .find(|p| !p.exists())
        .expect("range is infinite");
    warn!("Keeping damaged file as {}", target.display());
    rename(path, &target)
}

/// Allows persisting extra run state (like chunks). Cleared between runs.
#[derive(Clone)]
pub struct SaveState {
    inner: Arc<SaveStateInner>,
    path: PathBuf,
}

impl SaveState {
    pub(crate) fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        let has_savestate = path.join(format!("{}.bit", RunInfo::FILENAME)).exists();
        info!("Has savestate: {has_savestate}");
        if !has_savestate {
            // Without a run info there is no run to continue, so anything else in here is either
            // stale or from an older format. bitcode is not self describing, so bumping the run
            // info filename is what keeps old saves from being decoded as the new shapes.
            fs::remove_dir_all(path).ok();
        }
        if let Err(err) = fs::create_dir_all(path) {
            error!("Error while creating directories: {err}");
        }
        let path = path.canonicalize().unwrap_or(path.to_path_buf());
        info!("Will save to: {}", path.display());
        Self {
            path,
            inner: Arc::new(SaveStateInner {
                game_started: false.into(),
                unreadable: Default::default(),
            }),
        }
    }

    pub(crate) fn save<D: SaveStateEntry>(&self, data: &D) {
        if !self.is_game_started() {
            info!("Skipping save of {}, game not started yet", D::FILENAME);
            return;
        }

        let path = self.path_for_filename(D::FILENAME);
        let was_unreadable = self.inner.unreadable.lock().unwrap().contains(D::FILENAME);
        if was_unreadable {
            if let Err(err) = set_aside(&path) {
                error!(
                    "Not saving {:?}, it would replace a damaged file: {err}",
                    path
                );
                return;
            }
            self.inner.unreadable.lock().unwrap().remove(D::FILENAME);
        }
        match write_synced(&path, &encode_entry(data)) {
            Ok(()) => info!("Saved {}", path.display()),
            Err(err) => error!("Error while saving to {:?}: {err}", D::FILENAME),
        }
    }

    pub(crate) fn load<D: SaveStateEntry>(&self) -> Option<D> {
        match read_entry(&self.path_for_filename(D::FILENAME)) {
            Ok(Some(data)) => Some(data),
            Ok(None) => {
                info!("No save for {}, no need to load anything", D::FILENAME);
                None
            }
            Err(err) => {
                error!("Could not load {:?}: {err}", D::FILENAME);
                self.inner.unreadable.lock().unwrap().insert(D::FILENAME);
                None
            }
        }
    }

    pub(crate) fn is_game_started(&self) -> bool {
        self.inner.game_started.load(atomic::Ordering::SeqCst)
    }

    pub(crate) fn mark_game_started(&self) {
        self.inner
            .game_started
            .store(true, atomic::Ordering::SeqCst);
    }

    pub(crate) fn reset(&self) {
        self.inner
            .game_started
            .store(false, atomic::Ordering::SeqCst);
        self.inner.unreadable.lock().unwrap().clear();
        fs::remove_dir_all(&self.path).ok();
        fs::create_dir_all(&self.path).ok();
        self.clear_player_backup();
    }

    pub(crate) fn save_player_backup(&self, data: &[u8]) {
        let path = self.player_backup_path();
        let tmp = path.with_extension("tmp");
        if let Err(err) = fs::write(&tmp, data) {
            error!("Error writing player backup tmp: {err}");
            return;
        }
        if let Err(err) = fs::rename(&tmp, &path) {
            let _ = fs::write(&path, data);
            let _ = fs::remove_file(&tmp);
            warn!("Fallback write for player backup: {err}");
        }
    }

    pub(crate) fn load_player_backup(&self) -> Option<String> {
        fs::read_to_string(self.player_backup_path()).ok()
    }

    pub(crate) fn player_backup_mtime_secs(&self) -> Option<u64> {
        fs::metadata(self.player_backup_path())
            .ok()?
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs())
    }

    pub(crate) fn save_player_backup_meta(&self, meta: &PlayerBackupMeta) {
        let data = format!("{} {} {}", meta.seq, meta.proxy_seed, meta.world_num);
        let _ = fs::write(self.player_backup_meta_path(), data);
    }

    pub(crate) fn load_player_backup_meta(&self) -> Option<PlayerBackupMeta> {
        let raw = fs::read_to_string(self.player_backup_meta_path()).ok()?;
        let mut parts = raw.split_whitespace();
        let seq = parts.next()?.parse().ok()?;
        let proxy_seed = parts.next()?.parse().ok()?;
        let world_num = parts.next()?.parse().ok()?;
        Some(PlayerBackupMeta {
            seq,
            proxy_seed,
            world_num,
        })
    }

    pub(crate) fn clear_player_backup(&self) {
        let _ = fs::remove_file(self.player_backup_path());
        let _ = fs::remove_file(self.player_backup_meta_path());
    }

    /// Copies the character backup, if there is one, using the same names as in a slot.
    pub(crate) fn copy_player_backup(&self, dir: &Path) -> io::Result<bool> {
        let path = self.player_backup_path();
        if !path.exists() {
            return Ok(false);
        }
        fs::copy(path, dir.join(PLAYER_BACKUP))?;
        let meta = self.player_backup_meta_path();
        if meta.exists() {
            fs::copy(meta, dir.join(PLAYER_BACKUP_META))?;
        }
        Ok(true)
    }

    fn player_backup_path(&self) -> PathBuf {
        let base = self.path.parent().unwrap_or(&self.path);
        base.join(PLAYER_BACKUP)
    }

    fn player_backup_meta_path(&self) -> PathBuf {
        let base = self.path.parent().unwrap_or(&self.path);
        base.join(PLAYER_BACKUP_META)
    }

    fn path_for_filename(&self, filename: &str) -> PathBuf {
        self.path.join(format!("{filename}.bit"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_clears_game_started_until_restarted() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("ew_save_state_reset_test_{pid}"));
        let _ = fs::remove_dir_all(&dir);

        let state = SaveState::new(&dir);
        state.mark_game_started();
        state.save(&RunInfo { seed: 12345 });
        assert_eq!(state.load::<RunInfo>().map(|r| r.seed), Some(12345));

        state.reset();
        state.save(&RunInfo { seed: 67890 });
        assert!(state.load::<RunInfo>().is_none());

        state.mark_game_started();
        state.save(&RunInfo { seed: 67890 });
        assert_eq!(state.load::<RunInfo>().map(|r| r.seed), Some(67890));

        let _ = fs::remove_dir_all(&dir);
    }
}
