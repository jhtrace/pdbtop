//! Where threads wait, and which code woke them up.
//!
//! The operating system reports three things: a thread stopped running to
//! wait (with the call stack where it stopped), some other code made it
//! ready to run (with that code's call stack), and it ran again. Put
//! together, a wait on a lock shows both sides: the thread stuck behind
//! the lock and the code that released it.
//!
//! Nothing in here talks to the operating system, so it can be tested
//! anywhere. Times are in nanoseconds.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::mem;

use crate::profile::{CallPath, Filter, HISTORY_SECONDS, Location, Period, Resolver, is_kernel};

/// Events reach us out of order across CPUs, so they are held this long
/// and sorted before they are paired up.
const REORDER_DELAY: u64 = 2_000_000_000;
/// Bounds, so a long run cannot grow without limit.
const MAX_PENDING_EVENTS: usize = 2_000_000;
const MAX_BLOCKED_THREADS: usize = 100_000;

/// A call stack and the thread it was taken on.
#[derive(Clone, Debug, PartialEq)]
pub struct Stack {
    pub pid: u32,
    pub tid: u32,
    /// Innermost first, kernel frames included.
    pub frames: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq)]
enum Event {
    /// `tid` stopped running: to wait, or because another thread got
    /// its CPU.
    Stopped {
        time: u64,
        tid: u32,
        waits: bool,
        stack: Option<Stack>,
    },
    /// `waker` made `tid` ready to run.
    Readied { time: u64, tid: u32, waker: Stack },
    /// `tid` got a CPU again.
    Resumed {
        time: u64,
        tid: u32,
        stack: Option<Stack>,
    },
}

impl Event {
    fn time(&self) -> u64 {
        match self {
            Event::Stopped { time, .. }
            | Event::Readied { time, .. }
            | Event::Resumed { time, .. } => *time,
        }
    }
}

/// One way of waiting: the same waiting stack, woken by the same stack.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct WaitKey {
    pub pid: u32,
    pub frames: Vec<u64>,
    /// Process and stack of the code that woke the thread. None when
    /// nothing was seen waking it (it timed out, or the event was lost).
    pub waker: Option<(u32, Vec<u64>)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WaitStats {
    pub count: u64,
    pub total: u64,
    pub longest: u64,
}

impl WaitStats {
    fn add(&mut self, duration: u64) {
        self.count += 1;
        self.total += duration;
        self.longest = self.longest.max(duration);
    }

    fn merge(&mut self, other: &WaitStats) {
        self.count += other.count;
        self.total += other.total;
        self.longest = self.longest.max(other.longest);
    }
}

/// What one thread of a watched process did.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ThreadStats {
    pub pid: u32,
    /// Time on a CPU.
    pub running: u64,
    /// Time stopped in a wait, and how many waits.
    pub waiting: u64,
    pub waits: u64,
}

impl ThreadStats {
    fn merge(&mut self, other: &ThreadStats) {
        self.pid = other.pid;
        self.running += other.running;
        self.waiting += other.waiting;
        self.waits += other.waits;
    }
}

/// A thread woke another one: (waking process, waking thread, woken thread).
pub type WakeKey = (u32, u32, u32);

/// Waits that ended during one refresh interval.
#[derive(Default)]
pub struct WaitTick {
    pub waits: HashMap<WaitKey, WaitStats>,
    pub threads: HashMap<u32, ThreadStats>,
    /// Which thread woke which, and the waiting that ended.
    pub wakes: HashMap<WakeKey, WaitStats>,
    /// Each thread's longest wait: thread id -> (stack, nanoseconds).
    pub longest: HashMap<u32, (Vec<u64>, u64)>,
}

