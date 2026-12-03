//! Everything that only works on Windows.

mod cpu;
mod frame;
mod heap;
mod heap_flags;
mod process;
mod session;
mod symbols;
mod waits;

use std::collections::HashMap;

use crate::memory::HeapSnapshot;
use crate::profile::{Filter, Location, Resolver, StackFrame, Tick};
use crate::ui::{Memory, System, ThreadInfo};
use crate::waits::WaitTick;

pub use process::{is_elevated, open_own_console, restart_elevated, use_parent_console};

pub struct WindowsSystem {
    cpu: cpu::CpuSession,
    heap: Option<heap::HeapSession>,
    waits: Option<waits::WaitSession>,
    symbols: symbols::Symbols,
    names: HashMap<u32, String>,
    bits_32: HashMap<u32, bool>,
    /// Heap tracing turned on for programs, undone on drop.
    heap_marked: Vec<heap_flags::Mark>,
}

impl Drop for WindowsSystem {
    fn drop(&mut self) {
        for mark in &self.heap_marked {
            mark.undo();
        }
    }
}

impl WindowsSystem {
    /// With `heap`, also traces heap allocations of the processes picked
    /// by `filter`, which must name at least one running process.
    pub fn start(symbol_paths: &[String], filter: &Filter, heap: bool) -> Result<Self, String> {
        process::enable_profile_privilege()?;
        let cpu = cpu::CpuSession::start()?;
        let heap = if heap {
            Some(heap::HeapSession::start(&heap_pids(filter)?)?)
        } else {
            None
        };
        Ok(WindowsSystem {
            cpu,
            heap,
            waits: None,
            symbols: symbols::Symbols::new(symbol_paths),
            names: HashMap::new(),
            bits_32: HashMap::new(),
            heap_marked: Vec::new(),
        })
    }
}

/// The processes picked by --pid or --name.
pub fn find_filter_pids(filter: &Filter) -> Result<Vec<u32>, String> {
    match (filter.pid, &filter.name) {
        (Some(pid), _) => Ok(vec![pid]),
        (None, Some(name)) => Ok(process::find_pids(name)),
        (None, None) => Err("--heap and --waits need --name or --pid".to_string()),
    }
}

fn heap_pids(filter: &Filter) -> Result<Vec<u32>, String> {
    let pids = find_filter_pids(filter)?;
    if pids.is_empty() {
        return Err("--heap needs a running process; none matched --pid or --name".to_string());
    }
    if pids.len() > heap::MAX_PIDS {
        return Err(format!(
            "--heap can watch at most {} processes and {} match; use --pid",
            heap::MAX_PIDS,
            pids.len()
        ));
    }
    Ok(pids)
}

impl Resolver for WindowsSystem {
    fn locate(&mut self, pid: u32, address: u64) -> Location {
        self.symbols.locate(pid, address)
    }

    fn stack_frame(&mut self, pid: u32, address: u64) -> Option<StackFrame> {
        self.symbols.stack_frame(pid, address)
    }

    fn process_name(&mut self, pid: u32) -> String {
        // Process ids get reused, but within a few seconds that is rare
        // enough to ignore. The cache is dropped when it gets large.
        if self.names.len() > 4096 {
            self.names.clear();
        }
        self.names
            .entry(pid)
            .or_insert_with(|| process::process_name(pid))
            .clone()
    }
}

impl System for WindowsSystem {
    fn take_tick(&mut self) -> Tick {
        self.cpu.take_tick()
    }

    fn memory(&mut self, pid: u32) -> Option<Memory> {
        process::memory(pid)
    }

    fn heap_snapshot(&mut self) -> Option<HeapSnapshot> {
        Some(self.heap.as_ref()?.snapshot())
    }

    fn processes(&mut self) -> Vec<(u32, String)> {
        process::list()
    }

    fn start_heap(&mut self, pids: &[u32]) -> Result<(), String> {
        // The old session must be gone before a new one with the same
        // name starts.
        self.heap = None;
        self.heap = Some(heap::HeapSession::start(pids)?);
        Ok(())
    }

    fn trace_heap_from_start(&mut self, pid: u32) -> Result<String, String> {
        let program = self.process_name(pid);
        if let Some(mark) = heap_flags::mark(&program)? {
            self.heap_marked.push(mark);
        }
        Ok(program)
    }

    fn is_32_bit(&mut self, pid: u32) -> bool {
        // Asked for every listed process each second, so remembered like
        // the names above.
        if self.bits_32.len() > 4096 {
            self.bits_32.clear();
        }
        *self
            .bits_32
            .entry(pid)
            .or_insert_with(|| process::is_32_bit(pid))
    }

    fn is_protected(&mut self, pid: u32) -> bool {
        process::is_protected(pid)
    }

    fn stop_heap(&mut self) {
        self.heap = None;
    }

    fn set_symbol_folders(&mut self, folders: &[String]) {
        self.symbols = symbols::Symbols::new(folders);
    }

    fn start_waits(&mut self, pids: &[u32]) -> Result<(), String> {
        self.waits = None;
        self.waits = Some(waits::WaitSession::start(pids)?);
        Ok(())
    }

    fn stop_waits(&mut self) {
        self.waits = None;
    }

    fn threads(&mut self, pid: u32) -> Vec<ThreadInfo> {
        process::threads(pid)
    }

    fn take_waits(&mut self) -> Option<WaitTick> {
        Some(self.waits.as_ref()?.take_tick())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The window starts heap recording after CPU sampling is running,
    /// unlike `--heap`, which starts both at once. Needs an elevated
    /// prompt and BUSY_EXE pointing at tests/busy/busy.exe, so CI runs
    /// it with --ignored.
    #[test]
    #[ignore]
    fn heap_recording_started_later_gets_events() {
        let busy = std::env::var("BUSY_EXE").expect("BUSY_EXE");
        let mut child = std::process::Command::new(busy)
            .args(["20", "memory"])
            .spawn()
            .unwrap();
        let mut system = WindowsSystem::start(&[], &Filter::default(), false).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        system.take_tick();
        system.start_heap(&[child.id()]).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(4));
        let events = system.heap_snapshot().unwrap().events;
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            events > 0,
            "no heap events after starting heap recording late"
        );
    }

    /// The fallback for Windows that do not trace a running process: mark
    /// the program, start it, then record it.
    #[test]
    #[ignore]
    fn heap_recording_of_a_program_marked_before_it_starts_gets_events() {
        let busy = std::env::var("BUSY_EXE").expect("BUSY_EXE");
        let mut system = WindowsSystem::start(&[], &Filter::default(), false).unwrap();
        let mut first = std::process::Command::new(&busy)
            .args(["20"])
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let program = system.trace_heap_from_start(first.id()).unwrap();
        let _ = first.kill();
        let _ = first.wait();
        // As the window does: record without a filter, then start it again.
        system.start_heap(&[]).unwrap();
        let mut child = std::process::Command::new(&busy)
            .args(["20", "memory"])
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(4));
        let snapshot = system.heap_snapshot().unwrap();
        let from_child = snapshot.stacks.iter().any(|s| s.pid == child.id());
        let _ = child.kill();
        let _ = child.wait();
        drop(system);
        assert_eq!(program, "busy.exe");
        assert!(
            snapshot.events > 0 && from_child,
            "no heap stacks from a program marked before it started"
        );
    }
}
