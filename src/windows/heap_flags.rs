//! Heap tracing from the start of a program.
//!
//! Recording the heap of a program that is already running depends on
//! Windows passing the request on to that process, which some Windows 10
//! builds do not do. The documented way that works everywhere is the
//! `TracingFlags` value under Image File Execution Options: every new start
//! of that program then has heap tracing on from its first allocation.
//! pdbtop sets it only when asked, and removes what it set when it closes.

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegQueryValueExW, RegSetValueExW,
};

const IFEO: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options";
const VALUE: &str = "TracingFlags";

/// Turns heap tracing on for new starts of `program` (like `app.exe`).
/// Returns false when it was already on, so it is not ours to remove.
pub fn mark(program: &str) -> Result<bool, String> {
    check_name(program)?;
    let path = wide(&format!(r"{IFEO}\{program}"));
    let value = wide(VALUE);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: the strings are NUL-terminated and `key` receives the handle.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            path.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "could not open the settings for {program} (error {status})"
        ));
    }
    let mut current: u32 = 0;
    let mut size = 4u32;
    // SAFETY: `current` has room for the 4 bytes of a DWORD.
    let read = unsafe {
        RegQueryValueExW(
            key,
            value.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            (&mut current as *mut u32).cast(),
            &mut size,
        )
    };
    let result = if read == ERROR_SUCCESS && current & 1 != 0 {
        Ok(false)
    } else {
        let on = current | 1;
        // SAFETY: the data pointer and size describe `on`.
        let status = unsafe {
            RegSetValueExW(
                key,
                value.as_ptr(),
                0,
                REG_DWORD,
                (&on as *const u32).cast(),
                4,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(true)
        } else {
            Err(format!(
                "could not turn on heap tracing for {program} (error {status})"
            ))
        }
    };
    // SAFETY: `key` was opened above.
    unsafe { RegCloseKey(key) };
    result
}

/// Removes the value set by `mark`.
pub fn unmark(program: &str) {
    if check_name(program).is_err() {
        return;
    }
    let path = wide(&format!(r"{IFEO}\{program}"));
    let value = wide(VALUE);
    // SAFETY: both strings are NUL-terminated.
    unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, path.as_ptr(), value.as_ptr()) };
}

/// Only a plain program file name, so nothing outside its own key is touched.
fn check_name(program: &str) -> Result<(), String> {
    let plain = !program.is_empty()
        && program.len() < 256
        && program.to_ascii_lowercase().ends_with(".exe")
        && !program.contains(['\\', '/', '\0']);
    if plain {
        Ok(())
    } else {
        Err(format!("{program} is not a program file name"))
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_program_names_are_accepted() {
        assert!(check_name("notepad.exe").is_ok());
        assert!(check_name("My App.EXE").is_ok());
        assert!(check_name(r"..\Debugger").is_err());
        assert!(check_name("a/b.exe").is_err());
        assert!(check_name("notepad").is_err());
        assert!(check_name("").is_err());
    }

    /// Writes to the registry, so it needs an elevated prompt; CI runs it
    /// with --ignored.
    #[test]
    #[ignore]
    fn marking_is_undone_and_never_takes_over_an_existing_mark() {
        let program = "pdbtop-ci-check.exe";
        assert_eq!(mark(program), Ok(true));
        assert_eq!(mark(program), Ok(false));
        unmark(program);
        assert_eq!(mark(program), Ok(true));
        unmark(program);
    }
}
