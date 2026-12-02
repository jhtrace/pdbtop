//! Heap allocations with call stacks, for `--heap`.
//!
//! The `Microsoft-Windows-Heap` provider lives in ntdll inside every
//! process. We turn it on only for the processes being watched (a PID
//! filter) and ask ETW to attach the user call stack to each event.
//!
//! This costs the watched program real time: every malloc, new and free
//! writes an event and walks the stack. That is why it is opt in.

use std::sync::{LazyLock, Mutex, MutexGuard};

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Diagnostics::Etw::{
    ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_ENABLE_PROPERTY_STACK_TRACE, EVENT_FILTER_DESCRIPTOR, EVENT_FILTER_TYPE_PID,
    EVENT_HEADER_EXT_TYPE_STACK_TRACE64, EVENT_RECORD, EnableTraceEx2, TRACE_LEVEL_VERBOSE,
};
use windows_sys::core::GUID;

use super::session::{Session, SessionProperties, raw_event, same_guid};
use crate::events::{parse_heap_event, parse_stack_trace64};
use crate::memory::HeapLedger;

const SESSION_NAME: &str = "pdbtop-heap";

const HEAP_GUID: GUID = GUID::from_u128(0x222962ab_6180_4b88_a825_346b75f2a24a);

/// ETW accepts at most this many process ids in one PID filter.
pub const MAX_PIDS: usize = 8;

/// Heap events are far more frequent than CPU samples, so the buffers
/// are larger: 64 x 512 KB = 32 MB at most.
const BUFFER_SIZE_KB: u32 = 512;
const MIN_BUFFERS: u32 = 64;

static LEDGER: LazyLock<Mutex<HeapLedger>> = LazyLock::new(|| Mutex::new(HeapLedger::default()));

pub struct HeapSession {
    _session: Session,
}

impl HeapSession {
    pub fn start(pids: &[u32]) -> Result<Self, String> {
        if pids.is_empty() {
            return Err("--heap needs a running process; none matched --pid or --name".to_string());
        }
        let pids = &pids[..pids.len().min(MAX_PIDS)];

        let mut properties = SessionProperties::new();
        properties.properties.BufferSize = BUFFER_SIZE_KB;
        properties.properties.MinimumBuffers = MIN_BUFFERS;
        let session = Session::start(SESSION_NAME, properties)?;
        session.spawn_reader(on_event)?;

        let mut filter = EVENT_FILTER_DESCRIPTOR {
            Ptr: pids.as_ptr() as u64,
            Size: std::mem::size_of_val(pids) as u32,
            Type: EVENT_FILTER_TYPE_PID,
        };
        let parameters = ENABLE_TRACE_PARAMETERS {
            Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
            EnableProperty: EVENT_ENABLE_PROPERTY_STACK_TRACE,
            ControlFlags: 0,
            SourceId: GUID::from_u128(0),
            EnableFilterDesc: &mut filter,
            FilterDescCount: 1,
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

    pub fn ledger(&self) -> MutexGuard<'static, HeapLedger> {
        lock_ledger()
    }
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    // SAFETY: called by ETW with its own record.
    let Some(event) = (unsafe { raw_event(record) }) else {
        return;
    };
    if !same_guid(&event.provider, &HEAP_GUID) {
        return;
    }
    let Some(heap_event) = parse_heap_event(event.opcode, event.data, event.pointer_size) else {
        return;
    };
    // SAFETY: same record as above.
    let frames = unsafe { attached_stack(record) };
    lock_ledger().apply(event.process_id, heap_event, frames);
}

/// The call stack ETW attached to the event, innermost frame first.
unsafe fn attached_stack(record: *const EVENT_RECORD) -> Vec<u64> {
    // SAFETY: ETW passes a valid record; ExtendedData has
    // ExtendedDataCount items, each pointing at DataSize bytes.
    unsafe {
        let record = &*record;
        if record.ExtendedData.is_null() {
            return Vec::new();
        }
        let items =
            std::slice::from_raw_parts(record.ExtendedData, record.ExtendedDataCount as usize);
        for item in items {
            if item.ExtType as u32 == EVENT_HEADER_EXT_TYPE_STACK_TRACE64 && item.DataPtr != 0 {
                let data =
                    std::slice::from_raw_parts(item.DataPtr as *const u8, item.DataSize as usize);
                return parse_stack_trace64(data);
            }
        }
        Vec::new()
    }
}

fn lock_ledger() -> MutexGuard<'static, HeapLedger> {
    LEDGER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
