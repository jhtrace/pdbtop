//! The live terminal screen and the plain text report.

use std::io;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Row as TableRow, Table, TableState};
use ratatui::{DefaultTerminal, Frame};

use crate::memory::{
    HeapRow, HeapSnapshot, HeapTrend, build_heap_report, heap_call_paths, heap_rise_paths,
    heap_rows_with_freed,
};
use crate::own::inside_text;
use crate::profile::{
    CallPath, Filter, KERNEL_FUNCTION, Location, Period, Report, Resolver, Row, Tick, Window,
    build_report, call_paths,
};
use crate::source::{self, SourceMap};
use crate::waits::{WaitTick, WaitWindow, build_wait_report, duration_text, wait_paths};

/// The stretch the text report looks for the steepest heap rise in.
const SPIKE_SECONDS: usize = 5;

/// Memory use of one process, in bytes.
pub struct Memory {
    pub private_bytes: u64,
    pub working_set: u64,
}

/// A thread a process has now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadInfo {
    pub tid: u32,
    /// Set by the program with SetThreadDescription; often empty.
    pub name: String,
    /// The function the thread was started with. 0 when unknown.
    pub start_address: u64,
}

/// What the screen needs from the operating system.
pub trait System: Resolver {
    fn take_tick(&mut self) -> Tick;
    fn memory(&mut self, pid: u32) -> Option<Memory>;
    /// The heap call stacks seen so far, or None when `--heap` is off.
    fn heap_snapshot(&mut self) -> Option<HeapSnapshot>;
    /// Running processes as (process id, exe name).
    fn processes(&mut self) -> Vec<(u32, String)>;
    /// Starts recording heap allocations of these processes, replacing
    /// any earlier recording.
    fn start_heap(&mut self, pids: &[u32]) -> Result<(), String>;
    fn stop_heap(&mut self);
    /// Whether the process is a 32-bit program on a 64-bit system.
    fn is_32_bit(&mut self, _pid: u32) -> bool {
        false
    }
    /// Whether the system keeps tracing tools out of the process.
    fn is_protected(&mut self, _pid: u32) -> bool {
        false
    }
    /// Replaces the extra folders searched for PDB files.
    fn set_symbol_folders(&mut self, folders: &[String]);
    /// Starts recording where threads of these processes wait, replacing
    /// any earlier recording.
    fn start_waits(&mut self, _pids: &[u32]) -> Result<(), String> {
        Err("Recording waits is not available on this system yet.".to_string())
    }
    /// Starts recording waits of every process of `program` (like
    /// `app.exe`) that starts from now on, from its first wait. Only
    /// `--next-start --waits` uses it, which is for Windows.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn start_waits_for(&mut self, _program: &str) -> Result<(), String> {
        Err("Recording waits is not available on this system yet.".to_string())
    }
    fn stop_waits(&mut self) {}
    /// The threads the process has now.
    fn threads(&mut self, _pid: u32) -> Vec<ThreadInfo> {
        Vec::new()
    }
    /// Waits that ended since the last call, or None when not recording.
    fn take_waits(&mut self) -> Option<WaitTick> {
        None
    }
    /// Tells a system that samples only some processes which one is
    /// picked now. Systems that sample everything ignore it.
    fn watch(&mut self, _pid: Option<u32>) {}
    /// Keeps call stacks only for these processes and every process of
    /// `program`; other processes are only counted. No pids and no
    /// program keeps them all.
    fn focus(&mut self, _pids: &[u32], _program: Option<&str>) {}
    /// Samples every CPU this many times a second.
    fn set_sample_rate(&mut self, _per_second: u32) -> Result<(), String> {
        Err("Changing the sample rate works on Windows only.".to_string())
    }
    /// Why the picked process may show no samples, if the system knows.
    fn sampling_note(&mut self) -> Option<String> {
        None
    }
    /// Saves what was recorded to a file. Returns the seconds saved.
    fn save(&mut self, _path: &std::path::Path) -> Result<usize, String> {
        Err("This view cannot be saved.".to_string())
    }
    /// For a saved recording: how many seconds to play at once on start.
    fn replay_seconds(&self) -> usize {
        0
    }
    /// False for a recording saved with only its final heap, which
    /// cannot show when memory rose.
    fn heap_over_time(&self) -> bool {
        true
    }
    /// While paused the screen stays frozen, so nothing is kept for saving.
    fn set_paused(&mut self, _paused: bool) {}
    /// After Reset, what is saved starts again from now.
    fn restart_tape(&mut self) {}
    /// Asks Windows to trace the heap of every new start of `program`
    /// (like `app.exe`) from its first allocation. Undone when pdbtop closes.
    fn trace_heap_from_start(&mut self, _program: &str) -> Result<(), String> {
        Err("Only on Windows.".to_string())
    }
}

