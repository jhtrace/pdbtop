//! Turning a sample's registers and stack copy into return addresses,
//! using the DWARF CFI (`.eh_frame`) of each mapped file. This works for
//! code built without frame pointers, which is the GCC and Clang default
//! at -O2.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use framehop::x86_64::{CacheX86_64, UnwindRegsX86_64, UnwinderX86_64};
use framehop::{ExplicitModuleSectionInfo, Module, Unwinder};

use super::elf::{Elf, ElfCache};
use super::procfs;
use super::record::UserRegs;

const MAX_FRAMES: usize = 128;
const MAX_PROCESSES: usize = 512;
/// How often a process's mappings may be re-read when an address is not
/// in any known file (a library was loaded after we looked).
const MAPS_REFRESH: Duration = Duration::from_secs(1);

struct Process {
    unwinder: UnwinderX86_64<Arc<[u8]>>,
    ranges: Vec<std::ops::Range<u64>>,
    loaded_at: Instant,
}

#[derive(Default)]
pub struct Unwinding {
    files: ElfCache,
    processes: HashMap<u32, Process>,
    cache: Option<Box<CacheX86_64>>,
}

impl Unwinding {
    /// User frames for one sample, innermost first, as lookup addresses
    /// (return addresses minus one, so they point into the calling line).
    pub fn user_frames(&mut self, pid: u32, regs: UserRegs, stack: &[u8]) -> Vec<u64> {
        self.ensure_mapped(pid, regs.ip);
        let Some(process) = self.processes.get(&pid) else {
            return vec![regs.ip];
        };
        let cache = self
            .cache
            .get_or_insert_with(|| Box::new(CacheX86_64::new()));

        let mut read_stack = |address: u64| -> Result<u64, ()> {
            let offset = address.checked_sub(regs.sp).ok_or(())? as usize;
            let bytes = stack.get(offset..offset + 8).ok_or(())?;
            Ok(u64::from_ne_bytes(bytes.try_into().map_err(|_| ())?))
        };
        let mut frames = Vec::new();
        let mut iter = process.unwinder.iter_frames(
            regs.ip,
            UnwindRegsX86_64::new(regs.ip, regs.sp, regs.bp),
            cache,
            &mut read_stack,
        );
        while frames.len() < MAX_FRAMES {
            match iter.next() {
                Ok(Some(frame)) => frames.push(frame.address_for_lookup()),
                _ => break,
            }
        }
        if frames.is_empty() {
            frames.push(regs.ip);
        }
        frames
    }

    /// Loads the process's files the first time, and again (at most once
    /// a second) when `address` is outside all of them.
    fn ensure_mapped(&mut self, pid: u32, address: u64) {
        if let Some(process) = self.processes.get(&pid) {
            let known = process.ranges.iter().any(|range| range.contains(&address));
            if known || process.loaded_at.elapsed() < MAPS_REFRESH {
                return;
            }
        }
        if self.processes.len() >= MAX_PROCESSES {
            self.processes.clear();
        }
        let mut unwinder = UnwinderX86_64::new();
        let mut ranges = Vec::new();
        for mapping in procfs::executable_mappings(pid) {
            let Some(elf) =
                procfs::mapped_file(pid, &mapping).and_then(|path| self.files.get(&path))
            else {
                continue;
            };
            let Some(svma) = elf.address_of_offset(mapping.offset) else {
                continue;
            };
            let bias = mapping.start.wrapping_sub(svma);
            unwinder.add_module(Module::new(
                mapping.path.clone(),
                mapping.start..mapping.end,
                bias,
                section_info(&elf),
            ));
            ranges.push(mapping.start..mapping.end);
        }
        self.processes.insert(
            pid,
            Process {
                unwinder,
                ranges,
                loaded_at: Instant::now(),
            },
        );
    }
}

fn section_info(elf: &Elf) -> ExplicitModuleSectionInfo<Arc<[u8]>> {
    let range = |section: &Option<super::elf::Section>| {
        section
            .as_ref()
            .map(|s| s.address..s.address + s.data.len() as u64)
    };
    let data = |section: &Option<super::elf::Section>| section.as_ref().map(|s| s.data.clone());
    ExplicitModuleSectionInfo {
        base_svma: 0,
        text_svma: elf.text.clone(),
        got_svma: range(&elf.got),
        eh_frame_svma: range(&elf.eh_frame),
        eh_frame: data(&elf.eh_frame),
        eh_frame_hdr_svma: range(&elf.eh_frame_hdr),
        eh_frame_hdr: data(&elf.eh_frame_hdr),
        debug_frame: data(&elf.debug_frame),
        ..Default::default()
    }
}
