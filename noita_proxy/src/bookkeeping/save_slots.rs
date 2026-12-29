//! Named multiplayer save slots, and swapping them with the player's single-player worlds.
//!
//! While a slot is *mounted*, its worlds are in Noita's save folder and the single-player ones are
//! in `singleplayer_vault/`. Nothing in Noita's save folder is ever removed before a complete copy
//! of it exists somewhere under `root_dir`.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use super::{
    checkpoints::{Checkpoint, CheckpointStore},
    local_saves::{
        self, NATIVE_SAVES, NativeRun, captured_saves, clear_run, copy_dir, copy_entries, dir_size,
        ensure_disk_space, migrate_legacy_save00, mount_bundle, mtime_secs, recover_replaced_path,
        remove_path, rename, replace_path, runs_in, same_file, same_runs, snapshot_live,
        staging_path, worlds_size, write_atomic,
    },
    save_backups::{Backup, BackupSource, BackupStore},
};
use crate::{
    bookkeeping::save_state::{PLAYER_BACKUP, SaveStateEntry},
    net::RunInfo,
};

const WORLD_CHUNKS: &str = "world_chunks.bit";
const DEFAULT_AUTO_BACKUPS: usize = 3;
/// Resetting, deleting and restoring rely on what they replace ending up in an automatic backup, so
/// these can't be turned off completely.
pub const MIN_AUTO_BACKUPS: usize = 1;
pub const MAX_AUTO_BACKUPS: usize = 20;

/// Who a slot was last played with, to help picking the right one.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlotSession {
    /// Name of the host, or `None` if we were hosting.
    pub host: Option<String>,
    /// Everyone except us.
    pub players: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SaveSlotMeta {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub last_session: Option<SlotSession>,
}

impl SaveSlotMeta {
    fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            last_session: None,
        }
    }
}

fn default_auto_backups() -> usize {
    DEFAULT_AUTO_BACKUPS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SaveSlotManifest {
    active_slot_id: String,
    next_slot_num: u64,
    slots: Vec<SaveSlotMeta>,
    #[serde(default = "default_auto_backups")]
    auto_backups_to_keep: usize,
}

/// How far a swap got. Unless it's `Mounted`, Noita's save folder may contain a half-copied world
/// that must not be stored anywhere.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum SwapPhase {
    MountingSlot,
    #[default]
    Mounted,
    RestoringSingleplayer,
}

/// Persisted on disk while a multiplayer slot is mounted in Noita's save folder.
/// Presence of this marker guarantees we NEVER overwrite `singleplayer_vault/`
/// after a crash or unclean exit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveSessionMarker {
    pub slot_id: String,
    pub sp_backed_up: bool,
    #[serde(default)]
    pub phase: SwapPhase,
}

/// How to get back into a run after restoring a checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeWith {
    /// There's a Noita save from before the checkpoint, which the mod brings up to date.
    Continue,
    /// There is none, so the mod rebuilds everything in a new game.
    NewGame,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotSummary {
    pub seed: Option<u64>,
    pub has_proxy_save: bool,
    pub has_noita_save: bool,
    pub last_played_secs: Option<u64>,
    pub orb_count: Option<u32>,
}

pub fn format_relative_age(unix_secs: u64, now_secs: u64) -> String {
    let diff = now_secs.saturating_sub(unix_secs);
    if diff < 60 {
        "just now".to_string()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86400)
    }
}

fn parse_world_state_orbs(world_state_path: &Path) -> Option<u32> {
    let content = fs::read_to_string(world_state_path).ok()?;
    let start = content.find("<orbs_found_thisrun")?;
    let rest = &content[start..];
    let tag_end = rest.find('>')?;
    if rest[..tag_end].ends_with('/') {
        return Some(0);
    }
    let body = &rest[tag_end + 1..];
    let close = body.find("</orbs_found_thisrun>")?;
    let section = &body[..close];
    Some(section.matches("<primitive").count() as u32)
}

#[derive(Clone)]
pub struct SaveSlotManager {
    root_dir: PathBuf,
    manifest: SaveSlotManifest,
    active_session: Option<ActiveSessionMarker>,
    backups: BackupStore,
}

impl SaveSlotManager {
    /// Initializes the save slot manager under `root_dir` (e.g. `<data_dir>/save_slots`).
    /// On first run, if `legacy_save_state_dir` contains an existing `run_info_v2.bit`,
    /// its files are non-destructively copied into the default slot so existing runs are preserved.
    pub fn new(root_dir: impl AsRef<Path>, legacy_save_state_dir: Option<&Path>) -> Self {
        let root_dir = root_dir.as_ref().to_path_buf();
        if let Err(err) = fs::create_dir_all(root_dir.join("slots")) {
            error!(
                "Failed to create save slots directory {}: {err}",
                root_dir.display()
            );
        }

        let manifest_path = root_dir.join("manifest.ron");
        let mut manifest = if manifest_path.exists() {
            match fs::read_to_string(&manifest_path)
                .ok()
                .and_then(|s| ron::from_str::<SaveSlotManifest>(&s).ok())
            {
                Some(mut m) => {
                    if m.slots.is_empty() {
                        m.slots.push(SaveSlotMeta::new("slot_1", "Default"));
                        m.active_slot_id = "slot_1".to_string();
                        m.next_slot_num = m.next_slot_num.max(2);
                    } else if !m.slots.iter().any(|s| s.id == m.active_slot_id) {
                        m.active_slot_id = m.slots[0].id.clone();
                    }
                    m
                }
                None => {
                    warn!("Failed to parse save slots manifest, recreating it");
                    Self::recover_manifest(&root_dir)
                }
            }
        } else {
            let m = Self::default_manifest();
            if let Some(legacy_dir) = legacy_save_state_dir {
                Self::migrate_legacy_save_state(
                    legacy_dir,
                    &root_dir.join("slots").join("slot_1").join("proxy"),
                );
            }
            m
        };

        // Older versions allowed 0.
        manifest.auto_backups_to_keep = manifest
            .auto_backups_to_keep
            .clamp(MIN_AUTO_BACKUPS, MAX_AUTO_BACKUPS);

        let active_session = Self::load_active_session_from(&root_dir);
        let backups = BackupStore::new(root_dir.join("backups"));

        let manager = Self {
            root_dir,
            manifest,
            active_session,
            backups,
        };
        for slot in &manager.manifest.slots {
            let dir = manager.slot_dir(&slot.id);
            let worlds = manager.slot_worlds_dir(&slot.id);
            recover_replaced_path(&worlds);
            migrate_legacy_save00(&dir.join("noita_save00"), &worlds);
        }
        let vault = manager.vault_dir();
        recover_replaced_path(&vault);
        migrate_legacy_save00(&manager.root_dir.join("singleplayer_backup"), &vault);
        manager.save_manifest();
        manager
    }

    /// Loads everything from disk again.
    pub fn reload(&self) -> Self {
        Self::new(&self.root_dir, None)
    }

    fn default_manifest() -> SaveSlotManifest {
        SaveSlotManifest {
            active_slot_id: "slot_1".to_string(),
            next_slot_num: 2,
            slots: vec![SaveSlotMeta::new("slot_1", "Default")],
            auto_backups_to_keep: DEFAULT_AUTO_BACKUPS,
        }
    }

