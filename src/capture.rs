//! Saving a recording to a file and opening it again later, on any
//! machine.
//!
//! `Taped` wraps the live system and keeps what it hands out each second:
//! CPU samples, waits, and the memory and threads of the watched process.
//! Saving adds the heap, the process names and the name and source line
//! of every address, so the file opens without the program's PDBs.
//! `Replay` plays a file back through the same `System` interface, so the
//! window shows it like a recording that just stopped.
//!
//! The file is gzipped JSON. An opened file is untrusted: its size is
//! limited and every index in it is checked.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};

use crate::memory::{HeapSnapshot, StackTotals};
use crate::profile::{HISTORY_SECONDS, Location, Resolver, StackFrame, Tick, is_kernel};
use crate::ui::{Memory, System, ThreadInfo};
use crate::waits::{ThreadStats, WaitKey, WaitStats, WaitTick};

/// Changes when the layout changes in a way older versions cannot read.
const VERSION: u32 = 1;
/// The most a file may unpack to.
const MAX_FILE_BYTES: u64 = 1 << 30;
/// Distinct stacks kept before the oldest seconds are dropped.
const MAX_STACKS: usize = 2_000_000;

/// A stack, stored once and referred to by its index in `Recording::stacks`.
type StackId = u32;
/// (thread, name, start address).
type SavedThread = (u32, String, u64);

#[derive(Serialize, Deserialize, Default)]
struct Recording {
    version: u32,
    /// The process that was watched.
    pid: Option<u32>,
    /// Unix time the recording was saved.
    saved_at: u64,
    /// (process, frames).
    stacks: Vec<(u32, Vec<u64>)>,
    seconds: VecDeque<Second>,
    processes: Vec<(u32, String)>,
    heap: Option<Heap>,
    /// (process, address, location) for every address in `stacks` and
    /// every thread start.
    symbols: Vec<(u32, u64, Location)>,
}

#[derive(Serialize, Deserialize, Default)]
struct Second {
    samples: u64,
    idle_samples: u64,
    stacks: Vec<(StackId, u64)>,
    /// Each thread's last sampled stack.
    thread_stacks: Vec<(u32, StackId)>,
    waits: Option<Waits>,
    /// (process, private bytes, working set) of the watched process.
    memory: Option<(u32, u64, u64)>,
    /// (process, [(thread, name, start address)]) of the watched process.
    threads: Option<(u32, Vec<SavedThread>)>,
    /// The heap stacks whose totals changed in this second, with their
    /// new totals, so a spike can be picked in a saved recording too.
    /// Files saved before this was added have none.
    #[serde(default)]
    heap: Option<Vec<HeapTotals>>,
}

/// (stack, live bytes, live blocks, allocations).
type HeapTotals = (StackId, u64, u64, u64);

#[derive(Serialize, Deserialize, Default)]
struct Waits {
    /// (waiting stack, waking stack, stats).
    waits: Vec<(StackId, Option<StackId>, WaitStats)>,
    threads: Vec<(u32, ThreadStats)>,
    /// ((waking process, waking thread, woken thread), stats).
    wakes: Vec<((u32, u32, u32), WaitStats)>,
    /// (thread, stack, nanoseconds).
    longest: Vec<(u32, StackId, u64)>,
}

#[derive(Serialize, Deserialize, Default)]
struct Heap {
    stacks: Vec<HeapTotals>,
    dropped: u64,
    events: u64,
    stacks_matched: u64,
}

impl Recording {
    fn stack(&self, id: StackId) -> Option<&(u32, Vec<u64>)> {
        self.stacks.get(id as usize)
    }
}

/// The live system, keeping what it hands out so it can be saved.
pub struct Taped {
    inner: Box<dyn System>,
    recording: Recording,
    ids: HashMap<(u32, Vec<u64>), StackId>,
    watched: Option<u32>,
    /// Waits taken since the last second, as waits can be taken more
    /// than once per second.
    waits: WaitTick,
    paused: bool,
    /// The heap totals last kept, to keep only what changed.
    heap: HashMap<StackId, (u64, u64, u64)>,
    /// The heap taken for this second, handed to the next heap_snapshot
    /// call instead of copying every call stack again.
    heap_now: Option<HeapSnapshot>,
    /// The same for the threads of the watched process.
    threads_now: Option<(u32, Vec<ThreadInfo>)>,
}

