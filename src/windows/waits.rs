//! Where threads wait and who wakes them, from kernel context switches.
//!
//! A second private system logger session reports every context switch
//! (CSwitch) and every time a thread is made ready to run (ReadyThread),
//! both with call stacks. The stack of a switch is where the old thread
//! stopped; the stack of a ready event is the code that woke the thread.
//!
//! Windows walks the stack on every context switch of every process,
//! which costs a few percent of CPU on a busy machine. That is why this is
//! only on while the Waits view records a process.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex, MutexGuard};

use windows_sys::Win32::System::Diagnostics::Etw::{
    CLASSIC_EVENT_ID, EVENT_RECORD, EVENT_TRACE_FLAG_CSWITCH, EVENT_TRACE_FLAG_DISPATCHER,
    EVENT_TRACE_SYSTEM_LOGGER_MODE,
};
use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;
use windows_sys::core::GUID;

use super::process::process_name;
use super::session::{
    STACK_WALK_GUID, STACK_WALK_OPCODE, Session, SessionProperties, raw_event, same_guid,
};
use crate::events::{parse_stack_walk, read_u32};
use crate::waits::{WaitTick, WaitTracker};

const SESSION_NAME: &str = "pdbtop-waits";
const SESSION_GUID: GUID = GUID::from_u128(0x6a1f_3b52_8c4e_4d7a_9b21_5e0c_d3f4_a871);

/// Provider of the CSwitch (36) and ReadyThread (50) events.
const THREAD_GUID: GUID = GUID::from_u128(0x3d6fa8d1_fe05_11d0_9dda_00c04fd7ba7c);
const CSWITCH_OPCODE: u8 = 36;
const READY_THREAD_OPCODE: u8 = 50;

/// `OldThreadState` of a thread that stopped to wait (KTHREAD_STATE).
const STATE_WAITING: u8 = 5;

/// Context switches are frequent: 64 x 512 KB = 32 MB at most.
const BUFFER_SIZE_KB: u32 = 512;
const MIN_BUFFERS: u32 = 64;

static TRACKER: LazyLock<Mutex<Option<Tracker>>> = LazyLock::new(|| Mutex::new(None));

struct Tracker {
    waits: WaitTracker,
    /// A program (like `app.exe`) whose processes are watched as soon as
    /// their first thread shows up, so a program that is about to start
    /// is recorded from its first wait.
    program: Option<String>,
    /// Processes already compared with `program`.
    checked: HashSet<u32>,
    /// Ticks of the performance counter per second, for nanoseconds.
    frequency: u64,
}

pub struct WaitSession {
    _session: Session,
}

impl WaitSession {
    /// Records the waits of `pids`, and of every process of `program`
    /// that shows up while recording.
    pub fn start(pids: &[u32], program: Option<&str>) -> Result<Self, String> {
        if pids.is_empty() && program.is_none() {
            return Err("No running process to record waits for.".to_string());
        }
        let mut frequency = 0i64;
        // SAFETY: writes one i64.
        unsafe { QueryPerformanceFrequency(&mut frequency) };
        *lock_tracker() = Some(Tracker {
            waits: WaitTracker::new(pids),
            program: program.map(str::to_string),
            checked: HashSet::new(),
            frequency: frequency.max(1) as u64,
        });

        let mut properties = SessionProperties::new();
        properties.properties.Wnode.Guid = SESSION_GUID;
        properties.properties.LogFileMode |= EVENT_TRACE_SYSTEM_LOGGER_MODE;
        properties.properties.EnableFlags = EVENT_TRACE_FLAG_CSWITCH | EVENT_TRACE_FLAG_DISPATCHER;
        properties.properties.BufferSize = BUFFER_SIZE_KB;
        properties.properties.MinimumBuffers = MIN_BUFFERS;
        let session = Session::start(SESSION_NAME, properties)?;

        let stack_event = |opcode| CLASSIC_EVENT_ID {
            EventGuid: THREAD_GUID,
            Type: opcode,
            Reserved: [0; 7],
        };
        session.enable_stacks(&[
            stack_event(CSWITCH_OPCODE),
            stack_event(READY_THREAD_OPCODE),
        ])?;
        session.spawn_reader(on_event)?;
        Ok(WaitSession { _session: session })
    }

    pub fn take_tick(&self) -> WaitTick {
        match lock_tracker().as_mut() {
            Some(tracker) => tracker.waits.take_tick(),
            None => WaitTick::default(),
        }
    }
}

impl Drop for WaitSession {
    fn drop(&mut self) {
        *lock_tracker() = None;
    }
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    // SAFETY: called by ETW with its own record.
    let Some(event) = (unsafe { raw_event(record) }) else {
        return;
    };
    let mut guard = lock_tracker();
    let Some(tracker) = guard.as_mut() else {
        return;
    };
    let frequency = tracker.frequency;
    let nanoseconds = |ticks: u64| (ticks as u128 * 1_000_000_000 / frequency as u128) as u64;

    if same_guid(&event.provider, &THREAD_GUID) {
        let time = nanoseconds(event.timestamp);
        match event.opcode {
            CSWITCH_OPCODE => {
                let (Some(new), Some(old), Some(state)) = (
                    read_u32(event.data, 0),
                    read_u32(event.data, 4),
                    event.data.get(14),
                ) else {
                    return;
                };
                tracker
                    .waits
                    .switched(time, old, new, *state == STATE_WAITING);
            }
            READY_THREAD_OPCODE => {
                if let Some(tid) = read_u32(event.data, 0) {
                    tracker.waits.readied(time, tid);
                }
            }
            _ => {}
        }
    } else if same_guid(&event.provider, &STACK_WALK_GUID)
        && event.opcode == STACK_WALK_OPCODE
        && let Some(stack) = parse_stack_walk(event.data, event.pointer_size)
    {
        if let Some(program) = &tracker.program
            && tracker.checked.insert(stack.process_id)
            && process_name(stack.process_id).eq_ignore_ascii_case(program)
        {
            tracker.waits.watch(stack.process_id);
        }
        if tracker.checked.len() > 100_000 {
            tracker.checked.clear();
        }
        tracker.waits.stack(
            nanoseconds(stack.timestamp),
            stack.process_id,
            stack.thread_id,
            &stack.frames,
        );
    }
}

/// A panic while holding the lock must not stop recording for good.
fn lock_tracker() -> MutexGuard<'static, Option<Tracker>> {
    TRACKER.lock().unwrap_or_else(|p| p.into_inner())
}