    /// Rebuilds a manifest from the slot directories, so an unreadable one doesn't orphan them.
    fn recover_manifest(root_dir: &Path) -> SaveSlotManifest {
        let mut numbers: Vec<u64> = fs::read_dir(root_dir.join("slots"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.strip_prefix("slot_")?.parse().ok())
            .collect();
        numbers.sort_unstable();
        let Some(last) = numbers.last() else {
            return Self::default_manifest();
        };
        SaveSlotManifest {
            active_slot_id: format!("slot_{}", numbers[0]),
            next_slot_num: last + 1,
            slots: numbers
                .iter()
                .map(|n| SaveSlotMeta::new(format!("slot_{n}"), format!("Recovered slot {n}")))
                .collect(),
            auto_backups_to_keep: DEFAULT_AUTO_BACKUPS,
        }
    }

    fn migrate_legacy_save_state(legacy_dir: &Path, target_proxy_dir: &Path) {
        let run_info = legacy_dir.join(format!("{}.bit", RunInfo::FILENAME));
        if !run_info.exists() {
            return;
        }
        info!(
            "Migrating legacy save_state from {} to {}",
            legacy_dir.display(),
            target_proxy_dir.display()
        );
        if let Err(err) = copy_dir(legacy_dir, target_proxy_dir) {
            warn!("Failed to migrate legacy save_state: {err}");
        }
    }

    fn manifest_path(&self) -> PathBuf {
        self.root_dir.join("manifest.ron")
    }

    fn active_session_path(root_dir: &Path) -> PathBuf {
        root_dir.join("active_session.ron")
    }

    fn vault_dir(&self) -> PathBuf {
        self.root_dir.join("singleplayer_vault")
    }

    fn slot_dir(&self, slot_id: &str) -> PathBuf {
        self.root_dir.join("slots").join(slot_id)
    }

    pub fn slot_proxy_dir(&self, slot_id: &str) -> PathBuf {
        self.slot_dir(slot_id).join("proxy")
    }

    /// The bundle with the Noita worlds of a slot. Missing if they were never captured, which
    /// happens when the slot was only played with single-player protection turned off.
    pub fn slot_worlds_dir(&self, slot_id: &str) -> PathBuf {
        self.slot_dir(slot_id).join("noita_worlds")
    }

    /// Checkpoints are kept outside of the slot itself, so that they don't end up in its backups.
    pub fn checkpoints_dir(&self, slot_id: &str) -> PathBuf {
        self.root_dir.join("checkpoints").join(slot_id)
    }

    /// Noita worlds of the slot as they were before recent sessions, named after the time they were
    /// saved at. Noita only writes a complete save when it's closed, so going back to a checkpoint
    /// means starting from the last save before it.
    fn earlier_worlds_dir(&self, slot_id: &str) -> PathBuf {
        self.checkpoints_dir(slot_id).join("noita_worlds")
    }

    pub fn active_slot_id(&self) -> &str {
        &self.manifest.active_slot_id
    }

    pub fn active_slot(&self) -> &SaveSlotMeta {
        self.slot(self.active_slot_id())
            .unwrap_or(&self.manifest.slots[0])
    }

    fn slot(&self, slot_id: &str) -> Option<&SaveSlotMeta> {
        self.manifest.slots.iter().find(|s| s.id == slot_id)
    }

    pub fn active_proxy_dir(&self) -> PathBuf {
        self.slot_proxy_dir(self.active_slot_id())
    }

    pub fn slots(&self) -> &[SaveSlotMeta] {
        &self.manifest.slots
    }

    pub fn slot_name(&self, slot_id: &str) -> Option<&str> {
        self.slot(slot_id).map(|s| s.name.as_str())
    }

    fn slot_source(&self, slot_id: &str) -> BackupSource {
        BackupSource::Slot {
            id: slot_id.to_string(),
            name: self.slot_name(slot_id).unwrap_or(slot_id).to_string(),
        }
    }

    pub fn active_session(&self) -> Option<&ActiveSessionMarker> {
        self.active_session.as_ref()
    }

    pub fn is_singleplayer_vaulted(&self) -> bool {
        self.active_session.is_some()
    }

    fn is_mounted(&self, slot_id: &str) -> bool {
        self.active_session
            .as_ref()
            .is_some_and(|m| m.slot_id == slot_id)
    }

    /// Whether the live worlds are complete and belong to this slot.
    fn owns_live_worlds(&self, slot_id: &str) -> bool {
        self.active_session
            .as_ref()
            .is_some_and(|m| m.slot_id == slot_id && m.phase == SwapPhase::Mounted)
    }

    /// Whether launching the active slot replaces the worlds in Noita's save folder.
    pub fn needs_swap_for_launch(&self) -> bool {
        !self.owns_live_worlds(self.active_slot_id())
    }

    fn save_manifest(&self) {
        let config = ron::ser::PrettyConfig::default();
        match ron::ser::to_string_pretty(&self.manifest, config) {
            Ok(serialized) => {
                if let Err(err) = write_atomic(&self.manifest_path(), &serialized) {
                    error!("Failed to write save slots manifest: {err}");
                }
            }
            Err(err) => error!("Failed to serialize save slots manifest: {err}"),
        }
    }

    fn load_active_session_from(root_dir: &Path) -> Option<ActiveSessionMarker> {
        let path = Self::active_session_path(root_dir);
        let content = fs::read_to_string(path).ok()?;
        ron::from_str::<ActiveSessionMarker>(&content)
            .inspect_err(|err| error!("Failed to parse the active session marker: {err}"))
            .ok()
    }

    /// The marker on disk is what counts, in case something else swapped the saves meanwhile.
    fn refresh_active_session(&mut self) {
        if !Self::active_session_path(&self.root_dir).exists() {
            if self.active_session.take().is_some() {
                warn!("Single-player worlds were already restored by someone else");
            }
        } else if let Some(marker) = Self::load_active_session_from(&self.root_dir) {
            self.active_session = Some(marker);
        }
    }

    fn write_active_session(&mut self, slot_id: &str, phase: SwapPhase) -> io::Result<()> {
        let marker = ActiveSessionMarker {
            slot_id: slot_id.to_string(),
            sp_backed_up: true,
            phase,
        };
        let serialized = ron::ser::to_string_pretty(&marker, ron::ser::PrettyConfig::default())
            .map_err(io::Error::other)?;
        write_atomic(&Self::active_session_path(&self.root_dir), &serialized)?;
        self.active_session = Some(marker);
        Ok(())
    }

    fn clear_active_session(&mut self) -> io::Result<()> {
        remove_path(&Self::active_session_path(&self.root_dir))?;
        self.active_session = None;
        Ok(())
    }

    pub fn select_slot(&mut self, slot_id: &str) -> bool {
        if self.slot(slot_id).is_some() {
            self.manifest.active_slot_id = slot_id.to_string();
            self.save_manifest();
            true
        } else {
            false
        }
    }

    pub fn create_slot(&mut self, name: impl Into<String>) -> SaveSlotMeta {
        let num = self.manifest.next_slot_num;
        self.manifest.next_slot_num += 1;
        let id = format!("slot_{num}");
        let raw_name = name.into();
        let trimmed = raw_name.trim();
        let final_name = if trimmed.is_empty() {
            format!("Slot {num}")
        } else {
            trimmed.to_string()
        };
        let meta = SaveSlotMeta::new(id.clone(), final_name);
        self.manifest.slots.push(meta.clone());
        self.manifest.active_slot_id = id;
        self.save_manifest();
        meta
    }

    pub fn rename_slot(&mut self, slot_id: &str, new_name: &str) -> bool {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(slot) = self.manifest.slots.iter_mut().find(|s| s.id == slot_id) {
            slot.name = trimmed.to_string();
            self.save_manifest();
            true
        } else {
            false
        }
    }

    /// Remembers who the active slot is being played with.
    pub fn record_session(&mut self, session: SlotSession) {
        let active_id = self.manifest.active_slot_id.clone();
        if let Some(slot) = self.manifest.slots.iter_mut().find(|s| s.id == active_id)
            && slot.last_session.as_ref() != Some(&session)
        {
            slot.last_session = Some(session);
            self.save_manifest();
        }
    }

    /// Resets both proxy save_state and stored Noita worlds for a slot, after moving them to the
    /// backup history. Refuses to reset a slot that is currently mounted in Noita's save folder.
    pub fn reset_slot(&mut self, slot_id: &str) -> io::Result<()> {
        if self.is_mounted(slot_id) {
            return Err(io::Error::other(
                "Restore the single-player save before resetting this mounted slot",
            ));
        }
        self.archive_slot("Before reset", slot_id)
    }

    /// Moves everything a slot has stored to the backup history.
    fn archive_slot(&mut self, name: &str, slot_id: &str) -> io::Result<()> {
        let dir = self.slot_dir(slot_id);
        if self.slot_has_data(slot_id) {
            let source = self.slot_source(slot_id);
            self.backups.archive(name, source.clone(), true, &dir)?;
            self.prune(&source);
            Ok(())
        } else {
            remove_path(&dir)
        }
    }

    /// Whether the slot was used for multiplayer. Only hosts have a run info.
    fn slot_has_multiplayer_data(&self, slot_id: &str) -> bool {
        run_info_path(&self.slot_proxy_dir(slot_id)).exists()
            || self.slot_dir(slot_id).join(PLAYER_BACKUP).exists()
    }

    fn slot_has_data(&self, slot_id: &str) -> bool {
        self.slot_has_multiplayer_data(slot_id)
            || !runs_in(&self.slot_worlds_dir(slot_id)).is_empty()
    }

    /// Clears the active slot's most recent stored Noita world (e.g. when a run ends).
    ///
    /// When `clear_mounted` is `true` and this slot is currently mounted (so the single-player
    /// save is safely vaulted), also clears it from Noita's save folder so Noita does not keep an
    /// ended run on its main menu or re-snapshot it back into the slot on exit.
    pub fn clear_noita_run(
        &self,
        noita_save_root: Option<&Path>,
        clear_mounted: bool,
    ) -> io::Result<()> {
        let slot_id = self.active_slot_id();
        let mut bases = vec![self.slot_worlds_dir(slot_id)];
        if clear_mounted
            && let Some(noita_save_root) = noita_save_root
            && self.owns_live_worlds(slot_id)
        {
            bases.push(noita_save_root.to_path_buf());
        }
        for base in bases {
            if let Some(run) = runs_in(&base).first() {
                clear_run(&base.join(run.save))?;
            }
        }
        Ok(())
    }

    /// Deletes a slot, moving its contents to the backup history. Refuses to delete the last
    /// remaining slot or a slot that is currently mounted in Noita's save folder.
    pub fn delete_slot(&mut self, slot_id: &str) -> io::Result<()> {
        if self.manifest.slots.len() <= 1 {
            return Err(io::Error::other(
                "Cannot delete the last remaining save slot",
            ));
        }
        if self.is_mounted(slot_id) {
            return Err(io::Error::other(
                "Restore the single-player save before deleting this mounted slot",
            ));
        }
        let Some(pos) = self.manifest.slots.iter().position(|s| s.id == slot_id) else {
            return Err(io::Error::other("Slot not found"));
        };
        self.archive_slot("Before deletion", slot_id)?;
        if let Err(err) = remove_path(&self.checkpoints_dir(slot_id)) {
            warn!("Failed to remove checkpoints of '{slot_id}': {err}");
        }
        self.manifest.slots.remove(pos);
        if self.manifest.active_slot_id == slot_id {
            self.manifest.active_slot_id = self.manifest.slots[0].id.clone();
        }
        self.save_manifest();
        Ok(())
    }

    pub fn slot_summary(&self, slot_id: &str, noita_save_root: Option<&Path>) -> SlotSummary {
        let proxy = self.slot_proxy_dir(slot_id);
        let run_info_path = run_info_path(&proxy);
        let seed = read_seed(&proxy);

        let worlds = match noita_save_root {
            Some(root) if self.owns_live_worlds(slot_id) => root.to_path_buf(),
            _ => self.slot_worlds_dir(slot_id),
        };
        let runs = runs_in(&worlds);
        let latest = runs.first();
        SlotSummary {
            seed,
            has_proxy_save: run_info_path.exists(),
            has_noita_save: latest.is_some(),
            last_played_secs: mtime_secs(&run_info_path).max(latest.and_then(|r| r.played_secs)),
            orb_count: latest.and_then(|run| {
                parse_world_state_orbs(&worlds.join(run.save).join("world_state.xml"))
            }),
        }
    }

    /// The player's own worlds, wherever they currently are.
    pub fn singleplayer_runs(&self, noita_save_root: &Path) -> Vec<NativeRun> {
        match self.active_session {
            Some(_) => runs_in(&self.vault_dir()),
            None => runs_in(noita_save_root),
        }
    }

    /// Live worlds that may actually belong to the active slot.
    ///
    /// A slot played with single-player protection turned off has a multiplayer run, but its Noita
    /// world was left in Noita's save folder. Mounting the slot would then store that world as the
    /// single-player one and start the slot without a world, so the player has to be asked first.
    pub fn unclaimed_live_runs(&self, noita_save_root: &Path) -> Vec<NativeRun> {
        let slot_id = self.active_slot_id();
        if self.active_session.is_some()
            || self.slot_worlds_dir(slot_id).exists()
            || !self.slot_has_multiplayer_data(slot_id)
        {
            return Vec::new();
        }
        runs_in(noita_save_root)
    }

    /// Answers [`Self::unclaimed_live_runs`]: moves the world in the given native save from Noita's
    /// save folder to the active slot, or records that none of them belong to it.
    pub fn claim_live_run(
        &mut self,
        noita_save_root: &Path,
        save: Option<&'static str>,
    ) -> io::Result<()> {
        if self.active_session.is_some() {
            return Err(io::Error::other("A save slot is already mounted"));
        }
        let worlds = self.slot_worlds_dir(self.active_slot_id());
        let Some(save) = save else {
            return create_empty_worlds(&worlds);
        };
        snapshot_live(noita_save_root, &worlds, &[save], false)?;
        clear_run(&noita_save_root.join(save))
    }

    /// Prepares Noita's save folder for launching multiplayer with the active slot:
    /// 1. If no slot is mounted, copies all single-player worlds to the vault. If another slot
    ///    still is (e.g. after a crash), stores its worlds back into it instead.
    /// 2. Backs up the active slot as it was before this session.
    /// 3. Replaces the live worlds with the ones from the active slot. Unlocks, stats and the mod
    ///    list are left untouched.
    pub fn activate_slot_for_launch(&mut self, noita_save_root: &Path) -> io::Result<()> {
        fs::create_dir_all(noita_save_root.join("save00"))?;
        let slot_id = self.manifest.active_slot_id.clone();
        let vault = self.vault_dir();
        self.refresh_active_session();

        if self.active_session.is_some() {
            // Single-player worlds are already safely vaulted; NEVER overwrite them.
            self.store_mounted_worlds(noita_save_root)?;
            if self.owns_live_worlds(&slot_id) {
                info!("Slot '{slot_id}' is already mounted");
                return Ok(());
            }
            if !vault.exists() {
                error!("The single-player vault is missing, keeping the live worlds instead");
                snapshot_live(noita_save_root, &vault, &NATIVE_SAVES, true)?;
            }
        } else {
            let live = worlds_size(noita_save_root);
            let growth = worlds_size(&self.slot_worlds_dir(&slot_id)).saturating_sub(live);
            let backup = live + local_saves::progress_size(noita_save_root);
            // These are usually on the same disk, so ask for both.
            ensure_disk_space(&self.root_dir, backup + growth)?;
            ensure_disk_space(noita_save_root, growth)?;

            self.archive_vault("Recovered", false)?;
            snapshot_live(noita_save_root, &vault, &NATIVE_SAVES, true)?;
            info!("Backed up single-player worlds to {}", vault.display());
        }

        if let Err(err) = self.auto_backup_slot(&slot_id) {
            warn!("Failed to back up slot '{slot_id}' before launch: {err}");
        }

        self.write_active_session(&slot_id, SwapPhase::MountingSlot)?;
        let worlds = self.slot_worlds_dir(&slot_id);
        mount_bundle(&worlds, noita_save_root, &self.swapped_saves())?;
        self.write_active_session(&slot_id, SwapPhase::Mounted)?;
        info!(
            "Mounted save slot '{slot_id}' into {}",
            noita_save_root.display()
        );
        Ok(())
    }

    /// Native saves affected by the current session: exactly those that can be restored after it.
    fn swapped_saves(&self) -> Vec<&'static str> {
        let vault = self.vault_dir();
        if vault.exists() {
            captured_saves(&vault)
        } else {
            NATIVE_SAVES.to_vec()
        }
    }

