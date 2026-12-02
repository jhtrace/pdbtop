//! A Mach task port of another process, and reading its memory.

use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_types::task_t;
use mach2::port::{MACH_PORT_NULL, mach_port_t};
use mach2::traps::{mach_task_self, task_for_pid};
use mach2::vm::mach_vm_read_overwrite;

/// Rights to look into one process. Needs root; macOS still refuses
/// system programs and apps built with the hardened runtime.
pub struct Task(pub task_t);

impl Task {
    pub fn open(pid: u32) -> Option<Task> {
        let mut task: mach_port_t = MACH_PORT_NULL;
        // SAFETY: writes one port name into `task`.
        let result = unsafe { task_for_pid(mach_task_self(), pid as i32, &mut task) };
        (result == KERN_SUCCESS && task != MACH_PORT_NULL).then_some(Task(task))
    }

    /// Copies `buffer.len()` bytes of the process's memory at `address`.
    pub fn read(&self, address: u64, buffer: &mut [u8]) -> bool {
        let mut copied = 0;
        // SAFETY: the kernel writes at most `buffer.len()` bytes into it.
        let result = unsafe {
            mach_vm_read_overwrite(
                self.0,
                address,
                buffer.len() as u64,
                buffer.as_mut_ptr() as u64,
                &mut copied,
            )
        };
        result == KERN_SUCCESS && copied == buffer.len() as u64
    }

    pub fn read_u32(&self, address: u64) -> Option<u32> {
        let mut bytes = [0; 4];
        self.read(address, &mut bytes)
            .then(|| u32::from_le_bytes(bytes))
    }

    pub fn read_u64(&self, address: u64) -> Option<u64> {
        let mut bytes = [0; 8];
        self.read(address, &mut bytes)
            .then(|| u64::from_le_bytes(bytes))
    }

    /// A NUL-terminated string, up to 4 KB.
    pub fn read_string(&self, address: u64) -> Option<String> {
        let mut text = Vec::new();
        let mut chunk = [0u8; 256];
        while text.len() < 4096 {
            // Read up to the next 256-byte boundary, so a short string at
            // the end of a mapped page does not make the read fail.
            let at = address + text.len() as u64;
            let size = 256 - (at % 256) as usize;
            if !self.read(at, &mut chunk[..size]) {
                return None;
            }
            match chunk[..size].iter().position(|b| *b == 0) {
                Some(end) => {
                    text.extend_from_slice(&chunk[..end]);
                    return Some(String::from_utf8_lossy(&text).into_owned());
                }
                None => text.extend_from_slice(&chunk[..size]),
            }
        }
        None
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        release_port(self.0);
    }
}

pub fn release_port(port: mach_port_t) {
    // SAFETY: gives back one right this process holds.
    unsafe {
        mach2::mach_port::mach_port_deallocate(mach_task_self(), port);
    }
}
