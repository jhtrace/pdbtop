//! Process facts from /proc.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use crate::text::printable;
use crate::ui::Memory;

/// One file-backed executable mapping from /proc/<pid>/maps.
#[derive(Clone, Debug, PartialEq)]
pub struct Mapping {
    pub start: u64,
    pub end: u64,
    /// Offset in the file where this mapping starts.
    pub offset: u64,
    /// The mapped file's inode, to tell it from a newer file at the same path.
    pub inode: u64,
    pub path: String,
}

/// Running processes as (process id, name).
pub fn list() -> Vec<(u32, String)> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .map(|pid| (pid, process_name(pid)))
        .collect()
}

/// The executable's file name, or the kernel's short name for threads
/// without one.
pub fn process_name(pid: u32) -> String {
    let name = fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .map(|name| name.trim_end_matches(" (deleted)").to_string())
        .or_else(|| {
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .ok()
                .map(|name| name.trim_end().to_string())
        })
        .unwrap_or_else(|| format!("pid {pid}"));
    printable(&name)
}

/// Private memory (what the process alone uses) and resident memory.
pub fn memory(pid: u32) -> Option<Memory> {
    let text = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let field = |name: &str| -> u64 {
        text.lines()
            .find_map(|line| {
                line.strip_prefix(name)?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .unwrap_or(0)
            * 1024
    };
    Some(Memory {
        private_bytes: field("Private_Clean:") + field("Private_Dirty:") + field("Swap:"),
        working_set: field("Rss:"),
    })
}

/// Executable file mappings of a process.
pub fn executable_mappings(pid: u32) -> Vec<Mapping> {
    fs::read_to_string(format!("/proc/{pid}/maps"))
        .map(|text| parse_maps(&text))
        .unwrap_or_default()
}

/// A path that opens the very file a process mapped. The path as the
/// process sees it (inside its container, too) is used when it still holds
/// that file. A binary rebuilt since it was started has a new file there,
/// so then the kernel's link to the mapped file is used, which needs root.
pub fn mapped_file(pid: u32, mapping: &Mapping) -> Option<PathBuf> {
    let same_file = |path: &PathBuf| {
        fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.ino() == mapping.inode)
    };
    let by_path = PathBuf::from(format!("/proc/{pid}/root{}", mapping.path));
    if same_file(&by_path) {
        return Some(by_path);
    }
    let by_link = PathBuf::from(format!(
        "/proc/{pid}/map_files/{:x}-{:x}",
        mapping.start, mapping.end
    ));
    same_file(&by_link).then_some(by_link)
}

pub fn parse_maps(text: &str) -> Vec<Mapping> {
    text.lines().filter_map(parse_maps_line).collect()
}

fn parse_maps_line(line: &str) -> Option<Mapping> {
    // 55d4c3a00000-55d4c3a21000 r-xp 00002000 08:01 1234   /usr/bin/app
    let mut fields = line.splitn(6, ' ');
    let range = fields.next()?;
    let permissions = fields.next()?;
    let offset = fields.next()?;
    let _device = fields.next()?;
    let inode = fields.next()?;
    let path = fields.next()?.trim_start();
    if !permissions.contains('x') || !path.starts_with('/') {
        return None;
    }
    let (start, end) = range.split_once('-')?;
    Some(Mapping {
        start: u64::from_str_radix(start, 16).ok()?,
        end: u64::from_str_radix(end, 16).ok()?,
        offset: u64::from_str_radix(offset, 16).ok()?,
        inode: inode.parse().ok()?,
        path: path.trim_end_matches(" (deleted)").to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_executable_file_mappings_only() {
        let maps = "\
55d4c3a00000-55d4c3a02000 r--p 00000000 08:01 1234                       /usr/bin/app
55d4c3a02000-55d4c3a21000 r-xp 00002000 08:01 1234                       /usr/bin/app
7f0000000000-7f0000021000 rw-p 00000000 00:00 0
7ffd1a1b1000-7ffd1a1b3000 r-xp 00000000 00:00 0                          [vdso]
7f1000000000-7f1000010000 r-xp 00001000 08:01 99                         /tmp/lib with space.so (deleted)
";
        let mappings = parse_maps(maps);
        assert_eq!(
            mappings,
            vec![
                Mapping {
                    start: 0x55d4c3a02000,
                    end: 0x55d4c3a21000,
                    offset: 0x2000,
                    inode: 1234,
                    path: "/usr/bin/app".to_string(),
                },
                Mapping {
                    start: 0x7f1000000000,
                    end: 0x7f1000010000,
                    offset: 0x1000,
                    inode: 99,
                    path: "/tmp/lib with space.so".to_string(),
                },
            ]
        );
    }
}