    /// Copies the live worlds back into the slot they belong to.
    fn store_mounted_worlds(&mut self, noita_save_root: &Path) -> io::Result<()> {
        let Some(marker) = self.active_session.clone() else {
            return Ok(());
        };
        if marker.phase != SwapPhase::Mounted {
            // An interrupted swap; the slot's own copy is the good one.
            return Ok(());
        }
        let scope = self.swapped_saves();
        if self.slot(&marker.slot_id).is_some() {
            let worlds = self.slot_worlds_dir(&marker.slot_id);
            if let Err(err) = self.keep_earlier_worlds(&marker.slot_id, noita_save_root) {
                warn!("Failed to keep the previous worlds for checkpoints: {err}");
            }
            snapshot_live(noita_save_root, &worlds, &scope, false)?;
            info!("Stored worlds of slot '{}'", marker.slot_id);
        } else if !runs_in(noita_save_root).is_empty() {
            let source = self.slot_source(&marker.slot_id);
            self.backups.create("Recovered", source, false, |data| {
                snapshot_live(noita_save_root, &data.join("noita_worlds"), &scope, false)
            })?;
        }
        Ok(())
    }

    /// Moves the slot's stored worlds, which are about to be replaced by the live ones, to where
    /// checkpoints can find them.
    fn keep_earlier_worlds(&self, slot_id: &str, noita_save_root: &Path) -> io::Result<()> {
        let dir = self.earlier_worlds_dir(slot_id);
        let checkpoints = self.checkpoints(slot_id);
        let Some(oldest) = checkpoints.last() else {
            return remove_path(&dir);
        };
        let saved_at = |base: &Path| runs_in(base).first().and_then(|run| run.played_secs);
        let worlds = self.slot_worlds_dir(slot_id);
        if let Some(secs) = saved_at(&worlds)
            && saved_at(noita_save_root) != Some(secs)
        {
            let target = dir.join(secs.to_string());
            if !target.exists() {
                fs::create_dir_all(&dir)?;
                rename(&worlds, &target)?;
            }
        }
        // Only the last save before the oldest checkpoint, and later ones, can still be needed.
        let saves = self.earlier_worlds(slot_id);
        let needed_since = saves.iter().map(|s| s.0).filter(|s| *s <= oldest.id).max();
        for (secs, path) in saves {
            if needed_since.is_some_and(|since| secs < since) {
                remove_path(&path)?;
            }
        }
        Ok(())
    }

