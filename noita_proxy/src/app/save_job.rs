//! Runs save file operations on a background thread, as copying worlds can take a while.
//!
//! Nothing else in the UI is usable meanwhile, so that nobody works with half-swapped saves.

use std::{
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use eframe::egui::{self, Context};
use tracing::error;

use super::App;
use crate::bookkeeping::save_slots::SaveSlotManager;

/// Most jobs are done in less time than this. Showing a progress screen for them would only flicker.
const SHOW_PROGRESS_AFTER: Duration = Duration::from_millis(150);

type Finish = Box<dyn FnOnce(&mut App) + Send>;

pub(super) struct SaveJob {
    label: &'static str,
    started: Instant,
    worker: JoinHandle<(SaveSlotManager, Finish)>,
}

impl App {
    /// Runs `work` in the background, and then `done` with its result on the UI thread.
    ///
    /// Until then, `self.save_slots` is an outdated copy that gets replaced.
    ///
    /// Does nothing if another proxy is responsible for the saves.
    pub(super) fn start_save_job<R: Send + 'static>(
        &mut self,
        label: &'static str,
        work: impl FnOnce(&mut SaveSlotManager) -> R + Send + 'static,
        done: impl FnOnce(&mut App, R) + Send + 'static,
    ) {
        if self.is_extra_instance {
            self.save_slot_status =
                Some("Another proxy is open, use that one to manage saves.".to_string());
            return;
        }
        self.finish_save_jobs();
        let mut save_slots = self.save_slots.clone();
        let worker = thread::spawn(move || {
            let result = work(&mut save_slots);
            let finish: Finish = Box::new(move |app| done(app, result));
            (save_slots, finish)
        });
        self.save_job = Some(SaveJob {
            label,
            started: Instant::now(),
            worker,
        });
        self.egui_ctx.request_repaint();
    }

    /// Shows the progress of a running job. Returns `false` if there is none (anymore).
    pub(super) fn show_save_job(&mut self, ctx: &Context) -> bool {
        let Some(job) = &self.save_job else {
            return false;
        };
        while !job.worker.is_finished() && job.started.elapsed() < SHOW_PROGRESS_AFTER {
            thread::sleep(Duration::from_millis(5));
        }
        if job.worker.is_finished() {
            self.finish_save_job();
            return self.save_job.is_some();
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() / 3.0);
                ui.spinner();
                ui.heading(job.label);
                ui.label("This can take a moment for large worlds. Please don't close the proxy.");
            });
        });
        ctx.request_repaint_after(Duration::from_millis(50));
        true
    }

    fn finish_save_job(&mut self) {
        if let Some(finish) = self.join_save_job() {
            finish(self);
        }
    }

    /// Waits until nothing is running anymore, including follow-up jobs.
    fn finish_save_jobs(&mut self) {
        while self.save_job.is_some() {
            self.finish_save_job();
        }
    }

    /// Waits for a running job, without continuing with whatever should have happened after it.
    pub(super) fn join_save_job(&mut self) -> Option<Finish> {
        let job = self.save_job.take()?;
        match job.worker.join() {
            Ok((save_slots, finish)) => {
                self.save_slots = save_slots;
                Some(finish)
            }
            Err(_) => {
                error!("Save job '{}' panicked", job.label);
                self.save_slots = self.save_slots.reload();
                self.reload_active_save_state();
                self.save_slot_status =
                    Some("Something went wrong while copying saves, see the log.".to_string());
                None
            }
        }
    }
}
