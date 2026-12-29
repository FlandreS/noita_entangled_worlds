//! File operations on Noita's own save folder (`Nolla_Games_Noita/`).
//!
//! Noita keeps worlds in `save00/` and, for game modes with save slot support, in `save01/` to
//! `save06/`. `save00/` additionally holds progress that isn't tied to a world (unlocks, stats
//! and the mod list).
//!
//! A *bundle* is our copy of those worlds: a directory with one `saveNN/` subdirectory per
//! captured native save, and optionally a `progress/` directory. An empty `saveNN/` means "there
//! was no world here", while a missing one means "not captured, leave the live one alone".

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use tracing::{info, warn};

pub const NATIVE_SAVES: [&str; 7] = [
    "save00", "save01", "save02", "save03", "save04", "save05", "save06",
];

/// Entries directly inside a native save that are never wiped or swapped when changing worlds.
/// `persistent/` stores unlocks, spells, flags and cosmetics, `stats/` stores lifetime run history
/// and `mod_config.xml` stores the list of enabled mods (including `quant.ew`).
const SHARED_ENTRIES: &[&str] = &[
    "persistent",
    "stats",
    "mod_config.xml",
    "steam_autocloud.vdf",
];

const PROGRESS_DIR: &str = "progress";
const PROGRESS_ENTRIES: &[&str] = &["persistent", "stats", "mod_config.xml"];

const MOD_SETTINGS: &str = "mod_settings.bin";

/// Copies are refused if they would leave less than this on the disk.
const DISK_SPACE_RESERVE: u64 = 200 * 1024 * 1024;

/// Noita rewrites all of these whenever it saves, so they identify the state of a world.
const RUN_KEY_FILES: &[&str] = &["player.xml", "world_state.xml", "session_numbers.salakieli"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRun {
    pub save: &'static str,
    pub played_secs: Option<u64>,
}

fn is_shared_entry(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| SHARED_ENTRIES.contains(&s))
}

fn has_run(save_dir: &Path) -> bool {
    save_dir.join("player.xml").exists() || save_dir.join("world_state.xml").exists()
}

pub fn mtime_secs(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

/// Worlds that exist under `base` (Noita's save folder or a bundle), most recently played first.
pub fn runs_in(base: &Path) -> Vec<NativeRun> {
    let mut runs: Vec<_> = NATIVE_SAVES
        .into_iter()
        .filter(|save| has_run(&base.join(save)))
        .map(|save| NativeRun {
            save,
            played_secs: RUN_KEY_FILES
                .iter()
                .filter_map(|file| mtime_secs(&base.join(save).join(file)))
                .max(),
        })
        .collect();
    runs.sort_by_key(|run| std::cmp::Reverse(run.played_secs));
    runs
}

/// Native saves which `bundle` has an opinion about.
pub fn captured_saves(bundle: &Path) -> Vec<&'static str> {
    NATIVE_SAVES
        .into_iter()
        .filter(|save| bundle.join(save).is_dir())
        .collect()
}

/// Whether both directories contain the same worlds in the same state.
pub fn same_runs(a: &Path, b: &Path) -> bool {
    NATIVE_SAVES.into_iter().all(|save| {
        RUN_KEY_FILES
            .iter()
            .all(|file| same_file(&a.join(save).join(file), &b.join(save).join(file)))
    })
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => {
            ma.len() == mb.len()
                && matches!((fs::read(a), fs::read(b)), (Ok(da), Ok(db)) if da == db)
        }
        (Err(_), Err(_)) => true,
        _ => false,
    }
}

