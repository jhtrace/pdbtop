//! Address to function and source line, from DWARF debug info.
//!
//! Debug info is read from the mapped file itself, or, when it has been
//! stripped, from a file with the same name (or `name.debug`) in one of the
//! folders given with `--symbols` or added in the window, or from
//! /usr/lib/debug by build id.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use object::{Object, ObjectSection};

use super::elf::ElfCache;
use super::procfs::{self, Mapping};
use crate::profile::Location;
use crate::text::printable;

const MAX_PROCESSES: usize = 256;
/// DWARF readers kept; each can hold a lot of parsed debug info.
const MAX_LOADERS: usize = 128;
const MAX_CACHED_ADDRESSES: usize = 200_000;
const MAPS_REFRESH: Duration = Duration::from_secs(2);

struct Process {
    mappings: Vec<Mapping>,
    loaded_at: Instant,
}

pub struct Symbols {
    folders: Vec<PathBuf>,
    files: ElfCache,
    /// DWARF readers by device and inode of the mapped file, so a library
    /// used by many processes is read once.
    debug: HashMap<(u64, u64), Option<Rc<addr2line::Loader>>>,
    processes: HashMap<u32, Process>,
    cache: HashMap<(u32, u64), Location>,
}

impl Symbols {
    pub fn new(folders: &[String]) -> Self {
        Symbols {
            folders: folders.iter().map(PathBuf::from).collect(),
            files: ElfCache::default(),
            debug: HashMap::new(),
            processes: HashMap::new(),
            cache: HashMap::new(),
        }
    }

    pub fn locate(&mut self, pid: u32, address: u64) -> Location {
        if let Some(location) = self.cache.get(&(pid, address)) {
            return location.clone();
        }
        if self.cache.len() >= MAX_CACHED_ADDRESSES {
            self.cache.clear();
        }
        let location = self.resolve(pid, address);
        self.cache.insert((pid, address), location.clone());
        location
    }

    fn resolve(&mut self, pid: u32, address: u64) -> Location {
        let unknown = |module: &str| Location {
            function: format!("0x{address:x}"),
            module: module.to_string(),
            file: None,
            line: 0,
        };
        let Some(mapping) = self.mapping(pid, address) else {
            return unknown("?");
        };
        let module = printable(file_name(&mapping.path));
        let Some(path) = procfs::mapped_file(pid, &mapping) else {
            return unknown(&module);
        };
        let Some(elf) = self.files.get(&path) else {
            return unknown(&module);
        };
        let file_offset = address - mapping.start + mapping.offset;
        let Some(probe) = elf.address_of_offset(file_offset) else {
            return unknown(&module);
        };
        let Some(loader) = self.loader(&path, &mapping.path) else {
            return unknown(&module);
        };

        // The innermost frame is the code that ran, inlined or not.
        if let Ok(mut frames) = loader.find_frames(probe)
            && let Ok(Some(frame)) = frames.next()
        {
            let function = frame
                .function
                .as_ref()
                .and_then(|f| f.demangle().ok().map(|name| name.into_owned()));
            let (file, line) = match frame.location {
                Some(location) => (
                    location.file.map(str::to_string),
                    location.line.unwrap_or(0),
                ),
                None => (None, 0),
            };
            if let Some(function) = function {
                return Location {
                    function: printable(&function),
                    module,
                    file: file.map(|f| printable(&f)),
                    line,
                };
            }
        }
        match loader.find_symbol(probe) {
            Some(symbol) => Location {
                function: printable(&addr2line::demangle_auto(symbol.into(), None)),
                module,
                file: None,
                line: 0,
            },
            None => unknown(&module),
        }
    }

    fn mapping(&mut self, pid: u32, address: u64) -> Option<Mapping> {
        let find = |process: &Process| {
            process
                .mappings
                .iter()
                .find(|m| address >= m.start && address < m.end)
                .cloned()
        };
        if let Some(process) = self.processes.get(&pid)
            && (find(process).is_some() || process.loaded_at.elapsed() < MAPS_REFRESH)
        {
            return find(process);
        }
        if self.processes.len() >= MAX_PROCESSES {
            self.processes.clear();
        }
        let process = Process {
            mappings: procfs::executable_mappings(pid),
            loaded_at: Instant::now(),
        };
        let found = find(&process);
        self.processes.insert(pid, process);
        found
    }

    /// The DWARF reader for a mapped file: the file itself when it has
    /// debug info, else a separate debug file.
    fn loader(&mut self, path: &Path, original: &str) -> Option<Rc<addr2line::Loader>> {
        let metadata = std::fs::metadata(path).ok()?;
        let key = (metadata.dev(), metadata.ino());
        if let Some(loader) = self.debug.get(&key) {
            return loader.clone();
        }
        if self.debug.len() >= MAX_LOADERS {
            self.debug.clear();
        }
        let source = self.debug_file(path, original);
        let loader = source
            .and_then(|source| addr2line::Loader::new(source).ok())
            .map(Rc::new);
        self.debug.insert(key, loader.clone());
        loader
    }

    fn debug_file(&self, path: &Path, original: &str) -> Option<PathBuf> {
        let data = super::elf::map(path)?;
        let object = object::File::parse(&*data).ok()?;
        if object.section_by_name(".debug_info").is_some() {
            return Some(path.to_path_buf());
        }
        let name = file_name(original);
        let mut candidates: Vec<PathBuf> = Vec::new();
        for folder in &self.folders {
            candidates.push(folder.join(name));
            candidates.push(folder.join(format!("{name}.debug")));
        }
        if let Ok(Some(id)) = object.build_id()
            && id.len() > 1
        {
            let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
            candidates.push(PathBuf::from(format!(
                "/usr/lib/debug/.build-id/{}/{}.debug",
                &hex[..2],
                &hex[2..]
            )));
        }
        let with_debug_info = |candidate: &PathBuf| {
            let data = super::elf::map(candidate)?;
            let object = object::File::parse(&*data).ok()?;
            object.section_by_name(".debug_info").map(|s| s.size() > 0)
        };
        candidates
            .into_iter()
            .find(|candidate| with_debug_info(candidate) == Some(true))
            // Without debug info, the file's own symbol table still names
            // functions.
            .or_else(|| Some(path.to_path_buf()))
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
