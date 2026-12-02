//! Which call stacks hold heap memory right now.
//!
//! Every heap allocation made while `--heap` is on arrives with its call
//! stack. We keep each block until it is freed, so at any moment we know
//! how many bytes each call stack still holds. Blocks allocated before
//! pdbtop started are not known and their frees are ignored.

use std::cmp::Reverse;
use std::collections::HashMap;

use crate::events::HeapEvent;
use crate::profile::{CallPath, Filter, Location, Resolver, is_kernel};

/// Upper bounds so a program with millions of live blocks cannot make
/// pdbtop itself use gigabytes. Past these, new blocks are counted as
/// dropped and the screen says so.
const MAX_LIVE_BLOCKS: usize = 4_000_000;
const MAX_STACKS: usize = 500_000;

/// Modules whose frames are allocator internals, not the code to blame.
const ALLOCATOR_MODULES: &[&str] = &[
    "ntdll.dll",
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

    /// A copy of the stacks that still hold memory. Taken under the lock
    /// and then worked on without it, so symbol lookups never hold up the
    /// ETW callback.
    pub fn snapshot(&self) -> HeapSnapshot {
        HeapSnapshot {
            stacks: self
                .stacks
                .iter()
                .filter(|stack| stack.live_blocks > 0)
                .cloned()
                .collect(),
            dropped: self.dropped,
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

/// One line of the memory table: a function and what its call stacks hold.
#[derive(Clone, Debug)]
pub struct HeapRow {
    pub pid: u32,
    pub process: String,
    pub function: String,
    pub module: String,
    pub file: Option<String>,
    pub line: u32,
    pub live_bytes: u64,
    pub live_blocks: u64,
    pub allocations: u64,
}

/// The first frame that is not allocator code: the code that asked for
/// the memory. Falls back to the innermost user frame.
fn blame(pid: u32, frames: &[u64], resolver: &mut dyn Resolver) -> (usize, Location) {
    let mut fallback = None;
    for (index, address) in frames.iter().enumerate() {
        if is_kernel(*address) {
            continue;
        }
        let location = resolver.locate(pid, *address);
        if !is_allocator(&location) {
            return (index, location);
        }
        fallback.get_or_insert((index, location));
    }
    fallback.unwrap_or_else(|| {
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

pub fn build_heap_report(
    snapshot: &HeapSnapshot,
    filter: &Filter,
    resolver: &mut dyn Resolver,
) -> Vec<HeapRow> {
    let mut rows: HashMap<(u32, String, String), HeapRow> = HashMap::new();
    // The line shown for a function is the one whose stack holds the most.
    let mut best_line: HashMap<(u32, String, String), u64> = HashMap::new();

    for stack in &snapshot.stacks {
        if !filter.matches(stack.pid, resolver) {
            continue;
        }
        let (_, location) = blame(stack.pid, &stack.frames, resolver);
        let key = (
            stack.pid,
            location.module.clone(),
            location.function.clone(),
        );
        let row = rows.entry(key.clone()).or_insert_with(|| HeapRow {
            pid: stack.pid,
            process: resolver.process_name(stack.pid),
            function: location.function.clone(),
            module: location.module.clone(),
            file: None,
            line: 0,
            live_bytes: 0,
            live_blocks: 0,
            allocations: 0,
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

/// The call stacks behind one memory row, largest first. Frames start at
/// the blamed function; allocator frames above it are left out.
pub fn heap_call_paths(
    snapshot: &HeapSnapshot,
    row: &HeapRow,
    resolver: &mut dyn Resolver,
    limit: usize,
) -> Vec<CallPath> {
    const MAX_FRAMES: usize = 40;

    let mut merged: HashMap<Vec<(String, String, u32)>, CallPath> = HashMap::new();
    for stack in &snapshot.stacks {
        if stack.pid != row.pid {
            continue;
        }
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
            .or_insert(CallPath { samples: 0, frames })
            .samples += stack.live_bytes;
    }

    let mut paths: Vec<CallPath> = merged.into_values().collect();
    paths.sort_by_key(|path| Reverse(path.samples));
    paths.truncate(limit);
    paths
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
}
