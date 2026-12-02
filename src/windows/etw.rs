//! The kernel ETW session that delivers CPU samples with call stacks.
//!
//! We start a private "system logger" session (Windows 8 and later) instead
//! of the shared "NT Kernel Logger", so pdbtop does not fight with other
//! tools that use that one. Events are read in real time and counted in
//! memory; nothing is written to disk.

use std::mem;
use std::ptr;
use std::sync::{LazyLock, Mutex};
use std::thread;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, FALSE, TRUE};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Diagnostics::Etw::{
    CLASSIC_EVENT_ID, CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW,
    EVENT_HEADER_FLAG_64_BIT_HEADER, EVENT_RECORD, EVENT_TRACE_CONTROL_STOP,
    EVENT_TRACE_FLAG_PROFILE, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EVENT_TRACE_SYSTEM_LOGGER_MODE, OpenTraceW,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, ProcessTrace, StartTraceW,
    TraceSetInformation, TraceStackTracingInfo, WNODE_FLAG_TRACED_GUID,
};
use windows_sys::core::GUID;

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

/// The ETW callback runs on the consumer thread and has no way to carry
/// our own state, so samples go into this shared recorder.
static RECORDER: LazyLock<Mutex<Recorder>> = LazyLock::new(|| Mutex::new(Recorder::default()));

/// `EVENT_TRACE_PROPERTIES` must be followed in memory by the session name.
#[repr(C)]
struct SessionProperties {
    properties: EVENT_TRACE_PROPERTIES,
    name: [u16; 64],
}

impl SessionProperties {
    fn new() -> Box<Self> {
        // SAFETY: both fields are plain C data for which all zeroes is valid.
        let mut session: Box<Self> = Box::new(unsafe { mem::zeroed() });
        let properties = &mut session.properties;
        properties.Wnode.BufferSize = mem::size_of::<Self>() as u32;
        properties.Wnode.Guid = SESSION_GUID;
        properties.Wnode.ClientContext = 1; // QueryPerformanceCounter timestamps
        properties.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        properties.LoggerNameOffset = mem::offset_of!(Self, name) as u32;
        session
    }
}

pub struct Session {
    handle: CONTROLTRACE_HANDLE,
}

impl Session {
    /// Starts sampling every CPU (about 1000 times a second each) with
    /// call stacks. Needs an elevated process.
    pub fn start() -> Result<Session, String> {
        // A session left behind by a crash would make StartTrace fail.
        stop_session();

        let mut session = SessionProperties::new();
        session.properties.LogFileMode =
            EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_SYSTEM_LOGGER_MODE;
        session.properties.EnableFlags = EVENT_TRACE_FLAG_PROFILE;
        session.properties.BufferSize = BUFFER_SIZE_KB;
        session.properties.MinimumBuffers = MIN_BUFFERS;
        session.properties.FlushTimer = 1;

        let name = wide(SESSION_NAME);
        let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
        // SAFETY: `session` is a valid, correctly sized properties block.
        let status = unsafe { StartTraceW(&mut handle, name.as_ptr(), &mut session.properties) };
        if status != ERROR_SUCCESS {
            return Err(format!("could not start the ETW session (error {status})"));
        }
        let session = Session { handle };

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

        // If the console is closed or Ctrl+C kills us, stop the session
        // first. A real-time session nobody reads would keep running.
        // SAFETY: `on_console_close` has the signature Windows expects.
        unsafe { SetConsoleCtrlHandler(Some(on_console_close), TRUE) };

        thread::Builder::new()
            .name("etw".to_string())
            .spawn(read_events)
            .map_err(|e| format!("could not start the reader thread: {e}"))?;

        Ok(session)
    }

    pub fn take_tick(&self) -> Tick {
        lock_recorder().take_tick()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        stop_session();
    }
}

/// Stops our session by name. Safe to call when it is not running.
fn stop_session() {
    let mut session = SessionProperties::new();
    let name = wide(SESSION_NAME);
    // SAFETY: valid properties block; a zero handle means "look up by name".
    unsafe {
        ControlTraceW(
            CONTROLTRACE_HANDLE { Value: 0 },
            name.as_ptr(),
            &mut session.properties,
            EVENT_TRACE_CONTROL_STOP,
        );
    }
}

unsafe extern "system" fn on_console_close(_event: u32) -> i32 {
    stop_session();
    FALSE // let Windows continue with the default handling (exit)
}

/// Runs on its own thread until the session stops.
fn read_events() {
    let mut name = wide(SESSION_NAME);
    // SAFETY: plain C struct; all zeroes is a valid starting point.
    let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { mem::zeroed() };
    logfile.LoggerName = name.as_mut_ptr();
    logfile.Anonymous1.ProcessTraceMode =
        PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
    logfile.Anonymous2.EventRecordCallback = Some(on_event);

    // SAFETY: `logfile` and `name` live until ProcessTrace returns.
    unsafe {
        let trace = OpenTraceW(&mut logfile);
        if trace.Value == u64::MAX {
            return;
        }
        ProcessTrace(&trace, 1, ptr::null(), ptr::null());
        CloseTrace(trace);
    }
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    // SAFETY: ETW passes a valid record that lives for this call.
    let record = unsafe { &*record };
    let header = &record.EventHeader;
    let opcode = header.EventDescriptor.Opcode;
    let is_sample =
        same_guid(&header.ProviderId, &PERF_INFO_GUID) && opcode == SAMPLED_PROFILE_OPCODE;
    let is_stack = same_guid(&header.ProviderId, &STACK_WALK_GUID) && opcode == STACK_WALK_OPCODE;
    if !is_sample && !is_stack {
        return;
    }
    if record.UserData.is_null() {
        return;
    }

    // SAFETY: ETW guarantees UserData points to UserDataLength bytes.
    let data = unsafe {
        std::slice::from_raw_parts(record.UserData.cast::<u8>(), record.UserDataLength as usize)
    };
    let pointer_size = if header.Flags as u32 & EVENT_HEADER_FLAG_64_BIT_HEADER != 0 {
        8
    } else {
        4
    };

    if is_sample {
        if let Some(sample) = parse_sample(data, pointer_size) {
            lock_recorder().add_sample(sample);
        }
    } else if let Some(stack) = parse_stack_walk(data, pointer_size) {
        lock_recorder().add_stack(stack);
    }
}

/// A panic while holding the lock must not stop sampling for good.
fn lock_recorder() -> std::sync::MutexGuard<'static, Recorder> {
    RECORDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn same_guid(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
