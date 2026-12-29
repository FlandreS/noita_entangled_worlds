//! UI for swapping and backing up saves. The slot selector itself is in the parent module.

use std::{io, path::Path, sync::atomic::Ordering};

use eframe::egui::{self, Button, Color32, Context, DragValue, ScrollArea, Ui, Window};
use tracing::{error, warn};

use super::{App, AppSavedState, AppState};
use crate::{
    NetManStopOnDrop,
    bookkeeping::{
        checkpoints::Checkpoint,
        local_saves::{NativeRun, format_size},
        noita_launcher::is_noita_running_on_system,
        save_backups::{Backup, BackupSource},
        save_slots::{
            MAX_AUTO_BACKUPS, MIN_AUTO_BACKUPS, ResumeWith, SaveSlotManager, SlotSession,
            format_relative_age,
        },
    },
    net::checkpoint::damaged_world_files,
    paths::Paths,
};

const WARNING: Color32 = Color32::from_rgb(235, 175, 70);
const NOITA_RUNNING: &str = "Close Noita first.";

#[derive(Default)]
pub(super) struct BackupsUi {
    open: bool,
    name: String,
    with_progress: bool,
    confirm: Option<(String, BackupAction)>,
    confirm_checkpoint: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackupAction {
    Restore,
    RestoreAsNew,
    Delete,
}

#[derive(Clone, Copy)]
pub(super) enum HostVia {
    Ip,
    Steam,
}

/// Shown instead of hosting when the shared world of the active slot can't be loaded.
pub(super) struct DamagedSave {
    host_via: HostVia,
    files: Vec<String>,
    checkpoint: Option<Checkpoint>,
    backup: Option<Backup>,
}

/// All players see the same time for the same checkpoint, wherever they are.
fn checkpoint_time(checkpoint: &Checkpoint) -> String {
    let minutes = checkpoint.id / 60;
    format!(
        "{:02}:{:02} UTC ({})",
        minutes / 60 % 24,
        minutes % 60,
        format_relative_age(checkpoint.id, now_secs())
    )
}

pub(super) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn describe_run(run: &NativeRun) -> String {
    match run.played_secs {
        Some(secs) => format!(
            "{} (played {})",
            run.save,
            format_relative_age(secs, now_secs())
        ),
        None => run.save.to_string(),
    }
}

pub(super) fn describe_session(session: &SlotSession) -> String {
    let mut parts = Vec::new();
    match &session.host {
        Some(host) => parts.push(format!("hosted by {host}")),
        None => parts.push("hosted by you".to_string()),
    }
    let others: Vec<_> = session
        .players
        .iter()
        .filter(|p| Some(*p) != session.host.as_ref())
        .map(String::as_str)
        .collect();
    if !others.is_empty() {
        parts.push(format!("with {}", others.join(", ")));
    }
    parts.join(", ")
}

/// Asks who a world left over from an unprotected session belongs to. Returns `true` while the
/// game must not be launched because the question is still open. The answer is for
/// [`App::claim_world`].
pub(super) fn show_unclaimed_runs_prompt(
    ui: &mut Ui,
    save_slots: &SaveSlotManager,
    settings: &AppSavedState,
    paths: &Paths,
    answer: &mut Option<Option<&'static str>>,
) -> bool {
    let Some(noita_save) = paths.noita_save.as_deref() else {
        return false;
    };
    if !settings.protect_singleplayer_save {
        return false;
    }
    let runs = save_slots.unclaimed_live_runs(noita_save);
    if runs.is_empty() {
        return false;
    }
    let slot = save_slots.active_slot().name.clone();
    ui.group(|ui| {
        ui.colored_label(WARNING, "Which of these worlds belongs to this save slot?");
        ui.label(format!(
            "'{slot}' was played without save protection, so its Noita world is still in the \
             same folder as your single-player worlds. The others will be kept as single-player."
        ));
        ui.horizontal_wrapped(|ui| {
            for run in &runs {
                if ui.button(describe_run(run)).clicked() {
                    *answer = Some(Some(run.save));
                }
            }
            if ui.button("None, all are single-player").clicked() {
                *answer = Some(None);
            }
        });
    });
    true
}

/// Warns if the selected slot was last played in someone else's lobby. Returns `false` if the game
/// shouldn't be started without the user having had a chance to see that.
pub(super) fn show_slot_host_check(
    ui: &mut Ui,
    save_slots: &SaveSlotManager,
    netman: &NetManStopOnDrop,
) -> bool {
    let slot = save_slots.active_slot();
    let Some(last) = &slot.last_session else {
        return true;
    };
    ui.small(format!("Last played: {}", describe_session(last)));
    let host = if netman.peer.is_host() {
        None
    } else {
        let nicknames = netman.nicknames.lock().unwrap();
        match nicknames.get(&netman.peer.host_id()) {
            Some(name) => Some(name.clone()),
            None => return false,
        }
    };
    if last.host == host {
        return true;
    }
    let now = match &host {
        Some(name) => format!("{name} is hosting"),
        None => "you are hosting".to_string(),
    };
    ui.colored_label(
        WARNING,
        format!("'{}' is from a different lobby, now {now}.", slot.name),
    );
    let matching = save_slots
        .slots()
        .iter()
        .find(|s| s.id != slot.id && s.last_session.as_ref().is_some_and(|l| l.host == host));
    match matching {
        Some(other) => ui.small(format!(
            "Return to the main menu and select '{}' to continue with this host.",
            other.name
        )),
        None => {
            ui.small("If this is a new group, return to the main menu and create a slot for it.")
        }
    };
    false
}

impl App {
    /// Puts the active slot's worlds in place for launching Noita. Once that's done,
    /// `ready_to_launch` gets set.
    pub(super) fn prepare_saves_for_launch(&mut self) {
        let is_vaulted = self.save_slots.is_singleplayer_vaulted();
        // If a slot is still mounted, the swap has to be carried through even when protection was
        // turned off since. Otherwise this session would end up in the wrong slot.
        let without_swap = if self.is_extra_instance {
            Some("Another proxy is open: local Noita saves are not swapped by this one.")
        } else if !self.app_saved_state.protect_singleplayer_save && !is_vaulted {
            Some("Playing without save protection: local Noita saves were not backed up.")
        } else {
            None
        };
        if let Some(status) = without_swap {
            self.save_slot_status = Some(status.to_string());
            self.ready_to_launch = true;
            self.egui_ctx.request_repaint();
            return;
        }
        let Some(noita_save) = self.paths.noita_save.clone() else {
            warn!("Noita save path unknown; cannot protect single-player saves");
            self.save_slot_status = Some(
                "Noita's save folder was not found, so your single-player saves can't be backed \
                 up. Choose it in the Save Slots panel, or turn protection off."
                    .to_string(),
            );
            return;
        };
        if self.save_slots.needs_swap_for_launch() && is_noita_running_on_system() {
            self.save_slot_status =
                Some("Noita is already running. Close it, so that saves can be swapped.".into());
            return;
        }
        self.start_save_job(
            "Loading the save slot...",
            move |slots| slots.activate_slot_for_launch(&noita_save),
            |app, result| {
                app.ready_to_launch = result.is_ok();
                app.save_slot_status = Some(match result {
                    Ok(()) => format!(
                        "Mounted slot '{}' (single-player saves backed up)",
                        app.save_slots.active_slot().name
                    ),
                    Err(err) => {
                        error!("Failed to prepare save slot for launch: {err}");
                        format!("Failed to swap saves: {err}")
                    }
                });
            },
        );
    }

