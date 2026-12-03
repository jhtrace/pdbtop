//! Everything that only works on Linux.

mod elf;
mod perf;
mod procfs;

pub use procfs::list as running_processes;
mod record;
mod symbols;
mod unwind;

use std::collections::HashMap;

use crate::memory::HeapSnapshot;
use crate::profile::{Location, Resolver, Tick};
use crate::ui::{Memory, System};

pub struct LinuxSystem {
    cpu: perf::CpuSession,
    symbols: symbols::Symbols,
    names: HashMap<u32, String>,
}

impl LinuxSystem {
    pub fn start(symbol_folders: &[String]) -> Result<Self, String> {
        Ok(LinuxSystem {
            cpu: perf::CpuSession::start()?,
            symbols: symbols::Symbols::new(symbol_folders),
            names: HashMap::new(),
        })
    }
}

impl Resolver for LinuxSystem {
    fn locate(&mut self, pid: u32, address: u64) -> Location {
        self.symbols.locate(pid, address)
    }

    fn process_name(&mut self, pid: u32) -> String {
        if self.names.len() > 4096 {
            self.names.clear();
        }
        self.names
            .entry(pid)
            .or_insert_with(|| procfs::process_name(pid))
            .clone()
    }
}

impl System for LinuxSystem {
    fn take_tick(&mut self) -> Tick {
        self.cpu.take_tick()
    }

    fn memory(&mut self, pid: u32) -> Option<Memory> {
        procfs::memory(pid)
    }

    fn heap_snapshot(&mut self) -> Option<HeapSnapshot> {
        None
    }

    fn processes(&mut self) -> Vec<(u32, String)> {
        procfs::list()
    }

    fn start_heap(&mut self, _pids: &[u32]) -> Result<(), String> {
        Err("Heap recording is not available on Linux yet.".to_string())
    }

    fn stop_heap(&mut self) {}

    fn set_symbol_folders(&mut self, folders: &[String]) {
        self.symbols = symbols::Symbols::new(folders);
    }
}