    fn earlier_worlds(&self, slot_id: &str) -> Vec<(u64, PathBuf)> {
        fs::read_dir(self.earlier_worlds_dir(slot_id))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path())))
            .collect()
    }

    /// Checkpoints of a slot, newest first.
    pub fn checkpoints(&self, slot_id: &str) -> Vec<Checkpoint> {
        CheckpointStore::new(self.checkpoints_dir(slot_id))
            .list()
            .to_vec()
    }

    pub fn checkpoint_dir(&self, slot_id: &str, checkpoint_id: u64) -> PathBuf {
        CheckpointStore::new(self.checkpoints_dir(slot_id)).dir(checkpoint_id)
    }

    /// The newest checkpoint, if we were hosting and the session ended without saving the shared
    /// world, for example because the proxy crashed.
    pub fn unsaved_checkpoint(&self, slot_id: &str) -> Option<Checkpoint> {
        let proxy = self.slot_proxy_dir(slot_id);
        let seed = read_seed(&proxy)?;
        let saved_at = mtime_secs(&proxy.join(WORLD_CHUNKS)).unwrap_or(0);
        let newest = self.checkpoints(slot_id).into_iter().next()?;
        (newest.meta.seed == Some(seed) && newest.id > saved_at).then_some(newest)
    }

    /// Rolls a slot back to a checkpoint, after moving its current contents to the backup history.
    /// Selects that slot.
    pub fn restore_checkpoint(
        &mut self,
        slot_id: &str,
        checkpoint_id: u64,
    ) -> io::Result<ResumeWith> {
        if self.is_mounted(slot_id) {
            return Err(io::Error::other(
                "Restore the single-player save before rolling back this mounted slot",
            ));
        }
        let checkpoint = self.checkpoint_dir(slot_id, checkpoint_id);
        if !checkpoint.is_dir() || self.slot(slot_id).is_none() {
            return Err(io::Error::other("Checkpoint not found"));
        }

        let mut saves = self.earlier_worlds(slot_id);
        let current = self.slot_worlds_dir(slot_id);
        if let Some(secs) = runs_in(&current).first().and_then(|r| r.played_secs) {
            saves.push((secs, current));
        }
        let save = saves
            .into_iter()
            .filter(|(secs, _)| *secs <= checkpoint_id)
            .max_by_key(|(secs, _)| *secs);

        let worlds_len = save.as_ref().map_or(0, |(_, worlds)| dir_size(worlds));
        ensure_disk_space(&self.root_dir, dir_size(&checkpoint) + worlds_len)?;
        let staged = staging_path(&self.root_dir.join("slots").join("restore"))?;
        remove_path(&staged)?;
        copy_entries(&checkpoint, &staged, |name| name != "meta.ron")?;
        let resume = match save {
            Some((_, worlds)) => {
                copy_dir(&worlds, &staged.join("noita_worlds"))?;
                ResumeWith::Continue
            }
            None => {
                create_empty_worlds(&staged.join("noita_worlds"))?;
                ResumeWith::NewGame
            }
        };
        // This is now the saved state, see `unsaved_checkpoint`.
        let chunks = staged.join("proxy").join(WORLD_CHUNKS);
        if chunks.exists() {
            fs::File::options()
                .write(true)
                .open(chunks)?
                .set_modified(SystemTime::now())?;
        }

        self.archive_slot("Before restoring a checkpoint", slot_id)?;
        replace_path(&staged, &self.slot_dir(slot_id))?;
        self.select_slot(slot_id);
        Ok(resume)
    }

    /// Removes shared world files that can't be loaded from a slot, keeping a backup with them.
    pub fn discard_damaged_files(&mut self, slot_id: &str, files: &[String]) -> io::Result<()> {
        let dir = self.slot_dir(slot_id);
        let source = self.slot_source(slot_id);
        ensure_disk_space(&self.root_dir, dir_size(&dir))?;
        self.backups
            .create("Damaged world", source, false, |data| copy_dir(&dir, data))?;
        let proxy = self.slot_proxy_dir(slot_id);
        if files.iter().any(|f| proxy.join(f) == run_info_path(&proxy)) {
            // Without the seed, the remaining files don't belong to any world.
            return remove_path(&proxy);
        }
        files.iter().try_for_each(|f| remove_path(&proxy.join(f)))
    }

    /// Stores the mounted slot's worlds back into the slot and moves the single-player worlds from
    /// the vault back to Noita's save folder. Returns `false` if no slot was mounted.
    ///
    /// Without a vault there is nothing to put back, so Noita's save folder is left alone.
    pub fn deactivate_and_restore_singleplayer(
        &mut self,
        noita_save_root: &Path,
    ) -> io::Result<bool> {
        self.refresh_active_session();
        let Some(marker) = self.active_session.clone() else {
            return Ok(false);
        };
        self.store_mounted_worlds(noita_save_root)?;

        let vault = self.vault_dir();
        if !vault.exists() {
            self.clear_active_session()?;
            return Err(io::Error::other(
                "the copy of your single-player worlds is missing. Noita's save folder was not \
                 changed, look for an older copy in the backups",
            ));
        }
        self.write_active_session(&marker.slot_id, SwapPhase::RestoringSingleplayer)?;
        fs::create_dir_all(noita_save_root.join("save00"))?;
        mount_bundle(&vault, noita_save_root, &self.swapped_saves())?;
        info!("Restored single-player worlds");

        // Only let go of the vault AFTER the restore succeeded.
        self.clear_active_session()?;
        if let Err(err) = self.archive_vault("Before multiplayer", true) {
            warn!("Failed to move the vault to the backup history: {err}");
        }
        Ok(true)
    }

    /// Moves the vault to the backup history, unless its worlds are already in there.
    fn archive_vault(&mut self, name: &str, automatic: bool) -> io::Result<()> {
        let vault = self.vault_dir();
        let source = BackupSource::SinglePlayer;
        let known = self
            .backups
            .latest(&source)
            .is_some_and(|b| same_runs(&self.backups.data_dir(&b.id), &vault));
        if known || runs_in(&vault).is_empty() {
            return remove_path(&vault);
        }
        self.backups
            .archive(name, source.clone(), automatic, &vault)?;
        self.prune(&source);
        Ok(())
    }

    /// Backs up the stored state of a slot, unless it didn't change since the last backup.
    fn auto_backup_slot(&mut self, slot_id: &str) -> io::Result<()> {
        if !self.slot_has_data(slot_id) {
            return Ok(());
        }
        let dir = self.slot_dir(slot_id);
        let source = self.slot_source(slot_id);
        if let Some(latest) = self.backups.latest(&source)
            && same_slot_data(&self.backups.data_dir(&latest.id), &dir)
        {
            return Ok(());
        }
        ensure_disk_space(&self.root_dir, dir_size(&dir))?;
        self.backups
            .create("Before session", source.clone(), true, |data| {
                copy_dir(&dir, data)
            })?;
        self.prune(&source);
        Ok(())
    }

    fn prune(&mut self, source: &BackupSource) {
        self.backups
            .prune(source, self.manifest.auto_backups_to_keep);
    }

    pub fn backups(&self) -> &[Backup] {
        self.backups.list()
    }

    pub fn backups_dir(&self) -> &Path {
        self.backups.dir()
    }

    pub fn backup_data_dir(&self, id: &str) -> PathBuf {
        self.backups.data_dir(id)
    }

    pub fn backup_has_progress(&self, id: &str) -> bool {
        local_saves::has_progress(&self.backups.data_dir(id))
    }

    pub fn delete_backup(&mut self, id: &str) -> io::Result<()> {
        self.backups.delete(id)
    }

    pub fn auto_backups_to_keep(&self) -> usize {
        self.manifest.auto_backups_to_keep
    }

    /// Takes effect for existing backups the next time an automatic backup is made.
    pub fn set_auto_backups_to_keep(&mut self, keep: usize) {
        self.manifest.auto_backups_to_keep = keep.clamp(MIN_AUTO_BACKUPS, MAX_AUTO_BACKUPS);
        self.save_manifest();
    }

    /// Backs up all single-player worlds along with unlocks, stats and the mod list.
    /// Noita must not be running.
    pub fn backup_singleplayer(&mut self, noita_save_root: &Path, name: &str) -> io::Result<()> {
        let vault = self.vault_dir();
        let vaulted = self.active_session.is_some();
        let worlds_len = worlds_size(if vaulted { &vault } else { noita_save_root });
        let progress_len = local_saves::progress_size(noita_save_root);
        ensure_disk_space(&self.root_dir, worlds_len + progress_len)?;
        self.backups
            .create(name, BackupSource::SinglePlayer, false, |data| {
                if vaulted {
                    let is_save = |n: &std::ffi::OsStr| NATIVE_SAVES.iter().any(|s| n == *s);
                    copy_entries(&vault, data, is_save)?;
                    local_saves::copy_progress(noita_save_root, data)
                } else {
                    snapshot_live(noita_save_root, data, &NATIVE_SAVES, true)
                }
            })?;
        Ok(())
    }

    /// Backs up the multiplayer data and Noita worlds of a slot. Noita must not be running.
    pub fn backup_slot(
        &mut self,
        noita_save_root: Option<&Path>,
        slot_id: &str,
        name: &str,
    ) -> io::Result<()> {
        if self.owns_live_worlds(slot_id) {
            let root = noita_save_root
                .ok_or_else(|| io::Error::other("Noita's save folder is not known"))?;
            self.store_mounted_worlds(root)?;
        }
        if !self.slot_has_data(slot_id) {
            return Err(io::Error::other("This slot is empty"));
        }
        let dir = self.slot_dir(slot_id);
        ensure_disk_space(&self.root_dir, dir_size(&dir))?;
        let source = self.slot_source(slot_id);
        self.backups
            .create(name, source, false, |data| copy_dir(&dir, data))?;
        Ok(())
    }

    /// Replaces the single-player worlds with the ones from a backup, after backing up the current
    /// ones. Noita must not be running.
    pub fn restore_singleplayer_backup(
        &mut self,
        noita_save_root: &Path,
        backup_id: &str,
        with_progress: bool,
    ) -> io::Result<()> {
        if self.active_session.is_some() {
            return Err(io::Error::other(
                "Restore the current single-player save first",
            ));
        }
        self.expect_backup(backup_id)?;
        let data = self.backups.data_dir(backup_id);
        let source = BackupSource::SinglePlayer;
        let live = worlds_size(noita_save_root);
        let growth = worlds_size(&data).saturating_sub(live);
        let backup = live + local_saves::progress_size(noita_save_root);
        ensure_disk_space(&self.root_dir, backup + growth)?;
        ensure_disk_space(noita_save_root, growth)?;
        self.backups
            .create("Before restoring a backup", source.clone(), true, |dest| {
                snapshot_live(noita_save_root, dest, &NATIVE_SAVES, true)
            })?;
        mount_bundle(&data, noita_save_root, &captured_saves(&data))?;
        if with_progress {
            local_saves::restore_progress(&data, noita_save_root)?;
        }
        // Last, so that it can't remove the backup that's being restored.
        self.prune(&source);
        Ok(())
    }

    /// Restores a slot backup, either into the slot it was made from (backing up its current
    /// contents, or recreating it if it was deleted) or as a new slot. Selects that slot.
    pub fn restore_slot_backup(&mut self, backup_id: &str, as_new: bool) -> io::Result<()> {
        let backup = self.expect_backup(backup_id)?.clone();
        let BackupSource::Slot { id: old_id, name } = &backup.meta.source else {
            return Err(io::Error::other("Not a save slot backup"));
        };
        if !as_new && self.is_mounted(old_id) {
            return Err(io::Error::other(
                "Restore the single-player save before replacing this mounted slot",
            ));
        }

        let data = self.backups.data_dir(backup_id);
        ensure_disk_space(&self.root_dir, dir_size(&data))?;
        let staged = staging_path(&self.root_dir.join("slots").join("restore"))?;
        remove_path(&staged)?;
        copy_dir(&data, &staged)?;

        let slot_id = if as_new {
            self.create_slot(format!("{name} (restored)")).id
        } else {
            if self.slot(old_id).is_none() {
                self.manifest.slots.push(SaveSlotMeta::new(old_id, name));
            } else if self.slot_has_data(old_id) {
                // Prunes too, but we already have our copy.
                self.archive_slot("Before restoring a backup", old_id)?;
            }
            old_id.clone()
        };
        replace_path(&staged, &self.slot_dir(&slot_id))?;
        self.select_slot(&slot_id);
        Ok(())
    }

    fn expect_backup(&self, id: &str) -> io::Result<&Backup> {
        self.backups
            .get(id)
            .ok_or_else(|| io::Error::other("Backup not found"))
    }
}

fn run_info_path(proxy_dir: &Path) -> PathBuf {
    proxy_dir.join(format!("{}.bit", RunInfo::FILENAME))
}

fn read_seed(proxy_dir: &Path) -> Option<u64> {
    let raw = fs::read(run_info_path(proxy_dir)).ok()?;
    let raw = lz4_flex::decompress_size_prepended(&raw).ok()?;
    Some(bitcode::decode::<RunInfo>(&raw).ok()?.seed)
}

