//! CPU sampling with perf_event_open: one software CPU-clock event per
//! CPU, about 1000 samples a second each, read from a ring buffer by a
//! background thread. Nothing is written to disk.

use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::record::parse_sample;
use super::unwind::Unwinding;
use crate::events::{Sample, StackWalk};
use crate::profile::{Recorder, Tick};

const PERF_TYPE_SOFTWARE: u32 = 1;
const PERF_COUNT_SW_CPU_CLOCK: u64 = 0;

const SAMPLE_IP: u64 = 1 << 0;
const SAMPLE_TID: u64 = 1 << 1;
const SAMPLE_TIME: u64 = 1 << 2;
const SAMPLE_CALLCHAIN: u64 = 1 << 5;
const SAMPLE_REGS_USER: u64 = 1 << 12;
const SAMPLE_STACK_USER: u64 = 1 << 13;

/// x86_64 perf register numbers: bp, sp, ip.
const REGS_MASK: u64 = (1 << 6) | (1 << 7) | (1 << 8);

const RECORD_SAMPLE: u32 = 9;
const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;

/// One sample every millisecond of CPU time.
const PERIOD_NS: u64 = 1_000_000;
/// Bytes of user stack copied with each sample, for DWARF unwinding.
/// Deep enough for typical C++ call chains; perf uses 8 KB.
const STACK_COPY: u32 = 16 * 1024;
/// Ring buffer per CPU: 2^8 pages (1 MB with 4 KB pages).
const RING_PAGES: usize = 256;
const POLL: Duration = Duration::from_millis(10);

/// The kernel's perf_event_attr, up to `sig_data` (PERF_ATTR_SIZE_VER7).
#[repr(C)]
#[derive(Default)]
struct Attr {
    kind: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
    config2: u64,
    branch_sample_type: u64,
    sample_regs_user: u64,
    sample_stack_user: u32,
    clockid: i32,
    sample_regs_intr: u64,
    aux_watermark: u32,
    sample_max_stack: u16,
    reserved_2: u16,
    aux_sample_size: u32,
    reserved_3: u32,
    sig_data: u64,
}

struct Ring {
    fd: i32,
    base: *mut u8,
    len: usize,
    page: usize,
}

// SAFETY: the mapping is owned by this Ring and only used by the reader
// thread after being moved there.
unsafe impl Send for Ring {}

impl Drop for Ring {
    fn drop(&mut self) {
        // SAFETY: we own both the mapping and the descriptor.
        unsafe {
            libc::munmap(self.base.cast(), self.len);
            libc::close(self.fd);
        }
    }
}

