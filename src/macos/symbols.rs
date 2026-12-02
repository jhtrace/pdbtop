//! Address to function and source line on macOS.
//!
//! Lines come from DWARF: a `.dSYM` next to the binary (or in one of the
//! symbol folders), or the object files a debug build points to. System
//! libraries live only in the dyld shared cache, not as files, so they are
//! named by library and offset.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::images::{self, Image};
use super::task::Task;
use crate::profile::Location;
use crate::text::printable;

const MAX_PROCESSES: usize = 256;
const MAX_LOADERS: usize = 128;
const MAX_CACHED_ADDRESSES: usize = 200_000;
/// How often a process's image list may be read again when an address is
/// in none of its images (a library was loaded since).
const IMAGES_REFRESH: Duration = Duration::from_secs(2);

struct Process {
    images: Vec<Image>,
    loaded_at: Instant,
}

pub struct Symbols {
    folders: Vec<PathBuf>,
    processes: HashMap<u32, Process>,
    loaders: HashMap<String, Option<Rc<addr2line::Loader>>>,
    cache: HashMap<(u32, u64), Location>,
}

impl Symbols {
    pub fn new(folders: &[String]) -> Self {
        Symbols {
            folders: folders.iter().map(PathBuf::from).collect(),
            processes: HashMap::new(),
            loaders: HashMap::new(),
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
        let Some(image) = self.image(pid, address) else {
            return Location {
                function: format!("0x{address:x}"),
                module: "?".to_string(),
                file: None,
                line: 0,
            };
        };
        let module = printable(file_name(&image.path));
        let unknown = Location {
            function: format!("{module}+0x{:x}", address - image.start),
            module: module.clone(),
            file: None,
            line: 0,
        };
        let Some(loader) = self.loader(&image.path) else {
            return unknown;
        };
        let probe = image.file_address(address);

        // The innermost frame is the code that ran, inlined or not.
        if let Ok(mut frames) = loader.find_frames(probe)
            && let Ok(Some(frame)) = frames.next()
            && let Some(function) = frame
                .function
                .as_ref()
                .and_then(|f| f.demangle().ok().map(|name| name.into_owned()))
        {
            let (file, line) = match frame.location {
                Some(location) => (
                    location.file.map(str::to_string),
                    location.line.unwrap_or(0),
                ),
                None => (None, 0),
            };
            return Location {
                function: printable(&function),
                module,
                file: file.map(|f| printable(&f)),
                line,
            };
        }
        match loader.find_symbol(probe) {
            Some(symbol) => Location {
                function: printable(&addr2line::demangle_auto(symbol.into(), None)),
                module,
                file: None,
                line: 0,
            },
            None => unknown,
        }
    }

    fn image(&mut self, pid: u32, address: u64) -> Option<Image> {
        let find = |process: &Process| {
            process
                .images
                .iter()
                .find(|image| address >= image.start && address < image.end)
                .cloned()
        };
        if let Some(process) = self.processes.get(&pid)
            && (find(process).is_some() || process.loaded_at.elapsed() < IMAGES_REFRESH)
        {
            return find(process);
        }
        if self.processes.len() >= MAX_PROCESSES {
            self.processes.clear();
        }
        let process = Process {
            images: Task::open(pid)
                .map(|task| images::list(&task))
                .unwrap_or_default(),
            loaded_at: Instant::now(),
        };
        let found = find(&process);
        self.processes.insert(pid, process);
        found
    }

    /// The DWARF reader for an image file; None for files that are not on
    /// disk, like the system libraries in the shared cache.
    fn loader(&mut self, path: &str) -> Option<Rc<addr2line::Loader>> {
        if let Some(loader) = self.loaders.get(path) {
            return loader.clone();
        }
        if self.loaders.len() >= MAX_LOADERS {
            self.loaders.clear();
        }
        let loader = self
            .debug_file(Path::new(path))
            .and_then(|file| addr2line::Loader::new(file).ok())
            .map(Rc::new);
        self.loaders.insert(path.to_string(), loader.clone());
        loader
    }

    /// The binary itself (which finds a `.dSYM` next to it), or a copy of
    /// it in a symbol folder, for binaries copied without their `.dSYM`.
    fn debug_file(&self, path: &Path) -> Option<PathBuf> {
        let name = path.file_name()?;
        self.folders
            .iter()
            .map(|folder| folder.join(name))
            .find(|candidate| candidate.is_file())
            .or_else(|| path.is_file().then(|| path.to_path_buf()))
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
