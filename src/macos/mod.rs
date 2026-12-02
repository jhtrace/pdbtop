//! Everything that only works on macOS. Only the processes being looked at
//! are sampled (see `sampler`), not the whole machine.

mod images;
mod sampler;
mod symbols;
mod task;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::memory::HeapSnapshot;
use crate::profile::{Filter, Location, Resolver, Tick};
use crate::text::printable;
use crate::ui::{Memory, System};

/// How often a `--name` filter is matched again, to catch new processes.
const RESCAN: Duration = Duration::from_secs(1);

pub struct MacSystem {
    sampler: sampler::Sampler,
    symbols: symbols::Symbols,
    names: HashMap<u32, String>,
    filter: Filter,
    scanned_at: Option<Instant>,
}

impl MacSystem {
    /// Samples the processes `filter` matches; with an empty filter,
    /// nothing until `watch` picks a process.
    pub fn start(symbol_folders: &[String], filter: &Filter) -> Result<Self, String> {
        // SAFETY: no arguments, no side effects.
        if unsafe { libc::geteuid() } != 0 {
            return Err(
                "Looking into other programs on macOS needs root. Run pdbtop with sudo."
                    .to_string(),
            );
        }
        let mut system = MacSystem {
            sampler: sampler::Sampler::start(),
            symbols: symbols::Symbols::new(symbol_folders),
            names: HashMap::new(),
            filter: filter.clone(),
            scanned_at: None,
        };
        // Watch from the first sample on, not from the first tick.
        system.rescan();
        Ok(system)
    }

    fn rescan(&mut self) {
        if self.scanned_at.is_some_and(|at| at.elapsed() < RESCAN) {
            return;
        }
        self.scanned_at = Some(Instant::now());
        let pids = if self.filter.pid.is_none() && self.filter.name.is_none() {
            Vec::new()
        } else {
            let filter = self.filter.clone();
            list_pids()
                .into_iter()
                .filter(|pid| filter.matches(*pid, self))
                .collect()
        };
        self.sampler.watch(pids);
    }
}

impl Resolver for MacSystem {
    fn locate(&mut self, pid: u32, address: u64) -> Location {
        self.symbols.locate(pid, address)
    }

    fn process_name(&mut self, pid: u32) -> String {
        if self.names.len() > 4096 {
            self.names.clear();
        }
        self.names
            .entry(pid)
            .or_insert_with(|| process_name(pid))
            .clone()
    }
}

impl System for MacSystem {
    fn take_tick(&mut self) -> Tick {
        self.rescan();
        self.sampler.take_tick()
    }

    fn memory(&mut self, pid: u32) -> Option<Memory> {
        // SAFETY: plain struct the kernel fills; flavor 2 is
        // RUSAGE_INFO_V2, which matches the struct.
        unsafe {
            let mut info: libc::rusage_info_v2 = std::mem::zeroed();
            let result = libc::proc_pid_rusage(
                pid as i32,
                2,
                &mut info as *mut _ as *mut libc::rusage_info_t,
            );
            (result == 0).then_some(Memory {
                private_bytes: info.ri_phys_footprint,
                working_set: info.ri_resident_size,
            })
        }
    }

    fn heap_snapshot(&mut self) -> Option<HeapSnapshot> {
        None
    }

    fn processes(&mut self) -> Vec<(u32, String)> {
        list_pids()
            .into_iter()
            .map(|pid| (pid, self.process_name(pid)))
            .collect()
    }

    fn start_heap(&mut self, _pids: &[u32]) -> Result<(), String> {
        Err("Heap recording is not available on macOS yet.".to_string())
    }

    fn stop_heap(&mut self) {}

    fn set_symbol_folders(&mut self, folders: &[String]) {
        self.symbols = symbols::Symbols::new(folders);
    }

    fn watch(&mut self, pid: Option<u32>) {
        self.filter = Filter { pid, name: None };
        self.scanned_at = None;
        self.rescan();
    }

    fn sampling_note(&mut self) -> Option<String> {
        let refused = self.sampler.refused();
        let pid = *refused.first()?;
        Some(format!(
            "macOS does not let pdbtop look into {} ({pid}). System programs and \
             apps signed with the hardened runtime are closed even to root; \
             programs you build yourself work.",
            self.process_name(pid)
        ))
    }
}

fn list_pids() -> Vec<u32> {
    let mut pids = vec![0i32; 8192];
    // SAFETY: the buffer size is given in bytes.
    let count = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr() as *mut libc::c_void,
            (pids.len() * std::mem::size_of::<i32>()) as i32,
        )
    };
    pids.truncate(count.max(0) as usize);
    pids.into_iter()
        .filter(|pid| *pid > 0)
        .map(|pid| pid as u32)
        .collect()
}

fn process_name(pid: u32) -> String {
    let mut buffer = [0u8; 4096];
    // SAFETY: the buffer size is given.
    let length = unsafe {
        libc::proc_pidpath(
            pid as i32,
            buffer.as_mut_ptr() as *mut libc::c_void,
            buffer.len() as u32,
        )
    };
    let path = String::from_utf8_lossy(&buffer[..length.max(0) as usize]).into_owned();
    match path.rsplit('/').next() {
        Some(name) if !name.is_empty() => printable(name),
        _ => format!("pid {pid}"),
    }
}
