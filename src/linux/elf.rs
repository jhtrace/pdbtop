//! The parts of an ELF file pdbtop needs: where its segments load, and
//! the sections used for unwinding. Files are shared between processes,
//! so each is read once.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use object::{Object, ObjectSection, ObjectSegment};

/// A loaded segment: file offsets and the address the file says they
/// load at (the SVMA).
#[derive(Clone, Debug)]
pub struct Segment {
    pub file_offset: u64,
    pub file_size: u64,
    pub address: u64,
}

#[derive(Clone, Debug)]
pub struct Section {
    pub address: u64,
    pub data: Arc<[u8]>,
}

pub struct Elf {
    pub segments: Vec<Segment>,
    /// Where `.text` is. Its bytes are not kept: they would only help
    /// with samples inside a prolog, and can be many megabytes.
    pub text: Option<std::ops::Range<u64>>,
    pub eh_frame: Option<Section>,
    pub eh_frame_hdr: Option<Section>,
    pub got: Option<Section>,
    pub debug_frame: Option<Section>,
}

impl Elf {
    /// Turns a file offset into the address the file was linked for.
    pub fn address_of_offset(&self, offset: u64) -> Option<u64> {
        self.segments
            .iter()
            .find(|s| offset >= s.file_offset && offset < s.file_offset + s.file_size)
            .map(|s| s.address + (offset - s.file_offset))
    }
}

/// Reads ELF files and keeps them by device and inode, so a library
/// mapped by many processes is parsed once.
#[derive(Default)]
pub struct ElfCache {
    files: HashMap<(u64, u64), Option<Arc<Elf>>>,
}

/// Upper bound on files kept, so a long run cannot grow without limit.
const MAX_FILES: usize = 2048;

impl ElfCache {
    pub fn get(&mut self, path: &Path) -> Option<Arc<Elf>> {
        let metadata = std::fs::metadata(path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let key = (metadata.dev(), metadata.ino());
        if let Some(elf) = self.files.get(&key) {
            return elf.clone();
        }
        if self.files.len() >= MAX_FILES {
            self.files.clear();
        }
        let elf = read(path).map(Arc::new);
        self.files.insert(key, elf.clone());
        elf
    }
}

/// Maps a file read-only.
pub fn map(path: &Path) -> Option<memmap2::Mmap> {
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // SAFETY: the map is only read. If the file is truncated while mapped
    // a read would fault; binaries in use are not truncated in practice.
    unsafe { memmap2::Mmap::map(&file) }.ok()
}

fn read(path: &Path) -> Option<Elf> {
    let map = map(path)?;
    let object = object::File::parse(&*map).ok()?;

    let segments = object
        .segments()
        .map(|segment| {
            let (file_offset, file_size) = segment.file_range();
            Segment {
                file_offset,
                file_size,
                address: segment.address(),
            }
        })
        .collect();
    let section = |name: &str| {
        let section = object.section_by_name(name)?;
        let data = section.data().ok()?;
        Some(Section {
            address: section.address(),
            data: Arc::from(data),
        })
    };
    Some(Elf {
        segments,
        text: object
            .section_by_name(".text")
            .map(|text| text.address()..text.address() + text.size()),
        eh_frame: section(".eh_frame"),
        eh_frame_hdr: section(".eh_frame_hdr"),
        got: section(".got"),
        debug_frame: section(".debug_frame"),
    })
}