pub struct Options {
    pub filter: Filter,
    pub period: Period,
    pub source_map: SourceMap,
}

const REFRESH: Duration = Duration::from_secs(1);
const CALL_PATHS_SHOWN: usize = 5;
const SOURCE_CONTEXT: u32 = 6;
const WAITS_SETTLE: Duration = Duration::from_millis(2500);

// ---------------------------------------------------------------------------
// Plain text report (for `--seconds N`, scripts and CI)
// ---------------------------------------------------------------------------

pub fn print_report(system: &mut dyn System, options: &Options, seconds: u64, top: usize) {
    let mut window = Window::new(Period::All);
    let mut waits: Option<WaitWindow> = None;
    let mut heap = HeapTrend::default();
    for second in 0..seconds as usize {
        std::thread::sleep(REFRESH);
        window.push(system.take_tick());
        take_waits(system, &mut waits);
        record_heap(system, options, second + 1, &mut heap);
    }
    if waits.is_some() {
        // Waits are paired up a little late; collect the last ones.
        std::thread::sleep(WAITS_SETTLE);
        take_waits(system, &mut waits);
    }
    print_reports(&window, waits.as_ref(), &heap, system, options, top);
}

/// The text report of a saved recording, read all at once.
pub fn print_recording_report(system: &mut dyn System, options: &Options, top: usize) {
    let mut window = Window::new(Period::All);
    let mut waits: Option<WaitWindow> = None;
    let mut heap = HeapTrend::default();
    for second in 0..system.replay_seconds() {
        window.push(system.take_tick());
        take_waits(system, &mut waits);
        record_heap(system, options, second + 1, &mut heap);
    }
    print_reports(&window, waits.as_ref(), &heap, system, options, top);
}

/// What the heap holds after `second` seconds, to find spikes later.
fn record_heap(system: &mut dyn System, options: &Options, second: usize, heap: &mut HeapTrend) {
    if !system.heap_over_time() {
        return;
    }
    if let Some(snapshot) = system.heap_snapshot() {
        let rows = heap_rows_with_freed(&snapshot, &options.filter, system);
        heap.record(second, &rows, &snapshot.stacks);
    }
}

fn print_reports(
    window: &Window,
    waits: Option<&WaitWindow>,
    heap: &HeapTrend,
    system: &mut dyn System,
    options: &Options,
    top: usize,
) {
    if let Some(note) = system.sampling_note() {
        eprintln!("{note}");
    }
    print_cpu_report(window, system, options, top);
    if let Some(snapshot) = system.heap_snapshot() {
        println!();
        print_heap_report(&snapshot, heap, system, options, top);
    }
    if let Some(waits) = waits {
        println!();
        print_wait_report(waits, system, options, top);
    }
}

fn take_waits(system: &mut dyn System, waits: &mut Option<WaitWindow>) {
    if let Some(tick) = system.take_waits() {
        waits
            .get_or_insert_with(|| WaitWindow::new(Period::All))
            .push(0, tick);
    }
}

