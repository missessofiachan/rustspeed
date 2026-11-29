//! Safe PE32 & PE64 Import Address Table (IAT) patching for Wine/Proton executables & DLLs.
//!
//! IAT hooking avoids fragile instruction-boundary relocation on Wine's PE thunks
//! while intercepting all standard imports (`QueryPerformanceCounter`, `GetTickCount64`,
//! `GetTickCount`, `timeGetTime`) across both 64-bit (`x86_64`) and 32-bit (`i686`) games.

#![cfg(target_os = "windows")]

use std::ffi::{c_void, CStr};
use std::ptr;

#[cfg(target_pointer_width = "32")]
use windows_sys::Win32::System::Diagnostics::Debug::IMAGE_NT_HEADERS32 as ImageNtHeaders;
#[cfg(target_pointer_width = "64")]
use windows_sys::Win32::System::Diagnostics::Debug::IMAGE_NT_HEADERS64 as ImageNtHeaders;
use windows_sys::Win32::System::Diagnostics::Debug::IMAGE_DIRECTORY_ENTRY_IMPORT;
use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READWRITE};
#[cfg(target_pointer_width = "32")]
use windows_sys::Win32::System::SystemServices::IMAGE_ORDINAL_FLAG32 as IMAGE_ORDINAL_FLAG;
#[cfg(target_pointer_width = "64")]
use windows_sys::Win32::System::SystemServices::IMAGE_ORDINAL_FLAG64 as IMAGE_ORDINAL_FLAG;
use windows_sys::Win32::System::SystemServices::{
    IMAGE_DOS_HEADER, IMAGE_DOS_SIGNATURE, IMAGE_IMPORT_BY_NAME, IMAGE_IMPORT_DESCRIPTOR,
    IMAGE_NT_SIGNATURE,
};

#[cfg(target_pointer_width = "64")]
const EXPECTED_OPT_MAGIC: u16 = 0x20b; // IMAGE_NT_OPTIONAL_HDR64_MAGIC
#[cfg(target_pointer_width = "32")]
const EXPECTED_OPT_MAGIC: u16 = 0x10b; // IMAGE_NT_OPTIONAL_HDR32_MAGIC

/// Patch a named import in the given PE module's Import Address Table.
/// Returns the original function pointer if found and patched.
pub unsafe fn hook_iat_entry(
    module_base: *mut u8,
    target_func_name: &str,
    replacement: *const c_void,
) -> Option<*const c_void> {
    if module_base.is_null() {
        return None;
    }

    let dos = &*(module_base as *const IMAGE_DOS_HEADER);
    if dos.e_magic != IMAGE_DOS_SIGNATURE || dos.e_lfanew <= 0 || (dos.e_lfanew as usize) > 0x1000 {
        return None;
    }

    let nt = &*(module_base.offset(dos.e_lfanew as isize) as *const ImageNtHeaders);
    if nt.Signature != IMAGE_NT_SIGNATURE || nt.OptionalHeader.Magic != EXPECTED_OPT_MAGIC {
        return None;
    }

    let size_of_image = nt.OptionalHeader.SizeOfImage as usize;
    let import_dir = nt.OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT as usize];
    if import_dir.VirtualAddress == 0
        || import_dir.Size == 0
        || (import_dir.VirtualAddress as usize) >= size_of_image
    {
        return None;
    }

    let mut desc =
        module_base.add(import_dir.VirtualAddress as usize) as *const IMAGE_IMPORT_DESCRIPTOR;

    while (*desc).Name != 0 && ((*desc).Name as usize) < size_of_image {
        let orig_thunk_rva = (*desc).Anonymous.OriginalFirstThunk as usize;
        let first_thunk_rva = (*desc).FirstThunk as usize;

        if orig_thunk_rva != 0
            && first_thunk_rva != 0
            && orig_thunk_rva < size_of_image
            && first_thunk_rva < size_of_image
        {
            let mut orig_thunk = module_base.add(orig_thunk_rva) as *const usize;
            let mut iat_entry = module_base.add(first_thunk_rva) as *mut *const c_void;

            while *orig_thunk != 0 {
                if (*orig_thunk & (IMAGE_ORDINAL_FLAG as usize)) == 0
                    && (*orig_thunk + 2) < size_of_image
                {
                    let import_by_name =
                        module_base.add(*orig_thunk) as *const IMAGE_IMPORT_BY_NAME;
                    let name_ptr = ptr::addr_of!((*import_by_name).Name) as *const i8;
                    if let Ok(name) = CStr::from_ptr(name_ptr).to_str() {
                        if name.eq_ignore_ascii_case(target_func_name) {
                            let old_fn = *iat_entry;
                            if old_fn == replacement {
                                return Some(old_fn);
                            }
                            let mut old_prot: u32 = 0;
                            if VirtualProtect(
                                iat_entry as *const c_void,
                                std::mem::size_of::<*const c_void>(),
                                PAGE_READWRITE,
                                &mut old_prot,
                            ) != 0
                            {
                                ptr::write_volatile(iat_entry, replacement);
                                let mut _tmp: u32 = 0;
                                VirtualProtect(
                                    iat_entry as *const c_void,
                                    std::mem::size_of::<*const c_void>(),
                                    old_prot,
                                    &mut _tmp,
                                );
                                return Some(old_fn);
                            }
                        }
                    }
                }
                orig_thunk = orig_thunk.add(1);
                iat_entry = iat_entry.add(1);
            }
        }

        desc = desc.add(1);
    }

    None
}
