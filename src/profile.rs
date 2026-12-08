//! Turning raw samples into the table pdbtop shows.
//!
//! Nothing in here talks to Windows, so it can be tested anywhere. The
//! Windows side feeds a `Recorder` from the ETW callback and implements
//! `Resolver` with DbgHelp.

use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};
use std::mem;

use crate::events::{Sample, StackWalk};
use crate::own::own_frame;

/// Addresses at or above this are kernel addresses on x64 Windows.
const KERNEL_START: u64 = 0xFFFF_8000_0000_0000;

/// Name used for samples that never left kernel code.
pub const KERNEL_FUNCTION: &str = "[kernel]";

pub fn is_kernel(address: u64) -> bool {
    address >= KERNEL_START
}

/// Samples gathered during one refresh interval.
#[derive(Default)]
pub struct Tick {
    /// Every sample on every CPU, idle included.
    pub samples: u64,
    pub idle_samples: u64,
    /// (process id, frames) -> how many samples had exactly that stack.
    pub stacks: HashMap<(u32, Vec<u64>), u64>,
    /// The last stack sampled on each thread: thread id -> (process, frames).
    pub threads: HashMap<u32, (u32, Vec<u64>)>,
}

/// Collects events as they arrive from ETW.
///
/// When a sample lands in kernel code, Windows can report the kernel part
/// and the user part of the stack as two separate events with the same
/// timestamp and thread. We hold the last stack back until we know the
/// next event is not its continuation.
#[derive(Default)]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub struct Recorder {
    tick: Tick,
    pending: Option<StackWalk>,
}

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
impl Recorder {
    pub fn add_sample(&mut self, sample: Sample) {
        self.tick.samples += 1;
        if sample.thread_id == 0 {
            self.tick.idle_samples += 1;
        }
    }

    pub fn add_stack(&mut self, stack: StackWalk) {
        if let Some(pending) = &mut self.pending
            && pending.timestamp == stack.timestamp
            && pending.thread_id == stack.thread_id
        {
            pending.frames.extend(stack.frames);
            return;
        }
        self.flush_pending();
        self.pending = Some(stack);
    }

    /// Hands over everything collected since the last call.
    pub fn take_tick(&mut self) -> Tick {
        self.flush_pending();
        mem::take(&mut self.tick)
    }

    fn flush_pending(&mut self) {
        let Some(stack) = self.pending.take() else {
            return;
        };
        // Process 0 is the idle process. It is already counted by add_sample.
        if stack.process_id == 0 {
            return;
        }
        // A process outside the focus: its share of the CPU still counts,
        // for the process list, but not where it was.
        if stack.frames.is_empty() {
            *self
                .tick
                .stacks
                .entry((stack.process_id, Vec::new()))
                .or_default() += 1;
            return;
        }
        self.tick
            .threads
            .insert(stack.thread_id, (stack.process_id, stack.frames.clone()));
        *self
            .tick
            .stacks
            .entry((stack.process_id, stack.frames))
            .or_default() += 1;
    }
}

/// How much time the table covers.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Period {
    /// Everything since the start or the last reset. Rows settle down
    /// as samples pile up, so the table is easy to read.
    #[default]
    All,
    /// The last few seconds, to watch the program change.
    Last(usize),
    /// A stretch picked on the chart: seconds `from..=to`, counted from
    /// the start of pdbtop.
    Range(usize, usize),
}

/// Seconds kept one by one, for `Period::Last` and `Period::Range`.
pub const HISTORY_SECONDS: usize = 600;

/// Distinct stacks remembered for the history before it starts over.
const MAX_HISTORY_STACKS: usize = 2_000_000;

/// One second of the history. Stacks are stored once in `Window` and
/// referred to by number, so ten minutes stay small.
#[derive(Default)]
struct Second {
    samples: u64,
    idle_samples: u64,
    stacks: Vec<(u32, u64)>,
    /// (thread, stack id) of each thread's last sample in the second.
    threads: Vec<(u32, u32)>,
}

