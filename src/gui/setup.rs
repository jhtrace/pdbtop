//! The page for PDB and source folders: full paths, what each folder
//! holds, and whether the functions in the table got names and source.

use std::path::PathBuf;

use eframe::egui::{self, Align, Layout, RichText, Sense, Stroke, Ui, vec2};

use super::theme::*;
use super::worker::{Command, Model};
use super::{App, paint_folder_icon, section_title};
use crate::folders;

const GOOD: egui::Color32 = egui::Color32::from_rgb(0x89, 0xd1, 0x85);

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Symbols,
    Sources,
}

impl App {
    /// The bottom of the side bar: how many folders, how well names
    /// resolve, and the way to the page.
    pub(super) fn setup_summary(&mut self, ui: &mut Ui, model: &Model) {
        ui.add_space(6.0);
        ui.painter().hline(
            ui.max_rect().x_range(),
            ui.cursor().top(),
            Stroke::new(1.0, BORDER),
        );
        ui.add_space(6.0);
        section_title(ui, "SYMBOLS AND SOURCES");
        let status = &model.symbol_status;
        let (text, color) = if status.functions == 0 {
            ("Nothing to name yet".to_string(), TEXT_FAINT)
        } else if status.named == status.functions {
            (
                format!("All {} functions have names", status.functions),
                GOOD,
            )
        } else {
            (
                format!(
                    "{} of {} functions have names",
                    status.named, status.functions
                ),
                WARNING,
            )
        };
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(RichText::new(text).color(color).small());
        });
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            let symbols = if cfg!(windows) { "PDB" } else { "symbol" };
            let label = format!(
                "{}, {}",
                count(model.symbol_folders.len(), &format!("{symbols} folder")),
                count(model.source_folders.len(), "source folder")
            );
            if ui
                .button(RichText::new(label).color(TEXT))
                .on_hover_text("Add or check the folders pdbtop reads symbols and sources from")
                .clicked()
            {
                self.show_setup = true;
            }
        });
    }

    pub(super) fn setup_page(&mut self, ui: &mut Ui, model: &Model) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(900.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Symbols and sources")
                            .size(20.0)
                            .color(TEXT_BRIGHT),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Back to the table").clicked() {
                            self.show_setup = false;
                        }
                    });
                });
                ui.label(
                    RichText::new(
                        "pdbtop turns addresses into function names with the debug files \
                         in these folders, and shows source from the source folders. \
                         Changes take effect right away, also for a paused or finished \
                         recording, and the folders are remembered for the next start.",
                    )
                    .color(TEXT_DIM),
                );
                if let Some(error) = &model.save_error {
                    ui.label(RichText::new(error).color(WARNING).small());
                }
                ui.add_space(14.0);
                resolution_card(ui, model);
                ui.add_space(14.0);
                self.folder_card(ui, model, Kind::Symbols);
                ui.add_space(14.0);
                self.folder_card(ui, model, Kind::Sources);
            });
    }

    fn folder_card(&mut self, ui: &mut Ui, model: &Model, kind: Kind) {
        let (title, hint, list, input) = match kind {
            Kind::Symbols => (
                symbols_title(),
                "Subfolders are searched too, so a whole build output folder can be added.",
                &model.symbol_folders,
                &mut self.symbol_input,
            ),
            Kind::Sources => (
                "Source folders",
                "Files are matched by the end of their path, so the build machine's \
                 folders do not matter. Point this at your copy of the source tree.",
                &model.source_folders,
                &mut self.source_input,
            ),
        };
        // A list just changed here shows at once; the worker's copy
        // catches up when it has handled the change.
        let pending = match &self.pending_folders {
            Some((pending_kind, pending)) if *pending_kind == kind => {
                if pending == list {
                    self.pending_folders = None;
                    None
                } else {
                    Some(pending.clone())
                }
            }
            _ => None,
        };
        let list = pending.as_ref().unwrap_or(list);
        let mut change = None;
        card(ui, |ui| {
            ui.label(RichText::new(title).size(15.0).color(TEXT_BRIGHT));
            ui.label(RichText::new(hint).color(TEXT_FAINT).small());
            ui.add_space(8.0);
            if list.is_empty() {
                ui.label(RichText::new("No folders yet.").color(TEXT_DIM));
            }
            for (index, folder) in list.iter().enumerate() {
                ui.horizontal(|ui| {
                    paint_folder_icon(ui);
                    let files = match kind {
                        Kind::Symbols => &model.symbol_files,
                        Kind::Sources => &model.source_files,
                    };
                    let (status, color) = match (files.get(folder).copied(), kind) {
                        (None, _) => ("looking inside...".to_string(), TEXT_DIM),
                        (Some(None), _) => ("folder not found".to_string(), WARNING),
                        (Some(Some(0)), Kind::Symbols) if cfg!(windows) => {
                            ("no .pdb files found".to_string(), WARNING)
                        }
                        (Some(Some(0)), _) => ("no files found".to_string(), WARNING),
                        (Some(Some(n)), Kind::Symbols) if cfg!(windows) => {
                            (count(n, ".pdb file"), GOOD)
                        }
                        (Some(Some(n)), Kind::Symbols) => (count(n, "file"), GOOD),
                        (Some(Some(n)), Kind::Sources) => (count(n, "source file"), GOOD),
                    };
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Remove").clicked() {
                            change = Some(Change::Remove(index));
                        }
                        ui.label(RichText::new(status).color(color).small());
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(folder.display().to_string()).color(TEXT),
                                )
                                .wrap(),
                            );
                        });
                    });
                });
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let browse = browse_button(ui);
                let edit = ui.add(
                    egui::TextEdit::singleline(input)
                        .hint_text("Paste a folder path and press Enter")
                        .desired_width(ui.available_width() - 60.0),
                );
                let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let add =
                    ui.add(egui::Button::new(RichText::new("Add").color(TEXT_BRIGHT)).fill(ACCENT));
                if (add.clicked() || entered) && !input.trim().is_empty() {
                    change = Some(Change::Add(input.trim().to_string()));
                    input.clear();
                }
                if let Some(path) = browse {
                    change = Some(Change::Add(path));
                }
            });
            if let Some(error) = &self.folder_error {
                ui.label(RichText::new(error).color(WARNING).small());
            }
        });
        if let Some(change) = change {
            let list = list.clone();
            self.apply_folder_change(change, list, kind);
        }
    }

    fn apply_folder_change(&mut self, change: Change, mut list: Vec<PathBuf>, kind: Kind) {
        match change {
            Change::Remove(index) => {
                list.remove(index);
            }
            // Saved for the next start, so a relative path is made
            // absolute while it still means what the user meant.
            Change::Add(path) => match folders::existing_folder("folder", &path)
                .and_then(|folder| std::path::absolute(folder).map_err(|e| e.to_string()))
            {
                Ok(folder) if !list.contains(&folder) => list.push(folder),
                Ok(_) => return,
                Err(_) => {
                    self.folder_error = Some(format!("{path} is not a folder pdbtop can open"));
                    return;
                }
            },
        }
        self.folder_error = None;
        self.pending_folders = Some((kind, list.clone()));
        self.send(match kind {
            Kind::Symbols => Command::SetSymbolFolders(list),
            Kind::Sources => Command::SetSourceFolders(list),
        });
    }
}

