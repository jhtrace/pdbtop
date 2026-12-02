//! Decoding perf_event sample records.
//!
//! The layout follows the `sample_type` bits we ask for in `perf.rs`:
//! IP, TID, TIME, CALLCHAIN, REGS_USER (bp, sp, ip) and STACK_USER.

/// Markers inside a callchain that say which part follows.
const CONTEXT_KERNEL: u64 = -128i64 as u64;
const CONTEXT_USER: u64 = -512i64 as u64;
/// Anything above this is a context marker, not an address.
const CONTEXT_MAX: u64 = -4095i64 as u64;

/// `abi` value for a 64-bit user context.
const ABI_64: u64 = 2;

#[derive(Debug, Default, PartialEq)]
pub struct Sample<'a> {
    pub pid: u32,
    pub tid: u32,
    pub time: u64,
    /// Kernel frames from the callchain, innermost first.
    pub kernel_frames: Vec<u64>,
    /// User frames the kernel found by following frame pointers. Often
    /// wrong for code built without them; used when DWARF unwinding fails.
    pub user_frames: Vec<u64>,
    /// Registers at the moment of the sample, when it was in 64-bit user
    /// code (directly or below the kernel frames).
    pub regs: Option<UserRegs>,
    /// A copy of the top of the user stack, starting at `regs.sp`.
    pub stack: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UserRegs {
    pub bp: u64,
    pub sp: u64,
    pub ip: u64,
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let bytes = self.data.get(self.at..self.at.checked_add(len)?)?;
        self.at += len;
        Some(bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_ne_bytes(self.bytes(8)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_ne_bytes(self.bytes(4)?.try_into().ok()?))
    }
}

/// Decodes the body of a PERF_RECORD_SAMPLE (after the 8-byte header).
pub fn parse_sample(body: &[u8]) -> Option<Sample<'_>> {
    let mut reader = Reader { data: body, at: 0 };
    let _ip = reader.u64()?;
    let pid = reader.u32()?;
    let tid = reader.u32()?;
    let time = reader.u64()?;

    let count = reader.u64()? as usize;
    let chain = reader.bytes(count.checked_mul(8)?)?;
    let mut kernel_frames = Vec::new();
    let mut user_frames = Vec::new();
    let mut in_user = false;
    for entry in chain.chunks_exact(8) {
        let address = u64::from_ne_bytes(entry.try_into().ok()?);
        match address {
            CONTEXT_KERNEL => in_user = false,
            CONTEXT_USER => in_user = true,
            _ if address >= CONTEXT_MAX => {}
            _ if in_user => user_frames.push(address),
            _ => kernel_frames.push(address),
        }
    }

    let abi = reader.u64()?;
    let regs = if abi == 0 {
        None
    } else {
        // In register number order: bp (6), sp (7), ip (8).
        let bp = reader.u64()?;
        let sp = reader.u64()?;
        let ip = reader.u64()?;
        (abi == ABI_64).then_some(UserRegs { bp, sp, ip })
    };

    let size = reader.u64()? as usize;
    let mut stack: &[u8] = &[];
    if size > 0 {
        let copied = reader.bytes(size)?;
        let used = (reader.u64()? as usize).min(size);
        stack = &copied[..used];
    }

    Some(Sample {
        pid,
        tid,
        time,
        kernel_frames,
        user_frames,
        regs,
        stack,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(out: &mut Vec<u8>, values: &[u64]) {
        for value in values {
            out.extend_from_slice(&value.to_ne_bytes());
        }
    }

    #[test]
    fn decodes_a_user_sample_with_stack() {
        let mut body = Vec::new();
        push(&mut body, &[0x401000]);
        body.extend_from_slice(&42u32.to_ne_bytes());
        body.extend_from_slice(&43u32.to_ne_bytes());
        push(&mut body, &[1000]);
        push(
            &mut body,
            &[
                4,
                CONTEXT_KERNEL,
                0xffff_ffff_8100_0000,
                CONTEXT_USER,
                0x401000,
            ],
        );
        push(&mut body, &[ABI_64, 0x7ff0, 0x7fe0, 0x401000]);
        push(&mut body, &[16]);
        body.extend_from_slice(&[7u8; 16]);
        push(&mut body, &[8]);

        let sample = parse_sample(&body).unwrap();
        assert_eq!(sample.pid, 42);
        assert_eq!(sample.tid, 43);
        assert_eq!(sample.kernel_frames, vec![0xffff_ffff_8100_0000]);
        assert_eq!(sample.user_frames, vec![0x401000]);
        assert_eq!(
            sample.regs,
            Some(UserRegs {
                bp: 0x7ff0,
                sp: 0x7fe0,
                ip: 0x401000
            })
        );
        assert_eq!(sample.stack, &[7u8; 8]);
    }

    #[test]
    fn idle_sample_without_user_context() {
        let mut body = Vec::new();
        push(&mut body, &[0xffff_ffff_8100_0000]);
        body.extend_from_slice(&0u32.to_ne_bytes());
        body.extend_from_slice(&0u32.to_ne_bytes());
        push(&mut body, &[5, 2, CONTEXT_KERNEL, 0xffff_ffff_8100_0000]);
        push(&mut body, &[0, 0]);

        let sample = parse_sample(&body).unwrap();
        assert_eq!(sample.pid, 0);
        assert_eq!(sample.regs, None);
        assert!(sample.stack.is_empty());
    }

    #[test]
    fn rejects_truncated_records() {
        let mut body = Vec::new();
        push(&mut body, &[0x401000, 0, 0, 1000]);
        assert_eq!(parse_sample(&body), None);
    }
}
