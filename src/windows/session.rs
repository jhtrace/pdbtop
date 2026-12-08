//! Starting, reading and stopping ETW sessions.
//!
//! Sessions are real-time only: events go straight to a callback and are
//! counted in memory. Nothing is written to disk.

use std::mem;
use std::ptr;
use std::thread;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, FALSE, TRUE};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Diagnostics::Etw::{
    CLASSIC_EVENT_ID, CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW,
    EVENT_HEADER_FLAG_64_BIT_HEADER, EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW,
    EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, OpenTraceW,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_RAW_TIMESTAMP,
    PROCESS_TRACE_MODE_REAL_TIME, ProcessTrace, StartTraceW, TRACE_PROFILE_INTERVAL,
    TraceSampledProfileIntervalInfo, TraceSetInformation, TraceStackTracingInfo,
    WNODE_FLAG_TRACED_GUID,
};
use windows_sys::core::GUID;

/// Every session pdbtop may start. All of them are stopped when the
/// console closes, whether they are running or not.
pub const SESSION_NAMES: &[&str] = &["pdbtop", "pdbtop-heap", "pdbtop-waits", "pdbtop-virtual"];

/// Provider of the `Stack` event (opcode 32) that carries call stacks for
/// events picked with `TraceStackTracingInfo`.
pub const STACK_WALK_GUID: GUID = GUID::from_u128(0xdef2fe46_7bd6_4b80_bd94_f57fe20d0ce3);
pub const STACK_WALK_OPCODE: u8 = 32;

/// Called on the reader thread for every event.
pub type Callback = unsafe extern "system" fn(*mut EVENT_RECORD);

/// `EVENT_TRACE_PROPERTIES` must be followed in memory by the session name.
#[repr(C)]
pub struct SessionProperties {
    pub properties: EVENT_TRACE_PROPERTIES,
    name: [u16; 64],
}

impl SessionProperties {
    pub fn new() -> Box<Self> {
        // SAFETY: both fields are plain C data for which all zeroes is valid.
        let mut session: Box<Self> = Box::new(unsafe { mem::zeroed() });
        let properties = &mut session.properties;
        properties.Wnode.BufferSize = mem::size_of::<Self>() as u32;
        properties.Wnode.ClientContext = 1; // QueryPerformanceCounter timestamps
        properties.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        properties.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        properties.FlushTimer = 1;
        properties.LoggerNameOffset = mem::offset_of!(Self, name) as u32;
        session
    }
}

/// A running session. Dropping it stops the session.
pub struct Session {
    pub handle: CONTROLTRACE_HANDLE,
    name: &'static str,
}

impl Session {
    /// Starts a session named `name` with the given properties, after
    /// stopping any session of that name left behind by a crash.
    pub fn start(name: &'static str, mut session: Box<SessionProperties>) -> Result<Self, String> {
        stop_session(name);

        let wide_name = wide(name);
        let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
        // SAFETY: `session` is a valid, correctly sized properties block.
        let status =
            unsafe { StartTraceW(&mut handle, wide_name.as_ptr(), &mut session.properties) };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "could not start the ETW session '{name}' (error {status})"
            ));
        }

        // If the console is closed or Ctrl+C kills us, stop the sessions
        // first. A real-time session nobody reads would keep running.
        // Windows keeps every handler added, so it is added only once.
        static HANDLER: std::sync::Once = std::sync::Once::new();
        // SAFETY: `on_console_close` has the signature Windows expects.
        HANDLER.call_once(|| unsafe {
            SetConsoleCtrlHandler(Some(on_console_close), TRUE);
        });

        Ok(Session { handle, name })
    }

    /// Asks for a call stack on each of the given classic events. The
    /// stacks arrive as separate StackWalk events right after them.
    pub fn enable_stacks(&self, events: &[CLASSIC_EVENT_ID]) -> Result<(), String> {
        // SAFETY: the pointer and length describe `events`.
        let status = unsafe {
            TraceSetInformation(
                self.handle,
                TraceStackTracingInfo,
                events.as_ptr().cast(),
                mem::size_of_val(events) as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("could not turn on call stacks (error {status})"));
        }
        Ok(())
    }

    /// Reads events on a new thread until the session stops.
    pub fn spawn_reader(&self, callback: Callback) -> Result<(), String> {
        let name = self.name;
        thread::Builder::new()
            .name(name.to_string())
            .spawn(move || read_events(name, callback))
            .map(|_| ())
            .map_err(|e| format!("could not start the reader thread: {e}"))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        stop_session(self.name);
    }
}