fn print_wait_report(waits: &WaitWindow, system: &mut dyn System, options: &Options, top: usize) {
    let rows = build_wait_report(waits, &options.filter, system);
    println!(
        "{:>10} {:>7} {:>10}  {:<18} {:<40} {:<32} MODULE",
        "WAITED", "COUNT", "LONGEST", "KIND", "FUNCTION", "SOURCE"
    );
    for row in rows.iter().take(top) {
        println!(
            "{:>10} {:>7} {:>10}  {:<18} {:<40} {:<32} {}",
            duration_text(row.stats.total),
            row.stats.count,
            duration_text(row.stats.longest),
            row.kind,
            cut(&row.function, 40),
            cut(&source_text(&row.file, row.line), 32),
            row.module
        );
    }
    let Some(first) = rows.first() else {
        println!("No waits matched.");
        return;
    };
    println!();
    println!(
        "Most waiting: {} in {}",
        first.function,
        system.process_name(first.pid)
    );
    for path in wait_paths(waits, first, true, system, 3) {
        println!();
        let who = match path.pid {
            0 => "the kernel (timer or finished I/O)".to_string(),
            pid => format!("{} ({pid})", system.process_name(pid)),
        };
        println!(
            "  woken by {who}: {} over {} waits",
            duration_text(path.stats.total),
            path.stats.count
        );
        if let Some(inside) = inside_text(&path.inside) {
            println!("    {inside}");
        }
        for frame in &path.frames {
            println!(
                "    {:<50} {}",
                cut(&frame.function, 50),
                frame_source(frame)
            );
        }
    }
}

fn print_cpu_report(window: &Window, system: &mut dyn System, options: &Options, top: usize) {
    let report = build_report(window, &options.filter, system);
    println!(
        "CPU busy {:.1}% over {}s ({} samples)",
        report.busy_percent, report.seconds, report.samples
    );
    println!();
    println!(
        "{:>7} {:>7}  {:<40} {:<32} {:<20} PROCESS",
        "TOTAL%", "PROC%", "FUNCTION", "SOURCE", "MODULE"
    );
    for row in report.rows.iter().take(top) {
        println!(
            "{:>7.2} {:>7.2}  {:<40} {:<32} {:<20} {} ({})",
            row.total_percent,
            row.process_percent,
            cut(&row.function, 40),
            cut(&source_text(&row.file, row.line), 32),
            cut(&row.module, 20),
            row.process,
            row.pid
        );
    }

    let Some(hottest) = report.rows.first() else {
        println!("No CPU samples matched.");
        if options.filter.pid.is_some() || options.filter.name.is_some() {
            println!(
                "The program used no CPU while recording. Use it during the run, for example \
                 type or click in it."
            );
        }
        return;
    };
    println!();
    println!("Hottest: {} in {}", hottest.function, hottest.process);
    let paths = call_paths(window, hottest, system, 3);
    print_paths(&paths, |samples| format!("{samples} samples"));
    if hottest.address != 0 {
        print_stack_frame(system, hottest.pid, hottest.address, &hottest.function);
    }
}

fn print_stack_frame(system: &mut dyn System, pid: u32, address: u64, function: &str) {
    let Some(frame) = system.stack_frame(pid, address) else {
        return;
    };
    println!();
    match frame.frame_bytes {
        Some(bytes) => println!("Stack frame of {function}: {bytes} bytes per call"),
        None => println!("Stack frame of {function}: size unknown (32-bit code)"),
    }
    if frame.variables.is_empty() {
        println!("  no variables in the PDB for this function");
        return;
    }
    println!("  {:>8}  {:<24} TYPE", "BYTES", "NAME");
    for variable in &frame.variables {
        let mut notes = Vec::new();
        if variable.parameter {
            notes.push("parameter");
        }
        if variable.in_register {
            notes.push("in a register");
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!("  ({})", notes.join(", "))
        };
        println!(
            "  {:>8}  {:<24} {}{notes}",
            variable.size,
            cut(&variable.name, 24),
            variable.type_name
        );
    }
}

