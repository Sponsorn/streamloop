//! The current user's registry, as the raw calls the install crate needs. Every key is relative to HKCU.

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_BINARY, REG_DWORD, REG_SZ, RRF_NOEXPAND,
    RRF_RT_REG_BINARY, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};

pub const STRING: u32 = REG_SZ;
pub const BINARY: u32 = REG_BINARY;
pub const DWORD: u32 = REG_DWORD;

fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text).encode_wide().chain(std::iter::once(0)).collect()
}

fn check(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

/// The raw bytes of the value `name` under `HKCU\key`, `None` when the key or the value is missing.
pub fn get(key: &str, name: &str, kind: u32) -> io::Result<Option<Vec<u8>>> {
    let (key, name) = (wide(key), wide(name));
    let flags = match kind {
        STRING => RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
        DWORD => RRF_RT_REG_DWORD,
        _ => RRF_RT_REG_BINARY,
    };
    let mut buf: Vec<u8> = vec![0; 512];
    loop {
        let mut size = buf.len() as u32;
        // SAFETY: both names are NUL-terminated and outlive the call; `buf` holds `size` bytes.
        let code = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), flags, std::ptr::null_mut(), buf.as_mut_ptr().cast::<c_void>(), &mut size)
        };
        match code {
            ERROR_SUCCESS => {
                buf.truncate(size as usize);
                return Ok(Some(buf));
            }
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
            ERROR_MORE_DATA => buf.resize((size as usize).max(buf.len() * 2), 0),
            other => return Err(io::Error::from_raw_os_error(other as i32)),
        }
    }
}

/// A string value, without its terminating NUL.
pub fn get_string(key: &str, name: &str) -> io::Result<Option<String>> {
    Ok(get(key, name, STRING)?.map(|bytes| {
        let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units).trim_end_matches('\0').to_string()
    }))
}

pub fn get_dword(key: &str, name: &str) -> io::Result<Option<u32>> {
    Ok(get(key, name, DWORD)?.and_then(|b| <[u8; 4]>::try_from(b.as_slice()).ok()).map(u32::from_le_bytes))
}

/// Writes the value `name` under `HKCU\key`, creating the key when it is missing.
pub fn set(key: &str, name: &str, kind: u32, bytes: &[u8]) -> io::Result<()> {
    let (key, name) = (wide(key), wide(name));
    // SAFETY: both names are NUL-terminated and `bytes` is `len` readable bytes.
    let code = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), kind, bytes.as_ptr().cast::<c_void>(), bytes.len() as u32) };
    check(code)
}

pub fn set_string(key: &str, name: &str, text: &str) -> io::Result<()> {
    let bytes: Vec<u8> = text.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect();
    set(key, name, STRING, &bytes)
}

pub fn set_dword(key: &str, name: &str, value: u32) -> io::Result<()> {
    set(key, name, DWORD, &value.to_le_bytes())
}

/// Deletes the value `name` under `HKCU\key`; a missing key or value is already deleted.
pub fn delete(key: &str, name: &str) -> io::Result<()> {
    let (key, name) = (wide(key), wide(name));
    // SAFETY: both names are NUL-terminated and outlive the call.
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) } {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
        code => check(code),
    }
}

/// Deletes `HKCU\key` with everything under it; a missing key is already deleted.
pub fn delete_tree(key: &str) -> io::Result<()> {
    let key = wide(key);
    // SAFETY: the name is NUL-terminated and outlives the call.
    match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) } {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
        code => check(code),
    }
}
