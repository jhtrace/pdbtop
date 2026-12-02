//! The executable and libraries loaded in a process, from the list dyld
//! keeps in the process's memory.

use mach2::message::mach_msg_type_number_t;
use mach2::task::task_info;
use mach2::task_info::{TASK_DYLD_INFO, TASK_DYLD_INFO_COUNT, task_dyld_info};

use super::task::Task;

const MAX_IMAGES: u32 = 10_000;
const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_SEGMENT_64: u32 = 0x19;

/// One loaded Mach-O image.
#[derive(Clone, Debug)]
pub struct Image {
    /// Where its `__TEXT` segment is in the process.
    pub start: u64,
    pub end: u64,
    /// The address `__TEXT` was linked at; the image moved by
    /// `start - text_address`.
    pub text_address: u64,
    pub path: String,
}

impl Image {
    /// The address as the file and its debug info know it.
    pub fn file_address(&self, address: u64) -> u64 {
        address - self.start + self.text_address
    }
}

pub fn list(task: &Task) -> Vec<Image> {
    let mut info = task_dyld_info::default();
    let mut count: mach_msg_type_number_t = TASK_DYLD_INFO_COUNT;
    // SAFETY: the kernel fills at most `count` words of `info`.
    let result = unsafe {
        task_info(
            task.0,
            TASK_DYLD_INFO,
            &mut info as *mut task_dyld_info as *mut i32,
            &mut count,
        )
    };
    if result != 0 {
        return Vec::new();
    }
    // struct dyld_all_image_infos { uint32_t version; uint32_t infoArrayCount;
    //   const struct dyld_image_info* infoArray; ... }
    let all = info.all_image_info_addr;
    let (Some(images), Some(array)) = (task.read_u32(all + 4), task.read_u64(all + 8)) else {
        return Vec::new();
    };
    // struct dyld_image_info { const mach_header* imageLoadAddress;
    //   const char* imageFilePath; uintptr_t imageFileModDate; }
    (0..images.min(MAX_IMAGES))
        .filter_map(|index| {
            let entry = array + u64::from(index) * 24;
            let header = task.read_u64(entry)?;
            let path = task.read_string(task.read_u64(entry + 8)?)?;
            image(task, header, path)
        })
        .collect()
}

/// Finds the `__TEXT` segment in the image's load commands.
fn image(task: &Task, header: u64, path: String) -> Option<Image> {
    if task.read_u32(header)? != MH_MAGIC_64 {
        return None;
    }
    let commands = task.read_u32(header + 16)?;
    let size = task.read_u32(header + 20)? as usize;
    if size > 1 << 20 {
        return None;
    }
    let mut bytes = vec![0; size];
    if !task.read(header + 32, &mut bytes) {
        return None;
    }
    let u32_at = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let u64_at = |at: usize| Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?));
    let mut at = 0;
    for _ in 0..commands {
        let command = u32_at(at)?;
        let command_size = u32_at(at + 4)? as usize;
        // segment_command_64: cmd, cmdsize, segname[16], vmaddr, vmsize, ...
        if command == LC_SEGMENT_64 && bytes.get(at + 8..at + 24)?.starts_with(b"__TEXT\0") {
            let text_address = u64_at(at + 24)?;
            let text_size = u64_at(at + 32)?;
            return Some(Image {
                start: header,
                end: header + text_size,
                text_address,
                path,
            });
        }
        if command_size == 0 {
            return None;
        }
        at += command_size;
    }
    None
}
