//! How much stack an x64 function reserves, from its unwind data.
//!
//! Every x64 function that touches the stack has an UNWIND_INFO record in
//! the binary describing its prolog: which registers it pushes and how
//! much it subtracts from RSP. That is exactly what one call costs on the
//! stack, and it is there even without a PDB.

const UNW_FLAG_CHAININFO: u8 = 0x4;
/// Chained records point to each other; real code chains once or twice.
const MAX_CHAIN: usize = 8;

/// Bytes of stack one call of the function uses, return address included.
/// `read(rva, len)` returns `len` bytes of the loaded image at `rva`.
pub fn frame_bytes(
    unwind_rva: u32,
    read: &mut dyn FnMut(u32, usize) -> Option<Vec<u8>>,
) -> Option<u64> {
    let mut total = 8; // the return address pushed by `call`
    let mut rva = unwind_rva;
    for _ in 0..MAX_CHAIN {
        let header = read(rva, 4)?;
        let version = header[0] & 0x7;
        let flags = header[0] >> 3;
        let count = header[2] as usize;
        if version != 1 && version != 2 {
            return None;
        }
        let codes = read(rva.checked_add(4)?, count * 2)?;
        total += prolog_bytes(&codes)?;
        if flags & UNW_FLAG_CHAININFO == 0 {
            return Some(total);
        }
        // A RUNTIME_FUNCTION follows the codes, which are padded to an
        // even count; its third field is the next UNWIND_INFO.
        let padded = (count + 1) & !1;
        let chained = read(rva.checked_add(4 + padded as u32 * 2)?, 12)?;
        rva = u32::from_le_bytes(chained[8..12].try_into().ok()?);
    }
    None
}

/// Stack bytes allocated by a list of unwind codes (two bytes each).
fn prolog_bytes(codes: &[u8]) -> Option<u64> {
    let slot = |index: usize| -> Option<u64> {
        let bytes = codes.get(index * 2..index * 2 + 2)?;
        Some(u16::from_le_bytes([bytes[0], bytes[1]]) as u64)
    };
    let count = codes.len() / 2;
    let mut total = 0;
    let mut index = 0;
    while index < count {
        let operation = codes[index * 2 + 1] & 0xf;
        let info = (codes[index * 2 + 1] >> 4) as u64;
        index += match operation {
            // UWOP_PUSH_NONVOL
            0 => {
                total += 8;
                1
            }
            // UWOP_ALLOC_LARGE
            1 if info == 0 => {
                total += slot(index + 1)? * 8;
                2
            }
            1 => {
                total += slot(index + 1)? | (slot(index + 2)? << 16);
                3
            }
            // UWOP_ALLOC_SMALL
            2 => {
                total += info * 8 + 8;
                1
            }
            // UWOP_SET_FPREG, UWOP_EPILOG (version 2)
            3 | 6 => 1,
            // UWOP_SAVE_NONVOL, UWOP_SAVE_XMM128: stored inside the
            // space already allocated.
            4 | 8 => 2,
            // UWOP_SAVE_NONVOL_FAR, UWOP_SAVE_XMM128_FAR
            5 | 9 => 3,
            // UWOP_PUSH_MACHFRAME
            10 => {
                total += if info == 1 { 48 } else { 40 };
                1
            }
            _ => return None,
        };
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An image with UNWIND_INFO records at the given offsets.
    fn image(records: &[(u32, Vec<u8>)]) -> impl FnMut(u32, usize) -> Option<Vec<u8>> + use<> {
        let mut bytes = vec![0u8; 256];
        for (offset, record) in records {
            bytes[*offset as usize..*offset as usize + record.len()].copy_from_slice(record);
        }
        move |rva, len| {
            bytes
                .get(rva as usize..rva as usize + len)
                .map(<[u8]>::to_vec)
        }
    }

    #[test]
    fn push_and_large_allocation() {
        // push rbp; sub rsp, 0x1028 (UWOP_ALLOC_LARGE with a 16-bit slot)
        let record = vec![
            0x01, 0x0c, 0x03, 0x00, // version 1, no flags, 3 codes
            0x0c, 0x01, // ALLOC_LARGE, info 0
            0x05, 0x02, // 0x205 * 8 = 0x1028
            0x01, 0x00, // PUSH_NONVOL
        ];
        let mut read = image(&[(0x10, record)]);
        assert_eq!(frame_bytes(0x10, &mut read), Some(8 + 0x1028 + 8));
    }

    #[test]
    fn small_allocation_and_saved_register() {
        // sub rsp, 0x28; mov [rsp+0x30], rbx
        let record = vec![
            0x01, 0x04, 0x03, 0x00, // version 1, 3 codes
            0x04, 0x34, // SAVE_NONVOL rbx
            0x06, 0x00, // offset slot
            0x04, 0x42, // ALLOC_SMALL, info 4: 4 * 8 + 8 = 0x28
        ];
        let mut read = image(&[(0x20, record)]);
        assert_eq!(frame_bytes(0x20, &mut read), Some(8 + 0x28));
    }

    #[test]
    fn follows_chained_records() {
        let chained = vec![
            0x21, 0x00, 0x01, 0x00, // version 1, CHAININFO, 1 code
            0x00, 0x52, // ALLOC_SMALL, info 5: 48
            0x00, 0x00, // padding to an even count
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // begin, end
            0x80, 0x00, 0x00, 0x00, // next UNWIND_INFO at 0x80
        ];
        let first = vec![
            0x01, 0x00, 0x01, 0x00, // version 1, 1 code
            0x00, 0x00, // PUSH_NONVOL
        ];
        let mut read = image(&[(0x40, chained), (0x80, first)]);
        assert_eq!(frame_bytes(0x40, &mut read), Some(8 + 48 + 8));
    }

    #[test]
    fn rejects_unknown_data() {
        let mut read = image(&[(0x10, vec![0x07, 0, 0, 0])]);
        assert_eq!(frame_bytes(0x10, &mut read), None);
        assert_eq!(frame_bytes(0x1000, &mut read), None);
    }
}
