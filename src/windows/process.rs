//! Small process and token helpers.

use std::mem;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_PRIVILEGE_ENABLED, SE_SYSTEM_PROFILE_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION,
    TOKEN_PRIVILEGES, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessInformation, IsWow64Process, OpenProcess, OpenProcessToken,
    PROCESS_NAME_WIN32, PROCESS_PROTECTION_LEVEL_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROTECTION_LEVEL_NONE, ProcessProtectionLevelInfo, QueryFullProcessImageNameW,
};

use super::symbols::from_wide;
use crate::profile::name_matches;
use crate::text::printable;
use crate::ui::{Memory, ThreadInfo};

/// Closes a handle when it goes out of scope.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: we own this handle.
        unsafe { CloseHandle(self.0) };
    }
}

fn own_token(access: u32) -> Option<Handle> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo handle; token is an out pointer.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) };
    (ok != 0).then_some(Handle(token))
}

pub fn is_elevated() -> bool {
    let Some(token) = own_token(TOKEN_QUERY) else {
        return false;
    };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut size = 0u32;
    // SAFETY: the buffer is a TOKEN_ELEVATION of the size we pass.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            ptr::addr_of_mut!(elevation).cast(),
            mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
    };
    ok != 0 && elevation.TokenIsElevated != 0
}

/// Kernel CPU sampling needs SeSystemProfilePrivilege. Administrators
/// have it, but it starts disabled.
pub fn enable_profile_privilege() -> Result<(), String> {
    let token = own_token(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY)
        .ok_or("could not open the process token")?;
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: SE_SYSTEM_PROFILE_NAME is a static wide string.
    if unsafe { LookupPrivilegeValueW(ptr::null(), SE_SYSTEM_PROFILE_NAME, &mut luid) } == 0 {
        return Err("could not look up SeSystemProfilePrivilege".to_string());
    }
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `privileges` is a valid one-entry TOKEN_PRIVILEGES.
    let ok = unsafe {
        AdjustTokenPrivileges(token.0, 0, &privileges, 0, ptr::null_mut(), ptr::null_mut())
    };
    if ok == 0 {
        return Err("could not enable SeSystemProfilePrivilege".to_string());
    }
    Ok(())
}

pub fn process_name(pid: u32) -> String {
    match pid {
        0 => return "Idle".to_string(),
        4 => return "System".to_string(),
        _ => {}
    }
    // SAFETY: plain Win32 calls; the handle is closed by `Handle`.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return format!("pid {pid}");
        }
        let handle = Handle(handle);
        let mut buffer = [0u16; 1024];
        let mut size = buffer.len() as u32;
        if QueryFullProcessImageNameW(handle.0, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut size)
            == 0
        {
            return format!("pid {pid}");
        }
        let path = from_wide(&buffer[..size as usize]);
        printable(path.rsplit('\\').next().unwrap_or(&path))
    }
}

/// Whether a 64-bit Windows runs the process as a 32-bit program.
pub fn is_32_bit(pid: u32) -> bool {
    // SAFETY: plain Win32 calls; the handle is closed by `Handle`.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let handle = Handle(handle);
        let mut wow64 = 0;
        IsWow64Process(handle.0, &mut wow64) != 0 && wow64 != 0
    }
}

/// Whether Windows runs the process protected (PPL), as anti-malware
/// services often are. Tracing inside such a process is restricted.
pub fn is_protected(pid: u32) -> bool {
    // SAFETY: plain Win32 calls; the struct size is passed in.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let handle = Handle(handle);
        let mut info = PROCESS_PROTECTION_LEVEL_INFORMATION {
            ProtectionLevel: PROTECTION_LEVEL_NONE,
        };
        let ok = GetProcessInformation(
            handle.0,
            ProcessProtectionLevelInfo,
            ptr::addr_of_mut!(info).cast(),
            mem::size_of::<PROCESS_PROTECTION_LEVEL_INFORMATION>() as u32,
        );
        ok != 0 && info.ProtectionLevel != PROTECTION_LEVEL_NONE
    }
}

pub fn memory(pid: u32) -> Option<Memory> {
    // SAFETY: plain Win32 calls; the counters struct size is passed in.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let handle = Handle(handle);
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = mem::zeroed();
        counters.cb = mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = GetProcessMemoryInfo(
            handle.0,
            ptr::addr_of_mut!(counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        );
        (ok != 0).then_some(Memory {
            private_bytes: counters.PrivateUsage as u64,
            working_set: counters.WorkingSetSize as u64,
        })
    }
}

/// Ids of the running processes whose exe name matches `wanted`.
pub fn find_pids(wanted: &str) -> Vec<u32> {
    list()
        .into_iter()
        .filter(|(_, name)| name_matches(name, wanted))
        .map(|(pid, _)| pid)
        .collect()
}