impl Taped {
    pub fn new(inner: Box<dyn System>, watched: Option<u32>) -> Self {
        Taped {
            inner,
            recording: Recording::default(),
            ids: HashMap::new(),
            watched,
            waits: WaitTick::default(),
            paused: false,
            heap: HashMap::new(),
            heap_now: None,
            threads_now: None,
        }
    }

    fn id(&mut self, key: (u32, Vec<u64>)) -> StackId {
        let next = self.recording.stacks.len() as StackId;
        *self.ids.entry(key.clone()).or_insert_with(|| {
            self.recording.stacks.push(key);
            next
        })
    }

    fn push_second(&mut self, tick: &Tick) {
        if self.recording.stacks.len() > MAX_STACKS {
            // Rare and only after a long run: start over rather than grow.
            self.restart_tape();
        }
        if self.recording.seconds.len() == HISTORY_SECONDS {
            self.drop_oldest_second();
        }
        let mut second = Second {
            samples: tick.samples,
            idle_samples: tick.idle_samples,
            ..Second::default()
        };
        for (key, count) in &tick.stacks {
            second.stacks.push((self.id(key.clone()), *count));
        }
        for (tid, key) in &tick.threads {
            second.thread_stacks.push((*tid, self.id(key.clone())));
        }
        if let Some(pid) = self.watched {
            second.memory = self
                .inner
                .memory(pid)
                .map(|m| (pid, m.private_bytes, m.working_set));
            let threads = self.inner.threads(pid);
            let saved = threads
                .iter()
                .map(|t| (t.tid, t.name.clone(), t.start_address))
                .collect();
            second.threads = Some((pid, saved));
            self.threads_now = Some((pid, threads));
        }
        second.heap = self.heap_changes();
        self.recording.seconds.push_back(second);
    }

    /// The heap stacks whose totals changed since the last second.
    fn heap_changes(&mut self) -> Option<Vec<HeapTotals>> {
        let snapshot = self.inner.heap_snapshot()?;
        let mut seen = HashMap::new();
        let mut changes = Vec::new();
        for stack in &snapshot.stacks {
            let id = self.id((stack.pid, stack.frames.clone()));
            let totals = (stack.live_bytes, stack.live_blocks, stack.allocations);
            if self.heap.get(&id) != Some(&totals) {
                changes.push((id, totals.0, totals.1, totals.2));
            }
            seen.insert(id, totals);
        }
        // Gone after the heap recording started over.
        for id in self.heap.keys() {
            if !seen.contains_key(id) {
                changes.push((*id, 0, 0, 0));
            }
        }
        self.heap = seen;
        self.heap_now = Some(snapshot);
        Some(changes)
    }

    /// Drops the oldest second; its heap totals move to the next one, as
    /// later seconds only hold what changed.
    fn drop_oldest_second(&mut self) {
        let Some(oldest) = self.recording.seconds.pop_front() else {
            return;
        };
        let (Some(old), Some(next)) = (oldest.heap, self.recording.seconds.front_mut()) else {
            return;
        };
        let next = next.heap.get_or_insert_with(Vec::new);
        let newer: std::collections::HashSet<StackId> = next.iter().map(|c| c.0).collect();
        next.extend(old.into_iter().filter(|c| !newer.contains(&c.0)));
    }

