//! Which call stacks hold heap memory right now.
//!
//! Every heap allocation made while `--heap` is on arrives with its call
//! stack. We keep each block until it is freed, so at any moment we know
//! how many bytes each call stack still holds. Blocks allocated before
//! pdbtop started are not known and their frees are ignored.

use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};

use crate::events::{HeapEvent, StackWalk};
use crate::own::{is_system_module, is_user_code};
use crate::profile::{CallPath, Filter, Location, Resolver, is_kernel};

/// First frame of a call stack of VirtualAlloc memory, to keep it apart
/// from heap memory in the same snapshot. It is a kernel address, so the
/// code that reads frames skips it like the other kernel frames.
pub const VIRTUAL_ALLOC_MARK: u64 = u64::MAX;

/// Allocations waiting for their stack event. Stacks normally follow
/// right away, so this only guards against stacks that never come.
const MAX_WAITING: usize = 100_000;

/// Upper bounds so a program with millions of live blocks cannot make
/// pdbtop itself use gigabytes. Past these, new blocks are counted as
/// dropped and the screen says so.
const MAX_LIVE_BLOCKS: usize = 4_000_000;
const MAX_STACKS: usize = 500_000;

/// Modules whose frames are allocator internals, not the code to blame.
const ALLOCATOR_MODULES: &[&str] = &[
    "ntdll.dll",
    // The layer that runs 32-bit programs on 64-bit Windows.
    "wow64.dll",
    "wow64cpu.dll",
    "wow64win.dll",
    "kernelbase.dll",
    "kernel32.dll",
    "ucrtbase.dll",
    "ucrtbased.dll",
    "msvcrt.dll",
    "vcruntime140.dll",
    "vcruntime140d.dll",
    "vcruntime140_1.dll",
    "msvcp140.dll",
    "msvcp140d.dll",
];

/// Allocator functions that a statically linked CRT puts into the
/// program's own module.
const ALLOCATOR_FUNCTIONS: &[&str] = &[
    "malloc",
    "calloc",
    "realloc",
    "_malloc_base",
    "_calloc_base",
    "_realloc_base",
    "_malloc_dbg",
    "_calloc_dbg",
    "_realloc_dbg",
    "_aligned_malloc",
    "_aligned_realloc",
];

/// Function name prefixes we also step over: `operator new` and the
/// standard library's containers and allocators.
const ALLOCATOR_PREFIXES: &[&str] = &["operator new", "std::"];

fn is_allocator(location: &Location) -> bool {
    let module = location.module.to_ascii_lowercase();
    ALLOCATOR_MODULES.contains(&module.as_str())
        || ALLOCATOR_FUNCTIONS.contains(&location.function.as_str())
        || ALLOCATOR_PREFIXES
            .iter()
            .any(|prefix| location.function.starts_with(prefix))
}

/// Bytes still held by one call stack.
#[derive(Clone)]
pub struct StackTotals {
    pub pid: u32,
    pub frames: Vec<u64>,
    pub live_bytes: u64,
    pub live_blocks: u64,
    /// Every allocation from this stack since pdbtop started.
    pub allocations: u64,
}

struct Block {
    stack: usize,
    size: u64,
    heap: u64,
}

#[derive(Default)]
pub struct HeapSnapshot {
    pub stacks: Vec<StackTotals>,
    /// Allocations not tracked because a limit was reached.
    pub dropped: u64,
    /// Heap events received, and allocations that got their call stack,
    /// so an empty table can say why it is empty.
    pub events: u64,
    pub stacks_matched: u64,
}

#[derive(Default)]
pub struct HeapLedger {
    stack_ids: HashMap<(u32, Vec<u64>), usize>,
    stacks: Vec<StackTotals>,
    live: HashMap<(u32, u64), Block>,
    pub dropped: u64,
}

impl HeapLedger {
    pub fn apply(&mut self, pid: u32, event: HeapEvent, frames: Vec<u64>) {
        match event {
            HeapEvent::Alloc {
                heap,
                address,
                size,
            } => self.add(pid, heap, address, size, frames),
            HeapEvent::Realloc {
                heap,
                old_address,
                new_address,
                new_size,
            } => {
                self.remove(pid, old_address);
                self.add(pid, heap, new_address, new_size, frames);
            }
            HeapEvent::Free { address, .. } => self.remove(pid, address),
            HeapEvent::Decommit { address, size } => self.decommit(pid, address, size),
            HeapEvent::Destroy { heap } => {
                let gone: Vec<u64> = self
                    .live
                    .iter()
                    .filter(|((block_pid, _), block)| *block_pid == pid && block.heap == heap)
                    .map(|((_, address), _)| *address)
                    .collect();
                for address in gone {
                    self.remove(pid, address);
                }
            }
        }
    }