fn print_heap_report(
    snapshot: &HeapSnapshot,
    trend: &HeapTrend,
    system: &mut dyn System,
    options: &Options,
    top: usize,
) {
    let rows = build_heap_report(snapshot, &options.filter, system);
    let held: u64 = rows.iter().map(|row| row.live_bytes).sum();
    println!(
        "Memory allocated since pdbtop started and not freed yet (heap and VirtualAlloc): {}",
        byte_size(held)
    );
    if snapshot.dropped > 0 {
        println!(
            "({} allocations not tracked: limit reached)",
            snapshot.dropped
        );
    }
    println!();
    println!(
        "{:>10} {:>9} {:>9}  {:<12} {:<40} {:<32} PROCESS",
        "HELD", "BLOCKS", "ALLOCS", "FROM", "FUNCTION", "SOURCE"
    );
    for row in rows.iter().take(top) {
        println!(
            "{:>10} {:>9} {:>9}  {:<12} {:<40} {:<32} {} ({})",
            byte_size(row.live_bytes),
            row.live_blocks,
            row.allocations,
            if row.virtual_alloc {
                "VirtualAlloc"
            } else {
                "heap"
            },
            cut(&row.function, 40),
            cut(&source_text(&row.file, row.line), 32),
            row.process,
            row.pid
        );
    }

    if let Some(largest) = rows.first() {
        println!();
        println!("Largest: {} in {}", largest.function, largest.process);
        let paths = heap_call_paths(snapshot, largest, system, 3);
        print_paths(&paths, |bytes| format!("{} held", byte_size(bytes)));
    } else {
        println!(
            "No heap allocations held ({} heap events, {} with a call stack).",
            snapshot.events, snapshot.stacks_matched
        );
        if snapshot.events == 0 {
            println!(
                "A program that sits idle allocates nothing, so use it during the run. If it \
                 still shows 0, some Windows 10 versions do not pass heap recording on to a \
                 program that is already running. The window can record the program from its next start \
                 instead: Heap memory tab, \"Record ... from its next start\"."
            );
        }
    }
    // Also when everything was freed again by the end.
    let all = heap_rows_with_freed(snapshot, &options.filter, system);
    print_heap_spike(snapshot, trend, &all, system, top);
}

/// Where the memory rose fastest, and which code took it then, even if it
/// was freed again afterwards.
fn print_heap_spike(
    snapshot: &HeapSnapshot,
    trend: &HeapTrend,
    rows: &[HeapRow],
    system: &mut dyn System,
    top: usize,
) {
    let Some((span, rise)) = trend.steepest_rise(SPIKE_SECONDS) else {
        return;
    };
    let mut rows = rows.to_vec();
    trend.fill_growth(&mut rows, span);
    rows.retain(|row| row.growth > 0);
    rows.sort_by_key(|row| std::cmp::Reverse(row.growth));
    println!();
    println!(
        "Steepest rise: {} within {SPIKE_SECONDS} s, seconds {} to {} of the recording. \
         Rose most then (at its highest, freed again or not):",
        byte_change(rise),
        span.0.saturating_sub(1),
        span.1
    );
    println!();
    println!(
        "{:>10} {:>10}  {:<40} {:<32} PROCESS",
        "ROSE", "HELD NOW", "FUNCTION", "SOURCE"
    );
    for row in rows.iter().take(top) {
        println!(
            "{:>10} {:>10}  {:<40} {:<32} {} ({})",
            byte_change(row.growth),
            byte_size(row.live_bytes),
            cut(&row.function, 40),
            cut(&source_text(&row.file, row.line), 32),
            row.process,
            row.pid
        );
    }
    if let Some(first) = rows.first() {
        let paths = heap_rise_paths(snapshot, first, trend, span, system, 3);
        print_paths(&paths, |bytes| format!("rose {}", byte_size(bytes)));
    }
}