    fn record_waits(&mut self, tick: &WaitTick) {
        let mut waits = Waits::default();
        for (key, stats) in &tick.waits {
            let stack = self.id((key.pid, key.frames.clone()));
            let waker = key.waker.clone().map(|waker| self.id(waker));
            waits.waits.push((stack, waker, *stats));
        }
        waits.threads = tick.threads.iter().map(|(t, s)| (*t, *s)).collect();
        waits.wakes = tick.wakes.iter().map(|(k, s)| (*k, *s)).collect();
        for (tid, (frames, duration)) in &tick.longest {
            let pid = tick.threads.get(tid).map_or(0, |t| t.pid);
            let stack = self.id((pid, frames.clone()));
            waits.longest.push((*tid, stack, *duration));
        }
        if let Some(second) = self.recording.seconds.back_mut() {
            second.waits = Some(waits);
        }
    }

    /// Writes everything kept so far to `path`.
    pub fn save(&mut self, path: &Path) -> Result<usize, String> {
        let heap = self.inner.heap_snapshot().map(|snapshot| Heap {
            stacks: snapshot
                .stacks
                .iter()
                .map(|s| {
                    let id = self.id((s.pid, s.frames.clone()));
                    (id, s.live_bytes, s.live_blocks, s.allocations)
                })
                .collect(),
            dropped: snapshot.dropped,
            events: snapshot.events,
            stacks_matched: snapshot.stacks_matched,
        });

        // Names of every process seen, running or not.
        let mut names: HashMap<u32, String> = self.inner.processes().into_iter().collect();
        let pids: Vec<u32> = self.recording.stacks.iter().map(|(pid, _)| *pid).collect();
        for pid in pids {
            if let std::collections::hash_map::Entry::Vacant(entry) = names.entry(pid) {
                entry.insert(self.inner.process_name(pid));
            }
        }

        let mut addresses: Vec<(u32, u64)> = self
            .recording
            .stacks
            .iter()
            .flat_map(|(pid, frames)| frames.iter().map(|a| (*pid, *a)))
            .filter(|(_, address)| !is_kernel(*address))
            .collect();
        for second in &self.recording.seconds {
            if let Some((pid, threads)) = &second.threads {
                addresses.extend(threads.iter().map(|t| (*pid, t.2)).filter(|a| a.1 != 0));
            }
        }
        addresses.sort_unstable();
        addresses.dedup();
        let symbols = addresses
            .into_iter()
            .map(|(pid, address)| (pid, address, self.inner.locate(pid, address)))
            .collect();

        let recording = Recording {
            version: VERSION,
            pid: self.watched,
            saved_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            stacks: std::mem::take(&mut self.recording.stacks),
            seconds: std::mem::take(&mut self.recording.seconds),
            processes: names.into_iter().collect(),
            heap,
            symbols,
        };
        let result = write_file(path, &recording);
        let seconds = recording.seconds.len();
        // Keep recording after a save.
        self.recording.stacks = recording.stacks;
        self.recording.seconds = recording.seconds;
        result.map(|()| seconds)
    }
}

fn write_file(path: &Path, recording: &Recording) -> Result<(), String> {
    let file = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut writer = GzEncoder::new(BufWriter::new(file), Compression::default());
    serde_json::to_writer(&mut writer, recording).map_err(|e| e.to_string())?;
    writer
        .finish()
        .and_then(|mut file| file.flush())
        .map_err(|e| format!("{}: {e}", path.display()))
}

impl Resolver for Taped {
    fn locate(&mut self, pid: u32, address: u64) -> Location {
        self.inner.locate(pid, address)
    }
    fn process_name(&mut self, pid: u32) -> String {
        self.inner.process_name(pid)
    }
    fn stack_frame(&mut self, pid: u32, address: u64) -> Option<StackFrame> {
        self.inner.stack_frame(pid, address)
    }
}