/// Running processes as (process id, exe name).
pub fn list() -> Vec<(u32, String)> {
    let mut processes = Vec::new();
    // SAFETY: plain Win32 calls; the snapshot handle is closed by `Handle`.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot as isize == -1 {
            return processes;
        }
        let snapshot = Handle(snapshot);
        let mut entry: PROCESSENTRY32W = mem::zeroed();
        entry.dwSize = mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot.0, &mut entry) != 0;
        while more {
            processes.push((entry.th32ProcessID, printable(&from_wide(&entry.szExeFile))));
            more = Process32NextW(snapshot.0, &mut entry) != 0;
        }
    }
    processes
}

/// The threads a process has now, with their names and start addresses.
pub fn threads(pid: u32) -> Vec<ThreadInfo> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };

    let mut threads = Vec::new();
    // SAFETY: plain Win32 calls; the snapshot handle is closed by `Handle`.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot.is_null() || snapshot as isize == -1 {
            return threads;
        }
        let snapshot = Handle(snapshot);
        let mut entry: THREADENTRY32 = mem::zeroed();
        entry.dwSize = mem::size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot.0, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                threads.push(thread_info(entry.th32ThreadID));
            }
            more = Thread32Next(snapshot.0, &mut entry) != 0;
        }
    }
    threads
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationThread(
        thread: HANDLE,
        class: u32,
        information: *mut std::ffi::c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

/// `ThreadQuerySetWin32StartAddress`: the function the thread was started with.
const THREAD_START_ADDRESS: u32 = 9;

fn thread_info(tid: u32) -> ThreadInfo {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::System::Threading::{
        GetThreadDescription, OpenThread, THREAD_QUERY_INFORMATION,
    };

    let mut info = ThreadInfo {
        tid,
        name: String::new(),
        start_address: 0,
    };
    // SAFETY: the handle is checked and closed by `Handle`; the name
    // buffer is freed with LocalFree as GetThreadDescription documents.
    unsafe {
        let handle = OpenThread(THREAD_QUERY_INFORMATION, 0, tid);
        if handle.is_null() {
            return info;
        }
        let handle = Handle(handle);
        let mut name: *mut u16 = ptr::null_mut();
        if GetThreadDescription(handle.0, &mut name) >= 0 && !name.is_null() {
            let length = (0..).take_while(|&i| *name.add(i) != 0).count().min(256);
            let wide = std::slice::from_raw_parts(name, length);
            info.name = printable(&String::from_utf16_lossy(wide));
            LocalFree(name.cast());
        }
        let mut start: usize = 0;
        NtQueryInformationThread(
            handle.0,
            THREAD_START_ADDRESS,
            (&mut start as *mut usize).cast(),
            mem::size_of::<usize>() as u32,
            ptr::null_mut(),
        );
        info.start_address = start as u64;
    }
    info
}

/// Starts this program again with the same arguments, asking Windows for
/// administrator rights. Returns false when the user said no.
pub fn restart_elevated() -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let arguments: Vec<String> = std::env::args()
        .skip(1)
        .map(|a| quote_argument(&a))
        .collect();
    let arguments = super::session::wide(&arguments.join(" "));
    let verb = super::session::wide("runas");
    // SAFETY: all strings are NUL terminated and live across the call.
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            exe.as_ptr(),
            arguments.as_ptr(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute returns a value above 32 on success.
    result as isize > 32
}

/// Quotes one argument the way the C runtime splits command lines, so it
/// reaches the new process unchanged.
fn quote_argument(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return argument.to_string();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for c in argument.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push(c);
                backslashes = 0;
            }
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

/// pdbtop.exe is a console program, so a terminal waits for it and shows
/// its output. Started with a double click, Windows opens a console just
/// for it; the window does not need that, so it is closed again.
pub fn hide_own_console() {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};

    let mut processes = [0u32; 2];
    // SAFETY: the list has room for the 2 ids passed as its length.
    unsafe {
        if GetConsoleProcessList(processes.as_mut_ptr(), 2) == 1 {
            FreeConsole();
        }
    }
}

/// A crash in Windows code (an access violation, for example) otherwise
/// ends the process without a word. Prints what happened before it ends.
pub fn report_crashes() {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        EXCEPTION_POINTERS, SetUnhandledExceptionFilter,
    };

    unsafe extern "system" fn report(info: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows passes a valid record for the exception.
        let record = unsafe { &*(*info).ExceptionRecord };
        eprintln!(
            "pdbtop stopped: Windows exception 0x{:08x} at {:p}. Please report this with your Windows version (winver).",
            record.ExceptionCode as u32, record.ExceptionAddress
        );
        // EXCEPTION_CONTINUE_SEARCH: let Windows end the process as usual.
        0
    }
    // SAFETY: `report` only reads the record Windows passes to it.
    unsafe { SetUnhandledExceptionFilter(Some(report)) };
}

#[cfg(test)]
mod tests {
    use super::quote_argument;

    #[test]
    fn quotes_arguments_for_the_command_line() {
        assert_eq!(quote_argument("--demo"), "--demo");
        assert_eq!(quote_argument(r"C:\My Files\src"), r#""C:\My Files\src""#);
        assert_eq!(quote_argument(r"C:\My Files\"), r#""C:\My Files\\""#);
        assert_eq!(quote_argument(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_argument(""), r#""""#);
    }
}