impl WaitTick {
    pub fn merge(&mut self, other: &WaitTick) {
        for (key, stats) in &other.waits {
            self.waits.entry(key.clone()).or_default().merge(stats);
        }
        for (tid, stats) in &other.threads {
            self.threads.entry(*tid).or_default().merge(stats);
        }
        for (key, stats) in &other.wakes {
            self.wakes.entry(*key).or_default().merge(stats);
        }
        for (tid, wait) in &other.longest {
            self.note_wait(*tid, &wait.0, wait.1);
        }
    }

    fn note_wait(&mut self, tid: u32, frames: &[u64], duration: u64) {
        let longest = self.longest.get(&tid).map_or(0, |wait| wait.1);
        if duration > longest || !self.longest.contains_key(&tid) {
            self.longest.insert(tid, (frames.to_vec(), duration));
        }
    }
}

struct Blocked {
    since: u64,
    stack: Option<Stack>,
    waker: Option<Stack>,
}

/// Pairs up the events of the watched processes into waits.
///
/// Feed it with `switched`, `readied` and `stack` in the order the events
/// arrive: a call stack always comes right after the event it belongs to.
#[derive(Default)]
pub struct WaitTracker {
    watched: HashSet<u32>,
    /// Threads seen in watched processes. Other threads are ignored early.
    threads: HashSet<u32>,
    /// The last event, still taking its call stack.
    open: Option<Open>,
    pending: Vec<Event>,
    newest: u64,
    blocked: HashMap<u32, Blocked>,
    /// When each watched thread last got a CPU.
    running_since: HashMap<u32, u64>,
    /// The process of each watched thread.
    thread_pids: HashMap<u32, u32>,
    tick: WaitTick,
}

enum Open {
    Switch {
        time: u64,
        old: u32,
        new: u32,
        old_waits: bool,
        old_stack: Option<Stack>,
        new_stack: Option<Stack>,
    },
    Ready {
        time: u64,
        tid: u32,
        stack: Option<Stack>,
    },
}

impl WaitTracker {
    pub fn new(pids: &[u32]) -> Self {
        WaitTracker {
            watched: pids.iter().copied().collect(),
            ..Default::default()
        }
    }

    /// A CPU switched from thread `old` to thread `new`. `old_waits` says
    /// whether `old` stopped to wait, rather than being preempted.
    pub fn switched(&mut self, time: u64, old: u32, new: u32, old_waits: bool) {
        self.close();
        self.newest = self.newest.max(time);
        self.open = Some(Open::Switch {
            time,
            old,
            new,
            old_waits,
            old_stack: None,
            new_stack: None,
        });
    }

    /// The running thread made `tid` ready to run.
    pub fn readied(&mut self, time: u64, tid: u32) {
        self.close();
        self.newest = self.newest.max(time);
        self.open = Some(Open::Ready {
            time,
            tid,
            stack: None,
        });
    }

    /// A call stack for the last event. The kernel and user halves of a
    /// stack can come as two parts. A switch carries the stack of the
    /// thread that starts running, which shows where it had been waiting.
    pub fn stack(&mut self, time: u64, pid: u32, tid: u32, frames: &[u64]) {
        if self.watched.contains(&pid) {
            self.threads.insert(tid);
            self.thread_pids.insert(tid, pid);
        }
        let slot = match &mut self.open {
            Some(Open::Switch {
                time: at,
                old,
                new,
                old_stack,
                new_stack,
                ..
            }) if *at == time => {
                if tid == *new {
                    new_stack
                } else if tid == *old {
                    old_stack
                } else {
                    return;
                }
            }
            Some(Open::Ready {
                time: at, stack, ..
            }) if *at == time => stack,
            _ => return,
        };
        match slot {
            Some(stack) if stack.tid == tid => stack.frames.extend_from_slice(frames),
            Some(_) => {}
            None => {
                *slot = Some(Stack {
                    pid,
                    tid,
                    frames: frames.to_vec(),
                })
            }
        }
    }