    /// Moves a world from Noita's save folder to the active slot, or records that none of them
    /// belong to it.
    pub(super) fn claim_world(&mut self, save: Option<&'static str>) {
        let Some(noita_save) = self.paths.noita_save.clone() else {
            return;
        };
        if is_noita_running_on_system() {
            self.save_slot_status = Some(NOITA_RUNNING.to_string());
            return;
        }
        self.start_save_job(
            "Moving the world to the save slot...",
            move |slots| slots.claim_live_run(&noita_save, save),
            |app, result| {
                app.save_slot_status = result
                    .err()
                    .map(|err| format!("Failed to assign the world: {err}"));
            },
        );
    }

    /// Remembers who is in this lobby once Noita is connected.
    pub(super) fn record_slot_session(&mut self) {
        let AppState::ConnectedLobby { netman, .. } = &self.state else {
            return;
        };
        if !netman.local_connected.load(Ordering::Relaxed) {
            return;
        }
        let nicknames = netman.nicknames.lock().unwrap().clone();
        let my_id = netman.peer.my_id();
        let host = if netman.peer.is_host() {
            None
        } else if let Some(name) = nicknames.get(&netman.peer.host_id()) {
            Some(name.clone())
        } else {
            return;
        };
        // Accumulates, so that people leaving before us are still remembered.
        for peer in netman.peer.iter_peer_ids() {
            if peer != my_id
                && let Some(name) = nicknames.get(&peer)
                && !self.session_players.contains(name)
            {
                self.session_players.push(name.clone());
                self.session_players.sort();
            }
        }
        self.save_slots.record_session(SlotSession {
            host,
            players: self.session_players.clone(),
        });
    }

