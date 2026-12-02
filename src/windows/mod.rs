//! Everything that only works on Windows.

mod etw;
mod process;
mod symbols;

use std::collections::HashMap;

use crate::profile::{Location, Resolver, Tick};
use crate::ui::{Memory, System};

pub use process::is_elevated;

pub struct WindowsSystem {
    session: etw::Session,
    symbols: symbols::Symbols,
    names: HashMap<u32, String>,
}

impl WindowsSystem {
    pub fn start(symbol_paths: &[String]) -> Result<Self, String> {
        process::enable_profile_privilege()?;
        let session = etw::Session::start()?;
        Ok(WindowsSystem {
            session,
            symbols: symbols::Symbols::new(symbol_paths),
            names: HashMap::new(),
        })
    }
}

impl Resolver for WindowsSystem {
    fn locate(&mut self, pid: u32, address: u64) -> Location {
        self.symbols.locate(pid, address)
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
        self.session.take_tick()
    }

    fn memory(&mut self, pid: u32) -> Option<Memory> {
        process::memory(pid)
    }
}
