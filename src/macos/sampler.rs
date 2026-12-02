//! CPU sampling for the watched processes. macOS has no kernel sampling
//! interface open to other programs, so a thread of ours wakes up every
//! millisecond, stops each running thread of those processes for a
//! moment, reads its registers and walks the frame pointers. Frame
//! pointers are always kept on arm64 macOS and by Apple's compilers on
//! x86_64, so this finds the whole stack.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mach2::mach_types::{thread_act_array_t, thread_act_t};
use mach2::message::mach_msg_type_number_t;
use mach2::task::task_threads;
use mach2::thread_act::{thread_get_state, thread_resume, thread_suspend};
use mach2::traps::mach_task_self;

use super::task::{Task, release_port};
use crate::profile::Tick;

const PERIOD: Duration = Duration::from_millis(1);
const MAX_FRAMES: usize = 128;
/// How long a process that refused us is left alone before trying again.
const RETRY: Duration = Duration::from_secs(2);
/// Return addresses can carry a pointer signature in the top bits.
const ADDRESS_BITS: u64 = (1 << 47) - 1;

#[derive(Default)]
struct Shared {
    pids: Vec<u32>,
    stacks: HashMap<(u32, Vec<u64>), u64>,
    busy: u64,
    /// Sampling rounds done. Stopping threads takes time, so there can be
    /// fewer than one per millisecond.
    rounds: u64,
    /// Processes that could not be opened, for the error message.
    refused: Vec<u32>,
}

pub struct Sampler {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    cpus: u64,
    last_load: Option<[u32; 4]>,
}

impl Sampler {
    pub fn start() -> Sampler {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let shared = shared.clone();
            let stop = stop.clone();
            std::thread::spawn(move || run(&shared, &stop))
        };
        Sampler {
            shared,
            stop,
            thread: Some(thread),
            cpus: std::thread::available_parallelism().map_or(1, |n| n.get() as u64),
            last_load: cpu_load(),
        }
    }

    pub fn watch(&self, pids: Vec<u32>) {
        lock(&self.shared).pids = pids;
    }

    /// Processes that macOS would not let us look into.
    pub fn refused(&self) -> Vec<u32> {
        lock(&self.shared).refused.clone()
    }

    pub fn take_tick(&mut self) -> Tick {
        let (stacks, busy, rounds) = {
            let mut shared = lock(&self.shared);
            (
                std::mem::take(&mut shared.stacks),
                std::mem::take(&mut shared.busy),
                std::mem::take(&mut shared.rounds),
            )
        };
        // Each round looked at every CPU once, as far as shares go.
        let samples = rounds * self.cpus;

        // How busy the whole machine was comes from the kernel's tick
        // counters, since only the watched processes are sampled.
        let load = cpu_load();
        let idle_share = match (self.last_load, load) {
            (Some(before), Some(now)) => {
                let delta: Vec<u64> = (0..4)
                    .map(|i| u64::from(now[i].wrapping_sub(before[i])))
                    .collect();
                let total: u64 = delta.iter().sum();
                if total == 0 {
                    1.0
                } else {
                    delta[libc::CPU_STATE_IDLE as usize] as f64 / total as f64
                }
            }
            _ => 1.0,
        };
        self.last_load = load;
        let samples = samples.max(busy);
        let idle = ((samples as f64 * idle_share) as u64).min(samples - busy);
        Tick {
            samples,
            idle_samples: idle,
            stacks,
            ..Tick::default()
        }
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|p| p.into_inner())
}

fn run(shared: &Mutex<Shared>, stop: &AtomicBool) {
    let mut tasks: HashMap<u32, Task> = HashMap::new();
    let mut refused_at: HashMap<u32, Instant> = HashMap::new();
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        // Stopping our own threads would stop this one too.
        let own = std::process::id();
        let pids: Vec<u32> = lock(shared)
            .pids
            .iter()
            .copied()
            .filter(|pid| *pid != own)
            .collect();
        tasks.retain(|pid, _| pids.contains(pid));
        refused_at.retain(|pid, _| pids.contains(pid));

        let mut found: Vec<(u32, Vec<u64>)> = Vec::new();
        for &pid in &pids {
            let task = match tasks.entry(pid) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    if refused_at.get(&pid).is_some_and(|at| at.elapsed() < RETRY) {
                        continue;
                    }
                    let Some(task) = Task::open(pid) else {
                        refused_at.insert(pid, Instant::now());
                        continue;
                    };
                    refused_at.remove(&pid);
                    entry.insert(task)
                }
            };
            match running_stacks(task) {
                Some(stacks) => found.extend(stacks.into_iter().map(|s| (pid, s))),
                // The process exited.
                None => {
                    tasks.remove(&pid);
                }
            }
        }

        {
            let mut shared = lock(shared);
            for key in found {
                *shared.stacks.entry(key).or_insert(0) += 1;
                shared.busy += 1;
            }
            shared.refused = refused_at.keys().copied().collect();
            shared.rounds += 1;
        }

        next += PERIOD;
        let now = Instant::now();
        match next.checked_duration_since(now) {
            Some(wait) => std::thread::sleep(wait),
            // Running late: skip the missed beats instead of catching up.
            None => next = now,
        }
    }
}