/// The samples the table is computed from: a running total since the
/// start (or the last reset), and the last ten minutes second by second.
#[derive(Default)]
pub struct Window {
    total: Tick,
    total_seconds: usize,
    history: VecDeque<Second>,
    /// The number of the next second pushed, counted from the start.
    next: usize,
    /// The first second after the last reset.
    reset_at: usize,
    stack_ids: HashMap<(u32, Vec<u64>), u32>,
    stacks: Vec<(u32, Vec<u64>)>,
    period: Period,
    /// The seconds of `period` added up, when it is not `All`.
    view: Tick,
}

impl Window {
    pub fn new(period: Period) -> Self {
        Window {
            period,
            ..Default::default()
        }
    }

    pub fn push(&mut self, tick: Tick) {
        self.total.samples += tick.samples;
        self.total.idle_samples += tick.idle_samples;
        for (key, count) in &tick.stacks {
            *self.total.stacks.entry(key.clone()).or_default() += count;
        }
        self.total.threads.extend(tick.threads.clone());
        self.total_seconds += 1;

        if self.stacks.len() > MAX_HISTORY_STACKS {
            self.history.clear();
            self.stack_ids.clear();
            self.stacks.clear();
        }
        let mut second = Second {
            samples: tick.samples,
            idle_samples: tick.idle_samples,
            stacks: Vec::with_capacity(tick.stacks.len()),
            threads: Vec::with_capacity(tick.threads.len()),
        };
        for (key, count) in tick.stacks {
            let id = self.stack_id(key);
            second.stacks.push((id, count));
        }
        for (tid, key) in tick.threads {
            let id = self.stack_id(key);
            second.threads.push((tid, id));
        }
        if self.history.len() == HISTORY_SECONDS {
            self.history.pop_front();
        }
        self.history.push_back(second);
        self.next += 1;
        self.update_view();
    }

    fn stack_id(&mut self, key: (u32, Vec<u64>)) -> u32 {
        let next_id = self.stacks.len() as u32;
        *self.stack_ids.entry(key.clone()).or_insert_with(|| {
            self.stacks.push(key);
            next_id
        })
    }

    pub fn set_period(&mut self, period: Period) {
        self.period = period;
        self.update_view();
    }

    /// The number of the next second, counted from the start; the last
    /// second pushed is one less.
    pub fn next_second(&self) -> usize {
        self.next
    }

    /// Forgets the samples of one process.
    pub fn forget(&mut self, pid: u32) {
        self.total
            .stacks
            .retain(|(stack_pid, _), _| *stack_pid != pid);
        self.total
            .threads
            .retain(|_, (stack_pid, _)| *stack_pid != pid);
        let stacks = &self.stacks;
        for second in &mut self.history {
            second
                .stacks
                .retain(|(id, _)| stacks[*id as usize].0 != pid);
        }
        self.update_view();
    }

    /// Forgets the running total; counting starts again from now. The
    /// history stays, so a stretch before the reset can still be picked.
    pub fn reset(&mut self) {
        self.total = Tick::default();
        self.total_seconds = 0;
        self.reset_at = self.next;
        if matches!(self.period, Period::Last(_)) {
            self.update_view();
        }
    }

    /// The seconds the table covers, as numbers counted from the start.
    fn span(&self) -> std::ops::Range<usize> {
        let kept = self.next - self.history.len();
        let (from, to) = match self.period {
            Period::All => (self.next - self.total_seconds, self.next),
            Period::Last(seconds) => (
                self.next.saturating_sub(seconds).max(self.reset_at),
                self.next,
            ),
            Period::Range(from, to) => (from, to.saturating_add(1).min(self.next)),
        };
        from.max(kept)..to.max(from.max(kept))
    }