impl System for Taped {
    fn take_tick(&mut self) -> Tick {
        let tick = self.inner.take_tick();
        if !self.paused {
            self.push_second(&tick);
            self.waits = WaitTick::default();
        }
        tick
    }
    fn take_waits(&mut self) -> Option<WaitTick> {
        let waits = self.inner.take_waits()?;
        if !self.paused {
            self.waits.merge(&waits);
            let merged = std::mem::take(&mut self.waits);
            self.record_waits(&merged);
            self.waits = merged;
        }
        Some(waits)
    }
    fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }
    fn restart_tape(&mut self) {
        self.recording.seconds.clear();
        self.recording.stacks.clear();
        self.ids.clear();
        self.waits = WaitTick::default();
        self.heap.clear();
    }
    fn memory(&mut self, pid: u32) -> Option<Memory> {
        self.inner.memory(pid)
    }
    fn heap_snapshot(&mut self) -> Option<HeapSnapshot> {
        self.heap_now.take().or_else(|| self.inner.heap_snapshot())
    }
    fn processes(&mut self) -> Vec<(u32, String)> {
        self.inner.processes()
    }
    fn start_heap(&mut self, pids: &[u32]) -> Result<(), String> {
        self.heap_now = None;
        self.inner.start_heap(pids)
    }
    fn trace_heap_from_start(&mut self, program: &str) -> Result<(), String> {
        self.inner.trace_heap_from_start(program)
    }
    fn stop_heap(&mut self) {
        self.heap_now = None;
        self.inner.stop_heap();
    }
    fn is_32_bit(&mut self, pid: u32) -> bool {
        self.inner.is_32_bit(pid)
    }
    fn is_protected(&mut self, pid: u32) -> bool {
        self.inner.is_protected(pid)
    }
    fn set_symbol_folders(&mut self, folders: &[String]) {
        self.inner.set_symbol_folders(folders);
    }
    fn start_waits_for(&mut self, program: &str) -> Result<(), String> {
        self.inner.start_waits_for(program)
    }
    fn start_waits(&mut self, pids: &[u32]) -> Result<(), String> {
        self.inner.start_waits(pids)
    }
    fn stop_waits(&mut self) {
        self.inner.stop_waits();
    }
    fn threads(&mut self, pid: u32) -> Vec<ThreadInfo> {
        match self.threads_now.take() {
            Some((taken, threads)) if taken == pid => threads,
            _ => self.inner.threads(pid),
        }
    }
    fn watch(&mut self, pid: Option<u32>) {
        self.watched = pid;
        self.inner.watch(pid);
    }
    fn focus(&mut self, pids: &[u32], program: Option<&str>) {
        self.inner.focus(pids, program);
    }
    fn sampling_note(&mut self) -> Option<String> {
        self.inner.sampling_note()
    }
    fn set_sample_rate(&mut self, per_second: u32) -> Result<(), String> {
        self.inner.set_sample_rate(per_second)
    }
    fn save(&mut self, path: &Path) -> Result<usize, String> {
        Taped::save(self, path)
    }
}

/// A saved recording, played back one second per `take_tick`.
pub struct Replay {
    recording: Recording,
    symbols: HashMap<(u32, u64), Location>,
    names: HashMap<u32, String>,
    /// The next second to hand out.
    next: usize,
    /// Every second has been handed out.
    ended: bool,
    heap_on: bool,
    /// The heap totals as of `heap_seconds` seconds played, for files
    /// that keep the heap second by second.
    heap: HashMap<StackId, (u64, u64, u64)>,
    heap_seconds: usize,
}

impl Replay {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let reader = GzDecoder::new(BufReader::new(file)).take(MAX_FILE_BYTES);
        let recording: Recording = serde_json::from_reader(reader)
            .map_err(|e| format!("{} is not a pdbtop recording: {e}", path.display()))?;
        if recording.version != VERSION {
            return Err(format!(
                "{} was saved by another version of pdbtop (format {}, this one reads {VERSION}).",
                path.display(),
                recording.version
            ));
        }
        let symbols = recording
            .symbols
            .iter()
            .map(|(pid, address, location)| ((*pid, *address), location.clone()))
            .collect();
        let names = recording.processes.iter().cloned().collect();
        Ok(Replay {
            recording,
            symbols,
            names,
            next: 0,
            ended: false,
            heap_on: false,
            heap: HashMap::new(),
            heap_seconds: 0,
        })
    }

    /// The process that was watched while recording.
    pub fn pid(&self) -> Option<u32> {
        self.recording.pid
    }

    pub fn has_heap(&self) -> bool {
        self.recording.heap.is_some()
    }

    pub fn has_waits(&self) -> bool {
        self.recording.seconds.iter().any(|s| s.waits.is_some())
    }

    fn stack(&self, id: StackId) -> Option<(u32, Vec<u64>)> {
        self.recording.stack(id).cloned()
    }

    /// The second last handed out.
    fn current(&self) -> Option<&Second> {
        self.recording.seconds.get(self.next.checked_sub(1)?)
    }
}

