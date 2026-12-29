//! Keeps the proxy from being opened twice. Two of them would swap the same Noita saves.

use std::{
    env,
    path::PathBuf,
    time::{Duration, Instant},
};

use eframe::egui::{self, Context, Visuals};
use tracing::info;

use super::App;
use crate::{
    Args,
    bookkeeping::{instance_lock::InstanceLock, save_paths::SavePaths},
    paths,
};

/// A proxy that is restarting or was just closed needs a moment to go away.
const GRACE_PERIOD: Duration = Duration::from_secs(2);
const RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// Starts the actual app as soon as no other proxy is open.
///
/// If the user set up things so that several proxies can be used at the same time, additional ones
/// start as well, but don't touch any saves.
pub struct AppLauncher {
    // Dropped before the lock, as it may still have to restore saves.
    app: Option<App>,
    lock: Option<InstanceLock>,
    args: Args,
    allow_extra: bool,
    opened: Instant,
    last_try: Instant,
}

impl AppLauncher {
    pub fn new(cc: &eframe::CreationContext<'_>, args: Args) -> Self {
        // Both are ways to avoid that proxies compete for the same port.
        let allow_extra = env::var_os("NP_NOITA_ADDR").is_some()
            || SavePaths::new_with_maybe_override(
                args.settings_path.clone(),
                args.save_state_path.clone(),
            )
            .load_settings()
            .app
            .random_ports;
        let mut me = Self {
            app: None,
            lock: None,
            args,
            allow_extra,
            opened: Instant::now(),
            last_try: Instant::now(),
        };
        me.try_start(&cc.egui_ctx);
        me
    }

    fn try_start(&mut self, ctx: &Context) {
        self.last_try = Instant::now();
        self.lock = InstanceLock::try_acquire(&lock_path());
        let is_main = self.lock.is_some();
        match &mut self.app {
            Some(app) if is_main => app.take_over_saves(),
            Some(_) => {}
            None if is_main => self.app = Some(App::new(ctx, self.args.clone(), false)),
            None if self.allow_extra && self.opened.elapsed() >= GRACE_PERIOD => {
                info!("Another proxy is open, this one won't touch any saves");
                self.app = Some(App::new(ctx, self.args.clone(), true));
            }
            None => {}
        }
    }

    fn show_waiting(&self, ctx: &Context) {
        ctx.set_visuals(Visuals::dark());
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() / 3.0);
                ui.spinner();
                if self.opened.elapsed() < GRACE_PERIOD {
                    return;
                }
                ui.heading("The proxy is already open");
                ui.label(
                    "Close the other window to continue here. If you just did, it may still be \
                     restoring your saves, and this one continues once that's done.",
                );
                ui.add_space(10.0);
                if ui.button("Quit").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }
}

/// The same one for every copy of the proxy, as they all use the same Noita saves.
fn lock_path() -> PathBuf {
    paths::project_dirs()
        .map_or_else(paths::proxy_exe_dir, |dirs| dirs.data_dir().to_path_buf())
        .join("proxy.lock")
}

impl eframe::App for AppLauncher {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        // An extra one only takes over while it's idle, as its save slot may be in use otherwise.
        let can_start = self.app.as_ref().is_none_or(App::is_in_main_menu);
        if self.lock.is_none() && can_start && self.last_try.elapsed() >= RETRY_INTERVAL {
            self.try_start(ctx);
        }
        match &mut self.app {
            Some(app) => app.update(ctx, frame),
            None => {
                self.show_waiting(ctx);
                ctx.request_repaint_after(RETRY_INTERVAL);
            }
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Some(app) = &mut self.app {
            app.on_exit(gl);
        }
    }
}