fn print_paths(paths: &[CallPath], amount: impl Fn(u64) -> String) {
    for (index, path) in paths.iter().enumerate() {
        println!();
        println!("  call path {} ({})", index + 1, amount(path.samples));
        if let Some(inside) = inside_text(&path.inside) {
            println!("    {inside}");
        }
        for frame in &path.frames {
            println!(
                "    {:<50} {}",
                cut(&frame.function, 50),
                frame_source(frame)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Live screen
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum View {
    Cpu,
    Heap,
}

/// Identifies a row across refreshes: process, module, function.
type RowKey = (u32, String, String);

struct Screen {
    view: View,
    window: Window,
    report: Report,
    heap: Option<HeapSnapshot>,
    heap_rows: Vec<HeapRow>,
    table: TableState,
    selected: Option<RowKey>,
    detail: Option<Detail>,
    paused: bool,
}

/// The call stacks and source behind one row.
struct Detail {
    key: RowKey,
    view: View,
    title: String,
    /// A heading for each call path, and its frames.
    paths: Vec<(String, Vec<Location>)>,
    line: u32,
    source_path: Option<String>,
    source: Result<Vec<source::SourceLine>, String>,
}

pub fn run_live(system: &mut dyn System, options: &Options) -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = live_loop(&mut terminal, system, options);
    ratatui::restore();
    result
}

fn live_loop(
    terminal: &mut DefaultTerminal,
    system: &mut dyn System,
    options: &Options,
) -> io::Result<()> {
    let heap = system.heap_snapshot();
    let mut screen = Screen {
        // With --heap, memory is what the user asked about, so start there.
        view: if heap.is_some() {
            View::Heap
        } else {
            View::Cpu
        },
        window: Window::new(options.period),
        report: Report {
            rows: Vec::new(),
            busy_percent: 0.0,
            samples: 0,
            seconds: 0,
        },
        heap,
        heap_rows: Vec::new(),
        table: TableState::default(),
        selected: None,
        detail: None,
        paused: false,
    };
    let mut next_refresh = Instant::now() + REFRESH;

    loop {
        terminal.draw(|frame| draw(frame, &mut screen, system, options))?;

        let timeout = next_refresh.saturating_duration_since(Instant::now());
        if event::poll(timeout)?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            let ctrl_c =
                key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
            if ctrl_c || key.code == KeyCode::Char('q') {
                return Ok(());
            }
            handle_key(key.code, &mut screen, system, options);
        }

        if Instant::now() >= next_refresh {
            next_refresh = Instant::now() + REFRESH;
            // Always drain the session, even when paused, so nothing piles up.
            let tick = system.take_tick();
            if !screen.paused {
                screen.window.push(tick);
                refresh(&mut screen, system, options);
            }
        }
    }
}

fn refresh(screen: &mut Screen, system: &mut dyn System, options: &Options) {
    screen.report = build_report(&screen.window, &options.filter, system);
    if screen.heap.is_some() {
        let snapshot = system.heap_snapshot().unwrap_or_default();
        screen.heap_rows = build_heap_report(&snapshot, &options.filter, system);
        screen.heap = Some(snapshot);
    }

    let index = screen
        .selected
        .as_ref()
        .and_then(|key| row_keys(screen).iter().position(|k| k == key))
        .unwrap_or(0);
    select(screen, index);

    // Keep an open detail view in step with the new numbers.
    if let Some(detail) = &screen.detail {
        let (key, view) = (detail.key.clone(), detail.view);
        if let Some(fresh) = build_detail(screen, view, &key, system, options) {
            screen.detail = Some(fresh);
        }
    }
}

fn handle_key(code: KeyCode, screen: &mut Screen, system: &mut dyn System, options: &Options) {
    if code == KeyCode::Char('p') {
        screen.paused = !screen.paused;
        return;
    }
    if screen.detail.is_some() {
        if matches!(code, KeyCode::Esc | KeyCode::Backspace | KeyCode::Left) {
            screen.detail = None;
        }
        return;
    }

    let current = screen.table.selected().unwrap_or(0);
    match code {
        KeyCode::Down | KeyCode::Char('j') => select(screen, current + 1),
        KeyCode::Up | KeyCode::Char('k') => select(screen, current.saturating_sub(1)),
        KeyCode::PageDown => select(screen, current + 20),
        KeyCode::PageUp => select(screen, current.saturating_sub(20)),
        KeyCode::Home => select(screen, 0),
        KeyCode::Char('m') if screen.heap.is_some() => {
            screen.view = match screen.view {
                View::Cpu => View::Heap,
                View::Heap => View::Cpu,
            };
            screen.selected = None;
            select(screen, 0);
        }
        KeyCode::Enter | KeyCode::Right => {
            if let Some(key) = row_keys(screen).get(current).cloned() {
                screen.detail = build_detail(screen, screen.view, &key, system, options);
            }
        }
        _ => {}
    }
}

fn row_keys(screen: &Screen) -> Vec<RowKey> {
    match screen.view {
        View::Cpu => screen
            .report
            .rows
            .iter()
            .map(|r| (r.pid, r.module.clone(), r.function.clone()))
            .collect(),
        View::Heap => screen
            .heap_rows
            .iter()
            .map(|r| (r.pid, r.module.clone(), r.function.clone()))
            .collect(),
    }
}

fn select(screen: &mut Screen, index: usize) {
    let keys = row_keys(screen);
    if keys.is_empty() {
        screen.table.select(None);
        return;
    }
    let index = index.min(keys.len() - 1);
    screen.table.select(Some(index));
    screen.selected = Some(keys[index].clone());
}

fn build_detail(
    screen: &Screen,
    view: View,
    key: &RowKey,
    system: &mut dyn System,
    options: &Options,
) -> Option<Detail> {
    let matches = |pid: u32, module: &str, function: &str| {
        (pid, module.to_string(), function.to_string()) == *key
    };

    let (title, paths, file, line) = match view {
        View::Cpu => {
            let row = screen
                .report
                .rows
                .iter()
                .find(|r| matches(r.pid, &r.module, &r.function))?;
            let title = format!(
                " {} | {} | {} ({}) | {:.2}% of all CPU ",
                row.function, row.module, row.process, row.pid, row.total_percent
            );
            let total = row.samples.max(1) as f64;
            let paths = call_paths(&screen.window, row, system, CALL_PATHS_SHOWN)
                .into_iter()
                .map(|path| {
                    let share = path.samples as f64 * 100.0 / total;
                    let label = match inside_text(&path.inside) {
                        Some(inside) => format!("{share:.0}% of this function, {inside}"),
                        None => format!("{share:.0}% of this function"),
                    };
                    (label, path.frames)
                })
                .collect();
            (title, paths, row.file.clone(), row.line)
        }
        View::Heap => {
            let row = screen
                .heap_rows
                .iter()
                .find(|r| matches(r.pid, &r.module, &r.function))?;
            let snapshot = screen.heap.as_ref()?;
            let title = format!(
                " {} | {} | {} ({}) | {} held in {} blocks ",
                row.function,
                row.module,
                row.process,
                row.pid,
                byte_size(row.live_bytes),
                row.live_blocks
            );
            let paths = heap_call_paths(snapshot, row, system, CALL_PATHS_SHOWN)
                .into_iter()
                .map(|path| (format!("{} held", byte_size(path.samples)), path.frames))
                .collect();
            (title, paths, row.file.clone(), row.line)
        }
    };

    let source_path = file.as_deref().map(|file| options.source_map.find(file));
    let source = match &source_path {
        Some(path) => source::read_around(path, line, SOURCE_CONTEXT),
        None => Err("no line information (is the PDB next to the binary?)".to_string()),
    };
    Some(Detail {
        key: key.clone(),
        view,
        title,
        paths,
        line,
        source_path,
        source,
    })
}

fn draw(frame: &mut Frame, screen: &mut Screen, system: &mut dyn System, options: &Options) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    draw_header(frame, header, screen, system, options);
    match (&screen.detail, screen.view) {
        (Some(detail), _) => draw_detail(frame, body, detail),
        (None, View::Cpu) => draw_cpu_table(frame, body, screen),
        (None, View::Heap) => draw_heap_table(frame, body, screen),
    }

    let mut keys = if screen.detail.is_some() {
        " Esc back   p pause   q quit".to_string()
    } else {
        " ↑↓ select   Enter call stacks and source   p pause   q quit".to_string()
    };
    if screen.heap.is_some() && screen.detail.is_none() {
        keys.push_str("   m CPU / memory");
    }
    frame.render_widget(Paragraph::new(keys).dark_gray(), footer);
}

fn draw_header(
    frame: &mut Frame,
    area: Rect,
    screen: &Screen,
    system: &mut dyn System,
    options: &Options,
) {
    let report = &screen.report;
    let mut first = vec![
        "pdbtop".bold(),
        Span::raw(format!(
            "   CPU busy {:.1}%   last {}s   {} samples",
            report.busy_percent, report.seconds, report.samples
        )),
    ];
    if screen.view == View::Heap {
        let held: u64 = screen.heap_rows.iter().map(|row| row.live_bytes).sum();
        first.push(Span::raw(format!(
            "   heap held since start {}",
            byte_size(held)
        )));
        if let Some(snapshot) = &screen.heap
            && snapshot.dropped > 0
        {
            first.push(format!("   {} not tracked (limit)", snapshot.dropped).yellow());
        }
    }
    if screen.paused {
        first.push("   PAUSED".yellow().bold());
    }

    // With a filter, show how much the chosen process uses in total.
    let mut second = Vec::new();
    if options.filter.pid.is_some() || options.filter.name.is_some() {
        let mut pids: Vec<u32> = report.rows.iter().map(|row| row.pid).collect();
        pids.extend(screen.heap_rows.iter().map(|row| row.pid));
        pids.sort_unstable();
        pids.dedup();
        for pid in pids.into_iter().take(3) {
            let cpu: f64 = report
                .rows
                .iter()
                .filter(|row| row.pid == pid)
                .map(|row| row.total_percent)
                .sum();
            let mut text = format!("{} ({pid})  CPU {cpu:.1}%", system.process_name(pid));
            if let Some(memory) = system.memory(pid) {
                text.push_str(&format!(
                    "  private {}  working set {}",
                    byte_size(memory.private_bytes),
                    byte_size(memory.working_set)
                ));
            }
            second.push(Span::raw(text + "    "));
        }
        if second.is_empty() {
            second.push(Span::raw("waiting for the process...").dark_gray());
        }
    }

    let text = vec![Line::from(first), Line::from(second)];
    frame.render_widget(Paragraph::new(text), area);
}

fn draw_cpu_table(frame: &mut Frame, area: Rect, screen: &mut Screen) {
    let header = TableRow::new(["TOTAL%", "PROC%", "FUNCTION", "SOURCE", "MODULE", "PROCESS"]);
    let rows = screen.report.rows.iter().map(|row: &Row| {
        let style = if row.function == KERNEL_FUNCTION {
            Style::new().dark_gray()
        } else {
            Style::new()
        };
        TableRow::new(vec![
            format!("{:6.2}", row.total_percent),
            format!("{:6.2}", row.process_percent),
            row.function.clone(),
            source_text(&row.file, row.line),
            row.module.clone(),
            format!("{} ({})", row.process, row.pid),
        ])
        .style(style)
    });
    let widths = [
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Fill(3),
        Constraint::Fill(2),
        Constraint::Fill(1),
        Constraint::Fill(1),
    ];
    draw_table(frame, area, &mut screen.table, header, rows, widths);
}

fn draw_heap_table(frame: &mut Frame, area: Rect, screen: &mut Screen) {
    let header = TableRow::new(["HELD", "BLOCKS", "ALLOCS", "FUNCTION", "SOURCE", "PROCESS"]);
    let rows = screen.heap_rows.iter().map(|row| {
        TableRow::new(vec![
            byte_size(row.live_bytes),
            row.live_blocks.to_string(),
            row.allocations.to_string(),
            row.function.clone(),
            source_text(&row.file, row.line),
            format!("{} ({})", row.process, row.pid),
        ])
    });
    let widths = [
        Constraint::Length(11),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Fill(3),
        Constraint::Fill(2),
        Constraint::Fill(1),
    ];
    draw_table(frame, area, &mut screen.table, header, rows, widths);
}

fn draw_table<'a>(
    frame: &mut Frame,
    area: Rect,
    state: &mut TableState,
    header: TableRow<'a>,
    rows: impl IntoIterator<Item = TableRow<'a>>,
    widths: [Constraint; 6],
) {
    let table = Table::new(rows, widths)
        .header(header.style(Style::new().bold().reversed()))
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(table, area, state);
}