impl Resolver for Replay {
    fn locate(&mut self, pid: u32, address: u64) -> Location {
        if is_kernel(address) {
            return Location {
                function: "[kernel]".to_string(),
                module: "kernel".to_string(),
                file: None,
                line: 0,
            };
        }
        self.symbols
            .get(&(pid, address))
            .cloned()
            .unwrap_or_else(|| Location {
                function: format!("0x{address:x}"),
                module: "?".to_string(),
                file: None,
                line: 0,
            })
    }
    fn process_name(&mut self, pid: u32) -> String {
        self.names
            .get(&pid)
            .cloned()
            .unwrap_or_else(|| format!("pid {pid}"))
    }
}

impl System for Replay {
    fn take_tick(&mut self) -> Tick {
        // Past the end the last second stays current, for memory and
        // threads, but nothing is played twice.
        let Some(second) = self.recording.seconds.get(self.next) else {
            self.ended = true;
            return Tick::default();
        };
        let mut tick = Tick {
            samples: second.samples,
            idle_samples: second.idle_samples,
            ..Tick::default()
        };
        for (id, count) in &second.stacks {
            if let Some(key) = self.stack(*id) {
                *tick.stacks.entry(key).or_default() += count;
            }
        }
        for (tid, id) in &second.thread_stacks {
            if let Some(key) = self.stack(*id) {
                tick.threads.insert(*tid, key);
            }
        }
        self.next += 1;
        tick
    }

    fn take_waits(&mut self) -> Option<WaitTick> {
        if self.next == 0 {
            return None;
        }
        if self.ended {
            return Some(WaitTick::default());
        }
        let Some(waits) = self.current().and_then(|s| s.waits.as_ref()) else {
            return Some(WaitTick::default());
        };
        let mut tick = WaitTick::default();
        for (stack, waker, stats) in &waits.waits {
            let Some((pid, frames)) = self.stack(*stack) else {
                continue;
            };
            let waker = waker.and_then(|id| self.stack(id));
            let key = WaitKey { pid, frames, waker };
            *tick.waits.entry(key).or_default() = *stats;
        }
        tick.threads = waits.threads.iter().copied().collect();
        tick.wakes = waits.wakes.iter().copied().collect();
        for (tid, stack, duration) in &waits.longest {
            if let Some((_, frames)) = self.stack(*stack) {
                tick.longest.insert(*tid, (frames, *duration));
            }
        }
        Some(tick)
    }

    fn memory(&mut self, pid: u32) -> Option<Memory> {
        let (memory_pid, private_bytes, working_set) = self.current()?.memory?;
        (memory_pid == pid).then_some(Memory {
            private_bytes,
            working_set,
        })
    }

    fn heap_over_time(&self) -> bool {
        self.recording.seconds.iter().any(|s| s.heap.is_some())
    }

