//! Decoding of the kernel events pdbtop listens to.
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

/// An event from the `Microsoft-Windows-Heap` provider.
#[derive(Debug, PartialEq)]
pub enum HeapEvent {
    Alloc {
        heap: u64,
        address: u64,
        size: u64,
    },
    Realloc {
        heap: u64,
        old_address: u64,
        new_address: u64,
        new_size: u64,
    },
    Free {
        heap: u64,
        address: u64,
    },
    /// The whole heap went away, and every block in it.
    Destroy {
        heap: u64,
    },
}

pub const HEAP_ALLOC_OPCODE: u8 = 33;
pub const HEAP_REALLOC_OPCODE: u8 = 34;
pub const HEAP_DESTROY_OPCODE: u8 = 35;
pub const HEAP_FREE_OPCODE: u8 = 36;

/// Layouts, all pointer sized fields:
/// - Alloc:   HeapHandle, AllocSize, AllocAddress
/// - Realloc: HeapHandle, NewAllocAddress, OldAllocAddress, NewAllocSize, OldAllocSize
/// - Destroy: HeapHandle
/// - Free:    HeapHandle, FreeAddress
pub fn parse_heap_event(opcode: u8, data: &[u8], pointer_size: usize) -> Option<HeapEvent> {
    let field = |index: usize| {
        let start = index * pointer_size;
        data.get(start..start + pointer_size)
            .map(|chunk| read_pointer(chunk, pointer_size))
    };
    match opcode {
        HEAP_ALLOC_OPCODE => Some(HeapEvent::Alloc {
            heap: field(0)?,
            size: field(1)?,
            address: field(2)?,
        }),
        HEAP_REALLOC_OPCODE => Some(HeapEvent::Realloc {
            heap: field(0)?,
            new_address: field(1)?,
            old_address: field(2)?,
            new_size: field(3)?,
        }),
        HEAP_DESTROY_OPCODE => Some(HeapEvent::Destroy { heap: field(0)? }),
        HEAP_FREE_OPCODE => Some(HeapEvent::Free {
            heap: field(0)?,
            address: field(1)?,
        }),
        _ => None,
    }
}

/// The stack ETW attaches to an event when asked for one
/// (`EVENT_EXTENDED_ITEM_STACK_TRACE64`): a u64 match id, then one u64 per
/// frame, innermost first.
pub fn parse_stack_trace64(data: &[u8]) -> Vec<u64> {
    let (frames, _) = data.get(8..).unwrap_or_default().as_chunks::<8>();
    frames
        .iter()
        .map(|frame| u64::from_le_bytes(*frame))
        .collect()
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
    fn reads_heap_events() {
        let pointers =
            |values: &[u64]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };

        let alloc = pointers(&[0x100, 64, 0x2000]);
        assert_eq!(
            parse_heap_event(HEAP_ALLOC_OPCODE, &alloc, 8),
            Some(HeapEvent::Alloc {
                heap: 0x100,
                address: 0x2000,
                size: 64
            })
        );

        let realloc = pointers(&[0x100, 0x3000, 0x2000, 128, 64]);
        assert_eq!(
            parse_heap_event(HEAP_REALLOC_OPCODE, &realloc, 8),
            Some(HeapEvent::Realloc {
                heap: 0x100,
                old_address: 0x2000,
                new_address: 0x3000,
                new_size: 128
            })
        );

        let free = pointers(&[0x100, 0x3000]);
        assert_eq!(
            parse_heap_event(HEAP_FREE_OPCODE, &free, 8),
            Some(HeapEvent::Free {
                heap: 0x100,
                address: 0x3000
            })
        );

        assert_eq!(parse_heap_event(HEAP_ALLOC_OPCODE, &free, 8), None);
        assert_eq!(parse_heap_event(99, &alloc, 8), None);
    }

    #[test]
    fn reads_attached_stack() {
        let mut data = 7u64.to_le_bytes().to_vec();
        data.extend_from_slice(&0x1000u64.to_le_bytes());
        data.extend_from_slice(&0x2000u64.to_le_bytes());
        assert_eq!(parse_stack_trace64(&data), vec![0x1000, 0x2000]);
        assert!(parse_stack_trace64(&[1, 2]).is_empty());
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