    fn update_view(&mut self) {
        if self.period == Period::All {
            self.view = Tick::default();
            return;
        }
        let kept = self.next - self.history.len();
        let mut view = Tick::default();
        for index in self.span() {
            let second = &self.history[index - kept];
            view.samples += second.samples;
            view.idle_samples += second.idle_samples;
            for (id, count) in &second.stacks {
                *view
                    .stacks
                    .entry(self.stacks[*id as usize].clone())
                    .or_default() += count;
            }
            for (tid, id) in &second.threads {
                view.threads.insert(*tid, self.stacks[*id as usize].clone());
            }
        }
        self.view = view;
    }

    /// The seconds the table covers.
    pub fn seconds(&self) -> usize {
        match self.period {
            Period::All => self.total_seconds,
            _ => self.span().len(),
        }
    }

    fn ticks(&self) -> Box<dyn Iterator<Item = &Tick> + '_> {
        match self.period {
            Period::All => Box::new(std::iter::once(&self.total)),
            _ => Box::new(std::iter::once(&self.view)),
        }
    }

    /// The last stack sampled on each thread in the time covered:
    /// thread id -> (process, frames).
    pub fn thread_stacks(&self) -> HashMap<u32, (u32, Vec<u64>)> {
        let mut threads = HashMap::new();
        for tick in self.ticks() {
            threads.extend(tick.threads.clone());
        }
        threads
    }

    /// All samples in the window, idle included.
    pub fn samples(&self) -> u64 {
        self.ticks().map(|tick| tick.samples).sum()
    }

    fn idle_samples(&self) -> u64 {
        self.ticks().map(|tick| tick.idle_samples).sum()
    }

    /// Samples per process over the window.
    pub fn process_samples(&self) -> HashMap<u32, u64> {
        let mut totals = HashMap::new();
        for (pid, _, count) in self.stacks() {
            *totals.entry(pid).or_default() += count;
        }
        totals
    }

    fn stacks(&self) -> impl Iterator<Item = (u32, &Vec<u64>, u64)> {
        self.ticks()
            .flat_map(|tick| tick.stacks.iter())
            .map(|((pid, frames), count)| (*pid, frames, *count))
    }
}

/// Where an address points: function, module and, if the PDB has it,
/// the source line.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Location {
    pub function: String,
    pub module: String,
    pub file: Option<String>,
    pub line: u32,
}

impl Location {
    fn kernel() -> Self {
        Location {
            function: KERNEL_FUNCTION.to_string(),
            module: "kernel".to_string(),
            file: None,
            line: 0,
        }
    }
}

/// What one call of a function puts on the stack, read from the binary
/// and its PDB.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StackFrame {
    /// Bytes the function reserves on each call, return address included.
    /// None when the binary has no unwind data for it (32-bit code).
    pub frame_bytes: Option<u64>,
    /// Parameters and local variables, largest first. Empty without a
    /// PDB, and incomplete in optimized builds.
    pub variables: Vec<Variable>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Variable {
    pub name: String,
    pub type_name: String,
    pub size: u64,
    pub parameter: bool,
    /// Kept in a register, so it takes no stack space of its own.
    pub in_register: bool,
}

/// Looks up symbols and process names. Implemented with DbgHelp on Windows
/// and with a fake in tests.
pub trait Resolver {
    fn locate(&mut self, pid: u32, address: u64) -> Location;
    fn process_name(&mut self, pid: u32) -> String;
    /// The stack frame of the function that contains `address`.
    fn stack_frame(&mut self, _pid: u32, _address: u64) -> Option<StackFrame> {
        None
    }
}

/// Which processes to show. Empty means all of them.
#[derive(Clone, Default)]
pub struct Filter {
    pub pid: Option<u32>,
    pub name: Option<String>,
}