fn draw_detail(frame: &mut Frame, area: Rect, detail: &Detail) {
    let [stacks_area, source_area] =
        Layout::vertical([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(area);

    let mut lines = Vec::new();
    if detail.paths.is_empty() {
        lines.push(Line::from("No call stacks yet."));
    }
    for (index, (heading, frames)) in detail.paths.iter().enumerate() {
        lines.push(Line::from(format!("#{}  {heading}", index + 1).bold()));
        for frame in frames {
            lines.push(Line::from(vec![
                Span::raw(format!("    {}", frame.function)),
                Span::raw(format!("  {}", frame_source(frame))).dark_gray(),
            ]));
        }
    }
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(detail.title.clone())),
        stacks_area,
    );

    let source_title = match &detail.source_path {
        Some(path) => format!(" {}:{} ", path, detail.line),
        None => " source ".to_string(),
    };
    let source_lines: Vec<Line> = match &detail.source {
        Ok(lines) => lines
            .iter()
            .map(|line| {
                let text = format!("{:>6}  {}", line.number, line.text);
                if line.number == detail.line {
                    Line::from(text).reversed()
                } else {
                    Line::from(text)
                }
            })
            .collect(),
        Err(message) => vec![Line::from(message.clone()).dark_gray()],
    };
    frame.render_widget(
        Paragraph::new(source_lines).block(Block::bordered().title(source_title)),
        source_area,
    );
}