    /// Hands over the waits that ended, up to a little while ago.
    pub fn take_tick(&mut self) -> WaitTick {
        self.close();
        self.pending.sort_by_key(Event::time);
        let cutoff = self.newest.saturating_sub(REORDER_DELAY);
        let ready = self.pending.partition_point(|event| event.time() <= cutoff);
        let events: Vec<Event> = self.pending.drain(..ready).collect();
        for event in events {
            self.apply(event);
        }
        mem::take(&mut self.tick)
    }

    fn close(&mut self) {
        match self.open.take() {
            Some(Open::Switch {
                time,
                old,
                new,
                old_waits,
                old_stack,
                new_stack,
            }) => {
                if self.threads.contains(&old) {
                    self.push(Event::Stopped {
                        time,
                        tid: old,
                        waits: old_waits,
                        stack: old_stack,
                    });
                }
                if self.threads.contains(&new) {
                    self.push(Event::Resumed {
                        time,
                        tid: new,
                        stack: new_stack,
                    });
                }
            }
            Some(Open::Ready {
                time,
                tid,
                stack: Some(waker),
            }) if self.threads.contains(&tid) => self.push(Event::Readied { time, tid, waker }),
            _ => {}
        }
    }

    fn push(&mut self, event: Event) {
        if self.pending.len() < MAX_PENDING_EVENTS {
            self.pending.push(event);
        }
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Stopped {
                time,
                tid,
                waits,
                stack,
            } => {
                if let Some(since) = self.running_since.remove(&tid)
                    && let Some(pid) = self.thread_pids.get(&tid)
                {
                    let thread = self.tick.threads.entry(tid).or_default();
                    thread.pid = *pid;
                    thread.running += time.saturating_sub(since);
                }
                if !waits {
                    return;
                }
                if self.blocked.len() >= MAX_BLOCKED_THREADS {
                    self.blocked.clear();
                    self.running_since.clear();
                }
                self.blocked.insert(
                    tid,
                    Blocked {
                        since: time,
                        stack,
                        waker: None,
                    },
                );
            }
            Event::Readied { tid, waker, .. } => {
                if let Some(blocked) = self.blocked.get_mut(&tid)
                    && blocked.waker.is_none()
                    && waker.tid != tid
                {
                    blocked.waker = Some(waker);
                }
            }
            Event::Resumed { time, tid, stack } => {
                self.running_since.insert(tid, time);
                let Some(blocked) = self.blocked.remove(&tid) else {
                    return;
                };
                let Some(stack) = stack.or(blocked.stack) else {
                    return;
                };
                if !self.watched.contains(&stack.pid) {
                    return;
                }
                let duration = time.saturating_sub(blocked.since);
                let thread = self.tick.threads.entry(tid).or_default();
                thread.pid = stack.pid;
                thread.waiting += duration;
                thread.waits += 1;
                // A waker with no user code is the kernel finishing I/O or
                // a timer, on whatever thread it interrupted.
                if let Some(waker) = &blocked.waker
                    && waker.frames.iter().any(|a| !is_kernel(*a))
                {
                    self.tick
                        .wakes
                        .entry((waker.pid, waker.tid, tid))
                        .or_default()
                        .add(duration);
                }
                self.tick.note_wait(tid, &stack.frames, duration);
                let key = WaitKey {
                    pid: stack.pid,
                    frames: stack.frames,
                    waker: blocked.waker.map(|w| (w.pid, w.frames)),
                };
                self.tick.waits.entry(key).or_default().add(duration);
            }
        }
    }
}

/// Waits since the start (or the last reset) and over the last ten
/// minutes, like `profile::Window`.
#[derive(Default)]
pub struct WaitWindow {
    total: WaitTick,
    total_seconds: usize,
    /// Each second's waits, with the second's number counted from the
    /// start of pdbtop (the same numbers `profile::Window` uses).
    history: VecDeque<(usize, WaitTick)>,
    next: usize,
    reset_at: usize,
    period: Period,
}

impl WaitWindow {
    pub fn new(period: Period) -> Self {
        WaitWindow {
            period,
            ..Default::default()
        }
    }

