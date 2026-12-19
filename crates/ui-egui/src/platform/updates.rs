//! Help ▸ Check for updates (issue #28): ask for the latest release and offer its download page.
//!
//! The ask goes through `craft_update`'s `check_for_update` — GitHub's releases for
//! [`crate::UPDATE_APP`]'s repository, over rustls with the operating system's trusted roots —
//! and this dialog reports it in the fork's words. What the fork does with a newer release is
//! the owner's decision (parity `view.check-for-updates`): there is no check at start and no
//! in-place install, so the offer is the release page — Download opens it in the browser, Later
//! dismisses the card. PDF Forge never downloads or installs anything itself: the user does.
//! It asks only when the user does.
//!
//! The desktop app supplies how to ask ([`PdfCraftApp::set_update_source`] replaces it in tests);
//! without one (the web build) the command opens the releases page.

#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use egui::{Align, Layout};

#[cfg(not(target_arch = "wasm32"))]
use craft_update::Http;
#[cfg(not(target_arch = "wasm32"))]
pub use craft_update::Release;
#[cfg(not(target_arch = "wasm32"))]
use craft_update::updater::CheckSource;

use crate::PdfCraftApp;
#[cfg(not(target_arch = "wasm32"))]
use crate::{theme, widgets};

/// Where every PDF Forge release is listed.
pub const RELEASES_PAGE: &str = "https://github.com/wugaxp/pdf-forge/releases";

/// Asks for the latest release (blocking; it runs on its own thread), as craft_update's
/// `check_for_update` answers it: `Ok(None)` when there is nothing newer.
#[cfg(not(target_arch = "wasm32"))]
pub type UpdateSource = CheckSource;

/// Where a check is.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub(crate) enum Check {
    #[default]
    Idle,
    Running(std::sync::mpsc::Receiver<Result<Option<Release>, String>>),
    Done(Result<Option<Release>, String>),
}

pub(crate) struct Updates {
    /// Where the check asks for the latest release: the network, or a test's stand-in.
    #[cfg(not(target_arch = "wasm32"))]
    source: UpdateSource,
    #[cfg(not(target_arch = "wasm32"))]
    check: Check,
    /// The Updates dialog is showing.
    pub(crate) open: bool,
}

impl Default for Updates {
    fn default() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self { source: github(), check: Check::Idle, open: false }
        }
        #[cfg(target_arch = "wasm32")]
        {
            Self { open: false }
        }
    }
}

/// The desktop app's check source: GitHub's latest release for [`crate::UPDATE_APP`]'s repository,
/// over rustls with the operating system's trusted roots. This is where the fork's app-side fetch
/// (`apps/pdfcraft/src/updates.rs`, asking `wugaxp/pdf-forge` and identifying as PDF Forge) used
/// to live; craft-update's `check_for_update` carries the same guarantees from the app identity —
/// it asks only `UPDATE_APP.repo`, offers only that repository's release pages, and compares
/// versions (an app-specific pretend version included).
#[cfg(not(target_arch = "wasm32"))]
fn github() -> UpdateSource {
    Arc::new(|| {
        let http = Http::new(&format!("{}/Update", crate::UPDATE_APP.name)).map_err(|e| format!("could not initialize HTTP: {e}"))?;
        craft_update::check_for_update(&crate::UPDATE_APP, &http, env!("CARGO_PKG_VERSION"))
    })
}

/// Whether `latest` names a newer release than `current`. A tag that is not a three-part
/// version (a nightly, say) is never newer, and suffixes are ignored.
pub fn is_newer(latest: &str, current: &str) -> bool {
    matches!((parse(latest), parse(current)), (Some(l), Some(c)) if l > c)
}

fn parse(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let mut next = |required: bool| match parts.next() {
        Some(p) => p.parse::<u64>().ok(),
        None if required => None,
        None => Some(0),
    };
    let version = (next(true)?, next(false)?, next(false)?);
    parts.next().is_none().then_some(version)
}

