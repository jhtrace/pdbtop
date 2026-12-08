//! The window: processes and folders on the left, the hottest functions in
//! the middle, call stacks and source code below.

mod map;
mod setup;
mod theme;
mod worker;

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, FontId, Layout, Pos2, Rect, RichText, Sense, Stroke, Ui, vec2,
};

use crate::profile::{HISTORY_SECONDS, Location, Period};
use crate::ui::{byte_change, byte_size};
use crate::waits::duration_text;
use theme::*;
use worker::{Command, Model, PathView, ProcessRow, RowKey, View};

pub use worker::{Settings, Start};

const ROW_HEIGHT: f32 = 22.0;
const CHART_HEIGHT: f32 = 84.0;

/// The shortest time between two frames. Moving the mouse asks for a new
/// frame on every move; nobody reads a profiler at 60 frames a second.
const FRAME_GAP: Duration = Duration::from_millis(33);
/// Without a graphics card every frame is drawn by the CPU, which on a
/// one-CPU VM took most of it while the mouse moved.
const SOFTWARE_FRAME_GAP: Duration = Duration::from_millis(66);

pub fn run(start: Start, settings: Settings) -> Result<(), String> {
    let (size, maximized) = first_size();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("pdbtop")
            .with_inner_size(size)
            .with_maximized(maximized)
            .with_min_inner_size([640.0, 480.0])
            .with_icon(icon()),
        #[cfg(windows)]
        wgpu_options: gpu::options(),
        ..Default::default()
    };
    eframe::run_native(
        "pdbtop",
        options,
        Box::new(move |cc| {
            theme::load_fonts(&cc.egui_ctx);
            theme::apply(&cc.egui_ctx);
            let frame_gap = if software_drawing(cc) {
                SOFTWARE_FRAME_GAP
            } else {
                FRAME_GAP
            };
            let mut app = App::new(cc.egui_ctx.clone(), start, settings);
            app.frame_gap = frame_gap;
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("could not open the window: {e}"))
}

/// 1360 by 860, or the whole screen where that does not fit, as on the
/// small screen of a VM; otherwise the right side, with the source, would
/// start off the screen.
fn first_size() -> ([f32; 2], bool) {
    const SIZE: [f32; 2] = [1360.0, 860.0];
    #[cfg(windows)]
    {
        // Room for the title bar and the window's border.
        const FRAME: f32 = 48.0;
        if let Some((width, height)) = crate::windows::work_area()
            && (width < SIZE[0] + FRAME || height < SIZE[1] + FRAME)
        {
            return ([width.min(SIZE[0]), (height - FRAME).min(SIZE[1])], true);
        }
    }
    (SIZE, false)
}

#[cfg(windows)]
mod gpu {
    //! Which graphics adapter draws the window.
    //!
    //! The VMware display driver (vm3dmp.sys) can crash Windows when a
    //! program frees what it drew with OpenGL on it, which wgpu falls back
    //! to when Direct3D 12 has no hardware adapter, as in a VMware VM. So
    //! pdbtop never draws with OpenGL there: a real GPU through Direct3D 12
    //! comes first, then Direct3D 12's software renderer (WARP).

    use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup};
    use eframe::wgpu::{Adapter, Backend, DeviceType};

    const VMWARE: u32 = 0x15ad;

    pub fn options() -> WgpuConfiguration {
        let mut config = WgpuConfiguration::default();
        if let WgpuSetup::CreateNew(setup) = &mut config.wgpu_setup {
            setup.native_adapter_selector = Some(std::sync::Arc::new(|adapters, surface| {
                let usable = |adapter: &&Adapter| {
                    surface.is_none_or(|surface| adapter.is_surface_supported(surface))
                };
                let rank = |adapter: &Adapter| {
                    let info = adapter.get_info();
                    // OpenGL adapters carry no PCI vendor id in wgpu, so the
                    // driver's own strings are checked too ("SVGA3D").
                    let text = format!("{} {} {}", info.name, info.driver, info.driver_info)
                        .to_lowercase();
                    let vmware =
                        info.vendor == VMWARE || text.contains("vmware") || text.contains("svga");
                    let gpu = matches!(
                        info.device_type,
                        DeviceType::DiscreteGpu | DeviceType::IntegratedGpu
                    );
                    match info.backend {
                        Backend::Dx12 if gpu && !vmware => 0,
                        Backend::Dx12 if info.device_type == DeviceType::Cpu => 1,
                        Backend::Dx12 | Backend::Vulkan => 2,
                        _ if vmware => 9,
                        _ => 3,
                    }
                };
                adapters
                    .iter()
                    .filter(usable)
                    .min_by_key(|adapter| rank(adapter))
                    .filter(|adapter| rank(adapter) < 9)
                    .cloned()
                    .ok_or_else(|| "no graphics adapter can draw the window".to_string())
            }));
        }
        config
    }
}

/// True when the CPU draws the window: Direct3D's WARP, or no graphics
/// card at all.
fn software_drawing(cc: &eframe::CreationContext) -> bool {
    #[cfg(windows)]
    {
        cc.wgpu_render_state.as_ref().is_none_or(|state| {
            state.adapter.get_info().device_type == eframe::wgpu::DeviceType::Cpu
        })
    }
    #[cfg(not(windows))]
    {
        let _ = cc;
        false
    }
}

/// The window and taskbar icon. The exe also carries it as a resource
/// (see build.rs) for Explorer.
fn icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon.png")).unwrap_or_default()
}

struct App {
    model: Arc<Mutex<Arc<Model>>>,
    commands: Sender<Command>,
    worker: Option<JoinHandle<()>>,
    process_filter: String,
    /// Process ids in the order the list shows them. While the pointer is
    /// over the list the order stays put, so a row does not move away
    /// between pressing and releasing the mouse button.
    process_order: Vec<u32>,
    list_hovered: bool,
    /// The process just clicked, shown as picked until the worker has
    /// switched to it.
    picking: Option<Option<u32>>,
    /// The program last caught after waiting for it, and when the window
    /// first showed that, so the notice can go away after a while.
    caught_shown: Option<((String, u32), Instant)>,
    frame_gap: Duration,
    last_frame: Instant,
    symbol_input: String,
    source_input: String,
    folder_error: Option<String>,
    /// A folder list changed on the folders page, shown until the worker
    /// has taken it over.
    pending_folders: std::collections::HashMap<setup::Kind, Vec<std::path::PathBuf>>,
    /// The source position last scrolled to, so the view jumps only when
    /// a different line is picked.
    scrolled_to: Option<(String, u32)>,
    /// The bottom left panel shows the stack frame instead of call stacks.
    show_frame: bool,
    /// Where a drag across a chart started, as a second number.
    drag_from: Option<usize>,
    /// The Threads view shows the table instead of the 3D map.
    thread_table: bool,
    thread_map: map::ThreadMap,
    /// The symbols and sources page is open instead of the table.
    show_setup: bool,
}

impl App {
    fn new(ctx: egui::Context, start: Start, settings: Settings) -> Self {
        let model = Arc::new(Mutex::new(Arc::new(Model::default())));
        let (commands, receiver) = mpsc::channel();
        // A slow frame (one CPU, no graphics card) can make a click take
        // longer than egui's 0.8 seconds, and egui then drops it.
        ctx.options_mut(|options| options.input_options.max_click_duration = 5.0);
        let worker = worker::spawn(start, settings, model.clone(), receiver, ctx);
        App {
            model,
            commands,
            worker: Some(worker),
            process_filter: String::new(),
            process_order: Vec::new(),
            list_hovered: false,
            picking: None,
            caught_shown: None,
            frame_gap: FRAME_GAP,
            last_frame: Instant::now(),
            symbol_input: String::new(),
            source_input: String::new(),
            folder_error: None,
            pending_folders: Default::default(),
            scrolled_to: None,
            show_frame: false,
            drag_from: None,
            thread_table: true,
            thread_map: map::ThreadMap::default(),
            show_setup: false,
        }
    }

    fn send(&self, command: Command) {
        // Fails only after the worker stopped, and then there is nothing to do.
        let _ = self.commands.send(command);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        // Input that arrives meanwhile waits for the next frame, so
        // nothing is lost, only drawn less often.
        if let Some(rest) = self.frame_gap.checked_sub(self.last_frame.elapsed()) {
            std::thread::sleep(rest);
        }
        self.last_frame = Instant::now();
        let model = self.model.lock().unwrap_or_else(|p| p.into_inner()).clone();

        if let Some(start) = model.recording {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(EDITOR))
                .show(ui, |ui| self.recording_screen(ui, &model, start));
            return;
        }

        if ui.input(|i| i.key_pressed(egui::Key::Space))
            && !ui.ctx().egui_wants_keyboard_input()
            && model.opened.is_none()
        {
            self.send(Command::Pause(!model.paused));
        }

        let picked_rate = egui::Panel::bottom("status")
            .exact_size(24.0)
            .frame(egui::Frame::new().fill(status_color(&model)))
            .show(ui, |ui| status_bar(ui, &model))
            .inner;
        if let Some(rate) = picked_rate {
            self.send(Command::SampleRate(rate));
        }

        egui::Panel::left("activity")
            .exact_size(48.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(SIDE)
                    .stroke(Stroke::new(1.0, BORDER)),
            )
            .show(ui, |ui| self.activity_bar(ui, &model));

        egui::Panel::left("side")
            .default_size(290.0)
            .size_range(220.0..=480.0)
            .frame(
                egui::Frame::new()
                    .fill(SIDE)
                    .inner_margin(egui::Margin::symmetric(0, 6)),
            )
            .show(ui, |ui| self.side_bar(ui, &model));