    pub fn push(&mut self, second: usize, tick: WaitTick) {
        self.total.merge(&tick);
        self.total_seconds += 1;
        if self.history.len() == HISTORY_SECONDS {
            self.history.pop_front();
        }
        self.history.push_back((second, tick));
        self.next = second + 1;
    }

    pub fn set_period(&mut self, period: Period) {
        self.period = period;
    }

    /// Forgets the running total; the history stays for picking a stretch.
    pub fn reset(&mut self) {
        self.total = WaitTick::default();
        self.total_seconds = 0;
        self.reset_at = self.next;
    }

    /// Forgets everything, for a new recording.
    pub fn clear(&mut self) {
        *self = WaitWindow::new(self.period);
    }

    fn span(&self) -> std::ops::RangeInclusive<usize> {
        match self.period {
            Period::All => 0..=usize::MAX,
            Period::Last(seconds) => {
                self.next.saturating_sub(seconds).max(self.reset_at)..=usize::MAX
            }
            Period::Range(from, to) => from..=to,
        }
    }

    /// The seconds covered.
    pub fn seconds(&self) -> usize {
        match self.period {
            Period::All => self.total_seconds,
            _ => self.ticks().count(),
        }
    }

    fn ticks(&self) -> Box<dyn Iterator<Item = &WaitTick> + '_> {
        if self.period == Period::All {
            return Box::new(std::iter::once(&self.total));
        }
        let span = self.span();
        Box::new(
            self.history
                .iter()
                .filter(move |(second, _)| span.contains(second))
                .map(|(_, tick)| tick),
        )
    }

    fn waits(&self) -> impl Iterator<Item = (&WaitKey, &WaitStats)> {
        self.ticks().flat_map(|tick| tick.waits.iter())
    }

    /// What each thread of process `pid` did.
    pub fn threads(&self, pid: u32) -> HashMap<u32, ThreadStats> {
        let mut threads: HashMap<u32, ThreadStats> = HashMap::new();
        for tick in self.ticks() {
            for (tid, stats) in &tick.threads {
                if stats.pid == pid {
                    threads.entry(*tid).or_default().merge(stats);
                }
            }
        }
        threads
    }

    /// Each thread's longest wait in the time covered: (stack, nanoseconds).
    pub fn longest_waits(&self) -> HashMap<u32, (Vec<u64>, u64)> {
        let mut longest = WaitTick::default();
        for tick in self.ticks() {
            for (tid, wait) in &tick.longest {
                longest.note_wait(*tid, &wait.0, wait.1);
            }
        }
        longest.longest
    }

    /// Which thread woke which thread of process `pid`, and how much
    /// waiting that ended.
    pub fn wakes(&self, threads: &HashMap<u32, ThreadStats>) -> HashMap<WakeKey, WaitStats> {
        let mut wakes: HashMap<WakeKey, WaitStats> = HashMap::new();
        for tick in self.ticks() {
            for (key, stats) in &tick.wakes {
                if threads.contains_key(&key.2) {
                    wakes.entry(*key).or_default().merge(stats);
                }
            }
        }
        wakes
    }
}

/// One line of the waits table: a function in a process that waited.
#[derive(Clone, Debug)]
pub struct WaitRow {
    pub pid: u32,
    pub function: String,
    pub module: String,
    pub address: u64,
    pub file: Option<String>,
    pub line: u32,
    /// What it waited for, as far as the stack tells: "lock", "sleep"...
    pub kind: &'static str,
    pub stats: WaitStats,
}

/// Libraries that do the waiting on behalf of the program. A wait is
/// blamed on the first frame outside them, which is the code that asked.
const SYSTEM_MODULES: &[&str] = &[
    "ntdll.dll",
    "wow64.dll",
    "wow64cpu.dll",
    "wow64win.dll",
    "kernelbase.dll",
    "kernel32.dll",
    "ucrtbase.dll",
    "ucrtbased.dll",
    "win32u.dll",
    "user32.dll",
    "combase.dll",
    "rpcrt4.dll",
    "ws2_32.dll",
    "mswsock.dll",
    "libc.so.6",
    "libpthread.so.0",
];

