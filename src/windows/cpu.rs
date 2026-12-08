//! The kernel session that delivers CPU samples with call stacks.
//!
//! We start a private "system logger" session (Windows 8 and later) instead
//! of the shared "NT Kernel Logger", so pdbtop does not fight with other
//! tools that use that one.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};

use windows_sys::Win32::System::Diagnostics::Etw::{
    CLASSIC_EVENT_ID, CONTROLTRACE_HANDLE, EVENT_RECORD, EVENT_TRACE_FLAG_PROFILE,
    EVENT_TRACE_SYSTEM_LOGGER_MODE,
};
use windows_sys::core::GUID;

use super::process::process_name;
use super::session::{
    STACK_WALK_GUID, STACK_WALK_OPCODE, Session, SessionProperties, raw_event, same_guid,
    set_profile_interval,
};
use crate::events::{parse_sample, parse_stack_walk};
use crate::profile::{Recorder, Tick};

const SESSION_NAME: &str = "pdbtop";

/// Identifies our session. Any fixed GUID works; this one is ours.
const SESSION_GUID: GUID = GUID::from_u128(0x6a1f_3b52_8c4e_4d7a_9b21_5e0c_d3f4_a870);

/// Provider of the `SampledProfile` event (opcode 46).
const PERF_INFO_GUID: GUID = GUID::from_u128(0xce1dbfb4_137e_4da6_87b0_3f59aa102cbc);
const SAMPLED_PROFILE_OPCODE: u8 = 46;

/// Buffer sizes in KB. 32 x 256 KB = 8 MB at most, enough for busy
/// machines without making pdbtop itself heavy.
const BUFFER_SIZE_KB: u32 = 256;
const MIN_BUFFERS: u32 = 32;

/// The ETW callback has no way to carry our own state, so samples go into
/// this shared recorder.
static RECORDER: LazyLock<Mutex<Recorder>> = LazyLock::new(|| Mutex::new(Recorder::default()));

/// The processes whose call stacks are kept. Windows takes a stack for
/// every sample of every process and cannot be told otherwise before
/// Windows 11, but keeping, sorting and looking up the stacks of the whole
/// machine is most of pdbtop's own work. Other processes are only counted.
static FOCUS: LazyLock<Mutex<Option<Focus>>> = LazyLock::new(|| Mutex::new(None));

struct Focus {
    pids: HashSet<u32>,
    /// A program (like `app.exe`) whose processes are kept as soon as
    /// they show up, so one that starts is not missed.
    program: Option<String>,
    /// Processes already compared with `program`.
    checked: HashSet<u32>,
}

impl Focus {
    fn wants(&mut self, pid: u32) -> bool {
        if self.pids.contains(&pid) {
            return true;
        }
        let Some(program) = &self.program else {
            return false;
        };
        if self.checked.len() > 100_000 {
            self.checked.clear();
        }
        if self.checked.insert(pid) && process_name(pid).eq_ignore_ascii_case(program) {
            self.pids.insert(pid);
            return true;
        }
        false
    }
}

/// Keeps call stacks only for `pids` and the processes of `program`.
/// Neither keeps the stacks of every process.
pub fn focus(pids: &[u32], program: Option<&str>) {
    let focus = (!pids.is_empty() || program.is_some()).then(|| Focus {
        pids: pids.iter().copied().collect(),
        program: program.map(str::to_string),
        checked: HashSet::new(),
    });
    *FOCUS.lock().unwrap_or_else(|p| p.into_inner()) = focus;
}

pub struct CpuSession {
    session: Session,
}

/// Windows samples every CPU once a millisecond unless told otherwise.
const DEFAULT_INTERVAL: u32 = 10_000;

/// The session that changed the sample rate, or 0 when it is Windows'
/// default. Kept here so Ctrl+C can put the rate back.
static RATE_CHANGED_BY: AtomicU64 = AtomicU64::new(0);

impl CpuSession {
    /// Starts sampling every CPU (about 1000 times a second each) with
    /// call stacks. Needs an elevated process.
    pub fn start() -> Result<Self, String> {
        let mut properties = SessionProperties::new();
        properties.properties.Wnode.Guid = SESSION_GUID;
        properties.properties.LogFileMode |= EVENT_TRACE_SYSTEM_LOGGER_MODE;
        properties.properties.EnableFlags = EVENT_TRACE_FLAG_PROFILE;
        properties.properties.BufferSize = BUFFER_SIZE_KB;
        properties.properties.MinimumBuffers = MIN_BUFFERS;
        let session = Session::start(SESSION_NAME, properties)?;

        // Ask for a call stack on every SampledProfile event.
        session.enable_stacks(&[CLASSIC_EVENT_ID {
            EventGuid: PERF_INFO_GUID,
            Type: SAMPLED_PROFILE_OPCODE,
            Reserved: [0; 7],
        }])?;

        session.spawn_reader(on_event)?;
        Ok(CpuSession { session })
    }

    /// Samples every CPU `per_second` times a second. Fewer samples make
    /// pdbtop and Windows lighter, at the cost of detail. The rate is a
    /// setting of the whole machine, so it is put back on exit.
    pub fn set_rate(&mut self, per_second: u32) -> Result<(), String> {
        let interval = 10_000_000 / per_second.clamp(10, 8000);
        set_profile_interval(self.session.handle, interval)?;
        let changed_by = if interval == DEFAULT_INTERVAL {
            0
        } else {
            self.session.handle.Value
        };
        RATE_CHANGED_BY.store(changed_by, Ordering::Relaxed);
        Ok(())
    }

    pub fn take_tick(&self) -> Tick {
        lock_recorder().take_tick()
    }
}

/// Puts back Windows' default sample rate if pdbtop changed it. Called
/// when pdbtop closes, also on Ctrl+C or when its console window is closed.
pub fn undo_rate() {
    let session = RATE_CHANGED_BY.swap(0, Ordering::Relaxed);
    if session != 0 {
        let _ = set_profile_interval(CONTROLTRACE_HANDLE { Value: session }, DEFAULT_INTERVAL);
    }
}

impl Drop for CpuSession {
    fn drop(&mut self) {
        undo_rate();
    }
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    // SAFETY: called by ETW with its own record.
    let Some(event) = (unsafe { raw_event(record) }) else {
        return;
    };
    if same_guid(&event.provider, &PERF_INFO_GUID) && event.opcode == SAMPLED_PROFILE_OPCODE {
        if let Some(sample) = parse_sample(event.data, event.pointer_size) {
            lock_recorder().add_sample(sample);
        }
    } else if same_guid(&event.provider, &STACK_WALK_GUID)
        && event.opcode == STACK_WALK_OPCODE
        && let Some(mut stack) = parse_stack_walk(event.data, event.pointer_size)
    {
        let wanted = FOCUS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
            .is_none_or(|focus| focus.wants(stack.process_id));
        if !wanted {
            stack.frames.clear();
        }
        lock_recorder().add_stack(stack);
    }
}

/// A panic while holding the lock must not stop sampling for good.
fn lock_recorder() -> MutexGuard<'static, Recorder> {
    RECORDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