        if !model.started {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(EDITOR))
                .show(ui, |ui| start_screen(ui, &model));
            return;
        }

        if self.show_setup {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(EDITOR)
                        .inner_margin(egui::Margin::symmetric(24, 18)),
                )
                .show(ui, |ui| self.setup_page(ui, &model));
            return;
        }

        // While waiting for a program there is nothing to look at yet.
        if model.waiting_for.is_none() {
            egui::Panel::bottom("details")
                .resizable(true)
                .default_size(330.0)
                .size_range(120.0..=700.0)
                .frame(
                    egui::Frame::new()
                        .fill(EDITOR)
                        .stroke(Stroke::new(1.0, BORDER)),
                )
                .show(ui, |ui| self.details(ui, &model));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(EDITOR))
            .show(ui, |ui| self.main_area(ui, &model));
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Dropping the sender tells the worker to stop; joining it makes
        // sure the ETW sessions are closed before the process ends.
        self.commands = mpsc::channel().0;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Activity bar and side bar
// ---------------------------------------------------------------------------

impl App {
    fn activity_bar(&mut self, ui: &mut Ui, model: &Model) {
        ui.add_space(6.0);
        for (view, tip) in [
            (View::Cpu, "CPU"),
            (View::Heap, "Heap memory"),
            (View::Waits, "Waits and locks"),
            (View::Threads, "Threads"),
        ] {
            let (rect, response) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::click());
            let active = model.view == view && !self.show_setup;
            let color = if active || response.hovered() {
                TEXT_BRIGHT
            } else {
                TEXT_FAINT
            };
            if active {
                ui.painter().rect_filled(
                    Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
                    0.0,
                    ACCENT,
                );
            }
            match view {
                View::Cpu => paint_chip_icon(ui, rect.center(), color),
                View::Heap => paint_memory_icon(ui, rect.center(), color),
                View::Waits => paint_lock_icon(ui, rect.center(), color),
                View::Threads => paint_threads_icon(ui, rect.center(), color),
            }
            if response.on_hover_text(tip).clicked() {
                self.show_setup = false;
                self.send(Command::SetView(view));
            }
        }

        // Symbols and sources, apart from the views.
        ui.add_space(12.0);
        let (rect, response) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::click());
        let color = if self.show_setup || response.hovered() {
            TEXT_BRIGHT
        } else {
            TEXT_FAINT
        };
        if self.show_setup {
            ui.painter().rect_filled(
                Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
                0.0,
                ACCENT,
            );
        }
        paint_folders_icon(ui, rect.center(), color);
        if response
            .on_hover_text("Symbols and sources: PDB and source folders")
            .clicked()
        {
            self.show_setup = !self.show_setup;
        }
    }

    fn side_bar(&mut self, ui: &mut Ui, model: &Model) {
        section_title(ui, "PROCESSES");
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.process_filter)
                    .hint_text("Filter by name or id")
                    .desired_width(ui.available_width() - 10.0),
            );
        });
        ui.add_space(4.0);
        // Leaves room for the symbols summary at the bottom.
        let list_height = (ui.available_height() - 96.0).max(120.0);

        if self.picking == Some(model.selected) {
            self.picking = None;
        }
        let selected = self.picking.unwrap_or(model.selected);
        // While waiting for a program, no running process is the one shown.
        let waiting = model.waiting_for.is_some();
        if let Some(program) = &model.waiting_for {
            self.waiting_row(ui, program);
        }
        self.update_process_order(model);
        let by_pid: HashMap<u32, &ProcessRow> =
            model.processes.iter().map(|p| (p.pid, p)).collect();

        // The rows of the list: "All processes", then, for a typed name
        // that can be waited for, that program, then the processes.
        let typed = self.process_filter.trim();
        let wait_row = (!typed.is_empty() && model.opened.is_none() && !waiting)
            .then(|| crate::profile::program_file_name(typed));
        let filter = self.process_filter.to_lowercase();
        let shown: Vec<&ProcessRow> = self
            .process_order
            .iter()
            .filter_map(|pid| by_pid.get(pid).copied())
            .filter(|process| {
                filter.is_empty()
                    || process.name.to_lowercase().contains(&filter)
                    || process.pid.to_string().starts_with(&filter)
            })
            .collect();
        let extra = 1 + usize::from(wait_row.is_some());

        let mut pick = None;
        let list = egui::ScrollArea::vertical()
            .id_salt("processes")
            .max_height(list_height)
            .auto_shrink([false, false])
            // Only the rows on screen are drawn.
            .show_rows(ui, ROW_HEIGHT, extra + shown.len(), |ui, range| {
                for index in range {
                    if index == 0 {
                        let all = selected.is_none() && !waiting;
                        if pressed(side_row(ui, all, "All processes", "", None)) {
                            pick = Some(None);
                        }
                        continue;
                    }
                    // A program that is not running yet can be waited for.
                    if let Some(program) = wait_row.as_ref().filter(|_| index == 1) {
                        let label = format!("Wait for {program} to start  ");
                        let row = side_row(ui, false, &label, "records everything", None)
                            .on_hover_text(
                                "Start the program after this. pdbtop picks it the moment \
                                 it starts and records its CPU and heap memory from then.",
                            );
                        if pressed(row) {
                            self.send(Command::WaitForStart(Some(program.clone())));
                        }
                        continue;
                    }
                    let process = shown[index - extra];
                    let label = format!("{}  ", process.name);
                    let mut detail = process.pid.to_string();
                    if process.is_32_bit {
                        detail.push_str("  32-bit");
                    }
                    let cpu = (process.cpu_percent >= 0.05).then_some(process.cpu_percent);
                    let picked = !waiting && selected == Some(process.pid);
                    let row = side_row(ui, picked, &label, &detail, cpu);
                    if pressed(row) {
                        pick = Some(Some(process.pid));
                    }
                }
            });
        self.list_hovered = ui.rect_contains_pointer(list.inner_rect);
        if let Some(pid) = pick
            && (pid != selected || waiting)
        {
            // Picking a process stops waiting for the program.
            if waiting {
                self.send(Command::WaitForStart(None));
            }
            self.picking = Some(pid);
            self.send(Command::SelectProcess(pid));
        }

        self.setup_summary(ui, model);
    }
}

impl App {
    /// Above the process list while waiting for a program to start.
    fn waiting_row(&self, ui: &mut Ui, program: &str) {
        let (rect, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::hover());
        ui.painter().rect_filled(rect, 0.0, SELECTED);
        ui.painter().rect_stroke(
            rect.shrink(0.5),
            0.0,
            Stroke::new(1.0, ACCENT),
            egui::StrokeKind::Inside,
        );
        let mut row = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(vec2(8.0, 0.0))));
        row.horizontal_centered(|ui| {
            waiting_dots(ui, 14.0);
            ui.label(RichText::new(format!("Waiting for {program}")).color(TEXT_BRIGHT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if pressed(ui.small_button("Cancel")) {
                    self.send(Command::WaitForStart(None));
                }
            });
        });
        ui.add_space(4.0);
    }

    /// The worker sorts processes by CPU every second. The list follows
    /// that order except while the pointer is over it: then rows keep
    /// their places, gone processes drop out and new ones go last.
    fn update_process_order(&mut self, model: &Model) {
        if !self.list_hovered {
            self.process_order = model.processes.iter().map(|p| p.pid).collect();
            return;
        }
        let running: HashSet<u32> = model.processes.iter().map(|p| p.pid).collect();
        self.process_order.retain(|pid| running.contains(pid));
        let shown: HashSet<u32> = self.process_order.iter().copied().collect();
        for process in &model.processes {
            if !shown.contains(&process.pid) {
                self.process_order.push(process.pid);
            }
        }
    }
}

/// Picks on the press of the button rather than its release, so the
/// pick takes even when the window is slow to draw the next frame.
fn pressed(row: egui::Response) -> bool {
    row.hovered() && row.ctx.input(|input| input.pointer.primary_pressed())
}

/// The stretch the heap's ROSE column covers, for the header.
fn rise_span(period: Period) -> String {
    match period {
        Period::All | Period::Last(60) => "in the last minute".to_string(),
        Period::Last(seconds) => format!("in the last {seconds} s"),
        Period::Range(..) => "in the picked stretch".to_string(),
    }
}

fn section_title(ui: &mut Ui, title: &str) {
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        ui.label(RichText::new(title).size(11.0).strong().color(TEXT_DIM));
    });
    ui.add_space(2.0);
}

fn side_row(
    ui: &mut Ui,
    selected: bool,
    label: &str,
    detail: &str,
    cpu: Option<f64>,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::click());
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, 0.0, SELECTED);
        painter.rect_stroke(
            rect.shrink(0.5),
            0.0,
            Stroke::new(1.0, ACCENT),
            egui::StrokeKind::Inside,
        );
    } else if response.hovered() {
        painter.rect_filled(rect, 0.0, HOVER);
    }
    let font = FontId::proportional(13.0);
    let name = painter.layout_no_wrap(
        label.to_string(),
        font.clone(),
        if selected { TEXT_BRIGHT } else { TEXT },
    );
    let left = Pos2::new(rect.left() + 20.0, rect.center().y - name.size().y / 2.0);
    let name_width = name.size().x;
    painter.galley(left, name, TEXT);
    painter.text(
        Pos2::new(left.x + name_width, rect.center().y),
        Align2::LEFT_CENTER,
        detail,
        FontId::proportional(11.5),
        TEXT_FAINT,
    );
    if let Some(cpu) = cpu {
        painter.text(
            Pos2::new(rect.right() - 12.0, rect.center().y),
            Align2::RIGHT_CENTER,
            format!("{cpu:.1}%"),
            FontId::monospace(12.0),
            CPU,
        );
    }
    response
}