impl Filter {
    pub fn matches(&self, pid: u32, resolver: &mut dyn Resolver) -> bool {
        if let Some(wanted) = self.pid
            && pid != wanted
        {
            return false;
        }
        if let Some(wanted) = &self.name
            && !name_matches(&resolver.process_name(pid), wanted)
        {
            return false;
        }
        true
    }
}

/// `app` and `app.exe` both match `App.exe`.
pub fn name_matches(name: &str, wanted: &str) -> bool {
    name.eq_ignore_ascii_case(wanted) || name.eq_ignore_ascii_case(&format!("{wanted}.exe"))
}

/// The file name of a program as the system lists it: on Windows `app`
/// becomes `app.exe`.
pub fn program_file_name(name: &str) -> String {
    let name = name.trim();
    if !cfg!(windows) || name.to_ascii_lowercase().ends_with(".exe") {
        name.to_string()
    } else {
        format!("{name}.exe")
    }
}

/// One line of the table: a function in a process.
#[derive(Clone, Debug)]
pub struct Row {
    pub pid: u32,
    pub process: String,
    pub function: String,
    pub module: String,
    /// An address inside the function, for looking up its stack frame.
    /// 0 for kernel time.
    pub address: u64,
    /// The source line inside this function that got the most samples.
    pub file: Option<String>,
    pub line: u32,
    pub samples: u64,
    /// Share of all CPU time on the machine (all cores, idle included).
    pub total_percent: f64,
    /// Share of the time this process spent on a CPU.
    pub process_percent: f64,
}

pub struct Report {
    pub rows: Vec<Row>,
    pub busy_percent: f64,
    pub samples: u64,
    pub seconds: usize,
}