/// Creates a bundle saying that there are no worlds, as opposed to not knowing about any.
fn create_empty_worlds(dir: &Path) -> io::Result<()> {
    NATIVE_SAVES
        .iter()
        .try_for_each(|save| fs::create_dir_all(dir.join(save)))
}

fn same_slot_data(a: &Path, b: &Path) -> bool {
    let run_info = Path::new("proxy").join(format!("{}.bit", RunInfo::FILENAME));
    let proxy_files = [
        run_info.as_path(),
        Path::new("proxy/world_chunks.bit"),
        Path::new("proxy/des_entity_storage.bit"),
        Path::new("proxy/flags.bit"),
        Path::new(PLAYER_BACKUP),
    ];
    proxy_files
        .iter()
        .all(|file| same_file(&a.join(file), &b.join(file)))
        && same_runs(&a.join("noita_worlds"), &b.join("noita_worlds"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(name: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ew_save_slots_test_{}_{}_{}",
            std::process::id(),
            id,
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn migrates_legacy_save_state_into_default_slot() {
        let root = temp_test_dir("migrate");
        let legacy = root.join("save_state");
        let slots_root = root.join("save_slots");

        let encoded = bitcode::encode(&RunInfo { seed: 424242 });
        let compressed = lz4_flex::compress_prepend_size(&encoded);
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            legacy.join(format!("{}.bit", RunInfo::FILENAME)),
            compressed,
        )
        .unwrap();
        write_file(&legacy.join("flags.bit"), "dummy");

        let mgr = SaveSlotManager::new(&slots_root, Some(&legacy));
        assert_eq!(mgr.active_slot_id(), "slot_1");
        assert_eq!(mgr.active_slot().name, "Default");

        let summary = mgr.slot_summary("slot_1", None);
        assert!(summary.has_proxy_save);
        assert_eq!(summary.seed, Some(424242));
        assert!(mgr.slot_proxy_dir("slot_1").join("flags.bit").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn protects_singleplayer_and_preserves_persistent_and_mod_config() {
        let root = temp_test_dir("sp_protect");
        let noita_save = root.join("noita_save");
        let save00 = noita_save.join("save00");
        let slots_root = root.join("save_slots");

        // Set up an existing Single-Player run + persistent unlocks + mod_config.xml
        write_file(&save00.join("player.xml"), "<SinglePlayer/>");
        write_file(&save00.join("world/chunk_0.bin"), "sp_world");
        write_file(
            &save00.join("persistent/flags/secret_hat"),
            "unlocked_before",
        );
        write_file(&save00.join("mod_config.xml"), "<Mods quant.ew='1'/>");

        let mut mgr = SaveSlotManager::new(&slots_root, None);
        mgr.rename_slot("slot_1", "Group A");
        let slot_b = mgr.create_slot("Group B");
        mgr.select_slot("slot_1");

        // Launch Group A -> SP should be backed up, save00 cleared of SP run files
        mgr.activate_slot_for_launch(&noita_save).unwrap();
        assert!(mgr.is_singleplayer_vaulted());
        assert!(!save00.join("player.xml").exists());
        assert!(!save00.join("world/chunk_0.bin").exists());
        assert_eq!(
            fs::read_to_string(save00.join("persistent/flags/secret_hat")).unwrap(),
            "unlocked_before"
        );
        assert_eq!(
            fs::read_to_string(save00.join("mod_config.xml")).unwrap(),
            "<Mods quant.ew='1'/>"
        );

        // Simulate playing Group A and unlocking a new persistent flag during MP!
        write_file(&save00.join("player.xml"), "<GroupAPlayer/>");
        write_file(
            &save00.join("persistent/flags/mp_unlock"),
            "unlocked_during_mp",
        );

        // Exit Noita -> Group A saved, SP restored, MP persistent unlock KEPT!
        assert!(
            mgr.deactivate_and_restore_singleplayer(&noita_save)
                .unwrap()
        );
        assert!(!mgr.is_singleplayer_vaulted());
        assert_eq!(
            fs::read_to_string(save00.join("player.xml")).unwrap(),
            "<SinglePlayer/>"
        );
        assert_eq!(
            fs::read_to_string(save00.join("world/chunk_0.bin")).unwrap(),
            "sp_world"
        );
        assert_eq!(
            fs::read_to_string(save00.join("persistent/flags/mp_unlock")).unwrap(),
            "unlocked_during_mp"
        );
        assert!(mgr.slot_summary("slot_1", None).has_noita_save);
        assert!(!mgr.slot_summary(&slot_b.id, None).has_noita_save);

        // Now switch to Group B -> fresh save00
        mgr.select_slot(&slot_b.id);
        mgr.activate_slot_for_launch(&noita_save).unwrap();
        assert!(!save00.join("player.xml").exists());
        write_file(&save00.join("player.xml"), "<GroupBPlayer/>");
        mgr.deactivate_and_restore_singleplayer(&noita_save)
            .unwrap();
        assert_eq!(
            fs::read_to_string(save00.join("player.xml")).unwrap(),
            "<SinglePlayer/>"
        );

        // Switch back to Group A -> Group A's player.xml is restored!
        mgr.select_slot("slot_1");
        mgr.activate_slot_for_launch(&noita_save).unwrap();
        assert_eq!(
            fs::read_to_string(save00.join("player.xml")).unwrap(),
            "<GroupAPlayer/>"
        );
        mgr.deactivate_and_restore_singleplayer(&noita_save)
            .unwrap();
        assert_eq!(
            fs::read_to_string(save00.join("player.xml")).unwrap(),
            "<SinglePlayer/>"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn crash_recovery_never_overwrites_singleplayer_backup() {
        let root = temp_test_dir("crash_recovery");
        let noita_save = root.join("noita_save");
        let save00 = noita_save.join("save00");
        let slots_root = root.join("save_slots");

        write_file(&save00.join("player.xml"), "<SacredSinglePlayer/>");

        let mut mgr = SaveSlotManager::new(&slots_root, None);
        let slot_b = mgr.create_slot("Group B");
        mgr.select_slot("slot_1");

        // Launch slot_1, write MP files, then simulate a hard crash (drop mgr without restore)
        mgr.activate_slot_for_launch(&noita_save).unwrap();
        write_file(&save00.join("player.xml"), "<CrashedSlot1/>");
        drop(mgr);

        // Relaunch proxy after crash -> sees active_session.ron!
        let mut mgr2 = SaveSlotManager::new(&slots_root, None);
        assert!(mgr2.is_singleplayer_vaulted());
        assert_eq!(mgr2.active_session().unwrap().slot_id, "slot_1");

        // User switches to Group B and launches WITHOUT restoring SP first:
        // Slot 1's crashed save must be preserved, AND singleplayer_backup must NOT be clobbered!
        mgr2.select_slot(&slot_b.id);
        mgr2.activate_slot_for_launch(&noita_save).unwrap();
        assert!(!save00.join("player.xml").exists());
        write_file(&save00.join("player.xml"), "<GroupBPlayer/>");

        // Now restore SP -> SacredSinglePlayer must come back!
        mgr2.deactivate_and_restore_singleplayer(&noita_save)
            .unwrap();
        assert_eq!(
            fs::read_to_string(save00.join("player.xml")).unwrap(),
            "<SacredSinglePlayer/>"
        );
        // And Slot 1's crashed save was saved into slot_1/noita_save00!
        assert_eq!(
            fs::read_to_string(mgr2.slot_worlds_dir("slot_1").join("save00/player.xml")).unwrap(),
            "<CrashedSlot1/>"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn delete_and_reset_slot_guards() {
        let root = temp_test_dir("delete_reset");
        let noita_save = root.join("noita_save");
        let slots_root = root.join("save_slots");

        let mut mgr = SaveSlotManager::new(&slots_root, None);
        // Cannot delete last remaining slot
        assert!(mgr.delete_slot("slot_1").is_err());

        let slot2 = mgr.create_slot("Second");
        mgr.activate_slot_for_launch(&noita_save).unwrap();
        // Cannot delete or reset mounted slot while active_session points to it
        assert!(mgr.delete_slot(&slot2.id).is_err());
        assert!(mgr.reset_slot(&slot2.id).is_err());

        mgr.deactivate_and_restore_singleplayer(&noita_save)
            .unwrap();
        assert!(mgr.reset_slot(&slot2.id).is_ok());
        assert!(mgr.delete_slot(&slot2.id).is_ok());
        assert_eq!(mgr.slots().len(), 1);
        assert_eq!(mgr.active_slot_id(), "slot_1");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn preserves_stats_and_ignores_non_run_files_in_summary() {
        let root = temp_test_dir("stats_summary");
        let noita_save = root.join("noita_save");
        let save00 = noita_save.join("save00");
        let slots_root = root.join("save_slots");

        write_file(&save00.join("player.xml"), "<SinglePlayer/>");
        write_file(&save00.join("stats/stats.xml"), "<Stats sp='1'/>");

        let mut mgr = SaveSlotManager::new(&slots_root, None);
        mgr.activate_slot_for_launch(&noita_save).unwrap();
        assert_eq!(
            fs::read_to_string(save00.join("stats/stats.xml")).unwrap(),
            "<Stats sp='1'/>"
        );

        // Simulate MP writing new stats while no active run files exist at game over
        write_file(&save00.join("stats/session_mp.xml"), "<Session mp='1'/>");
        assert!(
            mgr.deactivate_and_restore_singleplayer(&noita_save)
                .unwrap()
        );
        assert_eq!(
            fs::read_to_string(save00.join("stats/stats.xml")).unwrap(),
            "<Stats sp='1'/>"
        );
        assert_eq!(
            fs::read_to_string(save00.join("stats/session_mp.xml")).unwrap(),
            "<Session mp='1'/>"
        );
        assert!(!mgr.slot_summary("slot_1", None).has_noita_save);

        // Stray non-run files (e.g. legacy stats/) do not mark a slot as having a saved run
        write_file(
            &mgr.slot_worlds_dir("slot_1").join("save00/stats/old.xml"),
            "<Old/>",
        );
        assert!(!mgr.slot_summary("slot_1", None).has_noita_save);

        write_file(
            &mgr.slot_worlds_dir("slot_1").join("save00/world_state.xml"),
            "<WorldState/>",
        );
        assert!(mgr.slot_summary("slot_1", None).has_noita_save);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_noita_run_respects_mount_and_preserves_sp() {
        let root = temp_test_dir("clear_noita_run");
        let noita_save = root.join("noita_save");
        let save00 = noita_save.join("save00");
        let slots_root = root.join("save_slots");

        write_file(&save00.join("player.xml"), "<SinglePlayer/>");
        write_file(&save00.join("persistent/flags/ok"), "1");
        write_file(&save00.join("stats/stats.xml"), "<Stats/>");
        write_file(&save00.join("mod_config.xml"), "<Mods/>");

        let mut mgr = SaveSlotManager::new(&slots_root, None);

        // 1. Not mounted: clears stored slot snapshot without touching SP save00.
        write_file(
            &mgr.slot_worlds_dir("slot_1").join("save00/player.xml"),
            "<OldMpRun/>",
        );
        mgr.clear_noita_run(Some(&noita_save), true).unwrap();
        assert!(!mgr.slot_summary("slot_1", None).has_noita_save);
        assert_eq!(
            fs::read_to_string(save00.join("player.xml")).unwrap(),
            "<SinglePlayer/>"
        );

        // 2. Mounted + clear_mounted_save00 == false (in-game): clears snapshot only.
        mgr.activate_slot_for_launch(&noita_save).unwrap();
        write_file(&save00.join("player.xml"), "<LiveMpRun/>");
        write_file(
            &mgr.slot_worlds_dir("slot_1").join("save00/player.xml"),
            "<StaleSnapshot/>",
        );
        mgr.clear_noita_run(Some(&noita_save), false).unwrap();
        assert!(!mgr.slot_summary("slot_1", None).has_noita_save);
        assert_eq!(
            fs::read_to_string(save00.join("player.xml")).unwrap(),
            "<LiveMpRun/>"
        );

        // 3. Mounted + clear_mounted_save00 == true (on menu): clears live save00 run files
        //    while keeping preserved entries intact, and SP restores cleanly afterward.
        write_file(
            &mgr.slot_worlds_dir("slot_1").join("save00/player.xml"),
            "<StaleSnapshot2/>",
        );
        mgr.clear_noita_run(Some(&noita_save), true).unwrap();
        assert!(!mgr.slot_summary("slot_1", None).has_noita_save);
        assert!(!save00.join("player.xml").exists());
        assert_eq!(
            fs::read_to_string(save00.join("persistent/flags/ok")).unwrap(),
            "1"
        );
        assert_eq!(
            fs::read_to_string(save00.join("stats/stats.xml")).unwrap(),
            "<Stats/>"
        );
        assert_eq!(
            fs::read_to_string(save00.join("mod_config.xml")).unwrap(),
            "<Mods/>"
        );

        assert!(
            mgr.deactivate_and_restore_singleplayer(&noita_save)
                .unwrap()
        );
        assert_eq!(
            fs::read_to_string(save00.join("player.xml")).unwrap(),
            "<SinglePlayer/>"
        );
        assert!(!mgr.slot_summary("slot_1", None).has_noita_save);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn slot_summary_parses_orbs_and_relative_age() {
        let root = temp_test_dir("slot_summary_rich");
        let slots_root = root.join("save_slots");
        let mgr = SaveSlotManager::new(&slots_root, None);
        let ws = mgr.slot_worlds_dir("slot_1").join("save00/world_state.xml");
        write_file(
            &ws,
            r#"<Entity><WorldStateComponent><orbs_found_thisrun><primitive>0</primitive><primitive>3</primitive></orbs_found_thisrun></WorldStateComponent></Entity>"#,
        );
        let summary = mgr.slot_summary("slot_1", None);
        assert!(summary.has_noita_save);
        assert_eq!(summary.orb_count, Some(2));
        assert!(summary.last_played_secs.is_some());
        assert_eq!(format_relative_age(1000, 1020), "just now");
        assert_eq!(format_relative_age(1000, 1300), "5m ago");
        assert_eq!(format_relative_age(1000, 8200), "2h ago");
        assert_eq!(format_relative_age(1000, 173800), "2d ago");
        let _ = fs::remove_dir_all(&root);
    }

    fn read(path: PathBuf) -> String {
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
    }

    fn write_run_info(mgr: &SaveSlotManager, slot_id: &str, seed: u64) {
        let dir = mgr.slot_proxy_dir(slot_id);
        fs::create_dir_all(&dir).unwrap();
        let data = lz4_flex::compress_prepend_size(&bitcode::encode(&RunInfo { seed }));
        fs::write(run_info_path(&dir), data).unwrap();
    }

    #[test]
    fn swaps_every_native_save() {
        let root = temp_test_dir("native_saves");
        let noita = root.join("noita");
        write_file(&noita.join("save00/player.xml"), "sp0");
        write_file(&noita.join("save03/player.xml"), "sp3");
        write_file(&noita.join("save03/world/a.bin"), "sp3 world");
        write_file(&noita.join("save_shared/config.xml"), "config");

        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.activate_slot_for_launch(&noita).unwrap();
        assert!(runs_in(&noita).is_empty());
        assert_eq!(mgr.singleplayer_runs(&noita).len(), 2);
        write_file(&noita.join("save01/player.xml"), "mp1");
        mgr.deactivate_and_restore_singleplayer(&noita).unwrap();

        assert_eq!(read(noita.join("save00/player.xml")), "sp0");
        assert_eq!(read(noita.join("save03/world/a.bin")), "sp3 world");
        assert_eq!(read(noita.join("save_shared/config.xml")), "config");
        assert!(!noita.join("save01/player.xml").exists());

        mgr.activate_slot_for_launch(&noita).unwrap();
        assert_eq!(read(noita.join("save01/player.xml")), "mp1");
        assert!(!noita.join("save03/player.xml").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn interrupted_swaps_never_overwrite_good_copies() {
        let root = temp_test_dir("interrupted");
        let noita = root.join("noita");
        write_file(&noita.join("save00/player.xml"), "sp");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.activate_slot_for_launch(&noita).unwrap();
        write_file(&noita.join("save00/player.xml"), "mp");

        // Crash after the slot was stored, but with single-player only partially restored.
        mgr.store_mounted_worlds(&noita).unwrap();
        mgr.write_active_session("slot_1", SwapPhase::RestoringSingleplayer)
            .unwrap();
        write_file(&noita.join("save00/player.xml"), "garbage");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        assert_eq!(read(noita.join("save00/player.xml")), "sp");
        assert_eq!(
            read(mgr.slot_worlds_dir("slot_1").join("save00/player.xml")),
            "mp"
        );

        // Crash while mounting the slot, followed by launching again.
        mgr.activate_slot_for_launch(&noita).unwrap();
        mgr.write_active_session("slot_1", SwapPhase::MountingSlot)
            .unwrap();
        write_file(&noita.join("save00/player.xml"), "garbage");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.activate_slot_for_launch(&noita).unwrap();
        assert_eq!(read(noita.join("save00/player.xml")), "mp");
        mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        assert_eq!(read(noita.join("save00/player.xml")), "sp");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unreadable_marker_keeps_the_vault() {
        let root = temp_test_dir("bad_marker");
        let noita = root.join("noita");
        write_file(&noita.join("save00/player.xml"), "sp");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.set_auto_backups_to_keep(0);
        mgr.activate_slot_for_launch(&noita).unwrap();
        write_file(&noita.join("save00/player.xml"), "mp");
        write_file(&root.join("slots/active_session.ron"), "\0\0\0");

        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.activate_slot_for_launch(&noita).unwrap();
        mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        let id = mgr
            .backups()
            .iter()
            .find(|b| b.meta.name == "Recovered")
            .unwrap()
            .id
            .clone();
        mgr.restore_singleplayer_backup(&noita, &id, false).unwrap();
        assert_eq!(read(noita.join("save00/player.xml")), "sp");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migrates_old_layout_mid_session() {
        let root = temp_test_dir("old_layout");
        let noita = root.join("noita");
        let slots = root.join("slots");
        // Exactly what v1.6.46 leaves behind when it's closed while Noita is running.
        write_file(
            &slots.join("manifest.ron"),
            r#"(active_slot_id: "slot_2", next_slot_num: 3, slots: [
                (id: "slot_1", name: "A"), (id: "slot_2", name: "B")])"#,
        );
        write_file(
            &slots.join("active_session.ron"),
            r#"(slot_id: "slot_2", sp_backed_up: true)"#,
        );
        write_file(&slots.join("singleplayer_backup/player.xml"), "sp");
        write_file(&slots.join("slots/slot_1/noita_save00/player.xml"), "a");
        write_file(&slots.join("slots/slot_2/noita_save00/player.xml"), "old b");
        write_file(&noita.join("save00/player.xml"), "b");
        // Never vaulted by the old version, so it has to stay.
        write_file(&noita.join("save01/player.xml"), "sp1");

        let mut mgr = SaveSlotManager::new(&slots, None);
        assert_eq!(mgr.slot_name("slot_2"), Some("B"));
        mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        assert_eq!(read(noita.join("save00/player.xml")), "sp");
        assert_eq!(read(noita.join("save01/player.xml")), "sp1");
        let stored = |slot: &str| read(mgr.slot_worlds_dir(slot).join("save00/player.xml"));
        assert_eq!(stored("slot_1"), "a");
        assert_eq!(stored("slot_2"), "b");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn asks_about_worlds_from_unprotected_sessions() {
        let root = temp_test_dir("unclaimed");
        let noita = root.join("noita");
        write_file(&noita.join("save00/player.xml"), "mp");
        write_file(&noita.join("save01/player.xml"), "sp");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        // A fresh slot can't own anything.
        assert!(mgr.unclaimed_live_runs(&noita).is_empty());
        write_run_info(&mgr, "slot_1", 1);
        assert_eq!(mgr.unclaimed_live_runs(&noita).len(), 2);

        mgr.claim_live_run(&noita, Some("save00")).unwrap();
        assert!(mgr.unclaimed_live_runs(&noita).is_empty());
        mgr.activate_slot_for_launch(&noita).unwrap();
        assert_eq!(read(noita.join("save00/player.xml")), "mp");
        assert!(!noita.join("save01/player.xml").exists());
        mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        assert!(!noita.join("save00/player.xml").exists());
        assert_eq!(read(noita.join("save01/player.xml")), "sp");

        // Answering "none of them" is remembered as well.
        let other = mgr.create_slot("Other");
        write_run_info(&mgr, &other.id, 2);
        assert_eq!(mgr.unclaimed_live_runs(&noita).len(), 1);
        mgr.claim_live_run(&noita, None).unwrap();
        assert!(mgr.unclaimed_live_runs(&noita).is_empty());
        assert_eq!(read(noita.join("save01/player.xml")), "sp");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn singleplayer_backups_roundtrip() {
        let root = temp_test_dir("sp_backups");
        let noita = root.join("noita");
        write_file(&noita.join("save00/player.xml"), "first");
        write_file(&noita.join("save00/persistent/flags/a"), "");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.backup_singleplayer(&noita, " My world ").unwrap();
        let first = mgr.backups()[0].clone();
        assert_eq!(first.meta.name, "My world");
        assert!(mgr.backup_has_progress(&first.id));

        write_file(&noita.join("save00/player.xml"), "second");
        write_file(&noita.join("save02/player.xml"), "second2");
        write_file(&noita.join("save00/persistent/flags/b"), "");

        // While a slot is mounted, the vaulted worlds are the ones to back up.
        mgr.activate_slot_for_launch(&noita).unwrap();
        write_file(&noita.join("save00/player.xml"), "mp");
        mgr.backup_singleplayer(&noita, "Second").unwrap();
        assert!(
            mgr.restore_singleplayer_backup(&noita, &first.id, false)
                .is_err()
        );
        mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        let second = mgr.backups().iter().find(|b| b.meta.name == "Second");
        let second = second.unwrap().id.clone();

        mgr.restore_singleplayer_backup(&noita, &first.id, false)
            .unwrap();
        assert_eq!(read(noita.join("save00/player.xml")), "first");
        assert!(!noita.join("save02/player.xml").exists());
        assert!(noita.join("save00/persistent/flags/b").exists());

        mgr.restore_singleplayer_backup(&noita, &second, false)
            .unwrap();
        assert_eq!(read(noita.join("save00/player.xml")), "second");
        assert_eq!(read(noita.join("save02/player.xml")), "second2");

        mgr.restore_singleplayer_backup(&noita, &first.id, true)
            .unwrap();
        assert!(noita.join("save00/persistent/flags/a").exists());
        assert!(!noita.join("save00/persistent/flags/b").exists());

        // Backups survive a restart, and restoring kept a copy of what was replaced.
        let mgr = SaveSlotManager::new(root.join("slots"), None);
        assert!(mgr.backups().iter().any(|b| b.id == second));
        let undo = mgr
            .backups()
            .iter()
            .find(|b| b.meta.name == "Before restoring a backup")
            .unwrap();
        let undo = mgr.backups.data_dir(&undo.id);
        assert_eq!(read(undo.join("save00/player.xml")), "second");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn slot_backups_restore_deleted_and_copied_slots() {
        let root = temp_test_dir("slot_backups");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        let slot = mgr.create_slot("Friends");
        write_run_info(&mgr, &slot.id, 7);
        write_file(
            &mgr.slot_worlds_dir(&slot.id).join("save00/player.xml"),
            "x",
        );
        mgr.backup_slot(None, &slot.id, "Before boss").unwrap();
        mgr.reset_slot(&slot.id).unwrap();
        assert_eq!(mgr.slot_summary(&slot.id, None), SlotSummary::default());
        assert_eq!(mgr.backups().len(), 2);
        let id = mgr
            .backups()
            .iter()
            .find(|b| !b.meta.automatic)
            .unwrap()
            .id
            .clone();

        mgr.restore_slot_backup(&id, true).unwrap();
        assert_eq!(mgr.active_slot().name, "Friends (restored)");
        assert_eq!(mgr.slot_summary(mgr.active_slot_id(), None).seed, Some(7));

        mgr.delete_slot(&slot.id).unwrap();
        mgr.restore_slot_backup(&id, false).unwrap();
        assert_eq!(mgr.active_slot_id(), slot.id);
        assert_eq!(mgr.active_slot().name, "Friends");
        let summary = mgr.slot_summary(&slot.id, None);
        assert_eq!(summary.seed, Some(7));
        assert!(summary.has_noita_save);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn automatic_backups_are_deduplicated_and_pruned() {
        let root = temp_test_dir("auto_backups");
        let noita = root.join("noita");
        write_file(&noita.join("save00/player.xml"), "sp 0");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.set_auto_backups_to_keep(2);
        mgr.backup_singleplayer(&noita, "manual").unwrap();
        let play = |mgr: &mut SaveSlotManager, i: usize| {
            mgr.activate_slot_for_launch(&noita).unwrap();
            write_run_info(mgr, "slot_1", i as u64);
            write_file(&noita.join("save00/player.xml"), &format!("mp {i}"));
            mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        };
        for i in 0..4 {
            play(&mut mgr, i);
        }
        let count = |mgr: &SaveSlotManager, sp: bool| {
            mgr.backups()
                .iter()
                .filter(|b| (b.meta.source == BackupSource::SinglePlayer) == sp)
                .count()
        };
        // Single-player never changed since the manual backup.
        assert_eq!(count(&mgr, true), 1);
        assert_eq!(count(&mgr, false), 2);
        for i in 1..5 {
            write_file(&noita.join("save00/player.xml"), &format!("sp {i}"));
            play(&mut mgr, 10 + i);
        }
        assert_eq!(count(&mgr, true), 3);
        assert!(mgr.backups().iter().any(|b| b.meta.name == "manual"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unreadable_manifest_keeps_slots() {
        let root = temp_test_dir("bad_manifest");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        let slot = mgr.create_slot("B");
        write_run_info(&mgr, &slot.id, 5);
        write_file(&root.join("slots/manifest.ron"), "oops");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        assert_eq!(mgr.slot_summary(&slot.id, None).seed, Some(5));
        assert_eq!(mgr.create_slot("").id, "slot_3");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fresh_slot_inherits_mod_settings() {
        let root = temp_test_dir("mod_settings");
        let noita = root.join("noita");
        write_file(&noita.join("save00/mod_settings.bin"), "mine");
        write_file(&noita.join("save00/player.xml"), "sp");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.activate_slot_for_launch(&noita).unwrap();
        assert_eq!(read(noita.join("save00/mod_settings.bin")), "mine");
        write_file(&noita.join("save00/mod_settings.bin"), "changed");
        mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        assert_eq!(read(noita.join("save00/mod_settings.bin")), "mine");
        mgr.activate_slot_for_launch(&noita).unwrap();
        assert_eq!(read(noita.join("save00/mod_settings.bin")), "changed");
        let _ = fs::remove_dir_all(&root);
    }

    fn set_mtime(path: PathBuf, secs: u64) {
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    fn add_checkpoint(mgr: &SaveSlotManager, slot: &str, id: u64, seed: Option<u64>) {
        let mut store = CheckpointStore::new(mgr.checkpoints_dir(slot));
        let fill = |dir: &Path| {
            write_file(&dir.join("player_backup.dat"), &format!("character {id}"));
            if let Some(seed) = seed {
                let info = bitcode::encode(&RunInfo { seed });
                let info = lz4_flex::compress_prepend_size(&info);
                write_file(&dir.join("proxy/world_chunks.bit"), &format!("world {id}"));
                fs::write(dir.join("proxy/run_info_v2.bit"), info)?;
            }
            Ok(true)
        };
        let meta = super::super::checkpoints::CheckpointMeta { seed };
        store.create(id, meta, fill).unwrap();
    }

    #[test]
    fn checkpoints_resume_from_the_last_save_before_them() {
        let root = temp_test_dir("checkpoints");
        let noita = root.join("noita");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        let play = |mgr: &mut SaveSlotManager, checkpoint: u64, end: u64| {
            mgr.activate_slot_for_launch(&noita).unwrap();
            write_run_info(mgr, "slot_1", 9);
            write_file(&mgr.slot_dir("slot_1").join(PLAYER_BACKUP), "latest");
            add_checkpoint(mgr, "slot_1", checkpoint, Some(9));
            let player = noita.join("save00/player.xml");
            write_file(&player, &format!("saved at {end}"));
            set_mtime(player, end);
            mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        };
        play(&mut mgr, 1200, 1500);
        play(&mut mgr, 1800, 2000);
        play(&mut mgr, 2400, 2500);
        let world = |mgr: &SaveSlotManager| {
            fs::read_to_string(mgr.slot_worlds_dir("slot_1").join("save00/player.xml")).ok()
        };
        assert_eq!(world(&mgr).as_deref(), Some("saved at 2500"));

        let restore = |mgr: &mut SaveSlotManager, id| mgr.restore_checkpoint("slot_1", id).unwrap();
        assert_eq!(restore(&mut mgr, 2400), ResumeWith::Continue);
        assert_eq!(world(&mgr).as_deref(), Some("saved at 2000"));
        let dir = mgr.slot_dir("slot_1");
        assert_eq!(read(dir.join("proxy/world_chunks.bit")), "world 2400");
        assert_eq!(read(dir.join(PLAYER_BACKUP)), "character 2400");
        assert!(!dir.join("meta.ron").exists());

        // Going back further, and changing your mind, both work.
        assert_eq!(restore(&mut mgr, 1800), ResumeWith::Continue);
        assert_eq!(world(&mgr).as_deref(), Some("saved at 1500"));
        assert_eq!(restore(&mut mgr, 1200), ResumeWith::NewGame);
        assert_eq!(world(&mgr), None);
        assert!(mgr.unclaimed_live_runs(&noita).is_empty());
        assert_eq!(restore(&mut mgr, 2400), ResumeWith::Continue);
        assert_eq!(world(&mgr).as_deref(), Some("saved at 2000"));
        assert!(
            mgr.backups()
                .iter()
                .any(|b| b.meta.name == "Before restoring a checkpoint")
        );

        // Worlds are dropped along with the checkpoints needing them.
        mgr.activate_slot_for_launch(&noita).unwrap();
        assert!(mgr.restore_checkpoint("slot_1", 2400).is_err());
        add_checkpoint(&mgr, "slot_1", 60_000, Some(9));
        write_file(&noita.join("save00/player.xml"), "much later");
        mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
        let kept: Vec<_> = mgr.earlier_worlds("slot_1").iter().map(|w| w.0).collect();
        assert_eq!(kept, [2000]);
        assert_eq!(mgr.checkpoints("slot_1").len(), 1);

        mgr.create_slot("Other");
        mgr.delete_slot("slot_1").unwrap();
        assert!(!mgr.checkpoints_dir("slot_1").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn client_checkpoints_only_contain_the_character() {
        let root = temp_test_dir("client_checkpoint");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        write_file(&mgr.slot_dir("slot_1").join(PLAYER_BACKUP), "latest");
        add_checkpoint(&mgr, "slot_1", 1200, None);
        assert_eq!(
            mgr.restore_checkpoint("slot_1", 1200).unwrap(),
            ResumeWith::NewGame
        );
        assert_eq!(
            read(mgr.slot_dir("slot_1").join(PLAYER_BACKUP)),
            "character 1200"
        );
        assert_eq!(mgr.backups().len(), 1);
        assert!(mgr.unsaved_checkpoint("slot_1").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn notices_sessions_that_were_not_saved() {
        let root = temp_test_dir("unsaved");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        write_run_info(&mgr, "slot_1", 9);
        assert!(mgr.unsaved_checkpoint("slot_1").is_none());
        add_checkpoint(&mgr, "slot_1", 1200, Some(9));
        // First session, crashed before anything was saved.
        assert_eq!(mgr.unsaved_checkpoint("slot_1").unwrap().id, 1200);
        let chunks = mgr.slot_proxy_dir("slot_1").join(WORLD_CHUNKS);
        write_file(&chunks, "x");
        assert!(mgr.unsaved_checkpoint("slot_1").is_none());
        set_mtime(chunks.clone(), 1100);
        assert!(mgr.unsaved_checkpoint("slot_1").is_some());
        // Restoring any checkpoint settles it.
        mgr.restore_checkpoint("slot_1", 1200).unwrap();
        assert!(mgr.unsaved_checkpoint("slot_1").is_none());
        // Checkpoints of a run that ended don't matter.
        set_mtime(chunks, 1100);
        write_run_info(&mgr, "slot_1", 10);
        assert!(mgr.unsaved_checkpoint("slot_1").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discarding_damaged_files_keeps_a_backup() {
        let root = temp_test_dir("discard_damaged");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        mgr.set_auto_backups_to_keep(0);
        write_run_info(&mgr, "slot_1", 9);
        let chunks = mgr.slot_proxy_dir("slot_1").join(WORLD_CHUNKS);
        write_file(&chunks, "broken");
        mgr.discard_damaged_files("slot_1", &[WORLD_CHUNKS.to_string()])
            .unwrap();
        assert!(!chunks.exists());
        assert_eq!(mgr.slot_summary("slot_1", None).seed, Some(9));
        let data = mgr.backups.data_dir(&mgr.backups()[0].id);
        assert_eq!(read(data.join("proxy").join(WORLD_CHUNKS)), "broken");

        mgr.discard_damaged_files("slot_1", &["run_info_v2.bit".to_string()])
            .unwrap();
        assert!(!mgr.slot_proxy_dir("slot_1").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn replaced_data_is_always_backed_up() {
        let root = temp_test_dir("min_backups");
        let noita = root.join("noita");
        let player = noita.join("save00/player.xml");
        let mut mgr = SaveSlotManager::new(root.join("slots"), None);
        // As stored by older versions.
        mgr.manifest.auto_backups_to_keep = 0;
        mgr.save_manifest();
        let mut mgr = mgr.reload();
        assert_eq!(mgr.auto_backups_to_keep(), MIN_AUTO_BACKUPS);
        mgr.set_auto_backups_to_keep(0);
        assert_eq!(mgr.auto_backups_to_keep(), MIN_AUTO_BACKUPS);

        for delete in [false, true] {
            let slot = mgr.create_slot("Group").id;
            let stored = mgr.slot_worlds_dir(&slot).join("save00/player.xml");
            write_file(&stored, "precious");
            if delete {
                mgr.delete_slot(&slot).unwrap();
            } else {
                mgr.reset_slot(&slot).unwrap();
            }
            assert!(!stored.exists());
            let backup = mgr
                .backups
                .latest(&mgr.slot_source(&slot))
                .unwrap()
                .id
                .clone();
            mgr.restore_slot_backup(&backup, false).unwrap();
            assert_eq!(fs::read_to_string(&stored).unwrap(), "precious");
        }

        write_file(&player, "old");
        mgr.backup_singleplayer(&noita, "named").unwrap();
        let named = mgr.backups.latest(&BackupSource::SinglePlayer).unwrap();
        let named = named.id.clone();
        write_file(&player, "current");
        mgr.restore_singleplayer_backup(&noita, &named, false)
            .unwrap();
        assert_eq!(fs::read_to_string(&player).unwrap(), "old");
        let replaced = mgr
            .backups()
            .iter()
            .find(|b| b.meta.source == BackupSource::SinglePlayer && b.meta.automatic)
            .unwrap();
        let replaced = mgr.backup_data_dir(&replaced.id).join("save00/player.xml");
        assert_eq!(fs::read_to_string(replaced).unwrap(), "current");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn saves_restored_by_another_proxy_are_left_alone() {
        let root = temp_test_dir("two_proxies");
        let noita = root.join("noita");
        let player = noita.join("save00/player.xml");
        write_file(&player, "single-player");
        let mut first = SaveSlotManager::new(root.join("slots"), None);
        first.activate_slot_for_launch(&noita).unwrap();
        write_file(&player, "multiplayer");

        let mut second = first.reload();
        assert!(second.deactivate_and_restore_singleplayer(&noita).unwrap());

        // The first one still thinks that its slot is mounted.
        assert!(first.is_singleplayer_vaulted());
        assert!(!first.deactivate_and_restore_singleplayer(&noita).unwrap());
        assert!(!first.is_singleplayer_vaulted());
        assert_eq!(fs::read_to_string(&player).unwrap(), "single-player");
        let stored = first.slot_worlds_dir("slot_1").join("save00/player.xml");
        assert_eq!(fs::read_to_string(&stored).unwrap(), "multiplayer");

        // The other way around: mounted by someone else.
        first.activate_slot_for_launch(&noita).unwrap();
        assert!(!second.is_singleplayer_vaulted());
        second.activate_slot_for_launch(&noita).unwrap();
        second.deactivate_and_restore_singleplayer(&noita).unwrap();
        assert_eq!(fs::read_to_string(&player).unwrap(), "single-player");
        assert_eq!(fs::read_to_string(&stored).unwrap(), "multiplayer");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_vault_never_clears_live_worlds() {
        for phase in [
            SwapPhase::Mounted,
            SwapPhase::MountingSlot,
            SwapPhase::RestoringSingleplayer,
        ] {
            let root = temp_test_dir("missing_vault");
            let noita = root.join("noita");
            let player = noita.join("save00/player.xml");
            let mut mgr = SaveSlotManager::new(root.join("slots"), None);
            let other = mgr.create_slot("Other").id;
            mgr.select_slot("slot_1");
            let lose_vault = |mgr: &mut SaveSlotManager| {
                mgr.activate_slot_for_launch(&noita).unwrap();
                write_file(&player, "live");
                mgr.write_active_session("slot_1", phase).unwrap();
                fs::remove_dir_all(mgr.vault_dir()).unwrap();
            };

            lose_vault(&mut mgr);
            assert!(mgr.deactivate_and_restore_singleplayer(&noita).is_err());
            assert_eq!(fs::read_to_string(&player).unwrap(), "live");
            // It's not stuck, and only complains once.
            assert!(!mgr.deactivate_and_restore_singleplayer(&noita).unwrap());

            // Launching another slot keeps them as well.
            lose_vault(&mut mgr);
            mgr.select_slot(&other);
            mgr.activate_slot_for_launch(&noita).unwrap();
            assert!(!player.exists());
            mgr.deactivate_and_restore_singleplayer(&noita).unwrap();
            assert_eq!(fs::read_to_string(&player).unwrap(), "live");
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn failed_snapshots_leave_nothing_behind() {
        let root = temp_test_dir("failed_snapshot");
        let noita = root.join("noita");
        write_file(&noita.join("save00/player.xml"), "x");
        // Can't be replaced, as its parent is a file.
        write_file(&root.join("file"), "");
        assert!(snapshot_live(&noita, &root.join("file/bundle"), &NATIVE_SAVES, false).is_err());

        // Copying fails after the first files.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("nowhere", noita.join("save00/broken")).unwrap();
            let dest = root.join("bundle");
            assert!(snapshot_live(&noita, &dest, &NATIVE_SAVES, false).is_err());
            assert!(!dest.exists());
            assert!(!staging_path(&dest).unwrap().exists());
        }
        let _ = fs::remove_dir_all(&root);
    }
}
