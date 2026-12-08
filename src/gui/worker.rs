//! The thread that owns the profiler.
//!
//! Symbol lookups can take seconds the first time a big PDB loads, so they
//! never run on the window's thread. The window sends commands; once a
//! second, and after every command, this thread publishes a fresh `Model`.
//! DbgHelp is not thread safe, so it is only ever used from here.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::folders;
use crate::memory::{
    GROWTH_SECONDS, HeapRow, HeapSnapshot, HeapTrend, heap_call_paths, heap_rise_paths,
    heap_rows_with_freed,
};
use crate::own::inside_text;
use crate::profile::{
    CallPath, Filter, HISTORY_SECONDS, Location, Period, Row, StackFrame, Window, build_report,
    call_paths, program_file_name,
};
use crate::saved;
use crate::source::{self, SourceLine, SourceMap};
use crate::ui::{System, byte_size};
use crate::waits::{
    ThreadStats, WaitPath, WaitRow, WaitStats, WaitWindow, blame, build_wait_report, duration_text,
    wait_kind, wait_paths,
};

const REFRESH: Duration = Duration::from_secs(1);
const CALL_PATHS_SHOWN: usize = 8;
const SOURCE_CONTEXT: u32 = 60;
/// Heap rows that get a trend line, and the points in each.
const TREND_ROWS: usize = 200;
const TREND_POINTS: usize = 60;

/// Creates the profiler on the worker thread, given the PDB folders.
pub type Start = Box<dyn FnOnce(&[String]) -> Result<Box<dyn System>, String> + Send>;

/// What the command line asked for; everything can be changed later in
/// the window.
pub struct Settings {
    pub pid: Option<u32>,
    pub name: Option<String>,
    pub symbol_folders: Vec<PathBuf>,
    pub source_folders: Vec<PathBuf>,
    pub source_maps: Vec<String>,
    pub period: Period,
    pub heap: bool,
    /// Samples a second on every CPU, when not the default.
    pub sample_rate: Option<u32>,
    /// Wait for this program to start and record everything from then.
    pub wait_for: Option<String>,
    /// The file name, when showing a saved recording.
    pub opened: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum View {
    #[default]
    Cpu,
    Heap,
    Waits,
    Threads,
}

/// Identifies a table row across refreshes.
#[derive(Clone, Debug, PartialEq)]
pub struct RowKey {
    pub pid: u32,
    pub function: String,
    pub module: String,
    /// A memory row of VirtualAlloc memory rather than heap memory.
    pub virtual_alloc: bool,
}

pub enum Command {
    SelectProcess(Option<u32>),
    SelectRow(Option<RowKey>),
    ShowFrame(Location),
    SetView(View),
    SetPeriod(Period),
    /// Start counting again from now.
    Reset,
    SetSymbolFolders(Vec<PathBuf>),
    SetSourceFolders(Vec<PathBuf>),
    TrackHeap(bool),
    /// Wait for this program (like `app.exe`) to start, then pick it and
    /// record its CPU, heap and waits from its first moment. None stops
    /// waiting.
    WaitForStart(Option<String>),
    /// Sort the memory table by growth over the last minute instead of
    /// by bytes held.
    HeapByGrowth(bool),
    TrackWaits(bool),
    Pause(bool),
    /// Start or stop measuring without showing anything until the end.
    Record(bool),
    /// Save what was recorded to this file.
    Save(PathBuf),
    SampleRate(u32),
}

#[derive(Clone)]
pub struct ProcessRow {
    pub pid: u32,
    pub name: String,
    pub cpu_percent: f64,
    pub is_32_bit: bool,
}

#[derive(Clone, Debug)]
pub struct ThreadRow {
    pub tid: u32,
    /// The name the program gave it, or empty.
    pub name: String,
    /// The function it was started with.
    pub start: Option<Location>,
    pub stats: ThreadStats,
    /// Share of one CPU over the time covered.
    pub cpu_percent: f64,
    pub state: ThreadState,
    /// "running Parser::ReadToken", "waiting on a lock in Cache::Get".
    pub doing: String,
}

/// What a thread mostly did in the time covered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ThreadState {
    Running,
    Waiting,
    /// Waiting, and its longest wait was on a lock.
    Lock,
    Exited,
    /// Waits are not being recorded, so it is not known.
    Unknown,
}