/// The frame a sample is counted under: the program's own code that was
/// running or had called into Windows (see `own`), or None if the sample
/// never left the kernel.
fn leaf(pid: u32, frames: &[u64], resolver: &mut dyn Resolver) -> Option<u64> {
    own_frame(pid, frames, resolver).map(|index| frames[index])
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

pub fn build_report(window: &Window, filter: &Filter, resolver: &mut dyn Resolver) -> Report {
    let samples = window.samples();
    let idle = window.idle_samples();

    let mut process_samples: HashMap<u32, u64> = HashMap::new();
    let mut leaf_samples: HashMap<(u32, Option<u64>), u64> = HashMap::new();
    for (pid, frames, count) in window.stacks() {
        if !filter.matches(pid, resolver) {
            continue;
        }
        *process_samples.entry(pid).or_default() += count;
        // Sampled while another process was in focus: no stack to show.
        if frames.is_empty() {
            continue;
        }
        let leaf = leaf(pid, frames, resolver);
        *leaf_samples.entry((pid, leaf)).or_default() += count;
    }

    // Group addresses into functions, and remember which line was hottest.
    struct Group {
        location: Location,
        address: u64,
        samples: u64,
        line_samples: HashMap<(Option<String>, u32), u64>,
    }
    let mut groups: HashMap<(u32, String, String), Group> = HashMap::new();
    for ((pid, address), count) in leaf_samples {
        let location = match address {
            Some(address) => resolver.locate(pid, address),
            None => Location::kernel(),
        };
        let key = (pid, location.module.clone(), location.function.clone());
        let group = groups.entry(key).or_insert_with(|| Group {
            location: location.clone(),
            address: address.unwrap_or(0),
            samples: 0,
            line_samples: HashMap::new(),
        });
        group.samples += count;
        *group
            .line_samples
            .entry((location.file.clone(), location.line))
            .or_default() += count;
    }

    let mut rows: Vec<Row> = groups
        .into_iter()
        .map(|((pid, module, function), group)| {
            let ((file, line), _) = group
                .line_samples
                .into_iter()
                .max_by_key(|(_, count)| *count)
                .unwrap_or(((group.location.file, group.location.line), 0));
            Row {
                pid,
                process: resolver.process_name(pid),
                function,
                module,
                address: group.address,
                file,
                line,
                samples: group.samples,
                total_percent: percent(group.samples, samples),
                process_percent: percent(group.samples, process_samples[&pid]),
            }
        })
        .collect();
    rows.sort_by(|a, b| b.samples.cmp(&a.samples).then(a.function.cmp(&b.function)));

    Report {
        rows,
        busy_percent: percent(samples - idle, samples),
        samples,
        seconds: window.seconds(),
    }
}

/// One distinct way the program reached a function, innermost frame first.
#[derive(Debug, PartialEq)]
pub struct CallPath {
    pub samples: u64,
    pub frames: Vec<Location>,
    /// The Windows or runtime functions the first frame was inside,
    /// innermost first. Empty when the program's own code was running.
    pub inside: Vec<Location>,
}

/// The most common call stacks that ended in `row`'s function.
pub fn call_paths(
    window: &Window,
    row: &Row,
    resolver: &mut dyn Resolver,
    limit: usize,
) -> Vec<CallPath> {
    const MAX_FRAMES: usize = 40;

    // Stacks by their user-mode frames, and how many of those frames are
    // Windows code inside the row's function.
    let mut paths: HashMap<(Vec<u64>, usize), u64> = HashMap::new();
    for (pid, frames, count) in window.stacks() {
        if pid != row.pid {
            continue;
        }
        let own = own_frame(pid, frames, resolver);
        let leaf = match own {
            Some(index) => resolver.locate(pid, frames[index]),
            None => Location::kernel(),
        };
        if leaf.module != row.module || leaf.function != row.function {
            continue;
        }
        let user = |frames: &[u64]| -> Vec<u64> {
            frames.iter().copied().filter(|a| !is_kernel(*a)).collect()
        };
        let own = own.unwrap_or(frames.len());
        let mut addresses = user(&frames[..own]);
        let inside = addresses.len();
        addresses.extend(user(&frames[own..]).into_iter().take(MAX_FRAMES));
        *paths.entry((addresses, inside)).or_default() += count;
    }

    // Different addresses can resolve to the same functions and lines, so
    // merge again after symbolizing. The Windows function called is part
    // of the key: reading a file and taking a lock are different paths.
    // (function, file, line) of each frame, and the Windows function called.
    type Key = (Vec<(String, String, u32)>, String);
    let mut merged: HashMap<Key, CallPath> = HashMap::new();
    for ((addresses, inside), count) in paths {
        let mut frames: Vec<Location> = addresses
            .iter()
            .map(|address| resolver.locate(row.pid, *address))
            .collect();
        let inside: Vec<Location> = frames.drain(..inside).collect();
        let called = inside.last().map_or(String::new(), |l| l.function.clone());
        let key = frames
            .iter()
            .map(|f| {
                (
                    f.function.clone(),
                    f.file.clone().unwrap_or_default(),
                    f.line,
                )
            })
            .collect();
        merged
            .entry((key, called))
            .or_insert(CallPath {
                samples: 0,
                frames,
                inside,
            })
            .samples += count;
    }

    let mut paths: Vec<CallPath> = merged.into_values().collect();
    paths.sort_by_key(|path| Reverse(path.samples));
    paths.truncate(limit);
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolves 0x1000..0x1fff to `hot` and everything else to `other`.
    struct FakeResolver;

    impl Resolver for FakeResolver {
        fn locate(&mut self, _pid: u32, address: u64) -> Location {
            if (0x5000..0x6000).contains(&address) {
                return Location {
                    function: "NtReadFile".to_string(),
                    module: "ntdll.dll".to_string(),
                    file: None,
                    line: 0,
                };
            }
            let (function, line) = if (0x1000..0x2000).contains(&address) {
                ("hot", if address == 0x1010 { 12 } else { 10 })
            } else {
                ("other", 1)
            };
            Location {
                function: function.to_string(),
                module: "app.exe".to_string(),
                file: Some("app.cpp".to_string()),
                line,
            }
        }

        fn process_name(&mut self, pid: u32) -> String {
            if pid == 7 { "app.exe" } else { "other.exe" }.to_string()
        }
    }

    fn stack(timestamp: u64, pid: u32, thread: u32, frames: &[u64]) -> StackWalk {
        StackWalk {
            timestamp,
            process_id: pid,
            thread_id: thread,
            frames: frames.to_vec(),
        }
    }

    fn sample(thread_id: u32) -> Sample {
        Sample { thread_id }
    }

    #[test]
    fn split_kernel_and_user_stacks_are_joined() {
        let mut recorder = Recorder::default();
        recorder.add_stack(stack(5, 7, 1, &[0xFFFF_F800_0000_1000]));
        recorder.add_stack(stack(5, 7, 1, &[0x1000, 0x3000]));
        recorder.add_stack(stack(6, 7, 1, &[0x1000]));

        let tick = recorder.take_tick();
        assert_eq!(
            tick.stacks
                .get(&(7, vec![0xFFFF_F800_0000_1000, 0x1000, 0x3000])),
            Some(&1)
        );
        assert_eq!(tick.stacks.get(&(7, vec![0x1000])), Some(&1));
        assert_eq!(tick.stacks.len(), 2);
    }

    /// A process outside the focus comes without frames: it counts for
    /// the process's share of the CPU, but makes no row.
    #[test]
    fn processes_outside_the_focus_are_only_counted() {
        let mut recorder = Recorder::default();
        recorder.add_sample(sample(1));
        recorder.add_sample(sample(2));
        recorder.add_stack(stack(1, 7, 1, &[0x1000, 0x3000]));
        recorder.add_stack(stack(2, 9, 2, &[]));
        let mut window = Window::new(Period::All);
        window.push(recorder.take_tick());

        let busy = window.process_samples();
        assert_eq!(busy.get(&9), Some(&1));
        let report = build_report(&window, &Filter::default(), &mut FakeResolver);
        assert!(report.rows.iter().all(|row| row.pid == 7));
    }

    #[test]
    fn idle_is_counted_but_not_shown() {
        let mut recorder = Recorder::default();
        recorder.add_sample(sample(0));
        recorder.add_sample(sample(42));
        recorder.add_stack(stack(1, 0, 0, &[0xFFFF_F800_0000_1000]));

        let tick = recorder.take_tick();
        assert_eq!(tick.samples, 2);
        assert_eq!(tick.idle_samples, 1);
        assert!(tick.stacks.is_empty());
    }

    fn sample_window() -> Window {
        let mut recorder = Recorder::default();
        for _ in 0..8 {
            recorder.add_sample(sample(1));
        }
        for _ in 0..2 {
            recorder.add_sample(sample(0));
        }
        recorder.add_stack(stack(1, 7, 1, &[0x1000, 0x3000]));
        recorder.add_stack(stack(2, 7, 1, &[0x1010, 0x3000]));
        recorder.add_stack(stack(3, 7, 1, &[0x1010, 0x3000]));
        recorder.add_stack(stack(4, 7, 1, &[0x3000]));
        recorder.add_stack(stack(5, 9, 2, &[0x3000]));
        recorder.add_stack(stack(6, 7, 1, &[0xFFFF_F800_0000_1000]));

        let mut window = Window::new(Period::Last(5));
        window.push(recorder.take_tick());
        window
    }

    #[test]
    fn report_groups_by_function_and_picks_the_hot_line() {
        let window = sample_window();
        let report = build_report(&window, &Filter::default(), &mut FakeResolver);

        assert_eq!(report.samples, 10);
        assert_eq!(report.busy_percent, 80.0);

        let top = &report.rows[0];
        assert_eq!(top.function, "hot");
        assert_eq!(top.samples, 3);
        assert_eq!(top.line, 12);
        assert_eq!(top.total_percent, 30.0);
        assert_eq!(top.process_percent, 60.0);
    }

    #[test]
    fn time_in_windows_is_charged_to_the_code_that_called_it() {
        let mut recorder = Recorder::default();
        recorder.add_sample(sample(1));
        recorder.add_stack(stack(1, 7, 1, &[0xFFFF_F800_0000_1000, 0x5000, 0x1000]));
        let mut window = Window::new(Period::All);
        window.push(recorder.take_tick());

        let report = build_report(&window, &Filter::default(), &mut FakeResolver);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].function, "hot");

        let paths = call_paths(&window, &report.rows[0], &mut FakeResolver, 5);
        assert_eq!(paths[0].frames[0].function, "hot");
        assert_eq!(paths[0].inside[0].function, "NtReadFile");
    }

    #[test]
    fn kernel_only_samples_get_their_own_row() {
        let window = sample_window();
        let report = build_report(&window, &Filter::default(), &mut FakeResolver);

        assert!(
            report
                .rows
                .iter()
                .any(|row| row.function == KERNEL_FUNCTION && row.pid == 7)
        );
    }

    #[test]
    fn filter_by_name_ignores_case_and_exe() {
        let window = sample_window();
        let filter = Filter {
            pid: None,
            name: Some("APP".to_string()),
        };
        let report = build_report(&window, &filter, &mut FakeResolver);

        assert!(report.rows.iter().all(|row| row.pid == 7));
        assert_eq!(report.rows.len(), 3);
    }

    #[test]
    fn call_paths_merge_same_lines() {
        let window = sample_window();
        let report = build_report(&window, &Filter::default(), &mut FakeResolver);
        let paths = call_paths(&window, &report.rows[0], &mut FakeResolver, 5);

        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0].samples, 2);
        assert_eq!(paths[0].frames[0].line, 12);
        assert_eq!(paths[0].frames[1].function, "other");
    }

    #[test]
    fn window_drops_old_ticks() {
        let mut window = Window::new(Period::Last(2));
        for _ in 0..3 {
            window.push(Tick {
                samples: 1,
                ..Tick::default()
            });
        }
        assert_eq!(window.seconds(), 2);
        assert_eq!(window.samples(), 2);
    }

    #[test]
    fn window_keeps_a_running_total_until_reset() {
        let mut window = Window::new(Period::All);
        for _ in 0..100 {
            let mut tick = Tick {
                samples: 10,
                ..Tick::default()
            };
            tick.stacks.insert((1, vec![0x1000]), 3);
            window.push(tick);
        }
        assert_eq!(window.seconds(), 100);
        assert_eq!(window.samples(), 1000);
        assert_eq!(window.process_samples()[&1], 300);

        window.set_period(Period::Last(5));
        assert_eq!(window.samples(), 50);

        // Seconds 10 to 19, counted from 0.
        window.set_period(Period::Range(10, 19));
        assert_eq!(window.seconds(), 10);
        assert_eq!(window.process_samples()[&1], 30);

        window.reset();
        window.set_period(Period::Last(5));
        assert_eq!(window.samples(), 0);
        // A stretch from before the reset can still be picked.
        window.set_period(Period::Range(10, 19));
        assert_eq!(window.samples(), 100);
        window.set_period(Period::All);
        assert_eq!(window.seconds(), 0);
    }
}

#[cfg(test)]
mod thread_stack_tests {
    use super::*;

    #[test]
    fn thread_stacks_follow_the_period() {
        let mut window = Window::new(Period::All);
        for frame in [0x1000, 0x2000, 0x3000] {
            let mut tick = Tick::default();
            tick.threads.insert(7, (1, vec![frame]));
            window.push(tick);
        }
        assert_eq!(window.thread_stacks()[&7], (1, vec![0x3000]));
        window.set_period(Period::Range(0, 1));
        assert_eq!(window.thread_stacks()[&7], (1, vec![0x2000]));
    }
}
