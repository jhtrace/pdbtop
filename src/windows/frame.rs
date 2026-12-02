//! A function's stack frame: its size from the x64 unwind data, and its
//! parameters and locals from the PDB.

use std::ffi::c_void;
use std::mem;
use std::ptr;

use windows_sys::Win32::Foundation::{BOOL, FALSE, GetLastError, HANDLE, LocalFree, TRUE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    IMAGEHLP_STACK_FRAME, IMAGEHLP_SYMBOL_TYPE_INFO, ReadProcessMemory, SYMBOL_INFOW,
    SYMFLAG_LOCAL, SYMFLAG_PARAMETER, SYMFLAG_REGISTER, SymEnumSymbolsW, SymFunctionTableAccess64,
    SymGetModuleBase64, SymGetTypeInfo, SymSetContext, TI_GET_BASETYPE, TI_GET_COUNT,
    TI_GET_IS_REFERENCE, TI_GET_LENGTH, TI_GET_SYMNAME, TI_GET_SYMTAG, TI_GET_TYPEID,
};
use windows_sys::Win32::System::Threading::IsWow64Process;

use crate::profile::{StackFrame, Variable};
use crate::text::printable;
use crate::unwind;

const MAX_VARIABLES: usize = 200;
const MAX_TYPE_DEPTH: usize = 8;
const MAX_TYPE_NAME: usize = 120;
/// Unwind records are small; this only bounds a bad read.
const MAX_UNWIND_READ: usize = 1024;

// Values of the DIA SymTagEnum that DbgHelp reports for types.
const TAG_UDT: u32 = 11;
const TAG_ENUM: u32 = 12;
const TAG_FUNCTION_TYPE: u32 = 13;
const TAG_POINTER: u32 = 14;
const TAG_ARRAY: u32 = 15;
const TAG_BASE_TYPE: u32 = 16;
const TAG_TYPEDEF: u32 = 17;

pub fn stack_frame(handle: HANDLE, address: u64) -> StackFrame {
    StackFrame {
        frame_bytes: frame_bytes(handle, address),
        variables: variables(handle, address),
    }
}

fn frame_bytes(handle: HANDLE, address: u64) -> Option<u64> {
    let mut wow64: BOOL = FALSE;
    // SAFETY: plain query on a handle we own.
    if unsafe { IsWow64Process(handle, &mut wow64) } == 0 || wow64 != 0 {
        return None; // 32-bit code has no unwind data
    }
    // SAFETY: DbgHelp returns a RUNTIME_FUNCTION (three u32) or null.
    let (base, entry) = unsafe {
        let base = SymGetModuleBase64(handle, address);
        let entry = SymFunctionTableAccess64(handle, address) as *const [u32; 3];
        if base == 0 || entry.is_null() {
            return None;
        }
        (base, ptr::read_unaligned(entry))
    };
    let [begin, end, unwind_rva] = entry;
    let offset = address.checked_sub(base)?;
    if offset < begin as u64 || offset >= end as u64 || unwind_rva & 1 != 0 {
        return None;
    }
    unwind::frame_bytes(unwind_rva, &mut |rva, len| {
        read_memory(handle, base.checked_add(rva as u64)?, len)
    })
}

fn read_memory(handle: HANDLE, address: u64, len: usize) -> Option<Vec<u8>> {
    if len > MAX_UNWIND_READ {
        return None;
    }
    let mut buffer = vec![0u8; len];
    let mut read = 0usize;
    // SAFETY: the buffer is `len` bytes long.
    let ok = unsafe {
        ReadProcessMemory(
            handle,
            address as *const c_void,
            buffer.as_mut_ptr().cast(),
            len,
            &mut read,
        )
    };
    (ok != 0 && read == len).then_some(buffer)
}

struct Found {
    name: String,
    flags: u32,
    module: u64,
    type_index: u32,
    size: u32,
}

fn variables(handle: HANDLE, address: u64) -> Vec<Variable> {
    // SAFETY: zeroed is valid for this plain C struct.
    let mut frame: IMAGEHLP_STACK_FRAME = unsafe { mem::zeroed() };
    frame.InstructionOffset = address;
    // SAFETY: plain DbgHelp call. FALSE with no error means the scope did
    // not change, which is fine; any other failure means no PDB scope, and
    // enumerating then would list the previous function's variables.
    unsafe {
        if SymSetContext(handle, &frame, ptr::null()) == 0 && GetLastError() != 0 {
            return Vec::new();
        }
    }

    let mut found: Vec<Found> = Vec::new();
    // SAFETY: the callback only runs during this call, while `found` lives.
    unsafe {
        SymEnumSymbolsW(
            handle,
            0,
            ptr::null(),
            Some(collect),
            ptr::addr_of_mut!(found).cast(),
        );
    }

    let mut variables: Vec<Variable> = found
        .into_iter()
        .map(|found| {
            // SYMBOL_INFO.Size is not the variable's size for locals, so
            // the type decides; Size is only a fallback.
            let size = type_u64(handle, found.module, found.type_index, TI_GET_LENGTH)
                .filter(|length| *length > 0)
                .unwrap_or(found.size as u64);
            Variable {
                name: printable(&found.name),
                type_name: printable(&cut(type_name(handle, found.module, found.type_index, 0))),
                size,
                parameter: found.flags & SYMFLAG_PARAMETER != 0,
                in_register: found.flags & SYMFLAG_REGISTER != 0,
            }
        })
        .collect();
    variables.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
    variables
}

