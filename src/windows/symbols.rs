//! Address to function and source line, using DbgHelp.
//!
//! DbgHelp finds the PDB the same way Visual Studio does: the path stored
//! in the binary, the binary's folder, and `_NT_SYMBOL_PATH`. Extra folders
//! can be passed with `--symbols`.
//!
//! DbgHelp is not thread safe. Only the main thread uses this.

use std::collections::HashMap;
use std::mem;
use std::ptr;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, TRUE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    IMAGEHLP_LINEW64, IMAGEHLP_MODULEW64, SYMBOL_INFOW, SYMOPT_DEFERRED_LOADS,
    SYMOPT_FAIL_CRITICAL_ERRORS, SYMOPT_INCLUDE_32BIT_MODULES, SYMOPT_LOAD_LINES,
    SYMOPT_NO_PROMPTS, SYMOPT_UNDNAME, SymCleanup, SymFromAddrW, SymGetLineFromAddrW64,
    SymGetModuleInfoW64, SymInitializeW, SymRefreshModuleList, SymSetOptions,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
};

use super::session::wide;
use crate::profile::{Location, StackFrame};
use crate::text::printable;

/// How often we re-read a process's module list when an address is not
/// in any known module (a DLL was loaded after we first looked).
const MODULE_REFRESH: Duration = Duration::from_secs(2);

/// Upper bounds so a long run on a busy machine cannot grow without limit.
const MAX_PROCESSES: usize = 256;
const MAX_CACHED_ADDRESSES: usize = 200_000;

const MAX_NAME: usize = 1024;

struct Process {
    /// None when the process could not be opened (for example a protected
    /// process). Its addresses are then shown as raw hex.
    handle: Option<HANDLE>,
    last_refresh: Instant,
}

pub struct Symbols {
    search_path: Option<Vec<u16>>,
    processes: HashMap<u32, Process>,
    cache: HashMap<(u32, u64), Location>,
}