    pub(super) fn show_local_saves_section(&mut self, ui: &mut Ui) {
        let Some(noita_save) = self.paths.noita_save.clone() else {
            ui.colored_label(
                WARNING,
                "Noita's save folder was not found, so single-player saves can't be backed up.",
            );
            if ui.button("Choose Noita save folder...").clicked()
                && let Some(dir) = rfd::FileDialog::new()
                    .set_title("Select the Nolla_Games_Noita folder")
                    .pick_folder()
            {
                // People may well pick the save00 folder itself.
                let root = if dir.join("save00").is_dir() {
                    Some(dir)
                } else if dir.file_name().is_some_and(|n| n == "save00") {
                    dir.parent().map(Path::to_path_buf)
                } else {
                    None
                };
                self.save_slot_status = match &root {
                    Some(_) => None,
                    None => Some("That folder doesn't contain a save00 folder.".to_string()),
                };
                self.paths.noita_save = root;
            }
            return;
        };

        if self.is_extra_instance {
            ui.colored_label(
                WARNING,
                "Another proxy is open and responsible for the saves, so this one doesn't swap or \
                 back up any.",
            );
        } else if !self.app_saved_state.protect_singleplayer_save {
            ui.colored_label(
                WARNING,
                "Protection is off: slots only store multiplayer data, and your single-player \
                 worlds can be overwritten.",
            );
        }

        let runs = self.save_slots.singleplayer_runs(&noita_save);
        if runs.is_empty() {
            ui.small("Single-player: no saved worlds");
        } else {
            let runs: Vec<_> = runs.iter().map(describe_run).collect();
            ui.small(format!("Single-player: {}", runs.join(", ")));
        }
        if let Some(checkpoint) = &self.unsaved_checkpoint {
            ui.colored_label(
                WARNING,
                format!(
                    "The last session ended unexpectedly, and the shared world was not saved. \
                     Open the backups to restore the checkpoint from {}.",
                    checkpoint_time(checkpoint)
                ),
            );
        }
        let count = self.save_slots.backups().len();
        if ui.button(format!("Backups ({count})...")).clicked() {
            self.backups_ui.open = !self.backups_ui.open;
        }
    }

    pub(super) fn show_backups_window(&mut self, ctx: &Context) {
        if !self.backups_ui.open {
            return;
        }
        let mut open = true;
        Window::new("Save Backups")
            .open(&mut open)
            .default_width(560.0)
            .show(ctx, |ui| self.backups_window_contents(ui));
        self.backups_ui.open = open;
    }

    fn backups_window_contents(&mut self, ui: &mut Ui) {
        let slot_name = self.save_slots.active_slot().name.clone();
        ui.horizontal(|ui| {
            ui.label("Name:");
            ui.text_edit_singleline(&mut self.backups_ui.name);
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.paths.noita_save.is_some(),
                    Button::new("Back up single-player"),
                )
                .on_hover_text("All of your own worlds, plus unlocks, stats and the mod list.")
                .clicked()
            {
                self.backup_now(true);
            }
            if ui
                .button(format!("Back up slot '{slot_name}'"))
                .on_hover_text("The multiplayer data and your Noita world of the selected slot.")
                .clicked()
            {
                self.backup_now(false);
            }
        });
        ui.horizontal(|ui| {
            let mut keep = self.save_slots.auto_backups_to_keep();
            ui.label("Automatic backups to keep for each slot and for single-player:");
            if ui
                .add(DragValue::new(&mut keep).range(MIN_AUTO_BACKUPS..=MAX_AUTO_BACKUPS))
                .on_hover_text(
                    "Made whenever saves are swapped, reset, deleted or replaced. \
                     Named backups are kept until you delete them.",
                )
                .changed()
            {
                self.save_slots.set_auto_backups_to_keep(keep);
            }
        });
        ui.checkbox(
            &mut self.backups_ui.with_progress,
            "Restoring single-player also rolls back unlocks, stats and the mod list",
        );
        if let Some(status) = &self.save_slot_status {
            ui.label(status);
        }
        ui.separator();
        self.show_checkpoints(ui, &slot_name);
        ui.separator();