    fn heap_snapshot(&mut self) -> Option<HeapSnapshot> {
        if !self.heap_on {
            return None;
        }
        let by_second = self.heap_over_time();
        let totals: Vec<HeapTotals> = if by_second {
            // The heap as it was in the second just played.
            let played = self.next.min(self.recording.seconds.len());
            for second in self
                .recording
                .seconds
                .range(self.heap_seconds.min(played)..played)
            {
                for (id, bytes, blocks, allocations) in second.heap.iter().flatten() {
                    self.heap.insert(*id, (*bytes, *blocks, *allocations));
                }
            }
            self.heap_seconds = played;
            self.heap
                .iter()
                .filter(|(_, totals)| totals.2 > 0)
                .map(|(id, (bytes, blocks, allocations))| (*id, *bytes, *blocks, *allocations))
                .collect()
        } else {
            self.recording.heap.as_ref()?.stacks.clone()
        };
        let heap = self.recording.heap.as_ref()?;
        let stacks = totals
            .iter()
            .filter_map(|(id, live_bytes, live_blocks, allocations)| {
                let (pid, frames) = self.stack(*id)?;
                Some(StackTotals {
                    pid,
                    frames,
                    live_bytes: *live_bytes,
                    live_blocks: *live_blocks,
                    allocations: *allocations,
                })
            })
            .collect();
        Some(HeapSnapshot {
            stacks,
            dropped: heap.dropped,
            events: heap.events,
            stacks_matched: heap.stacks_matched,
        })
    }

    fn processes(&mut self) -> Vec<(u32, String)> {
        let mut processes = self.recording.processes.clone();
        processes.sort();
        processes
    }

    fn start_heap(&mut self, _pids: &[u32]) -> Result<(), String> {
        if !self.has_heap() {
            return Err("This recording has no heap data.".to_string());
        }
        self.heap_on = true;
        Ok(())
    }

    fn stop_heap(&mut self) {
        self.heap_on = false;
    }

    fn set_symbol_folders(&mut self, _folders: &[String]) {}

    fn start_waits(&mut self, _pids: &[u32]) -> Result<(), String> {
        if self.has_waits() {
            Ok(())
        } else {
            Err("This recording has no waits.".to_string())
        }
    }

    /// The threads in the second being played, or the first second that
    /// has them when nothing has been played yet.
    fn threads(&mut self, pid: u32) -> Vec<ThreadInfo> {
        let seconds = &self.recording.seconds;
        let played = self.next.max(1);
        let found = seconds
            .iter()
            .take(played)
            .rev()
            .chain(seconds.iter())
            .find_map(|s| s.threads.as_ref().filter(|(p, _)| *p == pid));
        found.map_or_else(Vec::new, |(_, threads)| {
            threads
                .iter()
                .map(|(tid, name, start_address)| ThreadInfo {
                    tid: *tid,
                    name: name.clone(),
                    start_address: *start_address,
                })
                .collect()
        })
    }

    fn sampling_note(&mut self) -> Option<String> {
        None
    }