impl Symbols {
    pub fn new(extra_paths: &[String]) -> Self {
        // SAFETY: only sets global DbgHelp flags.
        unsafe {
            SymSetOptions(
                SYMOPT_UNDNAME
                    | SYMOPT_DEFERRED_LOADS
                    | SYMOPT_LOAD_LINES
                    | SYMOPT_FAIL_CRITICAL_ERRORS
                    | SYMOPT_NO_PROMPTS
                    // The 32-bit DLLs of a 32-bit program, next to the
                    // 64-bit ones Windows runs it with.
                    | SYMOPT_INCLUDE_32BIT_MODULES,
            );
        }
        let search_path = if extra_paths.is_empty() {
            None
        } else {
            let mut paths = extra_paths.to_vec();
            if let Ok(default) = std::env::var("_NT_SYMBOL_PATH") {
                paths.push(default);
            }
            Some(wide(&paths.join(";")))
        };
        Symbols {
            search_path,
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
        let (location, settled) = self.resolve(pid, address);
        // An address outside every known module may be in a DLL the
        // program has not loaded yet, as right after it starts; it is
        // looked up again later instead of staying a raw address.
        if settled {
            self.cache.insert((pid, address), location.clone());
        }
        location
    }

    /// Stack frame size and variables of the function at `address`.
    pub fn stack_frame(&mut self, pid: u32, address: u64) -> Option<StackFrame> {
        let handle = self.process(pid)?;
        if module_name(handle, address).is_none() {
            self.refresh_modules(pid);
            module_name(handle, address)?;
        }
        Some(super::frame::stack_frame(handle, address))
    }

    /// The location, and whether it is final: false when the address is
    /// in no module known yet.
    fn resolve(&mut self, pid: u32, address: u64) -> (Location, bool) {
        let unknown = Location {
            function: format!("0x{address:x}"),
            module: "?".to_string(),
            file: None,
            line: 0,
        };
        let Some(handle) = self.process(pid) else {
            return (unknown, true);
        };

        let module = match module_name(handle, address) {
            Some(name) => name,
            None => {
                self.refresh_modules(pid);
                match module_name(handle, address) {
                    Some(name) => name,
                    None => return (unknown, false),
                }
            }
        };

        let function = function_name(handle, address)
            .unwrap_or_else(|| format!("{module}+0x{:x}", address - module_base(handle, address)));
        let (file, line) = match source_line(handle, address) {
            Some((file, line)) => (Some(file), line),
            None => (None, 0),
        };
        let location = Location {
            function: printable(&function),
            module: printable(&module),
            file: file.map(|file| printable(&file)),
            line,
        };
        (location, true)
    }

    /// Opens the process and loads its module list the first time we see it.
    fn process(&mut self, pid: u32) -> Option<HANDLE> {
        if let Some(process) = self.processes.get(&pid) {
            return process.handle;
        }
        if self.processes.len() >= MAX_PROCESSES {
            self.forget_all();
        }

        // SAFETY: plain Win32 calls; the handle is closed in forget_all.
        let handle = unsafe {
            let handle = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
            if handle.is_null() {
                None
            } else {
                let path = self
                    .search_path
                    .as_ref()
                    .map_or(ptr::null(), |p| p.as_ptr());
                if SymInitializeW(handle, path, TRUE) == 0 {
                    CloseHandle(handle);
                    None
                } else {
                    Some(handle)
                }
            }
        };
        self.processes.insert(
            pid,
            Process {
                handle,
                last_refresh: Instant::now(),
            },
        );
        handle
    }

    fn refresh_modules(&mut self, pid: u32) {
        let Some(process) = self.processes.get_mut(&pid) else {
            return;
        };
        let Some(handle) = process.handle else {
            return;
        };
        if process.last_refresh.elapsed() < MODULE_REFRESH {
            return;
        }
        process.last_refresh = Instant::now();
        // SAFETY: handle was initialized with SymInitializeW.
        unsafe { SymRefreshModuleList(handle) };
    }

    fn forget_all(&mut self) {
        for process in self.processes.values() {
            if let Some(handle) = process.handle {
                // SAFETY: each handle was opened and initialized once by us.
                unsafe {
                    SymCleanup(handle);
                    CloseHandle(handle);
                }
            }
        }
        self.processes.clear();
        self.cache.clear();
    }
}

impl Drop for Symbols {
    fn drop(&mut self) {
        self.forget_all();
    }
}

fn module_info(handle: HANDLE, address: u64) -> Option<IMAGEHLP_MODULEW64> {
    // SAFETY: plain C struct, SizeOfStruct set as DbgHelp requires.
    unsafe {
        let mut info: IMAGEHLP_MODULEW64 = mem::zeroed();
        info.SizeOfStruct = mem::size_of::<IMAGEHLP_MODULEW64>() as u32;
        if SymGetModuleInfoW64(handle, address, &mut info) == 0 {
            return None;
        }
        Some(info)
    }
}

fn module_name(handle: HANDLE, address: u64) -> Option<String> {
    let info = module_info(handle, address)?;
    let image = from_wide(&info.ImageName);
    let name = image.rsplit('\\').next().unwrap_or(&image);
    if name.is_empty() {
        Some(from_wide(&info.ModuleName))
    } else {
        Some(name.to_string())
    }
}

fn module_base(handle: HANDLE, address: u64) -> u64 {
    module_info(handle, address).map_or(0, |info| info.BaseOfImage)
}

/// SYMBOL_INFOW ends with a one-element name array; DbgHelp writes the
/// rest of the name into the memory right after it.
#[repr(C)]
struct SymbolBuffer {
    info: SYMBOL_INFOW,
    name: [u16; MAX_NAME],
}

fn function_name(handle: HANDLE, address: u64) -> Option<String> {
    // SAFETY: the buffer has room for MaxNameLen characters after `info`.
    unsafe {
        let mut buffer: Box<SymbolBuffer> = Box::new(mem::zeroed());
        buffer.info.SizeOfStruct = mem::size_of::<SYMBOL_INFOW>() as u32;
        buffer.info.MaxNameLen = MAX_NAME as u32;
        let mut displacement = 0u64;
        if SymFromAddrW(handle, address, &mut displacement, &mut buffer.info) == 0 {
            return None;
        }
        let length = (buffer.info.NameLen as usize).min(MAX_NAME);
        let name_start = ptr::addr_of!(buffer.info.Name).cast::<u16>();
        let name = std::slice::from_raw_parts(name_start, length);
        Some(String::from_utf16_lossy(name))
    }
}

fn source_line(handle: HANDLE, address: u64) -> Option<(String, u32)> {
    // SAFETY: plain C struct; FileName points into DbgHelp's own memory
    // and is copied before the next DbgHelp call.
    unsafe {
        let mut line: IMAGEHLP_LINEW64 = mem::zeroed();
        line.SizeOfStruct = mem::size_of::<IMAGEHLP_LINEW64>() as u32;
        let mut displacement = 0u32;
        if SymGetLineFromAddrW64(handle, address, &mut displacement, &mut line) == 0 {
            return None;
        }
        if line.FileName.is_null() {
            return None;
        }
        let mut length = 0;
        while length < 32_768 && *line.FileName.add(length) != 0 {
            length += 1;
        }
        let file = String::from_utf16_lossy(std::slice::from_raw_parts(line.FileName, length));
        Some((file, line.LineNumber))
    }
}

/// Reads a NUL terminated UTF-16 string from a fixed buffer.
pub fn from_wide(buffer: &[u16]) -> String {
    let length = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..length])
}