// ---------------------------------------------------------------------------
// Main area: tabs, charts and the table
// ---------------------------------------------------------------------------

impl App {
    fn main_area(&mut self, ui: &mut Ui, model: &Model) {
        self.tabs(ui, model);
        egui::Frame::new()
            .inner_margin(egui::Margin {
                left: 14,
                right: 14,
                top: 10,
                bottom: 6,
            })
            .show(ui, |ui| {
                if let Some(program) = &model.waiting_for {
                    self.waiting_screen(ui, program, model);
                    return;
                }
                self.caught_banner(ui, model);
                self.charts(ui, model);
                ui.add_space(10.0);
                match model.view {
                    View::Cpu => {
                        if let Some(note) = &model.sampling_note {
                            ui.label(RichText::new(note).color(WARNING));
                            ui.add_space(6.0);
                        }
                        self.cpu_table(ui, model)
                    }
                    View::Heap => self.heap_area(ui, model),
                    View::Waits => self.waits_area(ui, model),
                    View::Threads => self.threads_area(ui, model),
                }
            });
    }

    fn tabs(&self, ui: &mut Ui, model: &Model) {
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 35.0), Sense::hover());
        ui.painter().rect_filled(bar, 0.0, SIDE);
        ui.painter()
            .hline(bar.x_range(), bar.bottom() - 0.5, Stroke::new(1.0, BORDER));

        let mut x = bar.left();
        for (view, title) in [
            (View::Cpu, "CPU"),
            (View::Heap, "Heap memory"),
            (View::Waits, "Waits"),
            (View::Threads, "Threads"),
        ] {
            let galley =
                ui.painter()
                    .layout_no_wrap(title.to_string(), FontId::proportional(13.0), TEXT);
            let rect = Rect::from_min_size(
                Pos2::new(x, bar.top()),
                vec2(galley.size().x + 36.0, bar.height()),
            );
            let response = ui.interact(rect, ui.scope_id().with(title), Sense::click());
            let active = model.view == view;
            let painter = ui.painter();
            painter.rect_filled(rect, 0.0, if active { EDITOR } else { SIDE });
            painter.vline(rect.right(), rect.y_range(), Stroke::new(1.0, BORDER));
            if active {
                painter.hline(rect.x_range(), rect.top() + 0.5, Stroke::new(1.5, ACCENT));
            }
            let dot = match view {
                View::Cpu => CPU,
                View::Heap => HEAP,
                View::Waits => WAIT,
                View::Threads => THREAD,
            };
            painter.circle_filled(Pos2::new(rect.left() + 14.0, rect.center().y), 3.5, dot);
            painter.text(
                Pos2::new(rect.left() + 24.0, rect.center().y),
                Align2::LEFT_CENTER,
                title,
                FontId::proportional(13.0),
                if active { TEXT_BRIGHT } else { TEXT_DIM },
            );
            if response.clicked() {
                self.send(Command::SetView(view));
            }
            x = rect.right();
        }

        // Editor-style actions on the right of the tab bar, right to left:
        // pause, reset, and how much time the table covers.
        let mut right = bar.right() - 8.0;
        // A saved recording that was opened can only be looked at, and
        // nothing can be recorded while waiting for a program to start.
        if model.opened.is_none() && model.waiting_for.is_none() {
            self.recording_actions(ui, bar, &mut right, model);
        }
        right -= 12.0;
        for (period, label, tip) in [
            (Period::Last(5), "5 s", "Only the last 5 seconds"),
            (Period::Last(60), "1 min", "Only the last minute"),
            (
                Period::All,
                "All",
                "Everything since the start or the last reset",
            ),
        ] {
            if bar_action(ui, bar, &mut right, label, model.period == period, tip) {
                self.send(Command::SetPeriod(period));
            }
        }
    }

    /// Pause, Save, Open, Record and Reset, right to left.
    fn recording_actions(&self, ui: &mut Ui, bar: Rect, right: &mut f32, model: &Model) {
        let pause = if model.paused { "Resume" } else { "Pause" };
        if bar_action(
            ui,
            bar,
            right,
            pause,
            model.paused,
            "Freeze the numbers (Space)",
        ) {
            self.send(Command::Pause(!model.paused));
        }
        if bar_action(
            ui,
            bar,
            right,
            "Save",
            false,
            "Save what was recorded to a file, to open later (pdbtop --open)",
        ) && let Some(path) = save_path()
        {
            self.send(Command::Save(path));
        }
        if cfg!(windows)
            && bar_action(
                ui,
                bar,
                right,
                "Open",
                false,
                "Open a saved recording in a new window",
            )
        {
            open_recording();
        }
        if bar_action(
            ui,
            bar,
            right,
            "Record",
            false,
            "Measure without showing anything, then look at the results",
        ) {
            self.send(Command::Record(true));
        }
        if bar_action(
            ui,
            bar,
            right,
            "Reset",
            false,
            "Forget what was counted and start again from now",
        ) {
            self.send(Command::Reset);
        }
    }

    /// All the window shows while measuring only: the time so far and a
    /// way to stop. Nothing else is drawn, so pdbtop stays out of the way
    /// of what it measures.
    fn recording_screen(&self, ui: &mut Ui, model: &Model, start: usize) {
        ui.add_space(ui.available_height() / 3.0);
        ui.vertical_centered(|ui| {
            let (dot, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
            ui.painter()
                .circle_filled(dot.center(), 7.0, Color32::from_rgb(0xe5, 0x48, 0x4d));
            ui.add_space(6.0);
            let what = match &model.selected_name {
                Some(name) => format!("Recording {name}"),
                None => "Recording all processes".to_string(),
            };
            ui.label(RichText::new(what).size(18.0).color(TEXT_BRIGHT));
            ui.label(
                RichText::new(clock(model.history_end.saturating_sub(start)))
                    .size(28.0)
                    .color(TEXT_BRIGHT),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "Only collecting samples. Tables, charts and names are worked out \
                     when you stop.",
                )
                .color(TEXT_DIM),
            );
            ui.add_space(14.0);
            let stop = egui::Button::new(RichText::new("Stop").color(TEXT_BRIGHT)).fill(ACCENT);
            if ui.add(stop).clicked() {
                self.send(Command::Record(false));
            }
        });
    }

    fn cpu_table(&mut self, ui: &mut Ui, model: &Model) {
        let fixed = [
            Column::new("TOTAL %", 130.0, true),
            Column::new("PROCESS %", 80.0, true),
            Column::new("FUNCTION", 0.0, false),
            Column::new("SOURCE", 230.0, false),
            Column::new("MODULE", 150.0, false),
            Column::new("PROCESS", 150.0, false),
        ];
        let max = model
            .cpu_rows
            .first()
            .map_or(1.0, |row| row.total_percent.max(0.01));
        let row_at = |index: usize| {
            let row = &model.cpu_rows[index];
            TableRow {
                key: RowKey {
                    pid: row.pid,
                    function: row.function.clone(),
                    module: row.module.clone(),
                    virtual_alloc: false,
                },
                bar: Some((row.total_percent / max, CPU)),
                trend: Vec::new(),
                cells: vec![
                    format!("{:.2}", row.total_percent),
                    format!("{:.1}", row.process_percent),
                    row.function.clone(),
                    source_text(&row.file, row.line),
                    row.module.clone(),
                    format!("{} ({})", row.process, row.pid),
                ],
            }
        };
        if model.cpu_rows.is_empty() {
            empty_note(ui, "Waiting for samples...");
            return;
        }
        if let Some(key) = table(
            ui,
            "cpu",
            &fixed,
            model.cpu_rows.len(),
            model.row.as_ref(),
            row_at,
        ) {
            self.send(Command::SelectRow(Some(key)));
        }
    }

    fn heap_area(&mut self, ui: &mut Ui, model: &Model) {
        let Some(heap_pid) = model.heap_pid else {
            self.heap_start_card(ui, model);
            return;
        };
        let process = model.processes.iter().find(|p| p.pid == heap_pid);
        let name = model.heap_name.as_str();
        let bits = match process {
            Some(p) if p.is_32_bit => ", 32-bit",
            Some(_) => "",
            None => ", exited",
        };
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(byte_size(model.heap_held))
                    .size(18.0)
                    .color(HEAP)
                    .strong(),
            );
            ui.label(
                RichText::new(format!(
                    "held by {name} ({heap_pid}{bits}), allocated since recording started"
                ))
                .color(TEXT_DIM),
            );
            ui.label(
                RichText::new(format!(
                    "rose {} {}",
                    byte_change(model.heap_growth),
                    rise_span(model.period)
                ))
                .color(if model.heap_growth > 0 {
                    WARNING
                } else {
                    TEXT_DIM
                }),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if model.opened.is_none() && ui.button("Stop recording").clicked() {
                    self.send(Command::TrackHeap(false));
                }
                ui.add_space(12.0);
                // Right to left: the last one added is shown first.
                if ui
                    .selectable_label(model.heap_by_growth, "Rose most")
                    .on_hover_text(
                        "Functions whose memory rose the most, at its highest, in the \
                         stretch picked on the chart, or in the last minute when \
                         everything is shown. Drag across the memory chart around a \
                         spike to see which code took the memory.",
                    )
                    .clicked()
                {
                    self.send(Command::HeapByGrowth(true));
                }
                if ui
                    .selectable_label(!model.heap_by_growth, "Most held")
                    .clicked()
                {
                    self.send(Command::HeapByGrowth(false));
                }
                ui.label(RichText::new("Sort:").color(TEXT_DIM));
            });
        });
        if model.heap_dropped > 0 {
            ui.label(
                RichText::new(format!(
                    "{} allocations not tracked: limit reached",
                    model.heap_dropped
                ))
                .color(WARNING)
                .small(),
            );
        }
        ui.add_space(6.0);

        let columns = [
            Column::new("HELD", 120.0, true),
            Column::new("ROSE", 100.0, true),
            Column::new(TREND, 110.0, false),
            Column::new("BLOCKS", 80.0, true),
            Column::new("AVG SIZE", 90.0, true),
            Column::new("FROM", 100.0, false),
            Column::new("FUNCTION", 0.0, false),
            Column::new("SOURCE", 230.0, false),
            Column::new("MODULE", 150.0, false),
        ];
        let max = model
            .heap_rows
            .iter()
            .map(|row| row.live_bytes)
            .max()
            .map_or(1.0, |bytes| bytes.max(1) as f64);
        let row_at = |index: usize| {
            let row = &model.heap_rows[index];
            TableRow {
                key: RowKey {
                    pid: row.pid,
                    function: row.function.clone(),
                    module: row.module.clone(),
                    virtual_alloc: row.virtual_alloc,
                },
                bar: Some((row.live_bytes as f64 / max, HEAP)),
                trend: model.heap_trends.get(index).cloned().unwrap_or_default(),
                cells: vec![
                    byte_size(row.live_bytes),
                    byte_change(row.growth),
                    String::new(),
                    row.live_blocks.to_string(),
                    byte_size(row.live_bytes / row.live_blocks.max(1)),
                    if row.virtual_alloc {
                        "VirtualAlloc"
                    } else {
                        "heap"
                    }
                    .to_string(),
                    row.function.clone(),
                    source_text(&row.file, row.line),
                    row.module.clone(),
                ],
            }
        };
        if model.heap_rows.is_empty() {
            let note = model.heap_note.as_deref();
            empty_note(ui, note.unwrap_or("Waiting for the first allocations..."));
            self.heap_from_start(ui, model, name);
            return;
        }
        if let Some(key) = table(
            ui,
            "heap",
            &columns,
            model.heap_rows.len(),
            model.row.as_ref(),
            row_at,
        ) {
            self.send(Command::SelectRow(Some(key)));
        }
    }

    /// When no heap event arrives at all, offers to record the program
    /// from its next start, which works on every Windows 10.
    fn heap_from_start(&mut self, ui: &mut Ui, model: &Model, name: &str) {
        if model.opened.is_some() || model.waiting_for.is_some() || !model.heap_silent {
            return;
        }
        ui.add_space(10.0);
        indented(ui, |ui| {
            ui.label(
                RichText::new(
                    "Some Windows 10 versions do not pass heap recording on to a \
                     program that is already running. Windows can trace the program \
                     from its next start instead. pdbtop turns that on now and turns \
                     it off when it closes.",
                )
                .color(TEXT_DIM),
            );
            ui.add_space(6.0);
            let button = egui::Button::new(
                RichText::new(format!("Record {name} from its next start")).color(TEXT_BRIGHT),
            )
            .fill(ACCENT);
            if ui.add(button).clicked() {
                self.send(Command::WaitForStart(Some(name.to_string())));
            }
        });
    }

    /// While waiting for a program to start: only that, with a way to
    /// stop waiting. Nothing can be recorded until the program runs.
    fn waiting_screen(&self, ui: &mut Ui, program: &str, model: &Model) {
        ui.add_space(ui.available_height() / 4.0);
        ui.vertical_centered(|ui| {
            waiting_dots(ui, 40.0);
            ui.add_space(14.0);
            ui.label(
                RichText::new(format!("Waiting for {program} to start"))
                    .size(20.0)
                    .color(TEXT_BRIGHT),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Start the program now. The moment it starts, pdbtop picks it and \
                     records its CPU and heap memory from its first moment.",
                )
                .color(TEXT_DIM),
            );
            // What could not be set up is lost once the program starts.
            if let Some(error) = &model.heap_error {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("Heap memory will not be recorded: {error}"))
                        .color(WARNING),
                );
            }
            ui.add_space(16.0);
            if pressed(ui.button("Cancel")) {
                self.send(Command::WaitForStart(None));
            }
        });
    }

    /// For a few seconds after the program waited for has started.
    fn caught_banner(&mut self, ui: &mut Ui, model: &Model) {
        const SHOWN: Duration = Duration::from_secs(15);
        let Some(caught) = &model.caught else {
            return;
        };
        let since = match &self.caught_shown {
            Some((shown, since)) if shown == caught => *since,
            _ => {
                self.caught_shown = Some((caught.clone(), Instant::now()));
                Instant::now()
            }
        };
        if since.elapsed() > SHOWN {
            return;
        }
        let (program, pid) = caught;
        egui::Frame::new()
            .fill(SIDE)
            .stroke(Stroke::new(1.0, GOOD))
            .corner_radius(4)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("●").color(GOOD));
                    ui.label(
                        RichText::new(format!(
                            "{program} started ({pid}). Recording its CPU and heap memory \
                             from its start."
                        ))
                        .color(TEXT_BRIGHT),
                    );
                });
            });
        ui.add_space(10.0);
        ui.ctx().request_repaint_after(SHOWN);
    }

    fn waits_area(&mut self, ui: &mut Ui, model: &Model) {
        let Some(wait_pid) = model.wait_pid else {
            self.waits_start_card(ui, model);
            return;
        };
        let name = model
            .processes
            .iter()
            .find(|p| p.pid == wait_pid)
            .map_or("process", |p| p.name.as_str());
        let total: u64 = model.wait_rows.iter().map(|r| r.stats.total).sum();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(duration_text(total))
                    .size(18.0)
                    .color(WAIT)
                    .strong(),
            );
            ui.label(
                RichText::new(format!(
                    "spent waiting by the threads of {name} ({wait_pid})"
                ))
                .color(TEXT_DIM),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if model.opened.is_none() && ui.button("Stop recording").clicked() {
                    self.send(Command::TrackWaits(false));
                }
            });
        });
        ui.add_space(6.0);

        let columns = [
            Column::new("WAITED", 130.0, true),
            Column::new("COUNT", 70.0, true),
            Column::new("LONGEST", 90.0, true),
            Column::new("KIND", 170.0, false),
            Column::new("FUNCTION", 0.0, false),
            Column::new("SOURCE", 230.0, false),
            Column::new("MODULE", 150.0, false),
        ];
        let max = model
            .wait_rows
            .first()
            .map_or(1.0, |row| row.stats.total.max(1) as f64);
        let row_at = |index: usize| {
            let row = &model.wait_rows[index];
            TableRow {
                key: RowKey {
                    pid: row.pid,
                    function: row.function.clone(),
                    module: row.module.clone(),
                    virtual_alloc: false,
                },
                bar: Some((row.stats.total as f64 / max, WAIT)),
                trend: Vec::new(),
                cells: vec![
                    duration_text(row.stats.total),
                    row.stats.count.to_string(),
                    duration_text(row.stats.longest),
                    row.kind.to_string(),
                    row.function.clone(),
                    source_text(&row.file, row.line),
                    row.module.clone(),
                ],
            }
        };
        if model.wait_rows.is_empty() {
            empty_note(
                ui,
                "No waits yet. They show up a few seconds after they happen.",
            );
            return;
        }
        if let Some(key) = table(
            ui,
            "waits",
            &columns,
            model.wait_rows.len(),
            model.row.as_ref(),
            row_at,
        ) {
            self.send(Command::SelectRow(Some(key)));
        }
    }

    fn threads_area(&mut self, ui: &mut Ui, model: &Model) {
        if model.selected.is_none() {
            empty_note(ui, "Pick a process on the left to see its threads.");
            return;
        }
        let recording = model.wait_pid.is_some() && model.wait_pid == model.selected;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("{} threads", model.thread_count))
                    .size(18.0)
                    .color(THREAD)
                    .strong(),
            );
            let shown = match model.period {
                Period::All => String::new(),
                Period::Last(seconds) => format!("  ·  map shows the last {seconds} s"),
                Period::Range(..) => "  ·  map shows the picked stretch".to_string(),
            };
            ui.label(
                RichText::new(format!("now, at most {} so far{shown}", model.thread_peak))
                    .color(TEXT_DIM),
            )
            .on_hover_text("Drag across the threads chart to look at only that stretch");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if recording {
                    if model.opened.is_none() && ui.button("Stop recording").clicked() {
                        self.send(Command::TrackWaits(false));
                    }
                } else if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Record running and waiting").color(TEXT_BRIGHT),
                        )
                        .fill(ACCENT),
                    )
                    .on_hover_text(
                        "Records every context switch of this process, like the Waits view. \
                         Costs the machine a few percent of CPU.",
                    )
                    .clicked()
                {
                    self.send(Command::TrackWaits(true));
                }
                ui.add_space(12.0);
                if ui.selectable_label(self.thread_table, "Table").clicked() {
                    self.thread_table = true;
                }
                if ui.selectable_label(!self.thread_table, "Map").clicked() {
                    self.thread_table = false;
                }
            });
        });
        if let Some(error) = &model.wait_error {
            ui.label(RichText::new(error).color(WARNING));
        }
        ui.add_space(6.0);
        if !self.thread_table {
            if model.thread_rows.is_empty() {
                empty_note(ui, "No threads seen yet.");
                return;
            }
            let selected = model
                .row
                .as_ref()
                .filter(|key| key.module == "thread")
                .and_then(|key| key.function.parse().ok());
            let pid = model.selected.unwrap_or(0);
            if let Some(tid) =
                self.thread_map
                    .show(ui, &model.thread_rows, &model.wake_links, selected)
            {
                self.send(Command::SelectRow(Some(RowKey {
                    pid,
                    function: tid.to_string(),
                    module: "thread".to_string(),
                    virtual_alloc: false,
                })));
            }
            return;
        }

        let columns = [
            Column::new("CPU %", 110.0, true),
            Column::new("RUNNING", 90.0, true),
            Column::new("WAITING", 90.0, true),
            Column::new("WAITS", 70.0, true),
            Column::new("THREAD", 0.0, false),
            Column::new("STARTED IN", 260.0, false),
            Column::new("WHAT IT DOES", 280.0, false),
        ];
        let max = model
            .thread_rows
            .iter()
            .map(|row| row.cpu_percent)
            .fold(1.0, f64::max);
        let dash = |value: u64, text: String| {
            if recording || value > 0 {
                text
            } else {
                "-".to_string()
            }
        };
        let row_at = |index: usize| {
            let row = &model.thread_rows[index];
            TableRow {
                key: RowKey {
                    pid: model.selected.unwrap_or(0),
                    function: row.tid.to_string(),
                    module: "thread".to_string(),
                    virtual_alloc: false,
                },
                bar: Some((row.cpu_percent / max, THREAD)),
                trend: Vec::new(),
                cells: vec![
                    dash(row.stats.running, format!("{:.1}", row.cpu_percent)),
                    dash(row.stats.running, duration_text(row.stats.running)),
                    dash(row.stats.waiting, duration_text(row.stats.waiting)),
                    dash(row.stats.waits, row.stats.waits.to_string()),
                    row.label(),
                    row.start.as_ref().map_or(String::new(), |start| {
                        format!(
                            "{}  {}",
                            start.function,
                            source_text(&start.file, start.line)
                        )
                    }),
                    row.doing.clone(),
                ],
            }
        };
        if model.thread_rows.is_empty() {
            empty_note(ui, "No threads seen yet.");
            return;
        }
        if let Some(key) = table(
            ui,
            "threads",
            &columns,
            model.thread_rows.len(),
            model.row.as_ref(),
            row_at,
        ) {
            self.send(Command::SelectRow(Some(key)));
        }
    }

    fn waits_start_card(&self, ui: &mut Ui, model: &Model) {
        start_card(
            ui,
            model,
            "Where do threads wait, and who holds them up?",
            "pdbtop records every time a thread of one process stops to wait: on a lock, \
             a condition variable, a sleep or the disk. Click a row to see the code that \
             woke it, which for a lock is the code that held it.",
            "Windows takes a call stack on every context switch while recording, which \
             costs the whole machine a few percent of CPU.",
            &model.wait_error,
            || self.send(Command::TrackWaits(true)),
        );
    }

    fn heap_start_card(&self, ui: &mut Ui, model: &Model) {
        start_card(
            ui,
            model,
            "Which code holds heap memory?",
            "pdbtop records every allocation of one process with its call stack and \
             shows the functions whose memory is still held.",
            "Only memory allocated after you start is counted. The process runs \
             slower while recording.",
            &model.heap_error,
            || self.send(Command::TrackHeap(true)),
        );
    }
}