pub struct CpuSession {
    recorder: Arc<Mutex<Recorder>>,
    cpus: u64,
    last_tick: Instant,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl CpuSession {
    pub fn start() -> Result<Self, String> {
        // SAFETY: plain sysconf queries.
        let (cpus, page) = unsafe {
            (
                libc::sysconf(libc::_SC_NPROCESSORS_CONF),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        let page = page.max(4096) as usize;
        let mut rings = Vec::new();
        for cpu in 0..cpus.max(1) as i32 {
            match open_ring(cpu, page) {
                Ok(ring) => rings.push(ring),
                // CPUs that are offline cannot be sampled; skip them.
                Err(error) if error.raw_os_error() == Some(libc::ENODEV) => {}
                Err(error) => return Err(open_error(error)),
            }
        }
        if rings.is_empty() {
            return Err("no CPU could be sampled".to_string());
        }

        let cpus = rings.len() as u64;
        let recorder = Arc::new(Mutex::new(Recorder::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let recorder = recorder.clone();
            let stop = stop.clone();
            std::thread::spawn(move || read_rings(rings, &recorder, &stop))
        };
        Ok(CpuSession {
            recorder,
            cpus,
            last_tick: Instant::now(),
            stop,
            reader: Some(reader),
        })
    }

    /// An idle CPU often skips its timer, so idle time is not sampled
    /// reliably. The total is what full sampling would have produced, and
    /// everything not seen running counts as idle.
    pub fn take_tick(&mut self) -> Tick {
        let mut tick = lock(&self.recorder).take_tick();
        let elapsed = self.last_tick.elapsed().as_nanos() as u64;
        self.last_tick = Instant::now();
        let busy = tick.samples - tick.idle_samples;
        tick.samples = (elapsed / PERIOD_NS * self.cpus).max(busy);
        tick.idle_samples = tick.samples - busy;
        tick
    }
}

impl Drop for CpuSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn open_error(error: io::Error) -> String {
    match error.raw_os_error() {
        Some(libc::EACCES) | Some(libc::EPERM) => {
            "Sampling the CPU needs more rights. Run pdbtop with sudo, or allow it once with: \
             sudo setcap cap_perfmon,cap_sys_ptrace+ep <path to pdbtop>"
                .to_string()
        }
        _ => format!("could not start CPU sampling: {error}"),
    }
}

fn open_ring(cpu: i32, page: usize) -> io::Result<Ring> {
    let attr = Attr {
        kind: PERF_TYPE_SOFTWARE,
        size: std::mem::size_of::<Attr>() as u32,
        config: PERF_COUNT_SW_CPU_CLOCK,
        sample_period: PERIOD_NS,
        sample_type: SAMPLE_IP
            | SAMPLE_TID
            | SAMPLE_TIME
            | SAMPLE_CALLCHAIN
            | SAMPLE_REGS_USER
            | SAMPLE_STACK_USER,
        sample_regs_user: REGS_MASK,
        sample_stack_user: STACK_COPY,
        ..Default::default()
    };
    // SAFETY: attr is a valid perf_event_attr of the size it states.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_perf_event_open,
            &attr as *const Attr,
            -1, // every process
            cpu,
            -1, // no group
            PERF_FLAG_FD_CLOEXEC,
        )
    } as i32;
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let len = page * (1 + RING_PAGES);
    // SAFETY: mapping the perf ring buffer as the kernel documents it.
    let base = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if base == libc::MAP_FAILED {
        let error = io::Error::last_os_error();
        // SAFETY: we own the descriptor.
        unsafe { libc::close(fd) };
        return Err(error);
    }
    Ok(Ring {
        fd,
        base: base.cast(),
        len,
        page,
    })
}

fn read_rings(rings: Vec<Ring>, recorder: &Mutex<Recorder>, stop: &AtomicBool) {
    let mut unwinding = Unwinding::default();
    let mut record = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        for ring in &rings {
            drain(ring, &mut record, &mut |body| {
                handle_sample(body, recorder, &mut unwinding)
            });
        }
        std::thread::sleep(POLL);
    }
}

/// Reads every complete record from the ring and frees the space.
fn drain(ring: &Ring, record: &mut Vec<u8>, handle: &mut dyn FnMut(&[u8])) {
    // Offsets in struct perf_event_mmap_page.
    const DATA_HEAD: usize = 1024;
    const DATA_TAIL: usize = 1032;

    let data_size = ring.len - ring.page;
    // SAFETY: the first page is the kernel's control page; head and tail
    // are aligned u64 fields in it. The data area follows it.
    unsafe {
        let head_ptr = ring.base.add(DATA_HEAD) as *const u64;
        let tail_ptr = ring.base.add(DATA_TAIL) as *mut u64;
        let head = ptr::read_volatile(head_ptr);
        fence(Ordering::Acquire);
        let mut tail = ptr::read_volatile(tail_ptr);
        let data = std::slice::from_raw_parts(ring.base.add(ring.page), data_size);

        while head.wrapping_sub(tail) >= 8 {
            copy_wrapped(data, tail, 8, record);
            let kind = u32::from_ne_bytes(record[0..4].try_into().unwrap_or_default());
            let size = u16::from_ne_bytes(record[6..8].try_into().unwrap_or_default()) as u64;
            if size < 8 || head.wrapping_sub(tail) < size {
                break;
            }
            if kind == RECORD_SAMPLE {
                copy_wrapped(data, tail, size as usize, record);
                handle(&record[8..]);
            }
            tail = tail.wrapping_add(size);
        }
        fence(Ordering::Release);
        ptr::write_volatile(tail_ptr, tail);
    }
}

/// Copies `len` bytes starting at ring position `at`, wrapping around the
/// end of the data area.
fn copy_wrapped(data: &[u8], at: u64, len: usize, out: &mut Vec<u8>) {
    out.clear();
    let size = data.len();
    let start = (at % size as u64) as usize;
    let first = len.min(size - start);
    out.extend_from_slice(&data[start..start + first]);
    out.extend_from_slice(&data[..len - first]);
}

fn handle_sample(body: &[u8], recorder: &Mutex<Recorder>, unwinding: &mut Unwinding) {
    let Some(sample) = parse_sample(body) else {
        return;
    };
    let mut frames = sample.kernel_frames.clone();
    match sample.regs {
        Some(regs) if sample.pid != 0 => {
            frames.extend(unwinding.user_frames(sample.pid, regs, sample.stack));
        }
        _ => frames.extend(&sample.user_frames),
    }
    let mut recorder = lock(recorder);
    recorder.add_sample(Sample {
        thread_id: sample.tid,
    });
    recorder.add_stack(StackWalk {
        timestamp: sample.time,
        process_id: sample.pid,
        thread_id: sample.tid,
        frames,
    });
}

/// A panic while holding the lock must not stop sampling for good.
fn lock(recorder: &Mutex<Recorder>) -> MutexGuard<'_, Recorder> {
    recorder.lock().unwrap_or_else(|p| p.into_inner())
}