fn is_system_module(module: &str) -> bool {
    let module = module.to_ascii_lowercase();
    SYSTEM_MODULES.contains(&module.as_str())
        || module.starts_with("msvcp")
        || module.starts_with("vcruntime")
        || module.starts_with("libstdc++")
}

/// Source folders of the C and C++ runtimes. Their code is often linked
/// into the program itself, with line numbers, but it is not the user's.
const LIBRARY_SOURCES: &[&str] = &[
    "\\vctools\\",
    "\\crts\\",
    "\\microsoft visual studio\\",
    "\\windows kits\\",
    "/usr/include/",
    "/include/c++/",
];

/// Code the user wrote: it has a source line outside the runtimes.
fn is_user_code(location: &Location) -> bool {
    let Some(file) = &location.file else {
        return false;
    };
    let file = file.to_ascii_lowercase();
    !is_system_module(&location.module) && !LIBRARY_SOURCES.iter().any(|dir| file.contains(dir))
}

/// Where a wait or a wake-up is blamed: the first frame of the user's own
/// code, else the first frame outside system libraries, else the first
/// user frame. Returns the frame's address, its location, and the
/// locations of the frames inside it (which tell what kind of wait it is).
pub fn blame(
    pid: u32,
    frames: &[u64],
    resolver: &mut dyn Resolver,
) -> Option<(u64, Location, Vec<Location>)> {
    let user: Vec<u64> = frames.iter().copied().filter(|a| !is_kernel(*a)).collect();
    let locations: Vec<Location> = user.iter().map(|a| resolver.locate(pid, *a)).collect();
    let index = locations
        .iter()
        .position(is_user_code)
        .or_else(|| locations.iter().position(|l| !is_system_module(&l.module)))
        .or((!locations.is_empty()).then_some(0))?;
    let inner = locations[..index].to_vec();
    Some((user[index], locations[index].clone(), inner))
}

/// Names a wait from the system functions it went through. The frames
/// next to the user's code come first: they are public functions with
/// exact names, while deeper ones may only be named after the nearest
/// export when there is no PDB for the system DLL.
pub fn wait_kind(inner: &[Location]) -> &'static str {
    const KINDS: &[(&str, &str)] = &[
        ("CriticalSection", "lock"),
        ("SRWLock", "lock"),
        ("Mtx_lock", "lock"),
        ("pthread_mutex", "lock"),
        ("ConditionVariable", "condition variable"),
        ("Cnd_wait", "condition variable"),
        ("pthread_cond", "condition variable"),
        ("GetQueuedCompletionStatus", "idle (thread pool)"),
        ("RemoveIoCompletion", "idle (thread pool)"),
        ("ReadFile", "file I/O"),
        ("WriteFile", "file I/O"),
        ("DeviceIoControl", "file I/O"),
        ("FlushFileBuffers", "file I/O"),
        ("recv", "network"),
        ("send", "network"),
        ("select", "network"),
        ("WSAPoll", "network"),
        ("Sleep", "sleep"),
        ("DelayExecution", "sleep"),
        ("nanosleep", "sleep"),
        ("WaitForSingleObject", "wait for object"),
        ("WaitForMultipleObjects", "wait for object"),
        ("WaitOnAddress", "wait on address"),
        ("join", "thread join"),
    ];
    for location in inner.iter().rev() {
        for (pattern, kind) in KINDS {
            if location.function.contains(pattern) {
                return kind;
            }
        }
    }
    if inner.is_empty() {
        "in kernel"
    } else {
        "other"
    }
}