/// The stacks of the threads running on a CPU right now, innermost first.
/// None when the process is gone.
fn running_stacks(task: &Task) -> Option<Vec<Vec<u64>>> {
    let mut list: thread_act_array_t = std::ptr::null_mut();
    let mut count: mach_msg_type_number_t = 0;
    // SAFETY: the kernel hands us an array of `count` thread ports.
    if unsafe { task_threads(task.0, &mut list, &mut count) } != 0 {
        return None;
    }
    let mut stacks = Vec::new();
    for index in 0..count as usize {
        // SAFETY: index is below the count the kernel gave.
        let thread = unsafe { *list.add(index) };
        if is_running(thread)
            && let Some(stack) = stack(task, thread)
        {
            stacks.push(stack);
        }
        release_port(thread);
    }
    // SAFETY: frees the array the kernel allocated in our address space.
    unsafe {
        libc::vm_deallocate(
            mach_task_self(),
            list as usize,
            count as usize * std::mem::size_of::<thread_act_t>(),
        );
    }
    Some(stacks)
}

fn is_running(thread: thread_act_t) -> bool {
    // SAFETY: plain struct the kernel fills, with its size in words.
    unsafe {
        let mut info: libc::thread_basic_info = std::mem::zeroed();
        let mut count = (std::mem::size_of::<libc::thread_basic_info>() / 4) as u32;
        let result = libc::thread_info(
            thread,
            libc::THREAD_BASIC_INFO as u32,
            &mut info as *mut _ as *mut i32,
            &mut count,
        );
        result == 0
            && info.run_state == libc::TH_STATE_RUNNING
            && info.flags & libc::TH_FLAGS_IDLE == 0
    }
}

fn stack(task: &Task, thread: thread_act_t) -> Option<Vec<u64>> {
    // SAFETY: the thread is resumed below whatever happens in between.
    if unsafe { thread_suspend(thread) } != 0 {
        return None;
    }
    // The walk reads the thread's stack, so it must stay stopped until
    // the walk is done.
    let frames = registers(thread).map(|(pc, fp)| walk(task, pc & ADDRESS_BITS, fp));
    // SAFETY: undoes the suspend above.
    unsafe { thread_resume(thread) };
    frames
}

/// Follows the chain of frame records: each holds the caller's frame
/// pointer and the return address.
fn walk(task: &Task, pc: u64, mut fp: u64) -> Vec<u64> {
    let mut frames = vec![pc];
    while frames.len() < MAX_FRAMES && fp != 0 && fp.is_multiple_of(8) {
        let mut record = [0u8; 16];
        if !task.read(fp, &mut record) {
            break;
        }
        let caller_fp = u64::from_le_bytes(record[..8].try_into().unwrap_or_default());
        let ret = u64::from_le_bytes(record[8..].try_into().unwrap_or_default()) & ADDRESS_BITS;
        if ret == 0 {
            break;
        }
        // The return address minus one is inside the calling line.
        frames.push(ret - 1);
        // Stacks grow down, so callers' frames are at higher addresses.
        if caller_fp <= fp {
            break;
        }
        fp = caller_fp;
    }
    frames
}

#[cfg(target_arch = "aarch64")]
fn registers(thread: thread_act_t) -> Option<(u64, u64)> {
    use mach2::structs::arm_thread_state64_t;
    use mach2::thread_status::ARM_THREAD_STATE64;
    let mut state = arm_thread_state64_t::new();
    let mut count = arm_thread_state64_t::count();
    // SAFETY: the kernel fills at most `count` words of `state`.
    let result = unsafe {
        thread_get_state(
            thread,
            ARM_THREAD_STATE64,
            &mut state as *mut _ as *mut u32,
            &mut count,
        )
    };
    (result == 0).then_some((state.__pc, state.__fp))
}

#[cfg(target_arch = "x86_64")]
fn registers(thread: thread_act_t) -> Option<(u64, u64)> {
    use mach2::structs::x86_thread_state64_t;
    use mach2::thread_status::x86_THREAD_STATE64;
    let mut state = x86_thread_state64_t::new();
    let mut count = x86_thread_state64_t::count();
    // SAFETY: the kernel fills at most `count` words of `state`.
    let result = unsafe {
        thread_get_state(
            thread,
            x86_THREAD_STATE64,
            &mut state as *mut _ as *mut u32,
            &mut count,
        )
    };
    (result == 0).then_some((state.__rip, state.__rbp))
}

/// CPU ticks of the whole machine: user, system, idle, nice.
fn cpu_load() -> Option<[u32; 4]> {
    // SAFETY: plain struct the kernel fills, with its size in words.
    unsafe {
        let mut info: libc::host_cpu_load_info = std::mem::zeroed();
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        let result = libc::host_statistics64(
            mach2::mach_init::mach_host_self(),
            libc::HOST_CPU_LOAD_INFO,
            &mut info as *mut _ as *mut i32,
            &mut count,
        );
        (result == 0).then_some(info.cpu_ticks)
    }
}
