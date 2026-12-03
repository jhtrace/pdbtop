//! Memory a program takes with VirtualAlloc, outside the heap.
//!
//! Some code gets its memory straight from Windows: custom allocators,
//! memory pools, big buffers. The kernel reports every VirtualAlloc and
//! VirtualFree of the machine; we keep those of the watched processes,
//! with a call stack for each allocation, in a ledger like the heap's.
//! Only committed memory counts, and a free is matched by its start
//! address, so freeing part of a block is not seen.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex, MutexGuard};

use windows_sys::Win32::System::Diagnostics::Etw::{
    CLASSIC_EVENT_ID, EVENT_RECORD, EVENT_TRACE_FLAG_VIRTUAL_ALLOC, EVENT_TRACE_SYSTEM_LOGGER_MODE,
    PageFaultGuid,
};
use windows_sys::core::GUID;

use super::process::process_name;
use super::session::{
    STACK_WALK_GUID, STACK_WALK_OPCODE, Session, SessionProperties, raw_event, same_guid,
};
use crate::events::{
    VIRTUAL_ALLOC_OPCODE, VIRTUAL_FREE_OPCODE, parse_stack_walk, parse_virtual_event,
};
use crate::memory::{HeapRecorder, HeapSnapshot, VIRTUAL_ALLOC_MARK};

const SESSION_NAME: &str = "pdbtop-virtual";

/// Identifies our session. Any fixed GUID works; this one is ours.
const SESSION_GUID: GUID = GUID::from_u128(0x0b4e_91c2_5d7f_4a36_8e15_c9a2_74d0_3b6f);

const BUFFER_SIZE_KB: u32 = 256;
const MIN_BUFFERS: u32 = 16;

static WATCH: LazyLock<Mutex<Option<Watch>>> = LazyLock::new(|| Mutex::new(None));

/// Which processes are recorded, and what they hold.
struct Watch {
    recorder: HeapRecorder,
    pids: HashSet<u32>,
    /// A program (like `app.exe`) whose new processes are recorded from
    /// their first allocation.
    program: Option<String>,
    /// Processes already compared with `program`.
    checked: HashSet<u32>,
}

impl Watch {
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

pub struct VirtualAllocSession {
    _session: Session,
}

impl VirtualAllocSession {
    /// Records VirtualAlloc memory of `pids`, and of every process of
    /// `program` that starts while recording.
    pub fn start(pids: &[u32], program: Option<&str>) -> Result<Self, String> {
        *lock_watch() = Some(Watch {
            recorder: HeapRecorder::default(),
            pids: pids.iter().copied().collect(),
            program: program.map(str::to_string),
            checked: HashSet::new(),
        });

        let mut properties = SessionProperties::new();
        properties.properties.Wnode.Guid = SESSION_GUID;
        properties.properties.LogFileMode |= EVENT_TRACE_SYSTEM_LOGGER_MODE;
        properties.properties.EnableFlags = EVENT_TRACE_FLAG_VIRTUAL_ALLOC;
        properties.properties.BufferSize = BUFFER_SIZE_KB;
        properties.properties.MinimumBuffers = MIN_BUFFERS;
        let session = Session::start(SESSION_NAME, properties)?;
        session.enable_stacks(&[CLASSIC_EVENT_ID {
            EventGuid: PageFaultGuid,
            Type: VIRTUAL_ALLOC_OPCODE,
            Reserved: [0; 7],
        }])?;
        session.spawn_reader(on_event)?;
        Ok(VirtualAllocSession { _session: session })
    }

    /// What the watched processes hold, each call stack starting with
    /// VIRTUAL_ALLOC_MARK so it stays apart from heap stacks.
    pub fn snapshot(&self) -> HeapSnapshot {
        let mut snapshot = match lock_watch().as_mut() {
            Some(watch) => watch.recorder.snapshot(),
            None => HeapSnapshot::default(),
        };
        for stack in &mut snapshot.stacks {
            stack.frames.insert(0, VIRTUAL_ALLOC_MARK);
        }
        snapshot
    }
}

impl Drop for VirtualAllocSession {
    fn drop(&mut self) {
        *lock_watch() = None;
    }
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    // SAFETY: called by ETW with its own record.
    let Some(event) = (unsafe { raw_event(record) }) else {
        return;
    };
    let mut guard = lock_watch();
    let Some(watch) = guard.as_mut() else {
        return;
    };
    if same_guid(&event.provider, &PageFaultGuid)
        && matches!(event.opcode, VIRTUAL_ALLOC_OPCODE | VIRTUAL_FREE_OPCODE)
    {
        if let Some((pid, virtual_event)) =
            parse_virtual_event(event.opcode, event.data, event.pointer_size)
            && watch.wants(pid)
        {
            watch
                .recorder
                .add_event(pid, event.thread_id, event.timestamp, virtual_event);
        }
    } else if same_guid(&event.provider, &STACK_WALK_GUID)
        && event.opcode == STACK_WALK_OPCODE
        && let Some(stack) = parse_stack_walk(event.data, event.pointer_size)
        && watch.pids.contains(&stack.process_id)
    {
        watch.recorder.add_stack(stack);
    }
}

/// A panic while holding the lock must not stop recording for good.
fn lock_watch() -> MutexGuard<'static, Option<Watch>> {
    WATCH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