pub fn build_wait_report(
    window: &WaitWindow,
    filter: &Filter,
    resolver: &mut dyn Resolver,
) -> Vec<WaitRow> {
    // Merge first by stack, so each stack is resolved once.
    let mut by_stack: HashMap<(u32, &Vec<u64>), WaitStats> = HashMap::new();
    for (key, stats) in window.waits() {
        by_stack
            .entry((key.pid, &key.frames))
            .or_default()
            .merge(stats);
    }

    struct Group {
        row: WaitRow,
        line_time: HashMap<(Option<String>, u32), u64>,
        kind_time: HashMap<&'static str, u64>,
    }
    let mut groups: HashMap<(u32, String, String), Group> = HashMap::new();
    for ((pid, frames), stats) in by_stack {
        if !filter.matches(pid, resolver) {
            continue;
        }
        let Some((address, location, inner)) = blame(pid, frames, resolver) else {
            continue;
        };
        let group = groups
            .entry((pid, location.module.clone(), location.function.clone()))
            .or_insert_with(|| Group {
                row: WaitRow {
                    pid,
                    function: location.function.clone(),
                    module: location.module.clone(),
                    address,
                    file: None,
                    line: 0,
                    kind: "",
                    stats: WaitStats::default(),
                },
                line_time: HashMap::new(),
                kind_time: HashMap::new(),
            });
        *group.kind_time.entry(wait_kind(&inner)).or_default() += stats.total;
        group.row.stats.merge(&stats);
        *group
            .line_time
            .entry((location.file.clone(), location.line))
            .or_default() += stats.total;
    }

    let mut rows: Vec<WaitRow> = groups
        .into_values()
        .map(|mut group| {
            // The line and the kind of wait with the most waiting time.
            // Ties go to the smaller value, so refreshes agree.
            if let Some(((file, line), _)) = group
                .line_time
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
            {
                group.row.file = file;
                group.row.line = line;
            }
            if let Some((kind, _)) = group
                .kind_time
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0)))
            {
                group.row.kind = kind;
            }
            group.row
        })
        .collect();
    rows.sort_by(|a, b| {
        b.stats
            .total
            .cmp(&a.stats.total)
            .then(a.function.cmp(&b.function))
    });
    rows
}

fn same_row(row: &WaitRow, location: &Location) -> bool {
    location.function == row.function && location.module == row.module
}

/// One distinct stack, with the waiting time behind it.
#[derive(Debug, PartialEq)]
pub struct WaitPath {
    pub stats: WaitStats,
    /// The process of the stack; for wakers, the waking process.
    pub pid: u32,
    /// Empty for waits that nothing woke up (they timed out), and for
    /// wake-ups that came from the kernel alone.
    pub frames: Vec<Location>,
}

/// The stacks that waited in `row`'s function, or (with `wakers`) the
/// stacks of the code that woke them, most waiting time first.
pub fn wait_paths(
    window: &WaitWindow,
    row: &WaitRow,
    wakers: bool,
    resolver: &mut dyn Resolver,
    limit: usize,
) -> Vec<WaitPath> {
    const MAX_FRAMES: usize = 40;

    let mut by_stack: HashMap<(u32, Vec<u64>), WaitStats> = HashMap::new();
    for (key, stats) in window.waits() {
        if key.pid != row.pid {
            continue;
        }
        match blame(key.pid, &key.frames, resolver) {
            Some((_, location, _)) if same_row(row, &location) => {}
            _ => continue,
        }
        let (pid, frames) = match (wakers, &key.waker) {
            (false, _) => (key.pid, key.frames.clone()),
            (true, Some((pid, frames))) => (*pid, frames.clone()),
            (true, None) => (0, Vec::new()),
        };
        let user: Vec<u64> = frames
            .into_iter()
            .filter(|a| !is_kernel(*a))
            .take(MAX_FRAMES)
            .collect();
        // Woken from the kernel alone: a timer or finished I/O, not a thread.
        let pid = if user.is_empty() { 0 } else { pid };
        by_stack.entry((pid, user)).or_default().merge(stats);
    }

    let mut merged: HashMap<(u32, Vec<(String, u32)>), WaitPath> = HashMap::new();
    for ((pid, addresses), stats) in by_stack {
        let frames: Vec<Location> = addresses.iter().map(|a| resolver.locate(pid, *a)).collect();
        let key = frames
            .iter()
            .map(|f| (f.function.clone(), f.line))
            .collect();
        merged
            .entry((pid, key))
            .or_insert(WaitPath {
                stats: WaitStats::default(),
                pid,
                frames,
            })
            .stats
            .merge(&stats);
    }
    let mut paths: Vec<WaitPath> = merged.into_values().collect();
    paths.sort_by_key(|path| Reverse(path.stats.total));
    paths.truncate(limit);
    paths
}