        let backups = self.save_slots.backups().to_vec();
        if backups.is_empty() {
            ui.label("No backups yet.");
        }
        let mut confirmed = None;
        ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for backup in &backups {
                if let Some(action) = self.show_backup(ui, backup) {
                    confirmed = Some((backup.clone(), action));
                }
            }
        });
        if let Some((backup, action)) = confirmed {
            self.run_backup_action(&backup, action);
        }

        ui.separator();
        let total: u64 = backups.iter().map(|b| b.meta.size_bytes).sum();
        ui.small(format!(
            "{} used in {}",
            format_size(total),
            self.save_slots.backups_dir().display()
        ));
    }

    fn show_checkpoints(&mut self, ui: &mut Ui, slot_name: &str) {
        ui.strong(format!("Checkpoints of slot '{slot_name}'"));
        if self.checkpoints.is_empty() {
            ui.small("None yet. They're made every 10 minutes while playing.");
            return;
        }
        ui.small(
            "Made every 10 minutes while playing, for the last hour of play. To go back, everyone \
             should leave the lobby, close Noita, and restore the one with the same time.",
        );
        let mut confirmed = None;
        egui::Grid::new("checkpoints").striped(true).show(ui, |ui| {
            for checkpoint in &self.checkpoints {
                ui.label(checkpoint_time(checkpoint));
                ui.label(match checkpoint.meta.seed {
                    Some(_) => "shared world and your character",
                    None => "your character",
                });
                if self.backups_ui.confirm_checkpoint == Some(checkpoint.id) {
                    let button = Button::new("Confirm rollback").fill(Color32::DARK_RED);
                    if ui.add(button).clicked() {
                        confirmed = Some(checkpoint.id);
                    }
                } else if ui.button("Roll back").clicked() {
                    self.backups_ui.confirm_checkpoint = Some(checkpoint.id);
                }
                ui.end_row();
            }
        });
        if let Some(id) = confirmed {
            self.backups_ui.confirm_checkpoint = None;
            self.restore_checkpoint(id);
        }
    }

    fn restore_checkpoint(&mut self, id: u64) {
        if self.is_system_noita_running(true) {
            self.save_slot_status = Some(NOITA_RUNNING.to_string());
            return;
        }
        let slot_id = self.save_slots.active_slot_id().to_string();
        self.start_save_job(
            "Rolling back...",
            move |slots| {
                let dir = slots.checkpoint_dir(&slot_id, id);
                if !damaged_world_files(&dir.join("proxy")).is_empty() {
                    return Err(io::Error::other("This checkpoint is damaged, try another"));
                }
                slots.restore_checkpoint(&slot_id, id)
            },
            move |app, result| {
                if result.is_ok() {
                    app.leave_damaged_save();
                }
                app.save_slot_status = Some(match result {
                    // Without protection, Noita's folder still contains the world from after the
                    // checkpoint.
                    Ok(ResumeWith::Continue) if app.app_saved_state.protect_singleplayer_save => {
                        "Rolled back. Start Noita from the lobby, and choose Continue.".to_string()
                    }
                    Ok(_) => "Rolled back. Start Noita from the lobby, and choose New Game (not \
                              Continue): your progress is restored once you're in the world."
                        .to_string(),
                    Err(err) => {
                        error!("Failed to restore checkpoint {id}: {err}");
                        format!("Rolling back failed: {err}")
                    }
                });
                app.reload_active_save_state();
            },
        );
    }

    /// Goes back to the main menu once a damaged save was replaced.
    fn leave_damaged_save(&mut self) {
        if matches!(self.state, AppState::DamagedSave(_)) {
            self.state = AppState::Connect;
        }
    }

    /// Checks the shared world before hosting. Hosting with an unreadable one would silently start
    /// over with an empty world.
    pub(super) fn show_damaged_save_instead(&mut self, host_via: HostVia) -> bool {
        let files = damaged_world_files(&self.active_save_state_path());
        if files.is_empty() {
            return false;
        }
        error!("Not hosting, damaged world files: {files:?}");
        let (mut checkpoint, mut backup) = (None, None);
        if self.custom_save_state_override.is_none() {
            let slot_id = self.save_slots.active_slot_id();
            let is_intact = |proxy: &Path| {
                proxy.join("run_info_v2.bit").exists() && damaged_world_files(proxy).is_empty()
            };
            checkpoint = self.save_slots.checkpoints(slot_id).into_iter().find(|c| {
                c.meta.seed.is_some()
                    && is_intact(&self.save_slots.checkpoint_dir(slot_id, c.id).join("proxy"))
            });
            backup = self
                .save_slots
                .backups()
                .iter()
                .find(|b| {
                    matches!(&b.meta.source, BackupSource::Slot { id, .. } if id == slot_id)
                        && is_intact(&self.save_slots.backup_data_dir(&b.id).join("proxy"))
                })
                .cloned();
        }
        self.save_slot_status = None;
        self.state = AppState::DamagedSave(DamagedSave {
            host_via,
            files,
            checkpoint,
            backup,
        });
        true
    }

    pub(super) fn show_damaged_save(&mut self, ctx: &Context) {
        enum Choice {
            Checkpoint(u64),
            Backup(String),
            StartAnyway,
            Back,
        }
        let AppState::DamagedSave(damaged) = &self.state else {
            return;
        };
        let mut choice = None;
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("The saved world is damaged");
            ui.label(format!(
                "The shared world of save slot '{}' can't be loaded ({}). Nothing was changed or \
                 deleted.",
                self.save_slots.active_slot().name,
                damaged.files.join(", ")
            ));
            ui.add_space(10.0);
            if let Some(checkpoint) = &damaged.checkpoint {
                let label = format!("Restore checkpoint from {}", checkpoint_time(checkpoint));
                if ui.button(label).clicked() {
                    choice = Some(Choice::Checkpoint(checkpoint.id));
                }
                ui.small("Everyone else should restore the checkpoint with the same time.");
            }
            if let Some(backup) = &damaged.backup {
                let label = format!(
                    "Restore backup '{}' from {}",
                    backup.meta.name,
                    format_relative_age(backup.meta.created_secs, now_secs())
                );
                if ui.button(label).clicked() {
                    choice = Some(Choice::Backup(backup.id.clone()));
                }
            }
            if damaged.checkpoint.is_none() && damaged.backup.is_none() {
                ui.label("There is no intact checkpoint or backup of this slot.");
            }
            ui.add_space(10.0);
            if ui.button("Host without the damaged files").clicked() {
                choice = Some(Choice::StartAnyway);
            }
            ui.small(
                "The world starts over where data is missing. A copy of the damaged files is kept.",
            );
            ui.add_space(10.0);
            if ui.button("Back").clicked() {
                choice = Some(Choice::Back);
            }
            if let Some(status) = &self.save_slot_status {
                ui.add_space(10.0);
                ui.colored_label(WARNING, status);
            }
        });

        let host_via = damaged.host_via;
        match choice {
            None => {}
            Some(Choice::Back) => self.state = AppState::Connect,
            Some(Choice::Checkpoint(id)) => self.restore_checkpoint(id),
            Some(Choice::Backup(id)) => {
                if let Some(backup) = damaged.backup.clone().filter(|b| b.id == id) {
                    self.run_backup_action(&backup, BackupAction::Restore);
                }
            }
            Some(Choice::StartAnyway) => {
                // With a custom save location, the files are set aside when saving instead.
                if self.custom_save_state_override.is_some() {
                    self.host_despite_damage(host_via);
                    return;
                }
                let slot_id = self.save_slots.active_slot_id().to_string();
                let files = damaged.files.clone();
                self.start_save_job(
                    "Keeping a copy of the damaged files...",
                    move |slots| slots.discard_damaged_files(&slot_id, &files),
                    move |app, result| match result {
                        Ok(()) => {
                            app.reload_active_save_state();
                            app.host_despite_damage(host_via);
                        }
                        Err(err) => {
                            app.save_slot_status =
                                Some(format!("Failed to keep a copy of the damaged files: {err}"));
                        }
                    },
                );
            }
        }
    }

    fn host_despite_damage(&mut self, host_via: HostVia) {
        self.state = AppState::Connect;
        match host_via {
            HostVia::Ip => self.start_server_unchecked(),
            HostVia::Steam => self.start_steam_host_unchecked(),
        }
    }

    /// Returns an action once the user confirmed it.
    fn show_backup(&mut self, ui: &mut Ui, backup: &Backup) -> Option<BackupAction> {
        let meta = &backup.meta;
        let (source, actions): (_, &[_]) = match &meta.source {
            BackupSource::SinglePlayer => (
                "Single-player".to_string(),
                &[
                    (BackupAction::Restore, "Restore"),
                    (BackupAction::Delete, "Delete"),
                ],
            ),
            BackupSource::Slot { name, .. } => (
                format!("Slot '{name}'"),
                &[
                    (BackupAction::Restore, "Restore"),
                    (BackupAction::RestoreAsNew, "Restore as new slot"),
                    (BackupAction::Delete, "Delete"),
                ],
            ),
        };
        let mut confirmed = None;
        ui.group(|ui| {
            ui.set_min_width(ui.available_width());
            let kind = if meta.automatic { " (automatic)" } else { "" };
            let name = match meta.name.as_str() {
                "" => String::new(),
                name => format!(": {name}"),
            };
            ui.strong(format!("{source}{name}{kind}"));
            ui.small(format!(
                "{}  |  {}",
                format_relative_age(meta.created_secs, now_secs()),
                format_size(meta.size_bytes)
            ));
            ui.horizontal(|ui| {
                for (action, label) in actions {
                    let key = (backup.id.clone(), *action);
                    if self.backups_ui.confirm.as_ref() == Some(&key) {
                        let button =
                            Button::new(format!("Confirm {label}")).fill(Color32::DARK_RED);
                        if ui.add(button).clicked() {
                            self.backups_ui.confirm = None;
                            confirmed = Some(*action);
                        }
                    } else if ui.button(*label).clicked() {
                        self.backups_ui.confirm = Some(key);
                    }
                }
            });
        });
        confirmed
    }

    fn backup_now(&mut self, single_player: bool) {
        if self.is_system_noita_running(true) {
            self.save_slot_status = Some(NOITA_RUNNING.to_string());
            return;
        }
        let name = std::mem::take(&mut self.backups_ui.name);
        let noita_save = self.paths.noita_save.clone();
        self.start_save_job(
            "Creating a backup...",
            move |slots| {
                let result = match (single_player, noita_save.as_deref()) {
                    (true, Some(root)) => slots.backup_singleplayer(root, &name),
                    (true, None) => Err(io::Error::other("Noita's save folder was not found")),
                    (false, root) => {
                        let slot_id = slots.active_slot_id().to_string();
                        slots.backup_slot(root, &slot_id, &name)
                    }
                };
                (result, name)
            },
            |app, (result, name)| {
                app.save_slot_status = Some(match result {
                    Ok(()) => "Backup created.".to_string(),
                    Err(err) => {
                        error!("Backup failed: {err}");
                        app.backups_ui.name = name;
                        format!("Backup failed: {err}")
                    }
                });
            },
        );
    }

    fn run_backup_action(&mut self, backup: &Backup, action: BackupAction) {
        let is_sp = backup.meta.source == BackupSource::SinglePlayer;
        if action != BackupAction::Delete && self.is_system_noita_running(true) {
            self.save_slot_status = Some(NOITA_RUNNING.to_string());
            return;
        }
        let id = backup.id.clone();
        let with_progress = self.backups_ui.with_progress;
        let noita_save = self.paths.noita_save.clone();
        let label = match action {
            BackupAction::Delete => "Deleting the backup...",
            BackupAction::Restore | BackupAction::RestoreAsNew => "Restoring the backup...",
        };
        self.start_save_job(
            label,
            move |slots| match (action, noita_save.as_deref()) {
                (BackupAction::Delete, _) => slots.delete_backup(&id),
                (_, Some(root)) if is_sp => {
                    let with_progress = with_progress && slots.backup_has_progress(&id);
                    slots.restore_singleplayer_backup(root, &id, with_progress)
                }
                (_, None) if is_sp => Err(io::Error::other("Noita's save folder was not found")),
                _ => slots.restore_slot_backup(&id, action == BackupAction::RestoreAsNew),
            },
            move |app, result| {
                let succeeded = result.is_ok();
                app.save_slot_status = Some(match result {
                    Ok(()) if action == BackupAction::Delete => "Backup deleted.".to_string(),
                    Ok(()) if is_sp => "Single-player backup restored.".to_string(),
                    Ok(()) => format!(
                        "Backup restored, selected slot '{}'.",
                        app.save_slots.active_slot().name
                    ),
                    Err(err) => {
                        error!("Backup action failed: {err}");
                        format!("Failed: {err}")
                    }
                });
                if action != BackupAction::Delete {
                    app.reload_active_save_state();
                    if succeeded {
                        app.leave_damaged_save();
                    }
                }
            },
        );
    }
}