/// The card shown before a recording starts: what it does, what it costs,
/// and a start button.
fn start_card(
    ui: &mut Ui,
    model: &Model,
    title: &str,
    what: &str,
    cost: &str,
    error: &Option<String>,
    start: impl FnOnce(),
) {
    ui.add_space(30.0);
    ui.vertical_centered(|ui| {
        egui::Frame::new()
            .fill(SIDE)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(6)
            .inner_margin(24)
            .show(ui, |ui| {
                ui.set_max_width(520.0);
                ui.label(RichText::new(title).size(17.0).color(TEXT_BRIGHT));
                ui.add_space(8.0);
                ui.label(what);
                ui.add_space(4.0);
                ui.label(RichText::new(cost).color(TEXT_DIM));
                ui.add_space(14.0);
                match (model.selected, &model.selected_name) {
                    (Some(_), Some(name)) => {
                        let button = egui::Button::new(
                            RichText::new(format!("Start recording {name}")).color(TEXT_BRIGHT),
                        )
                        .fill(ACCENT);
                        if ui.add(button).clicked() {
                            start();
                        }
                    }
                    _ => {
                        ui.label(RichText::new("Pick a process on the left first.").color(WARNING));
                    }
                }
                if let Some(error) = error {
                    ui.add_space(8.0);
                    ui.label(RichText::new(error).color(WARNING));
                }
            });
    });
}

