//! Decoding of the two kernel events pdbtop listens to.
//!
//! Both are classic (MOF) kernel events. Their payload layout is fixed and
//! documented, so we read the bytes directly instead of going through TDH.
//! Every read is bounds checked: a short or odd payload is skipped, never
//! trusted.

/// A `PerfInfo/SampledProfile` event: one CPU was interrupted by the
/// sampling timer while running `thread_id`. Thread 0 is the idle thread.
#[derive(Debug, PartialEq)]
pub struct Sample {
    pub thread_id: u32,
}

/// A `StackWalk/Stack` event: the call stack captured for a sample.
/// `frames[0]` is the innermost frame (where the CPU was).
#[derive(Debug, PartialEq)]
pub struct StackWalk {
    pub timestamp: u64,
    pub process_id: u32,
    pub thread_id: u32,
    pub frames: Vec<u64>,
}

/// Layout: InstructionPointer (pointer), ThreadId (u32), Count (u16), Reserved (u16).
pub fn parse_sample(data: &[u8], pointer_size: usize) -> Option<Sample> {
    let thread_id = read_u32(data, pointer_size)?;
    Some(Sample { thread_id })
}

/// Layout: EventTimeStamp (u64), StackProcess (u32), StackThread (u32),
/// then one pointer per frame until the end of the payload.
pub fn parse_stack_walk(data: &[u8], pointer_size: usize) -> Option<StackWalk> {
    let timestamp = read_u64(data, 0)?;
    let process_id = read_u32(data, 8)?;
    let thread_id = read_u32(data, 12)?;

    let frame_bytes = data.get(16..)?;
    let frames = frame_bytes
        .chunks_exact(pointer_size)
        .map(|chunk| read_pointer(chunk, pointer_size))
        .collect();

    Some(StackWalk {
        timestamp,
        process_id,
        thread_id,
        frames,
    })
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_u64(data: &[u8], offset: usize) -> Option<u64> {
    let bytes = data.get(offset..offset + 8)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn read_pointer(chunk: &[u8], pointer_size: usize) -> u64 {
    if pointer_size == 8 {
        u64::from_le_bytes(chunk.try_into().unwrap())
    } else {
        u32::from_le_bytes(chunk.try_into().unwrap()) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_sample_thread_after_the_instruction_pointer() {
        let mut data = Vec::new();
        data.extend_from_slice(&0x7ff6_1234_5678u64.to_le_bytes());
        data.extend_from_slice(&4321u32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());

        assert_eq!(parse_sample(&data, 8), Some(Sample { thread_id: 4321 }));
    }

    #[test]
    fn short_sample_is_rejected() {
        assert_eq!(parse_sample(&[0; 10], 8), None);
    }

    #[test]
    fn reads_stack_frames() {
        let mut data = Vec::new();
        data.extend_from_slice(&99u64.to_le_bytes());
        data.extend_from_slice(&10u32.to_le_bytes());
        data.extend_from_slice(&20u32.to_le_bytes());
        data.extend_from_slice(&0x1000u64.to_le_bytes());
        data.extend_from_slice(&0x2000u64.to_le_bytes());

        let stack = parse_stack_walk(&data, 8).unwrap();
        assert_eq!(stack.timestamp, 99);
        assert_eq!(stack.process_id, 10);
        assert_eq!(stack.thread_id, 20);
        assert_eq!(stack.frames, vec![0x1000, 0x2000]);
    }

    #[test]
    fn trailing_partial_frame_is_ignored() {
        let mut data = vec![0; 16];
        data.extend_from_slice(&0x1000u64.to_le_bytes());
        data.extend_from_slice(&[1, 2, 3]);

        let stack = parse_stack_walk(&data, 8).unwrap();
        assert_eq!(stack.frames, vec![0x1000]);
    }

    #[test]
    fn reads_32_bit_frames() {
        let mut data = vec![0; 16];
        data.extend_from_slice(&0x1000u32.to_le_bytes());
        data.extend_from_slice(&0x2000u32.to_le_bytes());

        let stack = parse_stack_walk(&data, 4).unwrap();
        assert_eq!(stack.frames, vec![0x1000, 0x2000]);
    }
}