// ---------------------------------------------------------------------------
// Small formatting helpers
// ---------------------------------------------------------------------------

fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

pub fn source_text(file: &Option<String>, line: u32) -> String {
    match file {
        Some(file) => format!("{}:{}", file_name(file), line),
        None => String::new(),
    }
}

fn frame_source(frame: &Location) -> String {
    match &frame.file {
        Some(file) => format!("{}:{}", file_name(file), frame.line),
        None => frame.module.clone(),
    }
}

/// "512 B", "27.9 KB", "3.1 MB": small amounts stay readable instead of
/// showing as 0.0 MB.
pub fn byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// A change in bytes with its sign: "+1.2 MB", "-300.0 KB", "0 B".
pub fn byte_change(bytes: i64) -> String {
    match bytes {
        1.. => format!("+{}", byte_size(bytes as u64)),
        0 => "0 B".to_string(),
        _ => format!("-{}", byte_size(bytes.unsigned_abs())),
    }
}

/// Shortens text to `width` characters for the plain text table.
pub fn cut(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}~")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_handles_both_separators() {
        assert_eq!(file_name(r"C:\src\app\main.cpp"), "main.cpp");
        assert_eq!(file_name("src/main.cpp"), "main.cpp");
        assert_eq!(file_name("main.cpp"), "main.cpp");
    }

    #[test]
    fn cut_keeps_short_text_and_marks_long_text() {
        assert_eq!(cut("short", 10), "short");
        assert_eq!(cut("abcdefghijk", 5), "abcd~");
    }
}
