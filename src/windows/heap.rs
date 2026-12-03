//! Heap allocations with call stacks, for `--heap`.
//!
//! The `Microsoft-Windows-Heap` provider lives in ntdll inside every
//! process. We turn it on only for the processes being watched (a PID
//! filter) and ask for a call stack on each allocation, which ETW sends as
//! a separate StackWalk event right after it.
//!
//! This costs the watched program real time: every malloc, new and free
//! writes an event, and every allocation walks the stack. That is why it
//! is opt in.

use std::sync::{LazyLock, Mutex, MutexGuard};

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Diagnostics::Etw::{
    CLASSIC_EVENT_ID, ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2,
    EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_FILTER_DESCRIPTOR, EVENT_FILTER_TYPE_PID,
    EVENT_RECORD, EnableTraceEx2, TRACE_LEVEL_VERBOSE,
};
use windows_sys::core::GUID;

use super::session::{
    STACK_WALK_GUID, STACK_WALK_OPCODE, Session, SessionProperties, raw_event, same_guid,
};
use crate::events::{HEAP_ALLOC_OPCODE, HEAP_REALLOC_OPCODE, parse_heap_event, parse_stack_walk};
use crate::memory::{HeapRecorder, HeapSnapshot};

const SESSION_NAME: &str = "pdbtop-heap";

const HEAP_GUID: GUID = GUID::from_u128(0x222962ab_6180_4b88_a825_346b75f2a24a);

/// ETW accepts at most this many process ids in one PID filter.
pub const MAX_PIDS: usize = 8;

/// Heap events are far more frequent than CPU samples, so the buffers
/// are larger: 64 x 512 KB = 32 MB at most.
const BUFFER_SIZE_KB: u32 = 512;
const MIN_BUFFERS: u32 = 64;

static RECORDER: LazyLock<Mutex<HeapRecorder>> =
    LazyLock::new(|| Mutex::new(HeapRecorder::default()));

pub struct HeapSession {
    _session: Session,
}

impl HeapSession {
    /// Records the heap of `pids`, or with none, of every process that has
    /// heap tracing turned on for its program (see `heap_flags`).
    pub fn start(pids: &[u32]) -> Result<Self, String> {
        let pids = &pids[..pids.len().min(MAX_PIDS)];
        *lock_recorder() = HeapRecorder::default();

        let mut properties = SessionProperties::new();
        properties.properties.BufferSize = BUFFER_SIZE_KB;
        properties.properties.MinimumBuffers = MIN_BUFFERS;
        let session = Session::start(SESSION_NAME, properties)?;

        // Frees need no stack: the block already has the one from its
        // allocation.
        let stack_event = |opcode| CLASSIC_EVENT_ID {
            EventGuid: HEAP_GUID,
            Type: opcode,
            Reserved: [0; 7],
        };
        session.enable_stacks(&[
            stack_event(HEAP_ALLOC_OPCODE),
            stack_event(HEAP_REALLOC_OPCODE),
        ])?;
        session.spawn_reader(on_event)?;

        let mut filter = EVENT_FILTER_DESCRIPTOR {
            Ptr: pids.as_ptr() as u64,
            Size: std::mem::size_of_val(pids) as u32,
            Type: EVENT_FILTER_TYPE_PID,
        };
        let parameters = ENABLE_TRACE_PARAMETERS {
            Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
            EnableProperty: 0,
            ControlFlags: 0,
            SourceId: GUID::from_u128(0),
            EnableFilterDesc: if pids.is_empty() {
                std::ptr::null_mut()
            } else {
                &mut filter
            },
            FilterDescCount: u32::from(!pids.is_empty()),
        };
        // SAFETY: `filter` and `pids` outlive the call; the handle is ours.
        let status = unsafe {
            EnableTraceEx2(
                session.handle,
                &HEAP_GUID,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                TRACE_LEVEL_VERBOSE as u8,
                0,
                0,
                0,
                &parameters,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("could not turn on heap tracing (error {status})"));
        }
        Ok(HeapSession { _session: session })
    }

    pub fn snapshot(&self) -> HeapSnapshot {
        lock_recorder().snapshot()
    }
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    // SAFETY: called by ETW with its own record.
    let Some(event) = (unsafe { raw_event(record) }) else {
        return;
    };
    if same_guid(&event.provider, &HEAP_GUID) {
        if let Some(heap_event) = parse_heap_event(event.opcode, event.data, event.pointer_size) {
            lock_recorder().add_event(
                event.process_id,
                event.thread_id,
                event.timestamp,
                heap_event,
            );
        }
    } else if same_guid(&event.provider, &STACK_WALK_GUID)
        && event.opcode == STACK_WALK_OPCODE
        && let Some(stack) = parse_stack_walk(event.data, event.pointer_size)
    {
        lock_recorder().add_stack(stack);
    }
}

/// A panic while holding the lock must not stop tracing for good.
fn lock_recorder() -> MutexGuard<'static, HeapRecorder> {
    RECORDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