impl From<WaitPath> for CallPath {
    fn from(path: WaitPath) -> Self {
        CallPath {
            samples: path.stats.total,
            frames: path.frames,
        }
    }
}

/// "1.25 s", "340 ms", "12 µs".
pub fn duration_text(nanoseconds: u64) -> String {
    let ns = nanoseconds as f64;
    if ns >= 1e9 {
        format!("{:.2} s", ns / 1e9)
    } else if ns >= 1e6 {
        format!("{:.1} ms", ns / 1e6)
    } else {
        format!("{:.0} µs", ns / 1e3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0x1000.. is `wait_here` in app.exe with a line, 0x2000.. is
    /// `release_here`, 0x9000.. is `RtlAcquireSRWLockExclusive` in ntdll.
    struct FakeResolver;

    impl Resolver for FakeResolver {
        fn locate(&mut self, _pid: u32, address: u64) -> Location {
            let (function, module, line) = match address {
                0x1000..0x2000 => ("wait_here", "app.exe", 10),
                0x2000..0x3000 => ("release_here", "app.exe", 20),
                // The C++ runtime, linked into the program.
                0x3000..0x4000 => ("_Mtx_lock", "app.exe", 165),
                _ => ("RtlAcquireSRWLockExclusive", "ntdll.dll", 0),
            };
            Location {
                function: function.to_string(),
                module: module.to_string(),
                file: match line {
                    0 => None,
                    165 => {
                        Some(r"D:\a\_work\1\s\src\vctools\crt\github\stl\src\mutex.cpp".to_string())
                    }
                    _ => Some("app.cpp".to_string()),
                },
                line,
            }
        }

        fn process_name(&mut self, _pid: u32) -> String {
            "app.exe".to_string()
        }
    }

    const KERNEL: u64 = 0xFFFF_F800_0000_1000;
    const SECOND: u64 = 1_000_000_000;

    /// Thread 7 of process 100 waits on a lock for 5 ms and thread 8
    /// releases it. Windows gives the waiting stack when 7 runs again.
    fn lock_wait(tracker: &mut WaitTracker, start: u64) {
        tracker.switched(start, 7, 0, true);
        tracker.readied(start + 4_000_000, 7);
        tracker.stack(start + 4_000_000, 100, 8, &[KERNEL]);
        tracker.stack(start + 4_000_000, 100, 8, &[0x9000, 0x2020]);
        tracker.switched(start + 5_000_000, 0, 7, false);
        tracker.stack(start + 5_000_000, 100, 7, &[KERNEL, 0x9000, 0x3010, 0x1010]);
    }

    /// The tracker learns a thread is watched from its first stack.
    fn meet_thread(tracker: &mut WaitTracker, tid: u32, pid: u32) {
        tracker.switched(1000, 0, tid, false);
        tracker.stack(1000, pid, tid, &[0x1010]);
    }

    #[test]
    fn pairs_a_wait_with_the_code_that_ended_it() {
        let mut tracker = WaitTracker::new(&[100]);
        meet_thread(&mut tracker, 7, 100);
        lock_wait(&mut tracker, SECOND);
        // Nothing is reported until the events are old enough to be in order.
        assert!(tracker.take_tick().waits.is_empty());
        tracker.switched(10 * SECOND, 1, 2, false);
        let tick = tracker.take_tick();

        let key = WaitKey {
            pid: 100,
            frames: vec![KERNEL, 0x9000, 0x3010, 0x1010],
            waker: Some((100, vec![KERNEL, 0x9000, 0x2020])),
        };
        assert_eq!(
            tick.waits.get(&key),
            Some(&WaitStats {
                count: 1,
                total: 5_000_000,
                longest: 5_000_000
            })
        );
    }

    #[test]
    fn sorts_events_that_arrive_out_of_order() {
        let mut tracker = WaitTracker::new(&[100]);
        meet_thread(&mut tracker, 7, 100);
        // The resume is seen before the stop, as with two CPUs.
        tracker.switched(SECOND + 5_000_000, 0, 7, false);
        tracker.stack(SECOND + 5_000_000, 100, 7, &[0x1010]);
        tracker.switched(SECOND, 7, 0, true);
        tracker.switched(10 * SECOND, 1, 2, false);
        let waits = tracker.take_tick().waits;
        assert_eq!(waits.values().map(|s| s.total).sum::<u64>(), 5_000_000);
    }

    #[test]
    fn ignores_other_processes() {
        let mut tracker = WaitTracker::new(&[100]);
        meet_thread(&mut tracker, 9, 200);
        tracker.switched(SECOND, 9, 0, true);
        tracker.switched(SECOND + 1000, 0, 9, false);
        tracker.stack(SECOND + 1000, 200, 9, &[0x1010]);
        tracker.switched(10 * SECOND, 1, 2, false);
        assert!(tracker.take_tick().waits.is_empty());
    }

    #[test]
    fn blames_the_program_and_names_the_wait() {
        let mut tracker = WaitTracker::new(&[100]);
        meet_thread(&mut tracker, 7, 100);
        lock_wait(&mut tracker, SECOND);
        lock_wait(&mut tracker, 2 * SECOND);
        tracker.switched(10 * SECOND, 1, 2, false);
        let mut window = WaitWindow::new(Period::All);
        window.push(0, tracker.take_tick());

        let rows = build_wait_report(&window, &Filter::default(), &mut FakeResolver);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].function, "wait_here");
        assert_eq!(rows[0].line, 10);
        assert_eq!(rows[0].kind, "lock");
        assert_eq!(rows[0].stats.count, 2);
        assert_eq!(rows[0].stats.total, 10_000_000);

        let wakers = wait_paths(&window, &rows[0], true, &mut FakeResolver, 5);
        assert_eq!(wakers.len(), 1);
        assert_eq!(wakers[0].frames[1].function, "release_here");
    }

    #[test]
    fn counts_running_waiting_and_who_woke_whom() {
        let mut tracker = WaitTracker::new(&[100]);
        meet_thread(&mut tracker, 7, 100);
        lock_wait(&mut tracker, SECOND);
        // Thread 7 runs for 2 ms after the wait, then is preempted.
        tracker.switched(SECOND + 7_000_000, 7, 0, false);
        tracker.switched(10 * SECOND, 1, 2, false);
        let mut window = WaitWindow::new(Period::All);
        window.push(0, tracker.take_tick());

        let threads = window.threads(100);
        assert_eq!(threads[&7].waits, 1);
        assert_eq!(threads[&7].waiting, 5_000_000);
        assert_eq!(threads[&7].running, 2_000_000 + (SECOND - 1000));
        let wakes = window.wakes(&threads);
        assert_eq!(wakes[&(100, 8, 7)].count, 1);
    }

    #[test]
    fn formats_durations() {
        assert_eq!(duration_text(1_250_000_000), "1.25 s");
        assert_eq!(duration_text(340_000_000), "340.0 ms");
        assert_eq!(duration_text(12_000), "12 µs");
    }
}