struct Column {
    title: &'static str,
    /// 0 means "take the space left".
    width: f32,
    right: bool,
}

impl Column {
    const fn new(title: &'static str, width: f32, right: bool) -> Self {
        Column {
            title,
            width,
            right,
        }
    }
}

struct TableRow {
    key: RowKey,
    /// A bar behind the first cell: (fraction of the largest, color).
    bar: Option<(f64, Color32)>,
    /// Points for the line drawn in the TREND column, oldest first.
    trend: Vec<f32>,
    cells: Vec<String>,
}

/// Draws a table of `count` rows, made by `row_at`, and returns the row
/// the user clicked.
fn table(
    ui: &mut Ui,
    id: &str,
    columns: &[Column],
    count: usize,
    selected: Option<&RowKey>,
    row_at: impl Fn(usize) -> TableRow,
) -> Option<RowKey> {
    let width = ui.available_width();
    let fixed: f32 = columns.iter().map(|c| c.width).sum();
    // On a narrow window the fixed columns shrink so every column stays
    // visible; the function column keeps at least MIN_FLEX.
    const MIN_FLEX: f32 = 160.0;
    let shrink = ((width - MIN_FLEX) / fixed).min(1.0);
    let flex = (width - fixed * shrink).max(MIN_FLEX);
    let widths: Vec<f32> = columns
        .iter()
        .map(|c| {
            if c.width == 0.0 {
                flex
            } else {
                c.width * shrink
            }
        })
        .collect();

    let (header, _) = ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::hover());
    paint_cells(ui, header, columns, &widths, |index| {
        (
            columns[index].title.to_string(),
            TEXT_DIM,
            FontId::proportional(11.0),
        )
    });
    ui.painter()
        .hline(header.x_range(), header.bottom(), Stroke::new(1.0, BORDER));

    let mut clicked = None;
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .show_rows(ui, ROW_HEIGHT, count, |ui, range| {
            // Only the rows on screen are made, so a table with thousands
            // of rows costs no more to draw than one that fits.
            for row in range.map(&row_at) {
                let (rect, response) =
                    ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::click());
                let is_selected = selected == Some(&row.key);
                let painter = ui.painter();
                if is_selected {
                    painter.rect_filled(rect, 0.0, SELECTED);
                } else if response.hovered() {
                    painter.rect_filled(rect, 0.0, HOVER);
                }
                if let Some((fraction, color)) = row.bar {
                    let bar_width = (widths[0] - 16.0) * fraction.clamp(0.0, 1.0) as f32;
                    let bar = Rect::from_min_size(
                        Pos2::new(rect.left() + 8.0, rect.center().y - 6.0),
                        vec2(bar_width.max(1.0), 12.0),
                    );
                    painter.rect_filled(bar, 2.0, color.gamma_multiply(0.35));
                }
                paint_cells(ui, rect, columns, &widths, |index| {
                    let color = match columns[index].title {
                        "FUNCTION" => FUNCTION,
                        "SOURCE" | "MODULE" => TEXT_DIM,
                        _ => TEXT,
                    };
                    (row.cells[index].clone(), color, FontId::monospace(12.5))
                });
                if let Some(index) = columns.iter().position(|c| c.title == TREND) {
                    let left: f32 = widths[..index].iter().sum();
                    let cell = Rect::from_min_size(
                        Pos2::new(rect.left() + left + 8.0, rect.top() + 4.0),
                        vec2(widths[index] - 16.0, rect.height() - 8.0),
                    );
                    trend_line(ui.painter(), cell, &row.trend);
                }
                if response.clicked() {
                    clicked = Some(row.key.clone());
                }
            }
        });
    clicked
}

/// Title of the column that shows a line instead of text.
const TREND: &str = "LAST 10 MIN";

/// A small line of the points, scaled to the largest, in `cell`.
fn trend_line(painter: &egui::Painter, cell: Rect, points: &[f32]) {
    let top = points.iter().copied().fold(0.0, f32::max);
    if points.len() < 2 || top <= 0.0 {
        return;
    }
    let step = cell.width() / (points.len() - 1) as f32;
    let line: Vec<Pos2> = points
        .iter()
        .enumerate()
        .map(|(index, value)| {
            Pos2::new(
                cell.left() + step * index as f32,
                cell.bottom() - cell.height() * value / top,
            )
        })
        .collect();
    painter.add(egui::Shape::line(line, Stroke::new(1.2, HEAP)));
}

fn paint_cells(
    ui: &Ui,
    rect: Rect,
    columns: &[Column],
    widths: &[f32],
    cell: impl Fn(usize) -> (String, Color32, FontId),
) {
    let mut x = rect.left();
    for (index, column) in columns.iter().enumerate() {
        let cell_rect = Rect::from_min_max(
            Pos2::new(x + 8.0, rect.top()),
            Pos2::new(x + widths[index] - 8.0, rect.bottom()),
        );
        let (text, color, font) = cell(index);
        let painter = ui.painter().with_clip_rect(cell_rect);
        let (pos, align) = if column.right {
            (
                Pos2::new(cell_rect.right(), rect.center().y),
                Align2::RIGHT_CENTER,
            )
        } else {
            (
                Pos2::new(cell_rect.left(), rect.center().y),
                Align2::LEFT_CENTER,
            )
        };
        painter.text(pos, align, text, font, color);
        x += widths[index];
    }
}