unsafe extern "system" fn collect(
    info: *const SYMBOL_INFOW,
    _size: u32,
    context: *const c_void,
) -> BOOL {
    // SAFETY: `context` is the Vec passed to SymEnumSymbolsW; `info` is a
    // valid record for the duration of the callback, with NameLen chars.
    unsafe {
        let found = &mut *(context as *mut Vec<Found>);
        if found.len() >= MAX_VARIABLES {
            return FALSE;
        }
        let info = &*info;
        if info.Flags & (SYMFLAG_LOCAL | SYMFLAG_PARAMETER) == 0 {
            return TRUE;
        }
        let mut len = info.NameLen as usize;
        if info.MaxNameLen > 0 {
            len = len.min(info.MaxNameLen as usize);
        }
        let name = std::slice::from_raw_parts(info.Name.as_ptr(), len);
        // Some DbgHelp versions count the terminating NUL in NameLen.
        let name = name.split(|c| *c == 0).next().unwrap_or(name);
        found.push(Found {
            name: String::from_utf16_lossy(name),
            flags: info.Flags,
            module: info.ModBase,
            type_index: info.TypeIndex,
            size: info.Size,
        });
    }
    TRUE
}

fn type_name(handle: HANDLE, module: u64, type_id: u32, depth: usize) -> String {
    if depth > MAX_TYPE_DEPTH {
        return "?".to_string();
    }
    let inner = |handle| {
        type_u32(handle, module, type_id, TI_GET_TYPEID)
            .map(|inner| type_name(handle, module, inner, depth + 1))
            .unwrap_or_else(|| "?".to_string())
    };
    match type_u32(handle, module, type_id, TI_GET_SYMTAG) {
        Some(TAG_BASE_TYPE) => base_type_name(
            type_u32(handle, module, type_id, TI_GET_BASETYPE).unwrap_or(0),
            type_u64(handle, module, type_id, TI_GET_LENGTH).unwrap_or(0),
        )
        .to_string(),
        Some(TAG_POINTER) => {
            let reference = type_u32(handle, module, type_id, TI_GET_IS_REFERENCE) == Some(1);
            format!("{}{}", inner(handle), if reference { "&" } else { "*" })
        }
        Some(TAG_ARRAY) => {
            let count = type_u32(handle, module, type_id, TI_GET_COUNT).unwrap_or(0);
            format!("{}[{count}]", inner(handle))
        }
        Some(TAG_UDT | TAG_ENUM | TAG_TYPEDEF) => {
            symbol_name(handle, module, type_id).unwrap_or_else(|| "?".to_string())
        }
        Some(TAG_FUNCTION_TYPE) => "function".to_string(),
        _ => "?".to_string(),
    }
}

/// Names of the DIA BasicType values, by size where C++ has several.
fn base_type_name(base_type: u32, length: u64) -> &'static str {
    match (base_type, length) {
        (1, _) => "void",
        (2, _) => "char",
        (3, _) => "wchar_t",
        (6, 1) => "signed char",
        (6, 2) => "short",
        (6, 8) => "__int64",
        (6, _) => "int",
        (7, 1) => "unsigned char",
        (7, 2) => "unsigned short",
        (7, 8) => "unsigned __int64",
        (7, _) => "unsigned int",
        (8, 4) => "float",
        (8, _) => "double",
        (10, _) => "bool",
        (13, _) => "long",
        (14, _) => "unsigned long",
        (16, _) => "char16_t",
        (17, _) => "char32_t",
        (32, _) => "char8_t",
        _ => "?",
    }
}

fn type_u32(
    handle: HANDLE,
    module: u64,
    type_id: u32,
    what: IMAGEHLP_SYMBOL_TYPE_INFO,
) -> Option<u32> {
    let mut value = 0u32;
    // SAFETY: these queries write one u32.
    let ok = unsafe {
        SymGetTypeInfo(
            handle,
            module,
            type_id,
            what,
            ptr::addr_of_mut!(value).cast(),
        )
    };
    (ok != 0).then_some(value)
}

fn type_u64(
    handle: HANDLE,
    module: u64,
    type_id: u32,
    what: IMAGEHLP_SYMBOL_TYPE_INFO,
) -> Option<u64> {
    let mut value = 0u64;
    // SAFETY: TI_GET_LENGTH writes one u64.
    let ok = unsafe {
        SymGetTypeInfo(
            handle,
            module,
            type_id,
            what,
            ptr::addr_of_mut!(value).cast(),
        )
    };
    (ok != 0).then_some(value)
}

fn symbol_name(handle: HANDLE, module: u64, type_id: u32) -> Option<String> {
    let mut name: *mut u16 = ptr::null_mut();
    // SAFETY: DbgHelp allocates a NUL terminated string with LocalAlloc,
    // which we free.
    unsafe {
        if SymGetTypeInfo(
            handle,
            module,
            type_id,
            TI_GET_SYMNAME,
            ptr::addr_of_mut!(name).cast(),
        ) == 0
            || name.is_null()
        {
            return None;
        }
        let mut len = 0;
        while len < 4096 && *name.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
        LocalFree(name.cast());
        Some(text)
    }
}

/// Template types can be very long; the table only needs the start.
fn cut(text: String) -> String {
    if text.chars().count() <= MAX_TYPE_NAME {
        return text;
    }
    let mut short: String = text.chars().take(MAX_TYPE_NAME - 3).collect();
    short.push_str("...");
    short
}
