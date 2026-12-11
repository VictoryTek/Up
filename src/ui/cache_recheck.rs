//! Hourly recheck of the VexOS binary cache after a cache miss.

use crate::ui::log_panel::LogPanel;
use adw::prelude::*;
use gettextrs::gettext;
use gtk::{gio, glib};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const INTERVAL_SECS: u32 = 60 * 60;

/// Handle to the recheck timer. Clones share one timer. Main thread only.
#[derive(Clone)]
pub struct CacheRecheck(Rc<Inner>);

struct Inner {
    log_panel: LogPanel,
    /// Set while an update or cleanup runs; no check is made meanwhile.
    updating: Rc<Cell<bool>>,
    run_checks: RefCell<Option<Rc<dyn Fn()>>>,
    timer: RefCell<Option<glib::SourceId>>,
    /// Bumped by `stop` so an in-flight check discards its result.
    generation: Cell<u64>,
    busy: Cell<bool>,
}

impl CacheRecheck {
    pub fn new(log_panel: LogPanel, updating: Rc<Cell<bool>>) -> Self {
        Self(Rc::new(Inner {
            log_panel,
            updating,
            run_checks: RefCell::new(None),
            timer: RefCell::new(None),
            generation: Cell::new(0),
            busy: Cell::new(false),
        }))
    }

    pub fn log_panel(&self) -> &LogPanel {
        &self.0.log_panel
    }

    /// Set what refreshes the update rows once the cache has caught up.
    pub fn set_run_checks(&self, run_checks: Rc<dyn Fn()>) {
        *self.0.run_checks.borrow_mut() = Some(run_checks);
    }

    /// Start checking every hour. Does nothing if already started.
    pub fn start(&self) {
        let mut timer = self.0.timer.borrow_mut();
        if timer.is_some() {
            return;
        }
        let this = self.clone();
        *timer = Some(glib::timeout_add_seconds_local(INTERVAL_SECS, move || {
            this.check();
            glib::ControlFlow::Continue
        }));
    }

    pub fn stop(&self) {
        if let Some(id) = self.0.timer.borrow_mut().take() {
            id.remove();
        }
        self.0.generation.set(self.0.generation.get() + 1);
        self.0.busy.set(false);
    }

    fn check(&self) {
        if self.0.updating.get() || self.0.busy.get() {
            return;
        }
        self.0.busy.set(true);
        let generation = self.0.generation.get();

        let (tx, rx) = async_channel::bounded::<Result<bool, String>>(1);
        crate::runtime::spawn_background(async move {
            let executor = crate::executor::SystemExecutor;
            let _ = tx
                .send(crate::backends::nix::vexos_cache_ready(&executor).await)
                .await;
        });

        let this = self.clone();
        glib::spawn_future_local(async move {
            let Ok(result) = rx.recv().await else { return };
            if this.0.generation.get() != generation {
                return;
            }
            this.0.busy.set(false);
            if this.0.updating.get() {
                return;
            }
            match result {
                Ok(true) => this.announce_ready(),
                Ok(false) => this
                    .0
                    .log_panel
                    .append_line(&gettext("Binary cache is still syncing.")),
                Err(e) => this
                    .0
                    .log_panel
                    .append_line(&gettext("Binary cache check failed: {}").replace("{}", &e)),
            }
        });
    }

    fn announce_ready(&self) {
        self.stop();
        let title = gettext("Binary cache caught up \u{2014} update ready");
        self.0.log_panel.append_line(&title);

        let run_checks = self.0.run_checks.borrow().clone();
        if let Some(run_checks) = run_checks {
            run_checks();
        }

        if let Some(app) = gio::Application::default() {
            let notification = gio::Notification::new(&title);
            notification.set_body(Some(&gettext(
                "Select Update All to apply the held-back update.",
            )));
            app.send_notification(Some("vexos-cache-ready"), &notification);
        }
    }
}