impl App {
    /// The CPU and memory charts. Dragging across either picks a stretch
    /// of time for the table.
    fn charts(&mut self, ui: &mut Ui, model: &Model) {
        let width = ui.available_width();
        let gap = 12.0;
        let half = (width - gap) / 2.0;
        let mut picked = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            let title = match &model.selected_name {
                Some(name) => format!(
                    "CPU  ·  machine {:.0}%  ·  {name}",
                    last(&model.busy_history)
                ),
                None => format!("CPU  ·  machine {:.0}%", last(&model.busy_history)),
            };
            let series = [
                (&model.busy_history, MACHINE),
                (&model.process_history, CPU),
            ];
            let chart = Chart {
                title: &title,
                series: &series,
                top: 100.0,
                unit: "%",
            };
            picked = picked.or(chart.show(ui, half, model, &mut self.drag_from));
            if model.view == View::Threads {
                let title = format!(
                    "Threads  ·  {} now  ·  peak {}",
                    model.thread_count, model.thread_peak
                );
                let series = [(&model.thread_history, THREAD)];
                let chart = Chart {
                    title: &title,
                    series: &series,
                    top: model.thread_history.iter().copied().fold(4.0, f32::max) * 1.25,
                    unit: "",
                };
                picked = picked.or(chart.show(ui, half, model, &mut self.drag_from));
                return;
            }
            // While the heap is recorded its own line shows, so a spike in
            // it can be picked even when private bytes hardly move.
            let heap = model.heap_pid.is_some() && model.view == View::Heap;
            let shown = if heap {
                &model.heap_history
            } else {
                &model.memory_history
            };
            let (title, top) = match (heap, model.private_bytes) {
                (true, _) => (
                    format!("Heap held  ·  {}", byte_size(model.heap_held)),
                    shown.iter().copied().fold(1.0, f32::max) * 1.25,
                ),
                (false, Some(bytes)) => (
                    format!("Memory  ·  {} private", byte_size(bytes)),
                    shown.iter().copied().fold(1.0, f32::max) * 1.25,
                ),
                (false, None) => ("Memory  ·  pick a process".to_string(), 1.0),
            };
            let series = [(shown, HEAP)];
            let chart = Chart {
                title: &title,
                series: &series,
                top,
                unit: " MB",
            };
            picked = picked.or(chart.show(ui, half, model, &mut self.drag_from));
        });
        if let Some(period) = picked {
            self.send(Command::SetPeriod(period));
        }
    }
}

struct Chart<'a> {
    title: &'a str,
    series: &'a [(&'a std::collections::VecDeque<f32>, Color32)],
    top: f32,
    unit: &'a str,
}

impl Chart<'_> {
    /// Draws the chart, one point per second, the newest on the right.
    /// Returns the stretch the user dragged across, if they just did.
    fn show(
        &self,
        ui: &mut Ui,
        width: f32,
        model: &Model,
        drag_from: &mut Option<usize>,
    ) -> Option<Period> {
        let (rect, response) = ui.allocate_exact_size(vec2(width, CHART_HEIGHT), Sense::drag());
        let response = response.on_hover_text("Drag across the chart to look at only that stretch");
        let painter = ui.painter();
        painter.rect(
            rect,
            4.0,
            SIDE,
            Stroke::new(1.0, BORDER),
            egui::StrokeKind::Inside,
        );
        painter.text(
            rect.left_top() + vec2(10.0, 8.0),
            Align2::LEFT_TOP,
            self.title,
            FontId::proportional(12.0),
            TEXT_DIM,
        );
        painter.text(
            rect.right_top() + vec2(-10.0, 8.0),
            Align2::RIGHT_TOP,
            format!("{:.0}{}", self.top, self.unit),
            FontId::monospace(10.5),
            TEXT_FAINT,
        );

        let plot = Rect::from_min_max(
            rect.left_top() + vec2(10.0, 28.0),
            rect.right_bottom() - vec2(10.0, 8.0),
        );
        for fraction in [0.0, 0.5, 1.0] {
            let y = plot.bottom() - plot.height() * fraction;
            painter.hline(
                plot.x_range(),
                y,
                Stroke::new(1.0, Color32::from_rgb(0x2a, 0x2a, 0x2a)),
            );
        }

        // Slot k (0 on the left) shows second `first + k`, counted from
        // the start of pdbtop; the newest second is on the right. The chart
        // fills up over the first minute, then widens to the whole history.
        let slots = model.history_end.clamp(60, HISTORY_SECONDS) as f32;
        let first = model.history_end as f32 - slots;
        let x_of =
            |second: usize| plot.left() + plot.width() * (second as f32 - first) / (slots - 1.0);
        let second_at = |x: f32| {
            let slot = ((x - plot.left()) / plot.width() * (slots - 1.0)).round();
            (first + slot.clamp(0.0, slots - 1.0)).max(0.0) as usize
        };

        let mut picked = None;
        if let Some(pointer) = response.interact_pointer_pos() {
            if response.drag_started() {
                *drag_from = Some(second_at(pointer.x));
            }
            if let Some(from) = *drag_from {
                let to = second_at(pointer.x);
                shade(painter, plot, x_of(from.min(to)), x_of(from.max(to)));
                if response.drag_stopped() {
                    if from != to {
                        picked = Some(Period::Range(from.min(to), from.max(to)));
                    }
                    *drag_from = None;
                }
            }
        } else if let Period::Range(from, to) = model.period {
            shade(painter, plot, x_of(from), x_of(to));
        }

        for (history, color) in self.series {
            if history.len() < 2 {
                continue;
            }
            let shown = history.len().min(slots as usize);
            let start = slots - shown as f32;
            let points: Vec<Pos2> = history
                .iter()
                .skip(history.len() - shown)
                .enumerate()
                .map(|(index, value)| {
                    let x = plot.left() + plot.width() * (start + index as f32) / (slots - 1.0);
                    let y = plot.bottom() - plot.height() * (value / self.top).clamp(0.0, 1.0);
                    Pos2::new(x, y)
                })
                .collect();
            painter.add(egui::Shape::line(points, Stroke::new(1.5, *color)));
        }
        picked
    }
}

/// Marks the picked stretch on a chart.
fn shade(painter: &egui::Painter, plot: Rect, left: f32, right: f32) {
    let left = left.clamp(plot.left(), plot.right());
    let right = right.clamp(plot.left(), plot.right()).max(left + 2.0);
    let area = Rect::from_x_y_ranges(left..=right, plot.y_range());
    painter.rect_filled(area, 0.0, ACCENT.gamma_multiply(0.25));
    painter.vline(left, plot.y_range(), Stroke::new(1.0, ACCENT));
    painter.vline(right, plot.y_range(), Stroke::new(1.0, ACCENT));
}

fn last(history: &std::collections::VecDeque<f32>) -> f32 {
    history.back().copied().unwrap_or(0.0)
}

// ---------------------------------------------------------------------------
// Bottom panel: call stacks and source
// ---------------------------------------------------------------------------

impl App {
    fn details(&mut self, ui: &mut Ui, model: &Model) {
        // Drag the line between the two to give the source more room.
        let stacks_width = (ui.available_width() * 0.38).max(260.0);
        egui::Panel::left("stacks")
            .default_size(stacks_width)
            .size_range(160.0..=(ui.available_width() - 200.0).max(160.0))
            .frame(egui::Frame::new().fill(EDITOR))
            .show(ui, |ui| {
                let tabs = match model.view {
                    View::Waits => ["WOKEN BY", "WAITING STACKS"],
                    View::Threads => ["WOKEN BY", "WAKES"],
                    _ => ["CALL STACKS", "STACK FRAME"],
                };
                let active = usize::from(self.show_frame);
                if let Some(tab) = panel_tabs(ui, &tabs, active, "") {
                    self.show_frame = tab == 1;
                }
                match (model.view, self.show_frame) {
                    (View::Threads, false) => {
                        self.call_stacks(ui, model, &model.wakers, "Woken by")
                    }
                    (View::Threads, true) => self.call_stacks(ui, model, &model.paths, "Wakes"),
                    (View::Waits, false) => self.call_stacks(ui, model, &model.wakers, "Woken by"),
                    (View::Waits, true) => self.call_stacks(ui, model, &model.paths, "Path"),
                    (_, false) => self.call_stacks(ui, model, &model.paths, "Path"),
                    (_, true) => stack_frame_view(ui, model),
                }
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(EDITOR))
            .show(ui, |ui| {
                let path = model
                    .source
                    .as_ref()
                    .map_or(String::new(), |s| s.path.clone());
                panel_tabs(ui, &["SOURCE"], 0, &path);
                self.source_view(ui, model);
            });
    }

    fn call_stacks(&mut self, ui: &mut Ui, model: &Model, paths: &[PathView], label: &str) {
        if model.row.is_none() {
            empty_note(ui, "Click a row to see how the program got there.");
            return;
        }
        // Scrolls sideways too, so a long function name never stops the
        // line to the source view from being dragged.
        egui::ScrollArea::both()
            .id_salt("stacks")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (index, path) in paths.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new(format!("{label} {}", index + 1))
                                .color(TEXT_BRIGHT)
                                .strong(),
                        );
                        ui.label(RichText::new(&path.amount).color(TEXT_DIM));
                    });
                    if let Some(inside) = &path.inside {
                        ui.horizontal(|ui| {
                            ui.add_space(24.0);
                            ui.label(RichText::new(inside).color(TEXT_DIM).italics())
                                .on_hover_text(
                                    "Windows or runtime code that your function called. \
                                     Its time is counted under your function.",
                                );
                        });
                    }
                    for frame in &path.frames {
                        let selected = model.frame.as_ref() == Some(frame);
                        if frame_row(ui, frame, selected).clicked() {
                            self.send(Command::ShowFrame(frame.clone()));
                        }
                    }
                    ui.add_space(6.0);
                }
            });
    }

    fn source_view(&mut self, ui: &mut Ui, model: &Model) {
        let Some(source) = &model.source else {
            empty_note(ui, "The selected line shows up here.");
            return;
        };
        let lines = match &source.lines {
            Ok(lines) => lines,
            Err(message) => {
                empty_note(ui, message);
                return;
            }
        };
        let position = (source.path.clone(), source.line);
        let jump = self.scrolled_to.as_ref() != Some(&position);
        egui::ScrollArea::both()
            .id_salt("source")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for line in lines {
                    let width = ui.available_width().max(600.0);
                    let (rect, _) = ui.allocate_exact_size(vec2(width, 19.0), Sense::hover());
                    let hot = line.number == source.line;
                    let painter = ui.painter();
                    if hot {
                        painter.rect_filled(rect, 0.0, HOT_LINE);
                        painter.rect_filled(
                            Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
                            0.0,
                            CPU,
                        );
                        if jump {
                            ui.scroll_to_rect(rect, Some(Align::Center));
                        }
                    }
                    painter.text(
                        Pos2::new(rect.left() + 52.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        line.number.to_string(),
                        FontId::monospace(12.5),
                        if hot { TEXT_BRIGHT } else { TEXT_FAINT },
                    );
                    painter.text(
                        Pos2::new(rect.left() + 70.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        &line.text,
                        FontId::monospace(12.5),
                        if hot { TEXT_BRIGHT } else { TEXT },
                    );
                }
            });
        if jump {
            self.scrolled_to = Some(position);
        }
    }
}