enum Change {
    Add(String),
    Remove(usize),
}

/// "1 file", "3 files".
fn count(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

fn symbols_title() -> &'static str {
    if cfg!(windows) {
        "PDB folders"
    } else {
        "Debug symbol folders"
    }
}

/// Whether the functions in the CPU table got names and source, which
/// says plainly whether the folders work.
fn resolution_card(ui: &mut Ui, model: &Model) {
    let status = &model.symbol_status;
    card(ui, |ui| {
        ui.label(
            RichText::new("In the CPU table now")
                .size(15.0)
                .color(TEXT_BRIGHT),
        );
        ui.add_space(4.0);
        if status.functions == 0 {
            ui.label(
                RichText::new("No functions sampled yet. Pick a process on the left.")
                    .color(TEXT_DIM),
            );
            return;
        }
        let line = |ui: &mut Ui, done: usize, of: usize, what: &str| {
            let color = if done == of { GOOD } else { WARNING };
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(dot.center(), 4.0, color);
                ui.label(RichText::new(format!("{done} of {of} {what}")).color(TEXT));
            });
        };
        line(ui, status.named, status.functions, "functions have names");
        for (module, count) in status.unnamed_modules.iter().take(6) {
            ui.label(
                RichText::new(format!(
                    "      no symbols for {module} ({count} functions): add the folder with its {}",
                    if cfg!(windows) { ".pdb" } else { "debug file" }
                ))
                .color(TEXT_DIM)
                .small(),
            );
        }
        if status.with_source > 0 {
            line(
                ui,
                status.source_found,
                status.with_source,
                "source files found on this machine",
            );
            for path in status.missing_sources.iter().take(6) {
                ui.label(
                    RichText::new(format!("      not found: {path}"))
                        .color(TEXT_DIM)
                        .small(),
                );
            }
        }
    });
}

fn card(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(SIDE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

/// A native folder picker on Windows. Elsewhere the path is typed.
#[cfg(windows)]
fn browse_button(ui: &mut Ui) -> Option<String> {
    if ui.button("Browse...").clicked() {
        return rfd::FileDialog::new()
            .pick_folder()
            .map(|path| path.display().to_string());
    }
    None
}

#[cfg(not(windows))]
fn browse_button(_ui: &mut Ui) -> Option<String> {
    None
}
