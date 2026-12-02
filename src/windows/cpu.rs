//! The kernel session that delivers CPU samples with call stacks.
//!
//! We start a private "system logger" session (Windows 8 and later) instead
//! of the shared "NT Kernel Logger", so pdbtop does not fight with other
//! tools that use that one.

use std::mem;
use std::sync::{LazyLock, Mutex, MutexGuard};

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Diagnostics::Etw::{
    CLASSIC_EVENT_ID, EVENT_RECORD, EVENT_TRACE_FLAG_PROFILE, EVENT_TRACE_SYSTEM_LOGGER_MODE,
    TraceSetInformation, TraceStackTracingInfo,
};
use windows_sys::core::GUID;

use super::session::{Session, SessionProperties, raw_event, same_guid};
use crate::events::{parse_sample, parse_stack_walk};
use crate::profile::{Recorder, Tick};

const SESSION_NAME: &str = "pdbtop";

/// Identifies our session. Any fixed GUID works; this one is ours.
const SESSION_GUID: GUID = GUID::from_u128(0x6a1f_3b52_8c4e_4d7a_9b21_5e0c_d3f4_a870);

/// Provider of the `SampledProfile` event (opcode 46).
const PERF_INFO_GUID: GUID = GUID::from_u128(0xce1dbfb4_137e_4da6_87b0_3f59aa102cbc);
const SAMPLED_PROFILE_OPCODE: u8 = 46;

/// Provider of the `Stack` event (opcode 32) that carries call stacks.
const STACK_WALK_GUID: GUID = GUID::from_u128(0xdef2fe46_7bd6_4b80_bd94_f57fe20d0ce3);
const STACK_WALK_OPCODE: u8 = 32;

/// Buffer sizes in KB. 32 x 256 KB = 8 MB at most, enough for busy
/// machines without making pdbtop itself heavy.
const BUFFER_SIZE_KB: u32 = 256;
const MIN_BUFFERS: u32 = 32;

/// The ETW callback has no way to carry our own state, so samples go into
/// this shared recorder.
static RECORDER: LazyLock<Mutex<Recorder>> = LazyLock::new(|| Mutex::new(Recorder::default()));

pub struct CpuSession {
    _session: Session,
}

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
        let stack_events = [CLASSIC_EVENT_ID {
            EventGuid: PERF_INFO_GUID,
            Type: SAMPLED_PROFILE_OPCODE,
            Reserved: [0; 7],
        }];
        // SAFETY: the pointer and length describe `stack_events`.
        let status = unsafe {
            TraceSetInformation(
                session.handle,
                TraceStackTracingInfo,
                stack_events.as_ptr().cast(),
                mem::size_of_val(&stack_events) as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("could not turn on call stacks (error {status})"));
        }

        session.spawn_reader(on_event)?;
        Ok(CpuSession { _session: session })
    }

    pub fn take_tick(&self) -> Tick {
        lock_recorder().take_tick()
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
        && let Some(stack) = parse_stack_walk(event.data, event.pointer_size)
    {
        lock_recorder().add_stack(stack);
    }
}

/// A panic while holding the lock must not stop sampling for good.
fn lock_recorder() -> MutexGuard<'static, Recorder> {
    RECORDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