    fn replay_seconds(&self) -> usize {
        self.recording.seconds.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoSystem;

    #[test]
    fn a_saved_recording_plays_back_the_same() {
        let mut taped = Taped::new(Box::new(DemoSystem::new(true)), Some(4242));
        taped.start_waits(&[4242]).unwrap();
        let mut ticks = Vec::new();
        for _ in 0..3 {
            ticks.push(taped.take_tick());
            taped.take_waits();
        }
        let path = std::env::temp_dir().join(format!("pdbtop-test-{}.pdbtop", std::process::id()));
        assert_eq!(taped.save(&path), Ok(3));

        let mut replay = Replay::open(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(replay.pid(), Some(4242));
        assert_eq!(replay.replay_seconds(), 3);
        for tick in &ticks {
            let played = replay.take_tick();
            assert_eq!(played.samples, tick.samples);
            assert_eq!(played.stacks, tick.stacks);
            assert!(replay.take_waits().is_some());
        }
        assert!(replay.start_heap(&[4242]).is_ok());
        assert!(!replay.heap_snapshot().unwrap().stacks.is_empty());
        assert!(!replay.threads(4242).is_empty());
        // A user-mode address: kernel ones are not stored in the file.
        let (pid, address) = ticks[0]
            .stacks
            .keys()
            .flat_map(|(pid, frames)| frames.iter().map(move |a| (*pid, *a)))
            .find(|(_, address)| !is_kernel(*address))
            .unwrap();
        let mut demo = DemoSystem::new(false);
        assert_eq!(replay.locate(pid, address), demo.locate(pid, address));
    }

    /// The heap is kept second by second, so playing back to a second
    /// gives what was held then, also after the oldest seconds dropped.
    #[test]
    fn the_heap_plays_back_second_by_second() {
        let held =
            |snapshot: HeapSnapshot| -> u64 { snapshot.stacks.iter().map(|s| s.live_bytes).sum() };
        let mut demo = DemoSystem::new(true);
        let mut taped = Taped::new(Box::new(DemoSystem::new(true)), Some(4242));
        let mut live = Vec::new();
        for _ in 0..HISTORY_SECONDS + 5 {
            taped.take_tick();
            demo.take_tick();
            live.push(held(demo.heap_snapshot().unwrap()));
        }
        let path = std::env::temp_dir().join(format!("pdbtop-heap-{}.pdbtop", std::process::id()));
        taped.save(&path).unwrap();
        let mut replay = Replay::open(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert!(replay.heap_over_time());
        replay.start_heap(&[]).unwrap();
        let kept = &live[live.len() - HISTORY_SECONDS..];
        for expected in kept {
            replay.take_tick();
            assert_eq!(held(replay.heap_snapshot().unwrap()), *expected);
        }
        assert_ne!(kept.first(), kept.last(), "the demo heap should change");
    }

    /// The heap taken for a second is handed out once, then the next ask
    /// gets a fresh one; stopping the heap drops it.
    #[test]
    fn the_heap_of_a_second_is_handed_out_once() {
        let mut taped = Taped::new(Box::new(DemoSystem::new(true)), Some(4242));
        taped.take_tick();
        assert!(taped.heap_now.is_some());
        assert!(taped.heap_snapshot().is_some());
        assert!(taped.heap_now.is_none());
        assert!(taped.heap_snapshot().is_some());
        taped.take_tick();
        taped.stop_heap();
        assert!(taped.heap_snapshot().is_none());
    }

    #[test]
    fn nothing_is_kept_while_paused() {
        let mut taped = Taped::new(Box::new(DemoSystem::new(false)), Some(4242));
        taped.take_tick();
        taped.set_paused(true);
        taped.take_tick();
        taped.take_tick();
        assert_eq!(taped.recording.seconds.len(), 1);
        taped.restart_tape();
        taped.set_paused(false);
        taped.take_tick();
        assert_eq!(taped.recording.seconds.len(), 1);
    }

    #[test]
    fn waits_taken_twice_in_a_second_add_up() {
        let mut taped = Taped::new(Box::new(DemoSystem::new(false)), Some(4242));
        taped.start_waits(&[4242]).unwrap();
        taped.take_tick();
        let first = taped.take_waits().unwrap();
        let second = taped.take_waits().unwrap();
        let count = |tick: &WaitTick| tick.waits.values().map(|s| s.count).sum::<u64>();
        let saved = taped
            .recording
            .seconds
            .back()
            .unwrap()
            .waits
            .as_ref()
            .unwrap();
        let saved: u64 = saved.waits.iter().map(|w| w.2.count).sum();
        assert_eq!(saved, count(&first) + count(&second));
    }

    #[test]
    fn the_last_second_stays_after_the_end() {
        let mut taped = Taped::new(Box::new(DemoSystem::new(false)), Some(4242));
        taped.take_tick();
        let path = std::env::temp_dir().join(format!("pdbtop-end-{}.pdbtop", std::process::id()));
        taped.save(&path).unwrap();
        let mut replay = Replay::open(&path).unwrap();
        std::fs::remove_file(&path).ok();
        replay.take_tick();
        assert_eq!(replay.take_tick().samples, 0);
        assert_eq!(replay.take_tick().samples, 0);
        assert!(replay.memory(4242).is_some());
        assert!(!replay.threads(4242).is_empty());
    }

    #[test]
    fn rejects_files_that_are_not_recordings() {
        let path = std::env::temp_dir().join(format!("pdbtop-bad-{}.pdbtop", std::process::id()));
        std::fs::write(&path, b"not gzip").unwrap();
        assert!(Replay::open(&path).is_err());
        std::fs::remove_file(&path).ok();
    }
}
