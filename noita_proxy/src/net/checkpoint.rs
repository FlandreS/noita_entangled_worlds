//! Periodic checkpoints of the running session, for rolling back after something went wrong.
//!
//! Every proxy takes them on its own when UTC time crosses a multiple of
//! [`CHECKPOINT_INTERVAL_SECS`], so they line up between players without any communication.
//!
//! The network thread only makes a cheap copy of the state, as it has to keep up with the game.
//! Everything else happens on a background thread.

use std::{
    fs,
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustc_hash::{FxHashMap, FxHashSet};
use tracing::{error, info, warn};

use super::{
    RunInfo,
    des::EntityStorage,
    world::world_model::{ChunkCoord, ChunkData},
};
use crate::bookkeeping::{
    checkpoints::{CHECKPOINT_INTERVAL_SECS, CheckpointMeta, CheckpointStore},
    save_state::{SaveState, encode_entry, file_name, read_entry},
};

/// Everything a host stores about the shared world.
pub(crate) struct WorldSnapshot {
    pub run_info: RunInfo,
    pub chunks: FxHashMap<ChunkCoord, ChunkData>,
    pub entities: EntityStorage,
    pub flags: FxHashSet<String>,
}

impl WorldSnapshot {
    fn write(&self, dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(
            dir.join(file_name::<RunInfo>()),
            encode_entry(&self.run_info),
        )?;
        fs::write(
            dir.join(file_name::<FxHashMap<ChunkCoord, ChunkData>>()),
            encode_entry(&self.chunks),
        )?;
        fs::write(
            dir.join(file_name::<EntityStorage>()),
            encode_entry(&self.entities),
        )?;
        fs::write(
            dir.join(file_name::<FxHashSet<String>>()),
            encode_entry(&self.flags),
        )
    }
}

/// Names of the shared world files in `proxy_dir` that exist, but can't be loaded.
pub(crate) fn damaged_world_files(proxy_dir: &Path) -> Vec<String> {
    fn check<D: crate::bookkeeping::save_state::SaveStateEntry>(dir: &Path) -> Option<String> {
        let name = file_name::<D>();
        read_entry::<D>(&dir.join(&name)).err().map(|err| {
            warn!("{name} in {} is damaged: {err}", dir.display());
            name
        })
    }
    [
        check::<RunInfo>(proxy_dir),
        check::<FxHashMap<ChunkCoord, ChunkData>>(proxy_dir),
        check::<EntityStorage>(proxy_dir),
        check::<FxHashSet<String>>(proxy_dir),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Decides when checkpoints are due.
struct Schedule {
    last_period: u64,
}

impl Schedule {
    fn new(now_secs: u64) -> Self {
        Self {
            last_period: now_secs / CHECKPOINT_INTERVAL_SECS,
        }
    }

    /// Returns the (rounded) time of the checkpoint that has to be taken now, if any.
    fn due(&mut self, now_secs: u64) -> Option<u64> {
        let period = now_secs / CHECKPOINT_INTERVAL_SECS;
        // Clock corrections may repeat the end of the previous period; only larger jumps back
        // restart the schedule.
        let is_new = period > self.last_period;
        if is_new || period + 1 < self.last_period {
            self.last_period = period;
        }
        is_new.then_some(period * CHECKPOINT_INTERVAL_SECS)
    }
}

pub(crate) struct Checkpointer {
    dir: Option<PathBuf>,
    schedule: Schedule,
    worker: Option<JoinHandle<()>>,
}

impl Checkpointer {
    pub(crate) fn new(dir: Option<PathBuf>, now_secs: u64) -> Self {
        Self {
            dir,
            schedule: Schedule::new(now_secs),
            worker: None,
        }
    }

    /// Takes a checkpoint if one is due. `world` is only called in that case, and should return
    /// the shared world if we're the host.
    pub(crate) fn update(
        &mut self,
        now_secs: u64,
        save_state: &SaveState,
        world: impl FnOnce() -> Option<WorldSnapshot>,
    ) {
        let Some(id) = self.schedule.due(now_secs) else {
            return;
        };
        let Some(dir) = self.dir.clone() else {
            return;
        };
        if !save_state.is_game_started() {
            return;
        }
        if self.worker.as_ref().is_some_and(|w| !w.is_finished()) {
            warn!("Skipping a checkpoint, the previous one is still being written");
            return;
        }
        self.join();

        let start = Instant::now();
        let world = world();
        let copy_time = start.elapsed();
        let save_state = save_state.clone();
        let worker = thread::Builder::new()
            .name("checkpoint".to_string())
            .spawn(move || write_checkpoint(&dir, id, &save_state, world, copy_time));
        match worker {
            Ok(worker) => self.worker = Some(worker),
            Err(err) => error!("Failed to start the checkpoint thread: {err}"),
        }
    }

    fn join(&mut self) {
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            error!("The checkpoint thread panicked");
        }
    }
}

impl Drop for Checkpointer {
    fn drop(&mut self) {
        self.join();
    }
}

fn write_checkpoint(
    dir: &Path,
    id: u64,
    save_state: &SaveState,
    world: Option<WorldSnapshot>,
    copy_time: Duration,
) {
    let start = Instant::now();
    let meta = CheckpointMeta {
        seed: world.as_ref().map(|w| w.run_info.seed),
    };
    let mut store = CheckpointStore::new(dir.to_path_buf());
    let result = store.create(id, meta, |target| {
        let has_character = save_state.copy_player_backup(target)?;
        if let Some(world) = &world {
            world.write(&target.join("proxy"))?;
        }
        Ok(has_character || world.is_some())
    });
    match result {
        Ok(true) => info!(
            "Checkpoint {id} written in {:?}, network thread was blocked for {copy_time:?}",
            start.elapsed()
        ),
        Ok(false) => info!("Nothing to put into a checkpoint yet"),
        Err(err) => error!("Failed to write checkpoint {id}: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bookkeeping::save_state::SaveStateEntry;

    fn snapshot(seed: u64) -> WorldSnapshot {
        WorldSnapshot {
            run_info: RunInfo { seed },
            chunks: [(ChunkCoord(1, -2), ChunkData::make_random())]
                .into_iter()
                .collect(),
            entities: Default::default(),
            flags: ["a".to_string()].into_iter().collect(),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ew_ckpt_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn schedules_line_up_between_players() {
        // The second player joins later, and polls at different moments.
        let run = |joined: u64| -> Vec<(u64, u64)> {
            let mut schedule = Schedule::new(joined);
            (joined..1_000_008_000)
                .step_by(2)
                .filter_map(|now| Some((schedule.due(now)?, now)))
                .collect()
        };
        let (a, b) = (run(1_000_000_000), run(1_000_000_555));
        assert_eq!((a.len(), b.len()), (13, 12));
        assert!(a[1..].iter().zip(&b).all(|(a, b)| a.0 == b.0));
        for (id, taken_at) in a.iter().chain(&b) {
            assert_eq!(id % 600, 0);
            assert!(taken_at - id <= 1, "{id} {taken_at}");
        }
    }

    #[test]
    fn schedule_survives_clock_changes() {
        let mut s = Schedule::new(6000);
        assert_eq!(s.due(6600), Some(6600));
        assert_eq!(s.due(6599), None); // Small correction...
        assert_eq!(s.due(6601), None); // ...must not repeat the checkpoint.
        assert_eq!(s.due(1200), None); // Large correction...
        assert_eq!(s.due(1800), Some(1800)); // ...continues from there.
        assert_eq!(s.due(60_000), Some(60_000)); // Suspend only results in one.
        assert_eq!(s.due(60_001), None);
    }

    #[test]
    fn checkpoints_can_be_loaded_again() {
        let root = temp_dir("roundtrip");
        let state = SaveState::new(root.join("slot/proxy"));
        let dir = root.join("checkpoints");
        let mut c = Checkpointer::new(Some(dir.clone()), 600);

        // Nothing is running yet.
        c.update(1200, &state, || panic!("not needed"));
        state.mark_game_started();
        state.save_player_backup(b"character");
        c.update(1201, &state, || panic!("not due"));
        c.update(1800, &state, || Some(snapshot(5)));
        drop(c);

        let store = CheckpointStore::new(dir);
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.list()[0].id, 1800);
        assert_eq!(store.list()[0].meta.seed, Some(5));
        let data = store.dir(1800);
        assert_eq!(
            fs::read(data.join("player_backup.dat")).unwrap(),
            b"character"
        );
        let proxy = data.join("proxy");
        assert!(damaged_world_files(&proxy).is_empty());
        let loaded = SaveState::new(&proxy);
        let chunks: FxHashMap<ChunkCoord, ChunkData> = loaded.load().unwrap();
        assert_eq!(
            chunks[&ChunkCoord(1, -2)].runs,
            ChunkData::make_random().runs
        );
        assert_eq!(loaded.load::<RunInfo>().unwrap().seed, 5);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn damaged_files_are_detected_and_never_overwritten() {
        let root = temp_dir("damaged");
        let proxy = root.join("proxy");
        snapshot(1).write(&proxy).unwrap();
        assert!(damaged_world_files(&proxy).is_empty());
        let chunks_name = file_name::<FxHashMap<ChunkCoord, ChunkData>>();
        let path = proxy.join(&chunks_name);
        let truncated = {
            let data = fs::read(&path).unwrap();
            data[..data.len() / 2].to_vec()
        };
        fs::write(&path, &truncated).unwrap();
        assert_eq!(damaged_world_files(&proxy), [chunks_name]);

        let state = SaveState::new(&proxy);
        state.mark_game_started();
        assert!(state.load::<FxHashMap<ChunkCoord, ChunkData>>().is_none());
        state.save(&snapshot(1).chunks);
        assert!(damaged_world_files(&proxy).is_empty());
        let kept = fs::read_dir(&proxy)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().contains(".damaged"))
            .expect("damaged file is kept");
        assert_eq!(fs::read(kept.path()).unwrap(), truncated);

        // Empty files are what a power loss tends to leave behind.
        fs::write(proxy.join(format!("{}.bit", RunInfo::FILENAME)), b"").unwrap();
        assert_eq!(damaged_world_files(&proxy).len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// `EW_BENCH_PROXY_DIR=<copy of a slot's proxy dir> cargo test bench_checkpoint -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a real save"]
    fn bench_checkpoint() {
        let dir = PathBuf::from(std::env::var("EW_BENCH_PROXY_DIR").unwrap());
        let start = Instant::now();
        assert!(damaged_world_files(&dir).is_empty());
        println!("validate: {:?}", start.elapsed());
        let load = |name: String| dir.join(name);
        let world = WorldSnapshot {
            run_info: RunInfo { seed: 1 },
            chunks: read_entry(&load(file_name::<FxHashMap<ChunkCoord, ChunkData>>()))
                .unwrap()
                .unwrap(),
            entities: read_entry(&load(file_name::<EntityStorage>()))
                .unwrap()
                .unwrap(),
            flags: read_entry(&load(file_name::<FxHashSet<String>>()))
                .unwrap()
                .unwrap(),
        };
        println!(
            "chunks: {}, flags: {}",
            world.chunks.len(),
            world.flags.len()
        );
        for _ in 0..3 {
            let start = Instant::now();
            let chunks = world.chunks.clone();
            let t_chunks = start.elapsed();
            let entities = world.entities.clone();
            let t_entities = start.elapsed() - t_chunks;
            let flags = world.flags.clone();
            let t_flags = start.elapsed() - t_chunks - t_entities;
            println!("copy: chunks {t_chunks:?}, entities {t_entities:?}, flags {t_flags:?}");
            let copy = WorldSnapshot {
                run_info: RunInfo { seed: 1 },
                chunks,
                entities,
                flags,
            };
            let out = temp_dir("bench");
            let start = Instant::now();
            copy.write(&out).unwrap();
            println!("encode and write: {:?}", start.elapsed());
            let _ = fs::remove_dir_all(&out);
        }
    }
}