impl ThreadRow {
    /// "1234 parser" or "1234 Worker::Run".
    pub fn label(&self) -> String {
        match (&self.name, &self.start) {
            (name, _) if !name.is_empty() => format!("{} {name}", self.tid),
            (_, Some(start)) => format!("{} {}", self.tid, start.function),
            _ => self.tid.to_string(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct WakeLink {
    /// The process of the waking thread, as "csrss.exe (612)", so a
    /// thread of another process says whose it is.
    pub from_process: String,
    pub from: u32,
    pub to: u32,
    pub stats: WaitStats,
}

#[derive(Clone)]
pub struct PathView {
    pub amount: String,
    pub frames: Vec<Location>,
    /// The Windows function the first frame had called, if any.
    pub inside: Option<String>,
}

#[derive(Clone)]
pub struct SourceView {
    pub path: String,
    pub line: u32,
    pub lines: Result<Vec<SourceLine>, String>,
}

/// How well the functions in the CPU table are resolved, so it is plain
/// whether the PDB and source folders did their job.
#[derive(Clone, Default)]
pub struct SymbolStatus {
    pub functions: usize,
    /// Functions with a name instead of a raw address.
    pub named: usize,
    /// Modules with functions that have no name, and how many.
    pub unnamed_modules: Vec<(String, usize)>,
    /// Functions whose debug info names a source file.
    pub with_source: usize,
    pub source_found: usize,
    /// Source files that were not found, as looked for.
    pub missing_sources: Vec<String>,
}

#[derive(Clone, Default)]
pub struct Model {
    pub started: bool,
    pub error: Option<String>,
    pub paused: bool,
    /// While measuring without showing anything: the second it started.
    pub recording: Option<usize>,
    /// The numbers shown are a finished measurement.
    pub recorded: bool,
    /// The file name, when showing a saved recording.
    pub opened: Option<String>,
    /// How the last save went.
    pub save_message: Option<String>,
    /// Samples a second on every CPU; None is Windows' default.
    pub sample_rate: Option<u32>,
    pub view: View,

    pub busy_percent: f64,
    pub period: Period,
    /// The number of the next second, counted from the start; the charts
    /// end just before it.
    pub history_end: usize,
    /// Seconds the table covers.
    pub seconds: usize,
    /// Whole machine CPU %, oldest first, one point a second.
    pub busy_history: VecDeque<f32>,
    /// CPU % of the selected process.
    pub process_history: VecDeque<f32>,
    /// Private bytes of the selected process, in MB.
    pub memory_history: VecDeque<f32>,
    /// Heap memory held, in MB, while the heap is recorded.
    pub heap_history: VecDeque<f32>,

    pub processes: Vec<ProcessRow>,
    pub selected: Option<u32>,
    pub selected_name: Option<String>,
    pub private_bytes: Option<u64>,

    pub cpu_rows: Vec<Row>,
    pub heap_rows: Vec<HeapRow>,
    /// The process whose heap is being recorded.
    pub heap_pid: Option<u32>,
    /// What the heap header names: the process, or the program followed.
    pub heap_name: String,
    pub heap_held: u64,
    /// How much the recorded process holds more than a minute ago.
    pub heap_growth: i64,
    pub heap_by_growth: bool,
    /// What each of the first heap rows held over the last minutes, for
    /// the trend lines; shorter than `heap_rows`.
    pub heap_trends: Vec<Vec<f32>>,
    pub heap_dropped: u64,
    pub heap_error: Option<String>,
    /// Why the heap table is empty, once it has been for a while.
    pub heap_note: Option<String>,
    /// Recording has run a while and no heap event has arrived at all.
    pub heap_silent: bool,
    /// The program waited for after WaitForStart, until it starts.
    pub waiting_for: Option<String>,
    /// The program last caught by WaitForStart, and its process id.
    pub caught: Option<(String, u32)>,

    pub wait_rows: Vec<WaitRow>,
    /// The process whose waits are being recorded.
    pub wait_pid: Option<u32>,
    pub wait_error: Option<String>,
    /// Why the picked process may show no samples.
    pub sampling_note: Option<String>,
    /// For the selected wait: the code that woke it, most waiting first.
    pub wakers: Vec<PathView>,

    /// Threads of the selected process, now and over time.
    pub thread_rows: Vec<ThreadRow>,
    pub thread_count: usize,
    pub thread_peak: usize,
    pub thread_history: VecDeque<f32>,
    /// Which thread woke which, for the threads of the recorded process.
    pub wake_links: Vec<WakeLink>,

    pub row: Option<RowKey>,
    pub paths: Vec<PathView>,
    pub frame: Option<Location>,
    pub source: Option<SourceView>,
    /// Stack frame of the selected row's function.
    pub stack_frame: Option<StackFrame>,

    pub symbol_folders: Vec<PathBuf>,
    pub source_folders: Vec<PathBuf>,
    /// Matching files in each folder above; None when it is not a folder,
    /// missing while it is still being looked through. Two maps, since
    /// one folder can be in both lists.
    pub symbol_files: HashMap<PathBuf, Option<usize>>,
    pub source_files: HashMap<PathBuf, Option<usize>>,
    pub symbol_status: SymbolStatus,
    /// Why the folder lists could not be saved for the next run.
    pub save_error: Option<String>,
}

pub fn spawn(
    start: Start,
    settings: Settings,
    model: Arc<Mutex<Arc<Model>>>,
    commands: Receiver<Command>,
    ctx: egui::Context,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut worker = Worker {
            model,
            ctx,
            window: Window::new(settings.period),
            wait_window: WaitWindow::new(settings.period),
            stale_waits: 0,
            source_map: SourceMap::new(&settings.source_maps, settings.source_folders.clone())
                .unwrap_or_default(),
            found_sources: HashMap::new(),
            state: Model {
                period: settings.period,
                symbol_folders: settings.symbol_folders.clone(),
                source_folders: settings.source_folders.clone(),
                view: if settings.heap { View::Heap } else { View::Cpu },
                ..Model::default()
            },
            settings,
            frame_for: None,
            heap_started: Instant::now(),
            heap_protected: false,
            waiting: None,
            following: None,
            focus: None,
            alive_pids: HashSet::new(),
            heap_trend: HeapTrend::default(),
            heap_now: None,
            folder_files: Arc::default(),
            names: HashMap::new(),
            thread_names: HashMap::new(),
            alive: Default::default(),
        };
        worker.count_folder_files();
        worker.publish();
        worker.run(start, commands);
    })
}

/// Sums up a thread: running when it spent at least half its time on a
/// CPU, else waiting, named after where it waited longest.
fn thread_activity(
    alive: bool,
    recording: bool,
    stats: &ThreadStats,
    ran_in: Option<String>,
    waited_in: Option<(String, &'static str)>,
) -> (ThreadState, String) {
    if !alive {
        return (ThreadState::Exited, "exited".to_string());
    }
    let running = |state| {
        let doing = ran_in
            .clone()
            .map_or("running".to_string(), |f| format!("running {f}"));
        (state, doing)
    };
    if !recording || stats.running + stats.waiting == 0 {
        let doing = ran_in.map_or(String::new(), |f| format!("last seen in {f}"));
        return (ThreadState::Unknown, doing);
    }
    if stats.running >= stats.waiting {
        return running(ThreadState::Running);
    }
    match waited_in {
        Some((function, "lock")) => (
            ThreadState::Lock,
            format!("waiting on a lock in {function}"),
        ),
        Some((function, "other" | "in kernel")) => {
            (ThreadState::Waiting, format!("waiting in {function}"))
        }
        Some((function, kind)) => {
            let what = match kind {
                "condition variable" => "waiting on a condition variable",
                "idle (thread pool)" => "idle in the thread pool",
                "file I/O" => "waiting for file I/O",
                "network" => "waiting for the network",
                "sleep" => "sleeping",
                "wait for object" => "waiting for an object",
                "wait on address" => "waiting on an address",
                "thread join" => "waiting for a thread to end",
                _ => "waiting",
            };
            (ThreadState::Waiting, format!("{what} in {function}"))
        }
        None => (ThreadState::Waiting, "waiting".to_string()),
    }
}

struct HeapProgress {
    seconds: u64,
    events: u64,
    stacks_matched: u64,
    protected: bool,
}

/// Says why the heap table is still empty, so it never just sits there.
fn heap_note(progress: &HeapProgress) -> String {
    let HeapProgress {
        seconds,
        events,
        stacks_matched,
        protected,
    } = *progress;
    if events == 0 && seconds < 5 {
        return "Waiting for the first allocations...".to_string();
    }
    if events == 0 {
        let mut note = format!(
            "No heap events have arrived in {seconds} s. Either the program has not \
             allocated since recording started (use it, then look again), or it \
             allocates outside the Windows heap, with its own allocator or \
             VirtualAlloc, which this recording cannot see."
        );
        if protected {
            note.push_str(
                " It is also a protected process, and Windows keeps most tracing \
                 out of protected processes.",
            );
        }
        return note;
    }
    if stacks_matched == 0 {
        return format!(
            "{events} heap events arrived, but none came with a call stack, so they \
             cannot be put on a function."
        );
    }
    format!(
        "{events} heap events arrived, but nothing allocated since recording \
         started is still held."
    )
}

/// Seconds between a wait ending and the tracker handing it out.
const WAITS_DELAY: usize = 2;

struct Worker {
    model: Arc<Mutex<Arc<Model>>>,
    ctx: egui::Context,
    window: Window,
    wait_window: WaitWindow,
    /// Wait ticks still to drop after a pause: they hold waits from the
    /// paused seconds, which have no place in the history.
    stale_waits: usize,
    source_map: SourceMap,
    /// Whether each source path from the debug info has a local copy.
    found_sources: HashMap<String, Option<String>>,
    /// The model being built; copied out on publish.
    state: Model,
    /// Name and start function of each thread seen, by thread id.
    thread_names: HashMap<u32, (String, Option<Location>)>,
    /// Threads of the selected process alive at the last look.
    alive: std::collections::HashSet<u32>,
    /// Name of each process id seen, to notice when an id is reused.
    names: HashMap<u32, String>,
    /// Which row and address `state.stack_frame` belongs to.
    frame_for: Option<(RowKey, u64)>,
    heap_started: Instant,
    heap_protected: bool,
    /// After WaitForStart: the program, and its processes running then.
    /// A new process of it gets picked and recorded.
    waiting: Option<(String, Vec<u32>)>,
    /// The same, once the program has started: the heap recording keeps
    /// every new process of it, so the table shows all of them, and when
    /// the process picked exits (a launcher that starts the program
    /// again, say), the next one is picked.
    following: Option<(String, Vec<u32>)>,
    /// The processes and program whose call stacks are kept, as last
    /// told to the system.
    focus: Option<(Vec<u32>, Option<String>)>,
    /// The processes running at the last update.
    alive_pids: HashSet<u32>,
    /// What each heap row held over time, to see which keep growing.
    heap_trend: HeapTrend,
    /// The heap as taken with this second's samples, for the update that
    /// follows. Taking it means copying every call stack, so it is taken
    /// once a second, not once for the chart and again for the table.
    heap_now: Option<HeapSnapshot>,
    /// Files counted in each folder, filled in by a thread of its own so
    /// that a big folder does not hold up the window.
    folder_files: Arc<Mutex<FolderFiles>>,
    settings: Settings,
}

#[derive(Default)]
struct FolderFiles {
    symbols: HashMap<PathBuf, Option<usize>>,
    sources: HashMap<PathBuf, Option<usize>>,
    /// Folders being counted now, so a later change does not start a
    /// second count of the same folder.
    counting_symbols: HashSet<PathBuf>,
    counting_sources: HashSet<PathBuf>,
}

impl FolderFiles {
    fn copy_to(&self, model: &mut Model) {
        model.symbol_files = self.symbols.clone();
        model.source_files = self.sources.clone();
    }
}

impl Worker {
    fn run(&mut self, start: Start, commands: Receiver<Command>) {
        let folders = pdb_folder_list(&self.state.symbol_folders);
        let mut system = match start(&folders) {
            Ok(system) => system,
            Err(error) => {
                self.state.error = Some(error);
                self.publish();
                return;
            }
        };
        self.state.started = true;
        if let Some(per_second) = self.settings.sample_rate {
            self.apply(Command::SampleRate(per_second), system.as_mut());
        }
        self.pick_first_process(system.as_mut());
        let replay = system.replay_seconds();
        if replay > 0 {
            self.play(replay, system.as_mut());
        }
        self.refresh(system.as_mut());

        loop {
            let deadline = Instant::now() + REFRESH;
            loop {
                let wait = deadline.saturating_duration_since(Instant::now());
                match commands.recv_timeout(wait) {
                    Ok(command) => {
                        self.apply(command, system.as_mut());
                        self.update(system.as_mut());
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    // The window closed.
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            if self.step(system.as_mut()) {
                self.update(system.as_mut());
            }
        }
    }

    /// Takes one second of samples and waits. False when paused.
    fn step(&mut self, system: &mut dyn System) -> bool {
        system.set_paused(self.state.paused);
        let tick = system.take_tick();
        let waits = system.take_waits();
        if self.state.paused {
            return false;
        }
        self.heap_now = system.heap_snapshot();
        self.record_history(&tick, system);
        self.window.push(tick);
        if let Some(waits) = waits {
            if self.stale_waits > 0 {
                self.stale_waits -= 1;
            } else {
                // Waits come out about two seconds after they end.
                let second = self.window.next_second().saturating_sub(1 + WAITS_DELAY);
                self.wait_window.push(second, waits);
            }
        }
        true
    }

    /// Plays a saved recording all at once, then holds it like a
    /// recording that just stopped.
    fn play(&mut self, seconds: usize, system: &mut dyn System) {
        self.state.opened = self.settings.opened.clone();
        if self.state.selected.is_some() && system.start_waits(&[]).is_ok() {
            self.apply(Command::TrackWaits(true), system);
        }
        for _ in 0..seconds {
            self.step(system);
            if let Some(snapshot) = self.take_heap_snapshot(system) {
                self.record_heap_trend(&snapshot, system);
            }
        }
        self.state.paused = true;
        self.state.recorded = true;
    }

    /// Keeps what the heap holds this second, for picking a spike later,
    /// and gives the rows, freed ones included.
    fn record_heap_trend(
        &mut self,
        snapshot: &HeapSnapshot,
        system: &mut dyn System,
    ) -> Vec<HeapRow> {
        let rows = heap_rows_with_freed(snapshot, &self.heap_filter(), system);
        if system.heap_over_time() {
            self.heap_trend
                .record(self.window.next_second(), &rows, &snapshot.stacks);
        }
        rows
    }

    /// The heap taken with this second's samples, else a fresh one.
    fn take_heap_snapshot(&mut self, system: &mut dyn System) -> Option<HeapSnapshot> {
        self.heap_now.take().or_else(|| system.heap_snapshot())
    }

    /// What the recorded heap holds this second, for the memory chart.
    fn heap_held_now(&self, system: &mut dyn System) -> u64 {
        if self.state.heap_pid.is_none() {
            return 0;
        }
        let Some(snapshot) = &self.heap_now else {
            return 0;
        };
        let filter = self.heap_filter();
        snapshot
            .stacks
            .iter()
            .filter(|stack| filter.matches(stack.pid, system))
            .map(|stack| stack.live_bytes)
            .sum()
    }

    /// Which processes the heap table covers.
    fn heap_filter(&self) -> Filter {
        match &self.following {
            Some((program, _)) => Filter {
                pid: None,
                name: Some(program.clone()),
            },
            None => Filter {
                pid: self.state.heap_pid,
                name: None,
            },
        }
    }

    /// The seconds the heap's growth is measured over: the stretch picked
    /// above the table, or the last minute when everything is shown. The
    /// trend's seconds are one ahead of the window's: the heap at second
    /// n is taken after n seconds were played.
    fn heap_span(&self) -> (usize, usize) {
        match self.state.period {
            Period::All => self.heap_trend.last(GROWTH_SECONDS),
            Period::Last(seconds) => self.heap_trend.last(seconds),
            Period::Range(from, to) => (from + 1, to + 1),
        }
    }

    /// Applies `--pid`/`--name` from the command line, and `--heap`.
    fn pick_first_process(&mut self, system: &mut dyn System) {
        let pid = self.settings.pid.or_else(|| {
            let name = self.settings.name.as_deref()?;
            system
                .processes()
                .into_iter()
                .find(|(_, process)| crate::profile::name_matches(process, name))
                .map(|(pid, _)| pid)
        });
        self.state.selected = pid;
        system.watch(pid);
        self.update_focus(system);
        if self.settings.heap && pid.is_some() {
            self.apply(Command::TrackHeap(true), system);
        }
        if let Some(program) = self.settings.wait_for.clone() {
            self.apply(Command::WaitForStart(Some(program)), system);
        }
    }

    fn apply(&mut self, command: Command, system: &mut dyn System) {
        let new_process = matches!(command, Command::SelectProcess(_));
        self.apply_to_state(command, system);
        // The threads of the newly picked process, not the last one's.
        if new_process {
            system.watch(self.state.selected);
            self.alive.clear();
            // Recording running and waiting moves to the new process and
            // starts over, so the map holds only that process.
            if self.state.wait_pid.is_some() && self.state.opened.is_none() {
                self.apply_to_state(Command::TrackWaits(self.state.selected.is_some()), system);
            }
            if let Some(pid) = self.state.selected {
                self.update_threads(pid, system);
            }
        }
        self.update_focus(system);
    }

    /// Keeps call stacks only for the picked process and the program
    /// waited for or followed, which makes sampling much lighter on a
    /// busy machine. With all processes shown, every stack is kept.
    fn update_focus(&mut self, system: &mut dyn System) {
        if self.state.opened.is_some() {
            return;
        }
        let pids: Vec<u32> = self.state.selected.into_iter().collect();
        let program = self
            .waiting
            .as_ref()
            .or(self.following.as_ref())
            .map(|(program, _)| program.clone());
        let focus = (pids, program);
        if self.focus.as_ref() != Some(&focus) {
            system.focus(&focus.0, focus.1.as_deref());
            self.focus = Some(focus);
        }
    }

    fn apply_to_state(&mut self, command: Command, system: &mut dyn System) {
        let state = &mut self.state;
        match command {
            Command::SelectProcess(pid) => {
                state.selected = pid;
                state.thread_history.clear();
                state.thread_peak = 0;
                state.row = None;
                state.frame = None;
                state.process_history.clear();
                state.memory_history.clear();
                state.heap_history.clear();
            }
            Command::SelectRow(row) => {
                state.row = row;
                state.frame = None;
            }
            Command::ShowFrame(location) => state.frame = Some(location),
            Command::SetView(view) => {
                state.view = view;
                state.row = None;
                state.frame = None;
            }
            Command::SetSymbolFolders(folders) => {
                // Shown first: loading the symbols can take a while.
                state.symbol_folders = folders.clone();
                self.count_folder_files();
                self.publish();
                system.set_symbol_folders(&pdb_folder_list(&folders));
                // New PDBs can add variables to the frame already shown.
                self.frame_for = None;
                self.save_folders();
            }
            Command::SetSourceFolders(folders) => {
                state.source_folders = folders.clone();
                self.count_folder_files();
                self.publish();
                self.source_map =
                    SourceMap::new(&self.settings.source_maps, folders).unwrap_or_default();
                self.found_sources.clear();
                self.save_folders();
            }
            Command::TrackHeap(on) => {
                self.following = None;
                self.heap_trend = HeapTrend::default();
                state.heap_error = None;
                state.heap_pid = None;
                state.heap_note = None;
                state.heap_silent = false;
                if !on {
                    state.waiting_for = None;
                    self.waiting = None;
                }
                system.stop_heap();
                if on && let Some(pid) = state.selected {
                    match system.start_heap(&[pid]) {
                        Ok(()) => {
                            state.heap_pid = Some(pid);
                            self.heap_started = Instant::now();
                            self.heap_protected = system.is_protected(pid);
                        }
                        Err(error) => state.heap_error = Some(error),
                    }
                }
            }
            Command::WaitForStart(None) => {
                state.waiting_for = None;
                self.waiting = None;
                self.following = None;
                // The recordings for the program, not for one process.
                if state.heap_pid.is_none() {
                    system.stop_heap();
                }
                if state.wait_pid.is_none() {
                    system.stop_waits();
                }
            }
            Command::WaitForStart(Some(name)) => {
                let program = program_file_name(&name);
                let running = system
                    .processes()
                    .into_iter()
                    .filter(|(_, name)| name.eq_ignore_ascii_case(&program))
                    .map(|(pid, _)| pid)
                    .collect();
                self.following = None;
                self.heap_trend = HeapTrend::default();
                state.heap_error = None;
                state.heap_pid = None;
                state.heap_note = None;
                state.heap_silent = false;
                // The heap of a new process is only recorded when Windows
                // traces it from its start; the recording runs without a
                // process filter, and only marked programs send events.
                let heap = system.trace_heap_from_start(&program).and_then(|()| {
                    system.stop_heap();
                    system.start_heap(&[])
                });
                match heap {
                    Ok(()) => self.heap_started = Instant::now(),
                    Err(error) => state.heap_error = Some(error),
                }
                // Waits are not recorded while waiting: Windows would take
                // a call stack on every context switch of the machine for
                // as long as the wait lasts. The Waits view records the
                // program once it runs.
                state.wait_error = None;
                state.wait_pid = None;
                system.stop_waits();
                self.wait_window.clear();
                // The program is only noticed while sampling runs.
                if state.paused {
                    self.stale_waits = WAITS_DELAY + 1;
                }
                state.paused = false;
                state.recorded = false;
                state.waiting_for = Some(program.clone());
                self.waiting = Some((program, running));
            }
            Command::HeapByGrowth(on) => state.heap_by_growth = on,
            Command::SetPeriod(period) => {
                self.window.set_period(period);
                self.wait_window.set_period(period);
                state.period = period;
            }
            Command::Reset => {
                state.recorded = false;
                // Samples taken before the click still sit in the recorder.
                system.take_tick();
                system.restart_tape();
                self.window.reset();
                self.wait_window.reset();
                // The wait recorder holds a few seconds of events back to
                // sort them; starting it again drops those too.
                if let Some(pid) = state.wait_pid
                    && let Err(error) = system.start_waits(&[pid])
                {
                    state.wait_pid = None;
                    state.wait_error = Some(error);
                }
            }
            Command::TrackWaits(on) => {
                state.wait_error = None;
                state.wait_pid = None;
                system.stop_waits();
                self.wait_window.clear();
                if on && let Some(pid) = state.selected {
                    match system.start_waits(&[pid]) {
                        Ok(()) => state.wait_pid = Some(pid),
                        Err(error) => state.wait_error = Some(error),
                    }
                }
            }
            Command::Record(on) => self.record(on, system),
            Command::SampleRate(per_second) => match system.set_sample_rate(per_second) {
                Ok(()) => state.sample_rate = Some(per_second),
                Err(error) => state.save_message = Some(error),
            },
            Command::Save(path) => {
                state.save_message = Some(match system.save(&path) {
                    Ok(seconds) => format!("Saved {seconds} s to {}", path.display()),
                    Err(error) => format!("Could not save: {error}"),
                });
            }
            Command::Pause(paused) => {
                if state.paused && !paused {
                    self.stale_waits = WAITS_DELAY + 1;
                }
                state.paused = paused;
                state.recorded &= paused;
            }
        }
    }

    /// Measuring only: counting starts again from now and nothing is
    /// worked out or shown until it stops. Then the numbers stay frozen on
    /// what was measured, to be looked at in peace.
    fn record(&mut self, on: bool, system: &mut dyn System) {
        if on {
            self.apply(Command::Reset, system);
            self.apply(Command::SetPeriod(Period::All), system);
            self.apply(Command::Pause(false), system);
            self.state.row = None;
            self.state.frame = None;
            self.state.recording = Some(self.window.next_second());
        } else if self.state.recording.take().is_some() {
            self.state.paused = true;
            self.state.recorded = true;
        }
    }

    /// Works out what the window shows, except while measuring only.
    fn update(&mut self, system: &mut dyn System) {
        if self.state.recording.is_some() {
            self.state.history_end = self.window.next_second();
            if let Some(snapshot) = self.take_heap_snapshot(system) {
                self.record_heap_trend(&snapshot, system);
            }
            self.publish();
        } else {
            self.refresh(system);
        }
    }

    fn record_history(&mut self, tick: &crate::profile::Tick, system: &mut dyn System) {
        let busy = percent(
            tick.samples - tick.idle_samples.min(tick.samples),
            tick.samples,
        );
        push_limited(&mut self.state.busy_history, busy as f32);

        if let Some(pid) = self.state.selected {
            let process: u64 = tick
                .stacks
                .iter()
                .filter(|((stack_pid, _), _)| *stack_pid == pid)
                .map(|(_, count)| *count)
                .sum();
            push_limited(
                &mut self.state.process_history,
                percent(process, tick.samples) as f32,
            );
            let megabytes = system.memory(pid).map_or(0.0, |memory| {
                memory.private_bytes as f32 / (1024.0 * 1024.0)
            });
            push_limited(&mut self.state.memory_history, megabytes);
            let heap = self.heap_held_now(system);
            push_limited(
                &mut self.state.heap_history,
                heap as f32 / (1024.0 * 1024.0),
            );
            self.update_threads(pid, system);
            push_limited(
                &mut self.state.thread_history,
                self.state.thread_count as f32,
            );
        }
    }

    fn refresh(&mut self, system: &mut dyn System) {
        let filter = Filter {
            pid: self.state.selected,
            name: None,
        };

        let report = build_report(&self.window, &filter, system);
        self.state.busy_percent = report.busy_percent;
        self.state.seconds = report.seconds;
        self.state.history_end = self.window.next_second();
        self.state.cpu_rows = report.rows;
        self.update_symbol_status();
        self.state.sampling_note = system.sampling_note();
        self.forget_reused_pids(system);
        self.pick_started_program(system);
        self.state.processes = process_rows(&self.window, system);
        self.state.selected_name = self.state.selected.map(|pid| system.process_name(pid));
        self.state.private_bytes = self
            .state
            .selected
            .and_then(|pid| system.memory(pid))
            .map(|memory| memory.private_bytes);

        let snapshot = self.take_heap_snapshot(system);
        match &snapshot {
            Some(snapshot) => {
                self.state.heap_name = match (&self.following, self.state.heap_pid) {
                    (Some((program, _)), _) => program.clone(),
                    (None, Some(pid)) => system.process_name(pid),
                    (None, None) => String::new(),
                };
                let mut rows = self.record_heap_trend(snapshot, system);
                let span = self.heap_span();
                self.heap_trend.fill_growth(&mut rows, span);
                // Memory freed again still shows when it rose in the stretch.
                rows.retain(|row| row.live_blocks > 0 || row.growth > 0);
                if self.state.heap_by_growth {
                    rows.sort_by_key(|row| (Reverse(row.growth), Reverse(row.live_bytes)));
                }
                self.state.heap_trends = rows
                    .iter()
                    .take(TREND_ROWS)
                    .map(|row| self.heap_trend.trend(row, TREND_POINTS))
                    .collect();
                self.state.heap_growth = self.heap_trend.total_growth(span);
                self.state.heap_rows = rows;
                self.state.heap_held = self.state.heap_rows.iter().map(|r| r.live_bytes).sum();
                self.state.heap_dropped = snapshot.dropped;
                self.state.heap_silent = snapshot.events == 0
                    && self.state.waiting_for.is_none()
                    && self.heap_started.elapsed().as_secs() >= 5;
                self.state.heap_note = self.state.heap_rows.is_empty().then(|| {
                    heap_note(&HeapProgress {
                        seconds: self.heap_started.elapsed().as_secs(),
                        events: snapshot.events,
                        stacks_matched: snapshot.stacks_matched,
                        protected: self.heap_protected,
                    })
                });
            }
            None => {
                self.state.heap_rows.clear();
                self.state.heap_trends.clear();
                self.state.heap_held = 0;
                self.state.heap_growth = 0;
            }
        }

        self.state.wait_rows = match self.state.wait_pid {
            Some(pid) => build_wait_report(
                &self.wait_window,
                &Filter {
                    pid: Some(pid),
                    name: None,
                },
                system,
            ),
            None => Vec::new(),
        };

        self.build_thread_rows(system);

        // Call stacks and source for the selected row.
        let mut paths = Vec::new();
        let mut wakers = Vec::new();
        let mut hot = None;
        let mut address = None;
        if let Some(key) = &self.state.row {
            match self.state.view {
                View::Cpu => {
                    if let Some(row) = self
                        .state
                        .cpu_rows
                        .iter()
                        .find(|r| same_row(key, r.pid, &r.function, &r.module))
                    {
                        hot = Some((row.file.clone(), row.line));
                        address = Some(row.address);
                        paths = call_paths(&self.window, row, system, CALL_PATHS_SHOWN)
                            .into_iter()
                            .map(|path| path_view(path, |n| format!("{n} samples")))
                            .collect();
                    }
                }
                View::Heap => {
                    if let (Some(snapshot), Some(row)) = (
                        &snapshot,
                        self.state.heap_rows.iter().find(|r| {
                            same_row(key, r.pid, &r.function, &r.module)
                                && key.virtual_alloc == r.virtual_alloc
                        }),
                    ) {
                        hot = Some((row.file.clone(), row.line));
                        address = Some(row.address);
                        paths = if self.state.heap_by_growth {
                            let span = self.heap_span();
                            heap_rise_paths(
                                snapshot,
                                row,
                                &self.heap_trend,
                                span,
                                system,
                                CALL_PATHS_SHOWN,
                            )
                            .into_iter()
                            .map(|path| {
                                path_view(path, |bytes| format!("rose {}", byte_size(bytes)))
                            })
                            .collect()
                        } else {
                            heap_call_paths(snapshot, row, system, CALL_PATHS_SHOWN)
                                .into_iter()
                                .map(|path| {
                                    path_view(path, |bytes| format!("{} held", byte_size(bytes)))
                                })
                                .collect()
                        };
                    }
                }
                View::Threads => {
                    if let Some(row) = self
                        .state
                        .thread_rows
                        .iter()
                        .find(|r| key.function == r.tid.to_string())
                    {
                        if let Some(start) = &row.start {
                            hot = Some((start.file.clone(), start.line));
                        }
                        let rows = &self.state.thread_rows;
                        let link_view = |tid: u32, stats: &WaitStats| {
                            let other = rows.iter().find(|r| r.tid == tid);
                            PathView {
                                amount: format!(
                                    "thread {}: {} over {} waits",
                                    other.map_or(tid.to_string(), ThreadRow::label),
                                    duration_text(stats.total),
                                    stats.count
                                ),
                                frames: other.and_then(|r| r.start.clone()).into_iter().collect(),
                                inside: None,
                            }
                        };
                        let links = &self.state.wake_links;
                        wakers = links
                            .iter()
                            .filter(|l| l.to == row.tid)
                            .map(|l| link_view(l.from, &l.stats))
                            .collect();
                        paths = links
                            .iter()
                            .filter(|l| l.from == row.tid)
                            .map(|l| link_view(l.to, &l.stats))
                            .collect();
                    }
                }
                View::Waits => {
                    if let Some(row) = self
                        .state
                        .wait_rows
                        .iter()
                        .find(|r| same_row(key, r.pid, &r.function, &r.module))
                    {
                        hot = Some((row.file.clone(), row.line));
                        address = Some(row.address);
                        paths = wait_paths(&self.wait_window, row, false, system, CALL_PATHS_SHOWN)
                            .into_iter()
                            .map(|path| wait_path_view(path, None))
                            .collect();
                        wakers = wait_paths(&self.wait_window, row, true, system, CALL_PATHS_SHOWN)
                            .into_iter()
                            .map(|path| {
                                let who = match path.pid {
                                    0 => "the kernel: a timer or finished I/O".to_string(),
                                    pid => format!("{} ({pid})", system.process_name(pid)),
                                };
                                wait_path_view(path, Some(who))
                            })
                            .collect();
                    }
                }
            }
        }
        self.state.paths = paths;
        self.state.wakers = wakers;
        self.update_stack_frame(address, system);
        if let Some(frame) = &self.state.frame {
            hot = Some((frame.file.clone(), frame.line));
        }
        self.state.source = hot.map(|(file, line)| self.read_source(file, line));
        self.publish();
    }

    /// Counts the threads the process has now and learns their names.
    fn update_threads(&mut self, pid: u32, system: &mut dyn System) {
        let threads = system.threads(pid);
        self.state.thread_count = threads.len();
        self.state.thread_peak = self.state.thread_peak.max(threads.len());
        if self.thread_names.len() > 100_000 {
            self.thread_names.clear();
        }
        self.alive = threads.iter().map(|t| t.tid).collect();
        for thread in threads {
            match self.thread_names.get_mut(&thread.tid) {
                // A thread can name itself after it started.
                Some((name, _)) => *name = thread.name,
                None => {
                    let start = (thread.start_address != 0)
                        .then(|| system.locate(pid, thread.start_address));
                    self.thread_names.insert(thread.tid, (thread.name, start));
                }
            }
        }
    }

    /// Every thread seen in the selected process: the ones alive now, and
    /// the ones that ran or waited while waits were recorded.
    fn build_thread_rows(&mut self, system: &mut dyn System) {
        let Some(pid) = self.state.selected else {
            self.state.thread_rows.clear();
            self.state.wake_links.clear();
            return;
        };
        let stats = self.wait_window.threads(pid);
        let seconds = self.wait_window.seconds().max(1) as f64;
        let mut tids: Vec<u32> = self.alive.iter().copied().collect();
        tids.extend(stats.keys().filter(|tid| !self.alive.contains(tid)));
        let longest = self.wait_window.longest_waits();
        let thread_stacks = self.window.thread_stacks();
        let recording = self.state.wait_pid == Some(pid);
        let mut rows: Vec<ThreadRow> = tids
            .into_iter()
            .map(|tid| {
                let (name, start) = self.thread_names.get(&tid).cloned().unwrap_or_default();
                let stats = stats.get(&tid).copied().unwrap_or_default();
                let alive = self.alive.contains(&tid);
                let ran_in = thread_stacks
                    .get(&tid)
                    .filter(|(stack_pid, _)| *stack_pid == pid)
                    .and_then(|(_, frames)| blame(pid, frames, system))
                    .map(|(_, location, _)| location.function);
                let waited_in = longest
                    .get(&tid)
                    .and_then(|(frames, _)| blame(pid, frames, system))
                    .map(|(_, location, inner)| (location.function, wait_kind(&inner)));
                let (state, doing) = thread_activity(alive, recording, &stats, ran_in, waited_in);
                ThreadRow {
                    tid,
                    name,
                    start,
                    cpu_percent: stats.running as f64 / 1e9 / seconds * 100.0,
                    stats,
                    state,
                    doing,
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            (b.stats.running + b.stats.waiting)
                .cmp(&(a.stats.running + a.stats.waiting))
                .then(a.tid.cmp(&b.tid))
        });
        self.state.thread_rows = rows;

        let mut links: Vec<WakeLink> = self
            .wait_window
            .wakes(&stats)
            .into_iter()
            .map(|((from_pid, from, to), stats)| WakeLink {
                from_process: format!("{} ({from_pid})", system.process_name(from_pid)),
                from,
                to,
                stats,
            })
            .collect();
        links.sort_by_key(|link| std::cmp::Reverse(link.stats.total));
        self.state.wake_links = links;
    }

    /// After WaitForStart, picks the first new process of that program and
    /// records everything for it. The heap recording already holds its
    /// allocations from its start, so it keeps running. When that process
    /// exits and another new one of the program runs, picks that one.
    fn pick_started_program(&mut self, system: &mut dyn System) {
        if self.waiting.is_none()
            && let Some(selected) = self.state.selected
            && self.following.is_some()
            && !self.alive_pids.contains(&selected)
        {
            self.waiting = self.following.take();
        }
        let Some((program, running)) = &self.waiting else {
            return;
        };
        let started = self
            .alive_pids
            .iter()
            .copied()
            .filter(|pid| !running.contains(pid))
            .find(|pid| {
                self.names
                    .get(pid)
                    .is_some_and(|name| name.eq_ignore_ascii_case(program))
            });
        let Some(pid) = started else {
            return;
        };
        self.state.caught = Some((program.clone(), pid));
        self.following = self.waiting.take();
        self.state.waiting_for = None;
        self.apply(Command::SelectProcess(Some(pid)), system);
        if system.heap_snapshot().is_some() {
            self.state.heap_pid = Some(pid);
            self.heap_protected = system.is_protected(pid);
        }
    }

    /// A process id that now belongs to a program with another name was
    /// reused; the old program's samples must not count for the new one.
    /// Samples of programs that simply exited are kept, to look at later.
    fn forget_reused_pids(&mut self, system: &mut dyn System) {
        self.alive_pids.clear();
        for (pid, name) in system.processes() {
            self.alive_pids.insert(pid);
            match self.names.insert(pid, name.clone()) {
                Some(old) if old != name => self.window.forget(pid),
                _ => {}
            }
        }
    }

    /// Looked up once per selected row; the PDB does not change while
    /// the program runs.
    fn update_stack_frame(&mut self, address: Option<u64>, system: &mut dyn System) {
        let key = self.state.row.clone().zip(address);
        if key == self.frame_for {
            return;
        }
        self.state.stack_frame = match &key {
            Some((row, address)) if *address != 0 => system.stack_frame(row.pid, *address),
            _ => None,
        };
        self.frame_for = key;
    }

    fn read_source(&self, file: Option<String>, line: u32) -> SourceView {
        let Some(file) = file else {
            return SourceView {
                path: String::new(),
                line,
                lines: Err(
                    "No line information. Add the folder with the PDB on the left.".to_string(),
                ),
            };
        };
        let path = self.source_map.find(&file);
        let lines = source::read_around(&path, line, SOURCE_CONTEXT).map_err(|_| {
            format!(
                "{file} was not found. Add the folder that holds a copy of the sources on the left."
            )
        });
        SourceView { path, line, lines }
    }

    fn publish(&self) {
        // The same lock order as the folder counting thread: files, then
        // the model.
        let files = self.folder_files.lock().unwrap_or_else(|p| p.into_inner());
        let mut model = self.model.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.state.clone();
        files.copy_to(&mut state);
        *model = Arc::new(state);
        drop(model);
        drop(files);
        self.ctx.request_repaint();
    }
}

fn same_row(key: &RowKey, pid: u32, function: &str, module: &str) -> bool {
    key.pid == pid && key.function == function && key.module == module
}

fn wait_path_view(path: WaitPath, who: Option<String>) -> PathView {
    let amount = format!(
        "{} over {} waits",
        duration_text(path.stats.total),
        path.stats.count
    );
    PathView {
        amount: match who {
            Some(who) => format!("{who} · {amount}"),
            None => amount,
        },
        inside: inside_text(&path.inside),
        frames: path.frames,
    }
}

fn path_view(path: CallPath, amount: impl Fn(u64) -> String) -> PathView {
    PathView {
        amount: amount(path.samples),
        inside: inside_text(&path.inside),
        frames: path.frames,
    }
}

/// Every running process, busiest first, with its CPU share over the window.
fn process_rows(window: &Window, system: &mut dyn System) -> Vec<ProcessRow> {
    let samples = window.samples();
    let busy: HashMap<u32, u64> = window.process_samples();
    let mut rows: Vec<ProcessRow> = system
        .processes()
        .into_iter()
        .filter(|(pid, _)| *pid != 0)
        .map(|(pid, name)| ProcessRow {
            pid,
            name,
            cpu_percent: percent(busy.get(&pid).copied().unwrap_or(0), samples),
            is_32_bit: system.is_32_bit(pid),
        })
        .collect();
    rows.sort_by(|a, b| {
        b.cpu_percent
            .total_cmp(&a.cpu_percent)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    rows
}

impl Worker {
    /// Counts the files in folders not counted yet, on a thread of its
    /// own. The page says "looking inside" until the count arrives.
    fn count_folder_files(&mut self) {
        let symbols = &self.state.symbol_folders;
        let sources = &self.state.source_folders;
        let (new_symbols, new_sources) = {
            let mut files = self.folder_files.lock().unwrap_or_else(|p| p.into_inner());
            // A removed folder is counted again if it comes back.
            files.symbols.retain(|folder, _| symbols.contains(folder));
            files.sources.retain(|folder, _| sources.contains(folder));
            let new = |list: &[PathBuf],
                       known: &HashMap<PathBuf, Option<usize>>,
                       counting: &mut HashSet<PathBuf>| {
                let new = list
                    .iter()
                    .filter(|folder| !known.contains_key(*folder) && !counting.contains(*folder))
                    .cloned()
                    .collect::<Vec<_>>();
                counting.extend(new.iter().cloned());
                new
            };
            let files = &mut *files;
            (
                new(symbols, &files.symbols, &mut files.counting_symbols),
                new(sources, &files.sources, &mut files.counting_sources),
            )
        };
        if new_symbols.is_empty() && new_sources.is_empty() {
            return;
        }
        let files = self.folder_files.clone();
        let model = self.model.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let lock = || files.lock().unwrap_or_else(|p| p.into_inner());
            let show = || {
                lock().copy_to(Arc::make_mut(
                    &mut model.lock().unwrap_or_else(|p| p.into_inner()),
                ));
                ctx.request_repaint();
            };
            for folder in new_symbols {
                let n = folders::count_files(&folder, folders::is_symbol_file);
                let mut files = lock();
                files.counting_symbols.remove(&folder);
                files.symbols.insert(folder, n);
                drop(files);
                show();
            }
            for folder in new_sources {
                let n = folders::count_files(&folder, folders::is_source_file);
                let mut files = lock();
                files.counting_sources.remove(&folder);
                files.sources.insert(folder, n);
                drop(files);
                show();
            }
        });
    }

    /// Remembers the folder lists for the next start.
    fn save_folders(&mut self) {
        let folders = saved::Folders {
            symbols: self.state.symbol_folders.clone(),
            sources: self.state.source_folders.clone(),
        };
        self.state.save_error = saved::save(&folders)
            .err()
            .map(|e| format!("Could not save the folders for next time: {e}"));
    }

    fn update_symbol_status(&mut self) {
        let mut status = SymbolStatus::default();
        let mut unnamed: HashMap<String, usize> = HashMap::new();
        if self.found_sources.len() > 10_000 {
            self.found_sources.clear();
        }
        for row in &self.state.cpu_rows {
            if row.address == 0 {
                continue; // kernel time
            }
            status.functions += 1;
            if row.function.starts_with("0x") || row.function.contains("+0x") {
                *unnamed.entry(row.module.clone()).or_default() += 1;
            } else {
                status.named += 1;
            }
            let Some(file) = &row.file else {
                continue;
            };
            status.with_source += 1;
            let source_map = &self.source_map;
            let found = self.found_sources.entry(file.clone()).or_insert_with(|| {
                let path = source_map.find(file);
                (!std::path::Path::new(&path).is_file()).then_some(path)
            });
            match found {
                None => status.source_found += 1,
                Some(path) if !status.missing_sources.contains(path) => {
                    status.missing_sources.push(path.clone())
                }
                Some(_) => {}
            }
        }
        status.unnamed_modules = unnamed.into_iter().collect();
        status
            .unnamed_modules
            .sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        self.state.symbol_status = status;
    }
}

fn pdb_folder_list(roots: &[PathBuf]) -> Vec<String> {
    roots
        .iter()
        .flat_map(|root| folders::pdb_folders(root))
        .map(|folder| folder.display().to_string())
        .collect()
}

fn push_limited(history: &mut VecDeque<f32>, value: f32) {
    if history.len() == HISTORY_SECONDS {
        history.pop_front();
    }
    history.push_back(value);
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_note_says_why_the_table_is_empty() {
        let progress = |seconds, events, stacks_matched, protected| HeapProgress {
            seconds,
            events,
            stacks_matched,
            protected,
        };
        assert!(heap_note(&progress(1, 0, 0, false)).starts_with("Waiting"));
        assert!(heap_note(&progress(10, 0, 0, false)).contains("own allocator"));
        assert!(!heap_note(&progress(10, 0, 0, false)).contains("protected"));
        assert!(heap_note(&progress(10, 0, 0, true)).contains("protected process"));
        assert!(heap_note(&progress(10, 50, 0, false)).contains("call stack"));
        assert!(heap_note(&progress(10, 50, 9, false)).contains("still held"));
    }
}
