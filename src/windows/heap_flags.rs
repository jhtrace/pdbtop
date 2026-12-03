//! Heap tracing from the start of a program.
//!
//! Recording the heap of a program that is already running depends on
//! Windows passing the request on to that process, which some Windows 10
//! builds do not do. The documented way that works everywhere is the
//! `TracingFlags` value under Image File Execution Options: every new start
//! of that program then has heap tracing on from its first allocation.
//! pdbtop sets it only when asked, and puts back what was there when it
//! closes.

use std::sync::{Mutex, MutexGuard};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegQueryValueExW, RegSetKeyValueW,
    RegSetValueExW,
};

const IFEO: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options";
const VALUE: &str = "TracingFlags";

/// Every mark made by this pdbtop, put back by `undo_all`.
static MARKS: Mutex<Vec<Mark>> = Mutex::new(Vec::new());

/// Turns heap tracing on for new starts of `program` (like `app.exe`)
/// until `undo_all`.
pub fn trace_from_start(program: &str) -> Result<(), String> {
    if let Some(mark) = mark(program)? {
        lock_marks().push(mark);
    }
    Ok(())
}

/// Puts back every value changed by `trace_from_start`. Called when pdbtop
/// closes, also on Ctrl+C or when its console window is closed.
pub fn undo_all() {
    for mark in lock_marks().drain(..) {
        mark.undo();
    }
}

fn lock_marks() -> MutexGuard<'static, Vec<Mark>> {
    MARKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What `mark` changed, to put back with `undo`.
#[derive(Debug, PartialEq)]
struct Mark {
    program: String,
    /// The value before, or None when there was none.
    previous: Option<u32>,
}

impl Mark {
    /// Puts the value back as it was before `mark`.
    fn undo(&self) {
        let path = wide(&format!(r"{IFEO}\{}", self.program));
        let value = wide(VALUE);
        // SAFETY: both strings are NUL-terminated.
        unsafe {
            match self.previous {
                None => {
                    RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, path.as_ptr(), value.as_ptr());
                }
                Some(previous) => {
                    RegSetKeyValueW(
                        HKEY_LOCAL_MACHINE,
                        path.as_ptr(),
                        value.as_ptr(),
                        REG_DWORD,
                        (&previous as *const u32).cast(),
                        4,
                    );
                }
            }
        }
    }
}

/// Turns heap tracing on for new starts of `program`.
/// Returns None when it was already on, so there is nothing to undo.
fn mark(program: &str) -> Result<Option<Mark>, String> {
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
    let mut kind = 0u32;
    let mut size = 4u32;
    // SAFETY: `current` has room for the 4 bytes of a DWORD.
    let read = unsafe {
        RegQueryValueExW(
            key,
            value.as_ptr(),
            std::ptr::null(),
            &mut kind,
            (&mut current as *mut u32).cast(),
            &mut size,
        )
    };
    // Anything but a missing value or a DWORD is left alone.
    let previous = match read {
        ERROR_SUCCESS if kind == REG_DWORD && size == 4 => Ok(Some(current)),
        ERROR_FILE_NOT_FOUND => Ok(None),
        _ => Err(format!(
            "{program} already has heap tracing settings pdbtop does not know"
        )),
    };
    let result = match previous {
        Err(error) => Err(error),
        Ok(previous) => set(key, &value, program, previous),
    };
    // SAFETY: `key` was opened above.
    unsafe { RegCloseKey(key) };
    result
}

/// Sets the heap tracing bit on top of `previous`.
fn set(
    key: HKEY,
    value: &[u16],
    program: &str,
    previous: Option<u32>,
) -> Result<Option<Mark>, String> {
    if previous.is_some_and(|flags| flags & 1 != 0) {
        Ok(None)
    } else {
        let on = previous.unwrap_or(0) | 1;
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
            Ok(Some(Mark {
                program: program.to_string(),
                previous,
            }))
        } else {
            Err(format!(
                "could not turn on heap tracing for {program} (error {status})"
            ))
        }
    }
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
        let mark = mark(program).unwrap().expect("a new mark");
        assert_eq!(super::mark(program), Ok(None));
        mark.undo();
        trace_from_start(program).unwrap();
        undo_all();
        let again = super::mark(program)
            .unwrap()
            .expect("a new mark after undo_all");
        again.undo();
    }
}