/// Stops a session by name. Safe to call when it is not running.
fn stop_session(name: &str) {
    let mut session = SessionProperties::new();
    let name = wide(name);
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

/// Sets how often every CPU is sampled, in 100 ns units. This is a
/// setting of the whole machine, not of one session.
pub fn set_profile_interval(session: CONTROLTRACE_HANDLE, interval: u32) -> Result<(), String> {
    let interval = TRACE_PROFILE_INTERVAL {
        Source: 0,
        Interval: interval,
    };
    // SAFETY: the pointer and length describe `interval`.
    let status = unsafe {
        TraceSetInformation(
            session,
            TraceSampledProfileIntervalInfo,
            (&raw const interval).cast(),
            mem::size_of_val(&interval) as u32,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("could not change the sample rate (error {status})"));
    }
    Ok(())
}

unsafe extern "system" fn on_console_close(_event: u32) -> i32 {
    // The sample rate is put back first, while the session still runs.
    super::cpu::undo_rate();
    for name in SESSION_NAMES {
        stop_session(name);
    }
    super::heap_flags::undo_all();
    FALSE // let Windows continue with the default handling (exit)
}

fn read_events(name: &str, callback: Callback) {
    let mut wide_name = wide(name);
    // SAFETY: plain C struct; all zeroes is a valid starting point.
    let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { mem::zeroed() };
    logfile.LoggerName = wide_name.as_mut_ptr();
    // Raw timestamps keep the header time in the same unit as the time
    // inside StackWalk events, which is how a stack finds its event.
    logfile.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME
        | PROCESS_TRACE_MODE_EVENT_RECORD
        | PROCESS_TRACE_MODE_RAW_TIMESTAMP;
    logfile.Anonymous2.EventRecordCallback = Some(callback);

    // SAFETY: `logfile` and `wide_name` live until ProcessTrace returns.
    unsafe {
        let trace = OpenTraceW(&mut logfile);
        if trace.Value == u64::MAX {
            return;
        }
        ProcessTrace(&trace, 1, ptr::null(), ptr::null());
        CloseTrace(trace);
    }
}

/// The parts of an event record the decoders need.
pub struct RawEvent<'a> {
    pub provider: GUID,
    pub opcode: u8,
    pub process_id: u32,
    pub thread_id: u32,
    pub timestamp: u64,
    pub data: &'a [u8],
    pub pointer_size: usize,
}

/// # Safety
/// `record` must be the pointer ETW passed to the callback.
pub unsafe fn raw_event<'a>(record: *const EVENT_RECORD) -> Option<RawEvent<'a>> {
    // SAFETY: ETW passes a valid record that lives for the callback.
    let record = unsafe { &*record };
    if record.UserData.is_null() {
        return None;
    }
    let header = &record.EventHeader;
    // SAFETY: ETW guarantees UserData points to UserDataLength bytes.
    let data = unsafe {
        std::slice::from_raw_parts(record.UserData.cast::<u8>(), record.UserDataLength as usize)
    };
    let pointer_size = if header.Flags as u32 & EVENT_HEADER_FLAG_64_BIT_HEADER != 0 {
        8
    } else {
        4
    };
    Some(RawEvent {
        provider: header.ProviderId,
        opcode: header.EventDescriptor.Opcode,
        process_id: header.ProcessId,
        thread_id: header.ThreadId,
        timestamp: header.TimeStamp as u64,
        data,
        pointer_size,
    })
}

pub fn same_guid(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