impl PdfCraftApp {
    /// Help ▸ Check for updates: ask for the latest release and show the outcome.
    pub fn check_for_updates(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.updates.open = true;
            if matches!(self.updates.check, Check::Running(_)) {
                return;
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let source = self.updates.source.clone();
            let ctx = self.ctx.clone();
            let spawned = std::thread::Builder::new().name("update-check".into()).spawn(move || {
                // The receiver may be gone (the app quit): nothing to report to then.
                let _ = tx.send(source());
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            });
            self.updates.check = match spawned {
                Ok(_) => Check::Running(rx),
                Err(e) => Check::Done(Err(format!("couldn't start the update check ({e})"))),
            };
        }
        #[cfg(target_arch = "wasm32")]
        self.open_url(RELEASES_PAGE);
    }

    /// Replaces the network with `source` (tests).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_update_source(&mut self, source: UpdateSource) {
        self.updates.source = source;
    }

    /// Picks up a finished check (each frame).
    pub(crate) fn poll_updates(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Check::Running(rx) = &self.updates.check {
            let result = match rx.try_recv() {
                Ok(r) => r,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("the update check stopped unexpectedly".into()),
            };
            self.updates.check = Check::Done(result);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = self;
    }
}

/// The Updates dialog that answers Help ▸ Check for updates.
pub(crate) fn dialog(app: &mut PdfCraftApp, ctx: &egui::Context) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        if !app.updates.open {
            return;
        }
        let t = theme::Tokens::get(ctx);
        let current = env!("CARGO_PKG_VERSION");
        let mut close = false;
        let mut download: Option<String> = None;
        let modal = widgets::show_modal(ctx, "updates", |ui| {
            ui.set_width(420.0);
            ui.horizontal(|ui| {
                ui.add(crate::icons::image("cloud", 22.0, t.accent));
                ui.label(egui::RichText::new(tl!("Check for updates")).font(theme::semibold(16.0)));
            });
            ui.add_space(8.0);
            match &app.updates.check {
                Check::Idle => {
                    ui.label(tl!("No check has run yet."));
                }
                Check::Running(_) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tl!("Checking for a newer version…"));
                    });
                }
                Check::Done(Ok(Some(r))) if is_newer(&r.tag, current) => {
                    let version = r.tag.trim_start_matches(['v', 'V']);
                    ui.label(egui::RichText::new(crate::i18n::fmt(tl!("PDF Forge {v} is available."), &[("v", version)])).strong());
                    ui.label(
                        egui::RichText::new(crate::i18n::fmt(
                            tl!("You have version {c}. Download the new version from its release page."),
                            &[("c", current)],
                        ))
                        .color(t.text_muted),
                    );
                    download = Some(r.html_url.clone());
                }
                Check::Done(Ok(_)) => {
                    ui.label(crate::i18n::fmt(tl!("PDF Forge {c} is up to date."), &[("c", current)]));
                }
                Check::Done(Err(e)) => {
                    ui.label(crate::i18n::fmt(tl!("Couldn't check for updates: {e}"), &[("e", e.as_str())]));
                    ui.label(
                        egui::RichText::new(crate::i18n::fmt(
                            tl!("You have version {c}. All releases are listed at {page}."),
                            &[("c", current), ("page", RELEASES_PAGE)],
                        ))
                        .color(t.text_muted),
                    );
                }
            }
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(tl!("Asks GitHub for the latest release. Nothing is downloaded or installed automatically."))
                    .color(t.text_muted)
                    .small(),
            );
            ui.add_space(12.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(url) = download.take() {
                    let get = widgets::pill_button(ui, tl!("Download"), true).clicked();
                    let later = widgets::pill_button(ui, tl!("Later"), false).clicked();
                    close = get || later;
                    download = get.then_some(url);
                } else if widgets::pill_button(ui, tl!("Close"), true).clicked() {
                    close = true;
                }
            });
        });
        if modal.should_close() {
            close = true;
            download = None;
        }
        if close {
            app.updates.open = false;
            if let Some(url) = download {
                app.open_url(&url);
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = (app, ctx);
}