    /// A copy of every stack seen so far. Taken under the lock and then
    /// worked on without it, so symbol lookups never hold up the ETW
    /// callback. Stacks that hold nothing now are kept for their
    /// allocation counts.
    pub fn snapshot(&self) -> HeapSnapshot {
        HeapSnapshot {
            stacks: self.stacks.clone(),
            dropped: self.dropped,
            ..HeapSnapshot::default()
        }
    }

    fn add(&mut self, pid: u32, heap: u64, address: u64, size: u64, frames: Vec<u64>) {
        // A block at the same address means we missed its free.
        self.remove(pid, address);

        if self.live.len() >= MAX_LIVE_BLOCKS {
            self.dropped += 1;
            return;
        }
        let Some(stack) = self.stack_id(pid, frames) else {
            self.dropped += 1;
            return;
        };
        let totals = &mut self.stacks[stack];
        totals.live_bytes += size;
        totals.live_blocks += 1;
        totals.allocations += 1;
        self.live
            .insert((pid, address), Block { stack, size, heap });
    }

    /// Moves a live block to the call stack that allocated it. The stack
    /// arrives as a separate event right after the allocation.
    fn set_stack(&mut self, pid: u32, address: u64, frames: Vec<u64>) {
        let Some(block) = self.live.get(&(pid, address)) else {
            return; // already freed
        };
        let (old, size) = (block.stack, block.size);
        let Some(new) = self.stack_id(pid, frames) else {
            return;
        };
        if new == old {
            return;
        }
        let from = &mut self.stacks[old];
        from.live_bytes -= size;
        from.live_blocks -= 1;
        from.allocations -= 1;
        let to = &mut self.stacks[new];
        to.live_bytes += size;
        to.live_blocks += 1;
        to.allocations += 1;
        if let Some(block) = self.live.get_mut(&(pid, address)) {
            block.stack = new;
        }
    }

    /// Gives back the start of a block; the rest stays held by the same
    /// call stack. A decommit that does not start at a block is not seen.
    fn decommit(&mut self, pid: u32, address: u64, size: u64) {
        let Some(block) = self.live.get(&(pid, address)) else {
            return;
        };
        if size == 0 || size >= block.size {
            self.remove(pid, address);
            return;
        }
        let Some(block) = self.live.remove(&(pid, address)) else {
            return;
        };
        self.stacks[block.stack].live_bytes -= size;
        let rest = Block {
            size: block.size - size,
            ..block
        };
        self.live.insert((pid, address + size), rest);
    }

    fn remove(&mut self, pid: u32, address: u64) {
        if let Some(block) = self.live.remove(&(pid, address)) {
            let totals = &mut self.stacks[block.stack];
            totals.live_bytes -= block.size;
            totals.live_blocks -= 1;
        }
    }

    fn stack_id(&mut self, pid: u32, frames: Vec<u64>) -> Option<usize> {
        let key = (pid, frames);
        if let Some(id) = self.stack_ids.get(&key) {
            return Some(*id);
        }
        if self.stacks.len() >= MAX_STACKS {
            return None;
        }
        let id = self.stacks.len();
        self.stacks.push(StackTotals {
            pid,
            frames: key.1.clone(),
            live_bytes: 0,
            live_blocks: 0,
            allocations: 0,
        });
        self.stack_ids.insert(key, id);
        Some(id)
    }
}