/// A panel header like an editor's bottom panel: tab titles with the
/// active one underlined, and a dim detail text after them. Returns the
/// tab that was clicked.
fn panel_tabs(ui: &mut Ui, tabs: &[&str], active: usize, detail: &str) -> Option<usize> {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
    let mut clicked = None;
    let mut x = rect.left() + 12.0;
    for (index, title) in tabs.iter().enumerate() {
        let color = if index == active {
            TEXT_BRIGHT
        } else {
            TEXT_DIM
        };
        let galley =
            ui.painter()
                .layout_no_wrap(title.to_string(), FontId::proportional(11.0), color);
        let width = galley.size().x;
        let tab = Rect::from_min_max(
            Pos2::new(x, rect.top()),
            Pos2::new(x + width, rect.bottom()),
        );
        let response = ui.interact(
            tab,
            ui.scope_id().with(("panel tab", *title)),
            Sense::click(),
        );
        if response.clicked() {
            clicked = Some(index);
        }
        let painter = ui.painter();
        painter.galley(
            Pos2::new(x, rect.center().y - galley.size().y / 2.0),
            galley,
            color,
        );
        if index == active {
            painter.hline(tab.x_range(), rect.bottom() - 1.0, Stroke::new(1.0, ACCENT));
        }
        x += width + 20.0;
    }
    ui.painter()
        .with_clip_rect(rect.shrink2(vec2(12.0, 0.0)))
        .text(
            Pos2::new(x + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            detail,
            FontId::proportional(11.5),
            TEXT_FAINT,
        );
    clicked
}

/// The selected function's stack frame: its size per call and the
/// variables that take the space, largest first.
fn stack_frame_view(ui: &mut Ui, model: &Model) {
    let Some(row) = &model.row else {
        empty_note(
            ui,
            "Click a row to see what one call of that function puts on the stack.",
        );
        return;
    };
    let Some(frame) = &model.stack_frame else {
        empty_note(ui, "No stack information for this function.");
        return;
    };
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.add_space(12.0);
        ui.label(RichText::new(&row.function).monospace().color(FUNCTION));
        let text = match frame.frame_bytes {
            Some(bytes) => format!("uses {} of stack per call", byte_size(bytes)),
            None => "stack size unknown (32-bit code)".to_string(),
        };
        ui.label(RichText::new(text).color(TEXT_BRIGHT));
    });
    ui.add_space(6.0);
    if frame.variables.is_empty() {
        empty_note(
            ui,
            "No variables found. The PDB may be missing, or the build was optimized so \
             much that nothing is kept on the stack.",
        );
        return;
    }

    let largest = frame
        .frame_bytes
        .unwrap_or(0)
        .max(frame.variables[0].size)
        .max(1);
    egui::ScrollArea::vertical()
        .id_salt("frame")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for variable in &frame.variables {
                let width = ui.available_width();
                let (rect, response) =
                    ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::hover());
                let painter = ui.painter();
                if response.hovered() {
                    painter.rect_filled(rect, 0.0, HOVER);
                }
                let fraction = variable.size as f32 / largest as f32;
                let bar = Rect::from_min_size(
                    Pos2::new(rect.left() + 12.0, rect.center().y - 6.0),
                    vec2((64.0 * fraction).max(1.0), 12.0),
                );
                painter.rect_filled(bar, 2.0, CPU.gamma_multiply(0.35));
                painter.text(
                    Pos2::new(rect.left() + 136.0, rect.center().y),
                    Align2::RIGHT_CENTER,
                    byte_size(variable.size),
                    FontId::monospace(12.5),
                    TEXT,
                );
                let name = painter.layout_no_wrap(
                    variable.name.clone(),
                    FontId::monospace(12.5),
                    TEXT_BRIGHT,
                );
                let name_width = name.size().x;
                painter.galley(
                    Pos2::new(rect.left() + 150.0, rect.center().y - name.size().y / 2.0),
                    name,
                    TEXT_BRIGHT,
                );
                let mut detail = variable.type_name.clone();
                if variable.parameter {
                    detail.push_str("  parameter");
                }
                if variable.in_register {
                    detail.push_str("  in a register");
                }
                painter.with_clip_rect(rect).text(
                    Pos2::new(rect.left() + 162.0 + name_width, rect.center().y),
                    Align2::LEFT_CENTER,
                    detail,
                    FontId::monospace(12.0),
                    TEXT_FAINT,
                );
            }
            ui.add_space(8.0);
            indented(ui, |ui| {
                ui.label(
                    RichText::new(
                        "The frame size comes from the binary and is exact. Variables come \
                         from the PDB; optimized builds keep some in registers or drop them, \
                         and the rest of the frame is saved registers and temporaries.",
                    )
                    .small()
                    .color(TEXT_FAINT),
                );
            });
        });
}

fn frame_row(ui: &mut Ui, frame: &Location, selected: bool) -> egui::Response {
    let function =
        ui.painter()
            .layout_no_wrap(frame.function.clone(), FontId::monospace(12.5), FUNCTION);
    let function_width = function.size().x;
    let source = source_text(&frame.file, frame.line);
    // As wide as the text, so a long row can be scrolled to.
    let text_width = 40.0 + function_width + 8.0 * source.chars().count() as f32 + 12.0;
    let width = ui.available_width().max(text_width);
    let (rect, response) = ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::click());
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    if selected {
        painter.rect_filled(rect, 0.0, SELECTED);
    } else if response.hovered() {
        painter.rect_filled(rect, 0.0, HOVER);
    }
    painter.galley(
        Pos2::new(
            rect.left() + 28.0,
            rect.center().y - function.size().y / 2.0,
        ),
        function,
        FUNCTION,
    );
    painter.text(
        Pos2::new(rect.left() + 40.0 + function_width, rect.center().y),
        Align2::LEFT_CENTER,
        source,
        FontId::proportional(12.0),
        TEXT_FAINT,
    );
    response
}

// ---------------------------------------------------------------------------
// Status bar, start screen, small helpers
// ---------------------------------------------------------------------------

fn status_color(model: &Model) -> Color32 {
    if model.error.is_some() {
        STATUS_ERROR
    } else if model.paused {
        STATUS_PAUSED
    } else {
        STATUS
    }
}

/// Samples a second on each CPU, as Windows takes them unless told otherwise.
const DEFAULT_RATE: u32 = 1000;
const RATES: [u32; 4] = [1000, 500, 250, 100];

/// Draws the status bar. Returns the sample rate if one was picked.
fn status_bar(ui: &mut Ui, model: &Model) -> Option<u32> {
    let mut picked = None;
    ui.horizontal_centered(|ui| {
        ui.add_space(10.0);
        let white = |text: String| RichText::new(text).color(TEXT_BRIGHT).size(12.0);
        let state = if model.error.is_some() {
            "Stopped"
        } else if !model.started {
            "Starting..."
        } else if model.paused {
            "Paused"
        } else {
            "Sampling"
        };
        ui.label(white(state.to_string()));
        if model.started && model.opened.is_none() {
            let rate = model.sample_rate.unwrap_or(DEFAULT_RATE);
            ui.menu_button(white(format!("{rate}/s")), |ui| {
                ui.label(
                    RichText::new(
                        "Samples a second on each CPU. Fewer is lighter for the machine.",
                    )
                    .color(TEXT_DIM),
                );
                for choice in RATES {
                    let label = if choice == DEFAULT_RATE {
                        format!("{choice} (Windows default)")
                    } else {
                        choice.to_string()
                    };
                    if ui.radio(rate == choice, label).clicked() {
                        picked = Some(choice);
                        ui.close();
                    }
                }
            })
            .response
            .on_hover_text("How often each CPU is sampled. Click to change.");
        }
        ui.add_space(14.0);
        ui.label(white(format!("CPU {:.1}%", model.busy_percent)));
        ui.add_space(14.0);
        if let (Some(pid), Some(name)) = (model.selected, &model.selected_name) {
            let memory = model.private_bytes.map(byte_size).unwrap_or_default();
            ui.label(white(format!("{name} ({pid})  {memory}")));
            ui.add_space(14.0);
        }
        if model.heap_pid.is_some() {
            ui.label(white(format!(
                "Heap recording  {}",
                byte_size(model.heap_held)
            )));
        }
        if let Some(message) = &model.save_message {
            ui.add_space(14.0);
            ui.label(white(message.clone()));
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(10.0);
            ui.label(white(match model.period {
                Period::All if model.opened.is_some() => format!(
                    "{}  {}",
                    model.opened.as_deref().unwrap_or_default(),
                    clock(model.seconds)
                ),
                Period::All if model.recorded => format!("recorded  {}", clock(model.seconds)),
                Period::All => format!("everything since start  {}", clock(model.seconds)),
                Period::Last(seconds) => format!("last {seconds} s"),
                Period::Range(from, to) => {
                    let ago = model.history_end.saturating_sub(to + 1);
                    format!("picked {}, ending {} ago", clock(to + 1 - from), clock(ago))
                }
            }));
        });
    });
    picked
}

