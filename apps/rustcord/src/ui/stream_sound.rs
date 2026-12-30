//! RustCord's own sound device on macOS, which streams get their sound from: adding and
//! removing it (`macvideo::sound`), for the settings and the Go Live window.
use crate::style::Theme;
use eframe::egui::{self, RichText, Ui};
use macvideo::sound::{self, Driver};
use std::sync::mpsc::{Receiver, TryRecvError};

#[derive(Default)]
pub struct StreamSound {
    /// Looked up when first shown, and again after a change.
    driver: Option<Driver>,
    /// Being added or removed, while macOS asks for the password.
    job: Option<Receiver<Result<(), String>>>,
    error: Option<String>,
}

impl StreamSound {
    fn run(&mut self, ctx: &egui::Context, work: impl FnOnce() -> Result<(), String> + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        self.error = None;
        let spawned = std::thread::Builder::new().name("rustcord-sound-device".into()).spawn(move || {
            let _ = tx.send(work());
            ctx.request_repaint();
        });
        self.job = spawned.is_ok().then_some(rx);
    }

    /// Whether streams have sound as they are; also takes in what a job did.
    pub fn ready(&mut self) -> bool {
        let done = self.job.as_ref().map(Receiver::try_recv);
        if let Some(done @ (Ok(_) | Err(TryRecvError::Disconnected))) = done {
            self.job = None;
            self.driver = None;
            if let Ok(Err(error)) = done {
                if !error.is_empty() {
                    log::warn!("stream sound device: {error}");
                    self.error = Some(error);
                }
            }
        }
        *self.driver.get_or_insert_with(sound::driver) == Driver::Ready
    }

    /// What it is, and the button that adds, updates or (in the settings) removes it.
    pub fn show(&mut self, ui: &mut Ui, t: &Theme, settings: bool) {
        self.ready();
        let driver = self.driver.unwrap_or(Driver::Missing);
        let text = match driver {
            Driver::Ready => "RustCord's sound device is there: your streams carry your Mac's sound, without RustCord's own.",
            Driver::Old => "This version of RustCord has a newer sound device for your streams.",
            Driver::Missing => "Share your Mac's sound too: add RustCord's own sound device, once. macOS asks for your password, and all sound stops for a moment.",
        };
        ui.add(egui::Label::new(RichText::new(crate::i18n::tr(text)).size(14.0).color(t.text_muted)).wrap());
        ui.add_space(8.0);
        if self.job.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new(crate::i18n::tr("Waiting for macOS…")).size(14.0).color(t.text_muted));
            });
        } else {
            ui.horizontal(|ui| {
                if driver != Driver::Ready {
                    let label = if driver == Driver::Old { "Update Sound Device" } else { "Add Sound Device" };
                    if super::settings::primary_button(ui, t, label).clicked() {
                        let why = crate::i18n::tr("RustCord adds its sound device, so that your streams can have your Mac's sound.").to_owned();
                        self.run(ui.ctx(), move || sound::install(&why));
                    }
                }
                if settings && driver != Driver::Missing && super::settings::secondary_button(ui, t, "Remove Sound Device").clicked() {
                    let why = crate::i18n::tr("RustCord removes its sound device.").to_owned();
                    self.run(ui.ctx(), move || sound::remove(&why));
                }
            });
        }
        if let Some(error) = &self.error {
            ui.add_space(6.0);
            ui.label(RichText::new(error).size(13.0).color(t.danger));
        }
    }
}