/// Feeds heap events and their stacks into the ledger.
///
/// Like CPU samples, a stack can come in two parts (kernel and user) with
/// the same thread and timestamp, so the last stack is held back until the
/// next event shows it is complete.
#[derive(Default)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct HeapRecorder {
    ledger: HeapLedger,
    /// (thread, timestamp) of an allocation -> (process, address).
    waiting: HashMap<(u32, u64), (u32, u64)>,
    pending: Option<StackWalk>,
    events: u64,
    stacks_matched: u64,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl HeapRecorder {
    pub fn add_event(&mut self, pid: u32, thread_id: u32, timestamp: u64, event: HeapEvent) {
        self.flush_pending();
        self.events += 1;
        let new_block = match &event {
            HeapEvent::Alloc { address, .. } => Some(*address),
            HeapEvent::Realloc { new_address, .. } => Some(*new_address),
            _ => None,
        };
        self.ledger.apply(pid, event, Vec::new());
        if let Some(address) = new_block {
            if self.waiting.len() >= MAX_WAITING {
                self.waiting.clear();
            }
            self.waiting.insert((thread_id, timestamp), (pid, address));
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

    pub fn snapshot(&mut self) -> HeapSnapshot {
        self.flush_pending();
        HeapSnapshot {
            events: self.events,
            stacks_matched: self.stacks_matched,
            ..self.ledger.snapshot()
        }
    }

    fn flush_pending(&mut self) {
        let Some(stack) = self.pending.take() else {
            return;
        };
        if let Some((pid, address)) = self.waiting.remove(&(stack.thread_id, stack.timestamp)) {
            self.stacks_matched += 1;
            self.ledger.set_stack(pid, address, stack.frames);
        }
    }
}

/// One line of the memory table: a function and what its call stacks hold.
#[derive(Clone, Debug)]
pub struct HeapRow {
    pub pid: u32,
    pub process: String,
    pub function: String,
    pub module: String,
    /// An address inside the function, for looking up its stack frame.
    pub address: u64,
    pub file: Option<String>,
    pub line: u32,
    pub live_bytes: u64,
    pub live_blocks: u64,
    pub allocations: u64,
    /// How far the bytes held rose in the stretch looked at (see `HeapTrend`).
    pub growth: i64,
    /// Memory taken with VirtualAlloc, outside the heap.
    pub virtual_alloc: bool,
}

/// The code that asked for the memory: the first frame of the program's
/// own code (see `own`) that is not allocator code, else the first frame
/// outside allocators and system libraries, else the first outside
/// allocators, else the innermost user frame.
fn blame(pid: u32, frames: &[u64], resolver: &mut dyn Resolver) -> (usize, Location) {
    let mut outside_system = None;
    let mut outside_allocator = None;
    let mut first = None;
    for (index, address) in frames.iter().enumerate() {
        if is_kernel(*address) {
            continue;
        }
        let location = resolver.locate(pid, *address);
        if is_allocator(&location) {
            first.get_or_insert((index, location));
            continue;
        }
        if is_user_code(&location) {
            return (index, location);
        }
        if outside_system.is_none() && !is_system_module(&location.module) {
            outside_system = Some((index, location.clone()));
        }
        outside_allocator.get_or_insert((index, location));
    }
    outside_system
        .or(outside_allocator)
        .or(first)
        .unwrap_or_else(|| {
            (
                0,
                Location {
                    function: "[no stack]".to_string(),
                    module: "?".to_string(),
                    file: None,
                    line: 0,
                },
            )
        })
}

fn is_virtual_alloc(stack: &StackTotals) -> bool {
    stack.frames.first() == Some(&VIRTUAL_ALLOC_MARK)
}

/// Whether a VirtualAlloc was made by the heap (or malloc, new) for its
/// own use rather than directly by the program.
fn through_heap(stack: &StackTotals, resolver: &mut dyn Resolver) -> bool {
    stack
        .frames
        .iter()
        .filter(|address| !is_kernel(**address))
        .any(|address| {
            let location = resolver.locate(stack.pid, *address);
            let module = location.module.to_ascii_lowercase();
            (ALLOCATOR_MODULES.contains(&module.as_str()) && location.function.contains("Heap"))
                || ALLOCATOR_FUNCTIONS.contains(&location.function.as_str())
                || location.function.starts_with("operator new")
        })
}

/// What each function holds, also the functions that freed all their
/// memory again: those still matter for a spike that came and went.
pub fn heap_rows_with_freed(
    snapshot: &HeapSnapshot,
    filter: &Filter,
    resolver: &mut dyn Resolver,
) -> Vec<HeapRow> {
    let mut rows: HashMap<(u32, String, String, bool), HeapRow> = HashMap::new();
    // The line shown for a function is the one whose stack holds the most.
    let mut best_line: HashMap<(u32, String, String, bool), u64> = HashMap::new();

    for stack in &snapshot.stacks {
        if !filter.matches(stack.pid, resolver) {
            continue;
        }
        let virtual_alloc = is_virtual_alloc(stack);
        // The heap gets its own memory with VirtualAlloc too; that memory
        // already shows as the heap blocks in it.
        if virtual_alloc && through_heap(stack, resolver) {
            continue;
        }
        let (index, location) = blame(stack.pid, &stack.frames, resolver);
        let address = stack.frames.get(index).copied().unwrap_or(0);
        let key = (
            stack.pid,
            location.module.clone(),
            location.function.clone(),
            virtual_alloc,
        );
        let row = rows.entry(key.clone()).or_insert_with(|| HeapRow {
            pid: stack.pid,
            process: resolver.process_name(stack.pid),
            function: location.function.clone(),
            module: location.module.clone(),
            address,
            file: None,
            line: 0,
            live_bytes: 0,
            live_blocks: 0,
            allocations: 0,
            growth: 0,
            virtual_alloc,
        });
        row.live_bytes += stack.live_bytes;
        row.live_blocks += stack.live_blocks;
        row.allocations += stack.allocations;

        let best = best_line.entry(key).or_default();
        if stack.live_bytes >= *best {
            *best = stack.live_bytes;
            row.file = location.file;
            row.line = location.line;
        }
    }

    let mut rows: Vec<HeapRow> = rows.into_values().collect();
    rows.sort_by_key(|row| (Reverse(row.live_bytes), row.function.clone()));
    rows
}

/// The memory table: like `heap_rows_with_freed`, without the functions
/// whose memory was all freed.
pub fn build_heap_report(
    snapshot: &HeapSnapshot,
    filter: &Filter,
    resolver: &mut dyn Resolver,
) -> Vec<HeapRow> {
    let mut rows = heap_rows_with_freed(snapshot, filter, resolver);
    rows.retain(|row| row.live_blocks > 0);
    rows
}

/// The call stacks behind one memory row, holding the most first. Frames
/// start at the blamed function; allocator frames above it are left out.
pub fn heap_call_paths(
    snapshot: &HeapSnapshot,
    row: &HeapRow,
    resolver: &mut dyn Resolver,
    limit: usize,
) -> Vec<CallPath> {
    // For a function that freed everything again (a spike that went), its
    // freed stacks are all there is to show.
    let held = |stack: &StackTotals| {
        (stack.live_blocks > 0 || row.live_blocks == 0).then_some(stack.live_bytes)
    };
    paths_by(snapshot, row, resolver, limit, held)
}

/// The call stacks behind one memory row that rose the most during
/// `span`, freed again or not.
pub fn heap_rise_paths(
    snapshot: &HeapSnapshot,
    row: &HeapRow,
    trend: &HeapTrend,
    span: (usize, usize),
    resolver: &mut dyn Resolver,
    limit: usize,
) -> Vec<CallPath> {
    let rose = |stack: &StackTotals| {
        let rise = trend.stack_rise(stack, span);
        (rise > 0).then_some(rise as u64)
    };
    paths_by(snapshot, row, resolver, limit, rose)
}

/// The row's call stacks, weighed by `amount`, largest first. Stacks it
/// gives None are left out.
fn paths_by(
    snapshot: &HeapSnapshot,
    row: &HeapRow,
    resolver: &mut dyn Resolver,
    limit: usize,
    amount: impl Fn(&StackTotals) -> Option<u64>,
) -> Vec<CallPath> {
    const MAX_FRAMES: usize = 40;

    let mut merged: HashMap<Vec<(String, String, u32)>, CallPath> = HashMap::new();
    for stack in &snapshot.stacks {
        if stack.pid != row.pid || is_virtual_alloc(stack) != row.virtual_alloc {
            continue;
        }
        let Some(amount) = amount(stack) else {
            continue;
        };
        let (start, location) = blame(stack.pid, &stack.frames, resolver);
        if location.module != row.module || location.function != row.function {
            continue;
        }
        let frames: Vec<Location> = stack.frames[start..]
            .iter()
            .filter(|address| !is_kernel(**address))
            .take(MAX_FRAMES)
            .map(|address| resolver.locate(stack.pid, *address))
            .collect();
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
            .entry(key)
            .or_insert(CallPath {
                samples: 0,
                frames,
                inside: Vec::new(),
            })
            .samples += amount;
    }

    let mut paths: Vec<CallPath> = merged.into_values().collect();
    paths.sort_by_key(|path| Reverse(path.samples));
    paths.truncate(limit);
    paths
}

/// Growth is measured over this many seconds: memory a function keeps
/// taking without giving it back (a leak) grows minute after minute,
/// memory taken once does not.
pub const GROWTH_SECONDS: usize = 60;
/// How far back the trend of each row goes.
pub const TREND_SECONDS: usize = 600;
/// Rows followed over time: the ones holding the most right now, so that
/// a program with countless small call sites cannot make this grow
/// forever, and a leak that comes to hold a lot always gets in.
const MAX_TREND_ROWS: usize = 2000;

type RowId = (u32, String, String, bool);

fn row_id(row: &HeapRow) -> RowId {
    (
        row.pid,
        row.module.clone(),
        row.function.clone(),
        row.virtual_alloc,
    )
}

fn stack_id(stack: &StackTotals) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (stack.pid, &stack.frames).hash(&mut hasher);
    hasher.finish()
}

/// Bytes held at the given seconds, oldest first. Seconds can be
/// missing, for example while the window only measured; a value holds
/// until the next one.
#[derive(Default)]
struct History(VecDeque<(usize, u64)>);

impl History {
    fn push(&mut self, second: usize, bytes: u64) {
        while self
            .0
            .front()
            .is_some_and(|(at, _)| at + TREND_SECONDS <= second)
        {
            self.0.pop_front();
        }
        self.0.push_back((second, bytes));
    }

    /// Like `push`, but only when the value changed, for the many call
    /// stacks that mostly stay the same. The last point from before
    /// TREND_SECONDS stays as long as it still holds.
    fn set(&mut self, second: usize, bytes: u64) {
        while self
            .0
            .get(1)
            .is_some_and(|(at, _)| at + TREND_SECONDS <= second)
        {
            self.0.pop_front();
        }
        if self.0.back().is_none_or(|(_, last)| *last != bytes) {
            self.0.push_back((second, bytes));
        }
    }

    /// What was held at `second`; nothing before the first point.
    fn at(&self, second: usize) -> u64 {
        self.0
            .iter()
            .rev()
            .find(|(at, _)| *at <= second)
            .map_or(0, |(_, bytes)| *bytes)
    }

    /// How far it rose, at its highest during `span`, above what it held
    /// just before. A spike that was freed again still shows.
    fn rise(&self, (from, to): (usize, usize)) -> i64 {
        let before = from.checked_sub(1).map_or(0, |second| self.at(second));
        let peak = self
            .0
            .iter()
            .filter(|(at, _)| *at > from && *at <= to)
            .map(|(_, bytes)| *bytes)
            .chain([self.at(from)])
            .max()
            .unwrap_or(0);
        let signed = |bytes: u64| i64::try_from(bytes).unwrap_or(i64::MAX);
        signed(peak).saturating_sub(signed(before))
    }
}

/// What each memory row held, one point a second, to tell memory that
/// keeps growing from memory that was taken once.
#[derive(Default)]
pub struct HeapTrend {
    rows: HashMap<RowId, History>,
    /// The same for each call stack, by a hash of its process and frames,
    /// to tell which caller took a spike.
    stacks: HashMap<u64, History>,
    total: History,
    /// The last second recorded.
    now: Option<usize>,
}

impl HeapTrend {
    /// Adds what each row and call stack holds at `second`. Asking again
    /// for the same second does nothing.
    pub fn record(&mut self, second: usize, rows: &[HeapRow], stacks: &[StackTotals]) {
        if self.now == Some(second) {
            return;
        }
        self.now = Some(second);
        let mut largest: Vec<&HeapRow> = rows.iter().collect();
        largest.sort_by_key(|row| Reverse(row.live_bytes));
        largest.truncate(MAX_TREND_ROWS);
        let mut kept = HashMap::new();
        for row in largest {
            let id = row_id(row);
            let mut history = self.rows.remove(&id).unwrap_or_default();
            history.push(second, row.live_bytes);
            kept.insert(id, history);
        }
        self.rows = kept;
        let mut kept = HashMap::new();
        for stack in stacks {
            let id = stack_id(stack);
            let mut history = self.stacks.remove(&id).unwrap_or_default();
            history.set(second, stack.live_bytes);
            kept.insert(id, history);
        }
        self.stacks = kept;
        self.total
            .push(second, rows.iter().map(|row| row.live_bytes).sum());
    }

    /// The last `seconds` recorded, as a span for `fill_growth`.
    pub fn last(&self, seconds: usize) -> (usize, usize) {
        let now = self.now.unwrap_or(0);
        ((now + 1).saturating_sub(seconds), now)
    }

    /// Fills in how far each row rose during `span` (seconds as given to
    /// `record`, both included).
    pub fn fill_growth(&self, rows: &mut [HeapRow], span: (usize, usize)) {
        for row in rows {
            row.growth = self
                .rows
                .get(&row_id(row))
                .map_or(0, |history| history.rise(span));
        }
    }

    /// How far one call stack rose during `span`.
    pub fn stack_rise(&self, stack: &StackTotals, span: (usize, usize)) -> i64 {
        self.stacks
            .get(&stack_id(stack))
            .map_or(0, |history| history.rise(span))
    }

    /// How far all rows together rose during `span`.
    pub fn total_growth(&self, span: (usize, usize)) -> i64 {
        self.total.rise(span)
    }

    /// The `seconds` long stretch in which all rows together rose the
    /// most, and by how much. None before anything rose.
    pub fn steepest_rise(&self, seconds: usize) -> Option<((usize, usize), i64)> {
        self.total
            .0
            .iter()
            .map(|(to, _)| {
                let span = ((to + 1).saturating_sub(seconds), *to);
                (span, self.total.rise(span))
            })
            .filter(|(_, rise)| *rise > 0)
            .max_by_key(|(_, rise)| *rise)
    }

    /// What the row held over the last TREND_SECONDS, oldest first, as
    /// `points` evenly spaced values. Empty before there is a history.
    pub fn trend(&self, row: &HeapRow, points: usize) -> Vec<f32> {
        let (Some(history), Some(now)) = (self.rows.get(&row_id(row)), self.now) else {
            return Vec::new();
        };
        let Some(&(first, _)) = history.0.front() else {
            return Vec::new();
        };
        let span = (now - first).max(1);
        let points = points.max(2);
        (0..points)
            .map(|index| {
                let second = first + span * index / (points - 1);
                history.at(second) as f32
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0x1000: malloc in ucrtbase, 0x2000: Cache::Add, 0x3000: main,
    /// 0x4000: Parser::Load.
    struct FakeResolver;

    impl Resolver for FakeResolver {
        fn locate(&mut self, _pid: u32, address: u64) -> Location {
            let (function, module) = match address {
                0x1000 => ("malloc", "ucrtbase.dll"),
                0x2000 => ("Cache::Add", "app.exe"),
                0x3000 => ("main", "app.exe"),
                0x4000 => ("Parser::Load", "app.exe"),
                _ => ("?", "?"),
            };
            Location {
                function: function.to_string(),
                module: module.to_string(),
                file: Some("app.cpp".to_string()),
                line: (address / 0x100) as u32,
            }
        }

        fn process_name(&mut self, _pid: u32) -> String {
            "app.exe".to_string()
        }
    }

    fn alloc(address: u64, size: u64) -> HeapEvent {
        HeapEvent::Alloc {
            heap: 1,
            address,
            size,
        }
    }

    fn free(address: u64) -> HeapEvent {
        HeapEvent::Free { heap: 1, address }
    }

    #[test]
    fn freed_blocks_stop_counting() {
        let mut ledger = HeapLedger::default();
        ledger.apply(7, alloc(0xa0, 100), vec![0x1000, 0x2000, 0x3000]);
        ledger.apply(7, alloc(0xb0, 50), vec![0x1000, 0x2000, 0x3000]);
        ledger.apply(7, free(0xa0), Vec::new());
        // A free for a block we never saw is ignored.
        ledger.apply(7, free(0xffff), Vec::new());

        let rows = build_heap_report(&ledger.snapshot(), &Filter::default(), &mut FakeResolver);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].function, "Cache::Add");
        assert_eq!(rows[0].live_bytes, 50);
        assert_eq!(rows[0].live_blocks, 1);
        assert_eq!(rows[0].allocations, 2);
    }

    #[test]
    fn allocation_count_survives_a_freed_stack() {
        let mut ledger = HeapLedger::default();
        ledger.apply(7, alloc(0xa0, 100), vec![0x1000, 0x2000, 0x3000]);
        ledger.apply(7, alloc(0xb0, 100), vec![0x1000, 0x2000, 0x4000]);
        ledger.apply(7, free(0xa0), Vec::new());

        let rows = build_heap_report(&ledger.snapshot(), &Filter::default(), &mut FakeResolver);
        assert_eq!(rows[0].function, "Cache::Add");
        assert_eq!(rows[0].allocations, 2);
        assert_eq!(rows[0].live_blocks, 1);
    }

    #[test]
    fn stacks_arriving_after_the_allocation_are_attached() {
        let mut recorder = HeapRecorder::default();
        recorder.add_event(7, 1, 100, alloc(0xa0, 100));
        recorder.add_stack(StackWalk {
            timestamp: 100,
            process_id: 7,
            thread_id: 1,
            frames: vec![0xFFFF_F800_0000_1000],
        });
        recorder.add_stack(StackWalk {
            timestamp: 100,
            process_id: 7,
            thread_id: 1,
            frames: vec![0x1000, 0x2000, 0x3000],
        });
        // Freed before its stack shows up: nothing to attach.
        recorder.add_event(7, 1, 101, alloc(0xb0, 50));
        recorder.add_event(7, 1, 102, free(0xb0));
        recorder.add_stack(StackWalk {
            timestamp: 101,
            process_id: 7,
            thread_id: 1,
            frames: vec![0x1000, 0x4000],
        });

        let snapshot = recorder.snapshot();
        let rows = build_heap_report(&snapshot, &Filter::default(), &mut FakeResolver);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].function, "Cache::Add");
        assert_eq!(rows[0].live_bytes, 100);
        assert_eq!(rows[0].allocations, 1);
    }

    #[test]
    fn realloc_moves_the_block() {
        let mut ledger = HeapLedger::default();
        ledger.apply(7, alloc(0xa0, 100), vec![0x1000, 0x2000]);
        ledger.apply(
            7,
            HeapEvent::Realloc {
                heap: 1,
                old_address: 0xa0,
                new_address: 0xc0,
                new_size: 300,
            },
            vec![0x1000, 0x4000],
        );

        let rows = build_heap_report(&ledger.snapshot(), &Filter::default(), &mut FakeResolver);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].function, "Parser::Load");
        assert_eq!(rows[0].live_bytes, 300);
    }

    #[test]
    fn destroying_a_heap_frees_its_blocks() {
        let mut ledger = HeapLedger::default();
        ledger.apply(7, alloc(0xa0, 100), vec![0x2000]);
        ledger.apply(
            7,
            HeapEvent::Alloc {
                heap: 2,
                address: 0xb0,
                size: 40,
            },
            vec![0x4000],
        );
        ledger.apply(7, HeapEvent::Destroy { heap: 1 }, Vec::new());

        let rows = build_heap_report(&ledger.snapshot(), &Filter::default(), &mut FakeResolver);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].function, "Parser::Load");
    }

    #[test]
    fn rows_are_sorted_by_bytes_held() {
        let mut ledger = HeapLedger::default();
        ledger.apply(7, alloc(0xa0, 10), vec![0x1000, 0x2000]);
        ledger.apply(7, alloc(0xb0, 500), vec![0x1000, 0x4000]);

        let rows = build_heap_report(&ledger.snapshot(), &Filter::default(), &mut FakeResolver);
        assert_eq!(rows[0].function, "Parser::Load");
        assert_eq!(rows[1].function, "Cache::Add");
    }

    #[test]
    fn call_paths_start_at_the_blamed_frame() {
        let mut ledger = HeapLedger::default();
        ledger.apply(7, alloc(0xa0, 100), vec![0x1000, 0x2000, 0x3000]);

        let rows = build_heap_report(&ledger.snapshot(), &Filter::default(), &mut FakeResolver);
        let paths = heap_call_paths(&ledger.snapshot(), &rows[0], &mut FakeResolver, 5);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].samples, 100);
        let names: Vec<&str> = paths[0]
            .frames
            .iter()
            .map(|f| f.function.as_str())
            .collect();
        assert_eq!(names, vec!["Cache::Add", "main"]);
    }

    #[test]
    fn std_and_operator_new_are_stepped_over() {
        let location = |function: &str| Location {
            function: function.to_string(),
            module: "app.exe".to_string(),
            file: None,
            line: 0,
        };
        assert!(is_allocator(&location("operator new")));
        assert!(is_allocator(&location(
            "std::vector<int>::_Emplace_reallocate"
        )));
        assert!(is_allocator(&location("_malloc_base")));
        assert!(!is_allocator(&location("Cache::Add")));
        assert!(!is_allocator(&location("freelist_push")));
    }

    fn held(function: &str, bytes: u64) -> HeapRow {
        HeapRow {
            pid: 1,
            process: "app.exe".to_string(),
            function: function.to_string(),
            module: "app.exe".to_string(),
            address: 0,
            file: None,
            line: 0,
            live_bytes: bytes,
            live_blocks: 1,
            allocations: 1,
            growth: 0,
            virtual_alloc: false,
        }
    }

    #[test]
    fn a_leak_keeps_growing_and_a_cache_filled_once_does_not() {
        let mut trend = HeapTrend::default();
        for second in 0..120 {
            let leak = 100 * (second as u64 + 1);
            trend.record(second, &[held("Leak", leak), held("Cache", 5000)], &[]);
        }
        let mut rows = [held("Leak", 12_000), held("Cache", 5000), held("New", 0)];
        trend.fill_growth(&mut rows, trend.last(GROWTH_SECONDS));
        // 12 000 bytes now, 6000 a minute ago.
        assert_eq!(rows[0].growth, 6000);
        assert_eq!(rows[1].growth, 0);
        assert_eq!(rows[2].growth, 0);
        assert_eq!(trend.total_growth(trend.last(GROWTH_SECONDS)), 6000);
        let line = trend.trend(&rows[0], 3);
        assert_eq!(line.first(), Some(&100.0));
        assert_eq!(line.last(), Some(&12_000.0));
    }

    #[test]
    fn memory_taken_after_recording_started_counts_as_growth() {
        let mut trend = HeapTrend::default();
        for second in 0..10 {
            trend.record(second, &[held("Load", 800)], &[]);
        }
        let mut rows = [held("Load", 800)];
        trend.fill_growth(&mut rows, trend.last(GROWTH_SECONDS));
        assert_eq!(rows[0].growth, 800);
    }

    /// While the window only measures, seconds are skipped; growth still
    /// compares with a minute before.
    #[test]
    fn growth_spans_seconds_that_were_not_recorded() {
        let mut trend = HeapTrend::default();
        trend.record(0, &[held("Leak", 1000)], &[]);
        trend.record(30, &[held("Leak", 2000)], &[]);
        trend.record(300, &[held("Leak", 9000)], &[]);
        let mut rows = [held("Leak", 9000)];
        trend.fill_growth(&mut rows, trend.last(GROWTH_SECONDS));
        assert_eq!(rows[0].growth, 7000);
    }

    /// A burst that was freed again still shows in the stretch picked
    /// around it, and is found as the steepest rise.
    #[test]
    fn a_spike_shows_in_its_stretch() {
        let mut trend = HeapTrend::default();
        for second in 0..30 {
            let burst = if (10..13).contains(&second) {
                50_000
            } else {
                0
            };
            trend.record(second, &[held("Burst", burst), held("Cache", 5000)], &[]);
        }
        let mut rows = [held("Burst", 0), held("Cache", 5000)];
        trend.fill_growth(&mut rows, (8, 14));
        assert_eq!(rows[0].growth, 50_000);
        assert_eq!(rows[1].growth, 0);
        trend.fill_growth(&mut rows, (20, 29));
        assert_eq!(rows[0].growth, 0);
        let (span, rise) = trend.steepest_rise(5).unwrap();
        assert_eq!(rise, 50_000);
        assert!(span.0 <= 10 && 10 <= span.1, "{span:?}");
    }

    #[test]
    fn a_spike_is_traced_to_the_caller_that_took_it() {
        let stack = |caller: u64, bytes: u64| StackTotals {
            pid: 7,
            frames: vec![0x1000, 0x2000, caller],
            live_bytes: bytes,
            live_blocks: u64::from(bytes > 0),
            allocations: 1,
        };
        let mut trend = HeapTrend::default();
        let mut snapshot = HeapSnapshot::default();
        for second in 0..20 {
            // Through main a little is kept; through Parser::Load a burst
            // comes and goes.
            let burst = if (5..8).contains(&second) { 50_000 } else { 0 };
            snapshot.stacks = vec![stack(0x3000, 100), stack(0x4000, burst)];
            let rows = heap_rows_with_freed(&snapshot, &Filter::default(), &mut FakeResolver);
            trend.record(second, &rows, &snapshot.stacks);
        }
        let rows = build_heap_report(&snapshot, &Filter::default(), &mut FakeResolver);
        let held = heap_call_paths(&snapshot, &rows[0], &mut FakeResolver, 5);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].frames[1].function, "main");
        let rose = heap_rise_paths(&snapshot, &rows[0], &trend, (3, 10), &mut FakeResolver, 5);
        assert_eq!(rose.len(), 1);
        assert_eq!(rose[0].samples, 50_000);
        assert_eq!(rose[0].frames[1].function, "Parser::Load");
    }

    #[test]
    fn a_new_large_row_gets_a_trend_even_when_many_rows_are_followed() {
        let mut trend = HeapTrend::default();
        let small: Vec<HeapRow> = (0..MAX_TREND_ROWS)
            .map(|index| held(&format!("Small{index}"), 10))
            .collect();
        trend.record(0, &small, &[]);
        let mut rows = small.clone();
        rows.push(held("Leak", 1_000_000));
        trend.record(1, &rows, &[]);
        let mut leak = [held("Leak", 1_000_000)];
        trend.fill_growth(&mut leak, trend.last(GROWTH_SECONDS));
        assert_eq!(leak[0].growth, 1_000_000);
    }

    #[test]
    fn decommitting_the_start_of_a_block_keeps_the_rest() {
        let mut ledger = HeapLedger::default();
        let alloc = HeapEvent::Alloc {
            heap: 0,
            address: 0x10000,
            size: 0x10000,
        };
        ledger.apply(1, alloc, vec![0x2000]);
        let start = HeapEvent::Decommit {
            address: 0x10000,
            size: 0x1000,
        };
        ledger.apply(1, start, Vec::new());
        assert_eq!(ledger.snapshot().stacks[0].live_bytes, 0xf000);
        let rest = HeapEvent::Decommit {
            address: 0x11000,
            size: 0,
        };
        ledger.apply(1, rest, Vec::new());
        assert_eq!(ledger.snapshot().stacks[0].live_bytes, 0);
    }
}
