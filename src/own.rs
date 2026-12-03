//! Which frames of a call stack are the program's own code. Time, memory
//! and waits are shown against that code rather than against the Windows
//! or runtime function that did the work, because that is what can be
//! changed.

use crate::profile::{Location, Resolver, is_kernel};

/// Windows and runtime libraries. Time, memory and waits inside them are
/// charged to the code that called them.
const SYSTEM_MODULES: &[&str] = &[
    "ntdll.dll",
    "wow64.dll",
    "wow64cpu.dll",
    "wow64win.dll",
    "kernelbase.dll",
    "kernel32.dll",
    "ucrtbase.dll",
    "ucrtbased.dll",
    "win32u.dll",
    "user32.dll",
    "combase.dll",
    "rpcrt4.dll",
    "ws2_32.dll",
    "mswsock.dll",
    "libc.so.6",
    "libpthread.so.0",
];

pub fn is_system_module(module: &str) -> bool {
    let module = module.to_ascii_lowercase();
    SYSTEM_MODULES.contains(&module.as_str())
        || module.starts_with("msvcp")
        || module.starts_with("vcruntime")
        || module.starts_with("libstdc++")
}

/// Source folders of the C and C++ runtimes. Their code is often linked
/// into the program itself, with line numbers, but it is not the user's.
const LIBRARY_SOURCES: &[&str] = &[
    "\\vctools\\",
    "\\crts\\",
    "\\microsoft visual studio\\",
    "\\windows kits\\",
    "/usr/include/",
    "/include/c++/",
];

/// Code the user wrote: it has a source line outside the runtimes.
pub fn is_user_code(location: &Location) -> bool {
    let Some(file) = &location.file else {
        return false;
    };
    let file = file.to_ascii_lowercase();
    !is_system_module(&location.module) && !LIBRARY_SOURCES.iter().any(|dir| file.contains(dir))
}

/// The frame to show a stack under: the innermost frame of the user's
/// own code, else the innermost frame outside system libraries, else the
/// innermost user-mode frame. None when the stack never left the kernel.
pub fn own_frame(pid: u32, frames: &[u64], resolver: &mut dyn Resolver) -> Option<usize> {
    let mut outside_system = None;
    let mut first = None;
    for (index, address) in frames.iter().enumerate() {
        if is_kernel(*address) {
            continue;
        }
        first.get_or_insert(index);
        let location = resolver.locate(pid, *address);
        if is_user_code(&location) {
            return Some(index);
        }
        if outside_system.is_none() && !is_system_module(&location.module) {
            outside_system = Some(index);
        }
    }
    outside_system.or(first)
}

/// Like `own_frame`, for frames already looked up.
pub fn own_index(locations: &[Location]) -> Option<usize> {
    locations
        .iter()
        .position(is_user_code)
        .or_else(|| locations.iter().position(|l| !is_system_module(&l.module)))
        .or((!locations.is_empty()).then_some(0))
}

/// "in ReadFile (KernelBase.dll)": the Windows function the program's
/// code had called, shown above its call stack in place of the frames
/// inside it.
pub fn inside_text(inside: &[Location]) -> Option<String> {
    let called = inside.last()?;
    Some(format!("in {} ({})", called.function, called.module))
}

/// The user-mode frames of `inner`, innermost first: what the own frame
/// called into.
pub fn system_frames(pid: u32, inner: &[u64], resolver: &mut dyn Resolver) -> Vec<Location> {
    inner
        .iter()
        .filter(|address| !is_kernel(**address))
        .map(|address| resolver.locate(pid, *address))
        .collect()
}