/// Where to save a recording: picked in a dialog on Windows, else a new
/// file in the current folder.
fn save_path() -> Option<std::path::PathBuf> {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let name = format!("pdbtop-{seconds}.pdbtop");
    #[cfg(windows)]
    return rfd::FileDialog::new()
        .set_file_name(&name)
        .add_filter("pdbtop recording", &["pdbtop"])
        .save_file();
    #[cfg(not(windows))]
    Some(std::path::PathBuf::from(name))
}

/// Picks a saved recording and opens it in a new window, so the live
/// one keeps running.
fn open_recording() {
    #[cfg(windows)]
    if let Some(path) = rfd::FileDialog::new()
        .add_filter("pdbtop recording", &["pdbtop"])
        .pick_file()
        && let Ok(exe) = std::env::current_exe()
    {
        let _ = std::process::Command::new(exe)
            .arg("--open")
            .arg(path)
            .spawn();
    }
}

/// A button in the tab bar, placed left of `right`, which moves past it.
fn bar_action(
    ui: &mut Ui,
    bar: Rect,
    right: &mut f32,
    label: &str,
    active: bool,
    tip: &str,
) -> bool {
    let width = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(13.0), TEXT)
        .size()
        .x
        + 20.0;
    *right -= width;
    let rect = Rect::from_min_size(Pos2::new(*right, bar.top() + 6.0), vec2(width, 23.0));
    *right -= 4.0;
    let color = if active { TEXT_BRIGHT } else { TEXT_DIM };
    let button = egui::Button::new(RichText::new(label).color(color));
    let button = if active {
        button.fill(SELECTED)
    } else {
        button.frame(false)
    };
    ui.put(rect, button).on_hover_text(tip).clicked()
}

/// "42 s", "3 min 05 s", "1 h 02 min".
fn clock(seconds: usize) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min {:02} s", seconds / 60, seconds % 60),
        _ => format!("{} h {:02} min", seconds / 3600, seconds % 3600 / 60),
    }
}

fn start_screen(ui: &mut Ui, model: &Model) {
    ui.add_space(ui.available_height() / 3.0);
    ui.vertical_centered(|ui| match &model.error {
        Some(error) => {
            ui.label(
                RichText::new("pdbtop could not start")
                    .size(18.0)
                    .color(TEXT_BRIGHT),
            );
            ui.add_space(8.0);
            ui.label(RichText::new(error).color(TEXT_DIM));
            restart_as_admin(ui);
        }
        None => {
            ui.spinner();
            ui.label(RichText::new("Starting...").color(TEXT_DIM));
        }
    });
}

#[cfg(windows)]
fn restart_as_admin(ui: &mut Ui) {
    if crate::windows::is_elevated() {
        return;
    }
    ui.add_space(14.0);
    let button = egui::Button::new(RichText::new("Restart as administrator").color(TEXT_BRIGHT))
        .fill(ACCENT);
    if ui.add(button).clicked() && crate::windows::restart_elevated() {
        std::process::exit(0);
    }
}

#[cfg(not(windows))]
fn restart_as_admin(_ui: &mut Ui) {}

fn empty_note(ui: &mut Ui, text: &str) {
    ui.add_space(10.0);
    indented(ui, |ui| {
        ui.label(RichText::new(text).color(TEXT_FAINT));
    });
}

/// Wrapped text that keeps its left margin on every line.
fn indented(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 14,
            right: 14,
            top: 0,
            bottom: 0,
        })
        .show(ui, add_contents);
}

fn source_text(file: &Option<String>, line: u32) -> String {
    match file {
        Some(file) => {
            let name = file.rsplit(['\\', '/']).next().unwrap_or(file);
            format!("{name}:{line}")
        }
        None => String::new(),
    }
}

fn paint_chip_icon(ui: &Ui, center: Pos2, color: Color32) {
    let painter = ui.painter();
    let body = Rect::from_center_size(center, vec2(16.0, 16.0));
    painter.rect_stroke(body, 2.0, Stroke::new(1.5, color), egui::StrokeKind::Middle);
    painter.rect_filled(Rect::from_center_size(center, vec2(6.0, 6.0)), 1.0, color);
    for offset in [-4.0, 0.0, 4.0] {
        for (from, to) in [
            (vec2(offset, -8.0), vec2(offset, -11.0)),
            (vec2(offset, 8.0), vec2(offset, 11.0)),
            (vec2(-8.0, offset), vec2(-11.0, offset)),
            (vec2(8.0, offset), vec2(11.0, offset)),
        ] {
            painter.line_segment([center + from, center + to], Stroke::new(1.5, color));
        }
    }
}

fn paint_lock_icon(ui: &Ui, center: Pos2, color: Color32) {
    let painter = ui.painter();
    let body = Rect::from_center_size(center + vec2(0.0, 4.0), vec2(16.0, 11.0));
    painter.rect_filled(body, 2.0, color);
    // The shackle: a half circle on two short legs.
    let top = center + vec2(0.0, -4.0);
    let mut points = vec![top + vec2(-5.0, 2.0)];
    for step in 0..=12 {
        let angle = std::f32::consts::PI * (1.0 + step as f32 / 12.0);
        points.push(top + vec2(5.0 * angle.cos(), 5.0 * angle.sin()));
    }
    points.push(top + vec2(5.0, 2.0));
    painter.add(egui::Shape::line(points, Stroke::new(2.0, color)));
}

fn paint_threads_icon(ui: &Ui, center: Pos2, color: Color32) {
    let painter = ui.painter();
    for (index, (start, end)) in [(-9.0, 5.0), (-5.0, 9.0), (-9.0, 1.0)].iter().enumerate() {
        let y = center.y - 6.0 + index as f32 * 6.0;
        painter.line_segment(
            [Pos2::new(center.x + start, y), Pos2::new(center.x + end, y)],
            Stroke::new(2.5, color),
        );
    }
}

fn paint_memory_icon(ui: &Ui, center: Pos2, color: Color32) {
    let painter = ui.painter();
    for (index, height) in [8.0, 14.0, 11.0, 18.0].iter().enumerate() {
        let x = center.x - 9.0 + index as f32 * 6.0;
        let bar = Rect::from_min_max(
            Pos2::new(x, center.y + 9.0 - height),
            Pos2::new(x + 4.0, center.y + 9.0),
        );
        painter.rect_filled(bar, 1.0, color);
    }
}

/// An outlined folder for the activity bar.
fn paint_folders_icon(ui: &Ui, center: Pos2, color: Color32) {
    let painter = ui.painter();
    let stroke = Stroke::new(1.6, color);
    let body = Rect::from_center_size(center + vec2(0.0, 1.5), vec2(20.0, 14.0));
    painter.rect_stroke(body, 2.0, stroke, egui::StrokeKind::Middle);
    painter.line_segment(
        [
            body.left_top() + vec2(1.0, -3.0),
            body.left_top() + vec2(8.0, -3.0),
        ],
        stroke,
    );
}

fn paint_folder_icon(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
    let painter = ui.painter();
    let body = Rect::from_min_max(rect.min + vec2(1.0, 4.0), rect.max - vec2(1.0, 2.0));
    painter.rect_filled(
        Rect::from_min_size(rect.min + vec2(1.0, 2.0), vec2(6.0, 3.0)),
        1.0,
        Color32::from_rgb(0xc0, 0x9a, 0x53),
    );
    painter.rect_filled(body, 1.5, Color32::from_rgb(0xdc, 0xb6, 0x67));
}

/// A slow ring of dots for waiting. egui's spinner redraws the window at
/// full frame rate, which costs a lot where the window is drawn without a
/// graphics card, as in many VMs; four steps a second are enough here.
fn waiting_dots(ui: &mut Ui, size: f32) {
    const DOTS: usize = 8;
    const STEP: Duration = Duration::from_millis(250);
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let now = (ui.input(|input| input.time) / STEP.as_secs_f64()) as usize % DOTS;
    let radius = size * 0.38;
    for index in 0..DOTS {
        let angle = index as f32 / DOTS as f32 * std::f32::consts::TAU;
        let at = rect.center() + vec2(angle.cos(), angle.sin()) * radius;
        let behind = (now + DOTS - index) % DOTS;
        let color = ACCENT.gamma_multiply(1.0 - behind as f32 / DOTS as f32);
        ui.painter().circle_filled(at, size * 0.07, color);
    }
    ui.ctx().request_repaint_after(STEP);
}