/// Replaces `dest` with a bundle of the native saves in `scope`.
pub fn snapshot_live(
    noita_save_root: &Path,
    dest: &Path,
    scope: &[&'static str],
    with_progress: bool,
) -> io::Result<()> {
    let staged = staging_path(dest)?;
    remove_path(&staged)?;
    let copy = || {
        for save in scope {
            let target = staged.join(save);
            fs::create_dir_all(&target)?;
            let live = noita_save_root.join(save);
            if live.exists() {
                copy_entries(&live, &target, |name| !is_shared_entry(name))?;
            }
        }
        if with_progress {
            copy_progress(noita_save_root, &staged)?;
        }
        replace_path(&staged, dest)
    };
    copy().inspect_err(|_| {
        // Especially if the disk is full, don't keep half a copy around.
        let _ = remove_path(&staged);
    })
}

/// Copies unlocks, stats and the mod list into `bundle`.
pub fn copy_progress(noita_save_root: &Path, bundle: &Path) -> io::Result<()> {
    let progress = bundle.join(PROGRESS_DIR);
    fs::create_dir_all(&progress)?;
    let save00 = noita_save_root.join("save00");
    if save00.exists() {
        copy_entries(&save00, &progress, |name| {
            name.to_str().is_some_and(|s| PROGRESS_ENTRIES.contains(&s))
        })?;
    }
    Ok(())
}

pub fn has_progress(bundle: &Path) -> bool {
    bundle.join(PROGRESS_DIR).is_dir()
}

/// Rolls unlocks, stats and the mod list back to the state stored in `bundle`.
pub fn restore_progress(bundle: &Path, noita_save_root: &Path) -> io::Result<()> {
    let save00 = noita_save_root.join("save00");
    fs::create_dir_all(&save00)?;
    for entry in PROGRESS_ENTRIES {
        let src = bundle.join(PROGRESS_DIR).join(entry);
        if !src.exists() {
            continue;
        }
        let dest = save00.join(entry);
        let staged = staging_path(&dest)?;
        remove_path(&staged)?;
        copy_path(&src, &staged)?;
        replace_path(&staged, &dest)?;
    }
    Ok(())
}

/// Replaces the live worlds in `scope` with the ones from `bundle`. Worlds which the bundle doesn't
/// have are removed, so callers must have stored the live ones beforehand.
pub fn mount_bundle(
    bundle: &Path,
    noita_save_root: &Path,
    scope: &[&'static str],
) -> io::Result<()> {
    for save in scope {
        let live = noita_save_root.join(save);
        let stored = bundle.join(save);
        // A world without its own mod settings starts out with the current ones, instead of having
        // every mod reset to defaults.
        let keep_mod_settings = !stored.join(MOD_SETTINGS).exists();
        clear_run_files(&live, keep_mod_settings)?;
        if stored.exists() && fs::read_dir(&stored)?.next().is_some() {
            copy_entries(&stored, &live, |name| !is_shared_entry(name))?;
        }
    }
    Ok(())
}

/// Removes a world, leaving shared entries and mod settings in place.
pub fn clear_run(save_dir: &Path) -> io::Result<()> {
    clear_run_files(save_dir, true)
}

fn clear_run_files(save_dir: &Path, keep_mod_settings: bool) -> io::Result<()> {
    if !save_dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(save_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_shared_entry(&name) || (keep_mod_settings && name == MOD_SETTINGS) {
            continue;
        }
        remove_path(&entry.path())?;
    }
    Ok(())
}

/// Older versions stored only the contents of `save00/`, directly in `legacy_dir`.
pub fn migrate_legacy_save00(legacy_dir: &Path, bundle: &Path) {
    let target = bundle.join("save00");
    if !legacy_dir.exists() || target.exists() {
        return;
    }
    let result = fs::create_dir_all(bundle).and_then(|()| rename(legacy_dir, &target));
    match result {
        Ok(()) => info!("Migrated {} to {}", legacy_dir.display(), target.display()),
        Err(err) => warn!("Failed to migrate {}: {err}", legacy_dir.display()),
    }
}

fn sibling(path: &Path, suffix: &str) -> io::Result<PathBuf> {
    let mut name = path
        .file_name()
        .ok_or_else(|| io::Error::other(format!("{} has no file name", path.display())))?
        .to_owned();
    name.push(suffix);
    Ok(path.with_file_name(name))
}

/// Virus scanners and indexers on Windows briefly hold files open right after they were written,
/// which makes renaming their directory fail.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempts = if cfg!(target_os = "windows") { 10 } else { 1 };
    loop {
        attempts -= 1;
        match fs::rename(from, to) {
            Err(err) if attempts > 0 && err.kind() == io::ErrorKind::PermissionDenied => {
                std::thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

/// Where to assemble something that will later be moved to `dest` with [`replace_path`].
pub fn staging_path(dest: &Path) -> io::Result<PathBuf> {
    sibling(dest, ".tmp")
}

/// Moves `staged` to `dest`. The previous `dest` is only deleted once the new one is in place.
pub fn replace_path(staged: &Path, dest: &Path) -> io::Result<()> {
    let old = sibling(dest, ".old")?;
    if dest.exists() {
        remove_path(&old)?;
        rename(dest, &old)?;
    }
    if let Err(err) = rename(staged, dest) {
        if old.exists() && !dest.exists() {
            rename(&old, dest)?;
        }
        return Err(err);
    }
    if let Err(err) = remove_path(&old) {
        warn!("Failed to remove {}: {err}", old.display());
    }
    Ok(())
}

/// Finishes a [`replace_path`] that was interrupted by a crash.
pub fn recover_replaced_path(dest: &Path) {
    let Ok(old) = sibling(dest, ".old") else {
        return;
    };
    if !dest.exists()
        && old.exists()
        && let Err(err) = rename(&old, dest)
    {
        warn!("Failed to recover {}: {err}", dest.display());
    }
}

pub fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    let staged = staging_path(path)?;
    fs::write(&staged, content)?;
    // Unlike for directories, renaming over an existing file works on both Windows and Linux.
    rename(&staged, path)
}

pub fn remove_path(path: &Path) -> io::Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

pub fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => dir_size(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Size of the worlds under `base` (Noita's save folder or a bundle).
pub fn worlds_size(base: &Path) -> u64 {
    let entries = NATIVE_SAVES
        .into_iter()
        .filter_map(|save| fs::read_dir(base.join(save)).ok())
        .flatten()
        .flatten();
    entries
        .filter(|entry| !is_shared_entry(&entry.file_name()))
        .map(|entry| path_size(&entry.path()))
        .sum()
}

/// Size of what [`copy_progress`] would copy.
pub fn progress_size(noita_save_root: &Path) -> u64 {
    let save00 = noita_save_root.join("save00");
    PROGRESS_ENTRIES
        .iter()
        .map(|entry| path_size(&save00.join(entry)))
        .sum()
}

fn path_size(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => dir_size(path),
        Ok(meta) => meta.len(),
        Err(_) => 0,
    }
}

pub fn format_size(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{mb:.1} MB")
    }
}

/// Fails if `needed` more bytes don't comfortably fit on the disk that contains `dir`.
pub fn ensure_disk_space(dir: &Path, needed: u64) -> io::Result<()> {
    match fs4::available_space(dir) {
        Ok(available) => check_disk_space(available, needed),
        Err(err) => {
            // Copying fails safely, so there is no need to give up here.
            warn!("Could not get free space of {}: {err}", dir.display());
            Ok(())
        }
    }
}

fn check_disk_space(available: u64, needed: u64) -> io::Result<()> {
    let needed_with_reserve = needed.saturating_add(DISK_SPACE_RESERVE);
    if needed == 0 || available >= needed_with_reserve {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::StorageFull,
        format!(
            "not enough free disk space ({} needed, {} free)",
            format_size(needed_with_reserve),
            format_size(available)
        ),
    ))
}

pub fn copy_dir(src: &Path, dst: &Path) -> io::Result<()> {
    copy_entries(src, dst, |_| true)
}

/// Copies the top-level entries of `src` accepted by `filter` into `dst`.
///
/// Worlds can consist of tens of thousands of small files, so files are copied in parallel.
pub fn copy_entries(src: &Path, dst: &Path, filter: impl Fn(&OsStr) -> bool) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    let mut files = Vec::new();
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if filter(&name) {
            collect_files(&entry.path(), &dst.join(name), &mut files)?;
        }
    }
    files
        .par_iter()
        .try_for_each(|(from, to)| copy_file(from, to))
}

fn copy_path(src: &Path, dst: &Path) -> io::Result<()> {
    if src.is_dir() {
        copy_dir(src, dst)
    } else {
        copy_file(src, dst)
    }
}

fn collect_files(src: &Path, dst: &Path, files: &mut Vec<(PathBuf, PathBuf)>) -> io::Result<()> {
    if !src.is_dir() {
        files.push((src.to_path_buf(), dst.to_path_buf()));
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        collect_files(&entry.path(), &dst.join(entry.file_name()), files)?;
    }
    Ok(())
}

fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    fs::copy(src, dst)?;
    // Windows already keeps modification times. Do the same elsewhere, so that a restored world
    // looks unchanged to Steam Cloud and "last played" stays meaningful.
    #[cfg(not(target_os = "windows"))]
    if let Ok(modified) = fs::metadata(src).and_then(|meta| meta.modified())
        && let Ok(file) = fs::File::options().write(true).open(dst)
    {
        let _ = file.set_modified(modified);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_copies_that_would_fill_the_disk() {
        assert!(check_disk_space(DISK_SPACE_RESERVE + 10, 10).is_ok());
        // Nothing to copy is always fine.
        assert!(check_disk_space(0, 0).is_ok());
        let err = check_disk_space(DISK_SPACE_RESERVE + 9, 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert!(check_disk_space(u64::MAX - 1, u64::MAX).is_err());

        let dir = std::env::temp_dir();
        assert!(ensure_disk_space(&dir, 1).is_ok());
        assert!(ensure_disk_space(&dir, u64::MAX / 2).is_err());
    }

    #[test]
    fn sizes_only_count_what_gets_copied() {
        let root = std::env::temp_dir().join(format!("ew_sizes_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, len) in [
            ("save00/player.xml", 1),
            ("save00/world/a/b", 10),
            ("save03/player.xml", 100),
            ("save00/persistent/flags/x", 1000),
            ("save00/mod_config.xml", 10_000),
            ("save_shared/x", 100_000),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![0; len]).unwrap();
        }
        assert_eq!(worlds_size(&root), 111);
        assert_eq!(progress_size(&root), 11_000);
        assert_eq!(worlds_size(&root.join("missing")), 0);
        let _ = fs::remove_dir_all(&root);
    }
}
