//! The few registry calls NurVoice needs on Windows: the Run value for
//! autostart (HKCU) and the display adapter's name and memory size (HKLM).

// `root` is HKEY_CURRENT_USER or HKEY_LOCAL_MACHINE, which only the registry
// API looks at; clippy takes the handle type for a pointer the functions read.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, KEY_READ, REG_SZ, RRF_RT_ANY, RRF_RT_REG_SZ, RegCloseKey, RegDeleteKeyValueW, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW, RegSetKeyValueW,
};

pub use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn check(rc: u32) -> io::Result<()> {
    if rc == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(rc as i32)) }
}

/// The raw bytes of a value, None when the key or value does not exist.
fn read_raw(root: HKEY, key: &str, value: &str, flags: u32) -> io::Result<Option<Vec<u8>>> {
    let (k, v) = (wide(key), wide(value));
    let mut len = 0u32;
    let rc = unsafe { RegGetValueW(root, k.as_ptr(), v.as_ptr(), flags, null_mut(), null_mut(), &mut len) };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(rc)?;
    let mut buf = vec![0u8; len as usize];
    let rc = unsafe { RegGetValueW(root, k.as_ptr(), v.as_ptr(), flags, null_mut(), buf.as_mut_ptr().cast(), &mut len) };
    check(rc)?;
    buf.truncate(len as usize);
    Ok(Some(buf))
}

/// A REG_SZ value without its terminating NUL.
pub fn read_string(root: HKEY, key: &str, value: &str) -> io::Result<Option<String>> {
    Ok(read_raw(root, key, value, RRF_RT_REG_SZ)?.map(|b| {
        let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units).trim_end_matches('\0').to_string()
    }))
}

/// A number stored as QWORD, DWORD or little-endian binary (drivers differ).
pub fn read_u64(root: HKEY, key: &str, value: &str) -> io::Result<Option<u64>> {
    Ok(read_raw(root, key, value, RRF_RT_ANY)?.and_then(|b| match b.len() {
        8 => Some(u64::from_le_bytes(b[..8].try_into().ok()?)),
        4 => Some(u64::from(u32::from_le_bytes(b[..4].try_into().ok()?))),
        _ => None,
    }))
}

pub fn set_string(root: HKEY, key: &str, value: &str, data: &str) -> io::Result<()> {
    let (k, v, d) = (wide(key), wide(value), wide(data));
    let rc = unsafe { RegSetKeyValueW(root, k.as_ptr(), v.as_ptr(), REG_SZ, d.as_ptr().cast(), (d.len() * 2) as u32) };
    check(rc)
}

/// Removes a value; a missing one is fine.
pub fn delete_value(root: HKEY, key: &str, value: &str) -> io::Result<()> {
    let (k, v) = (wide(key), wide(value));
    match unsafe { RegDeleteKeyValueW(root, k.as_ptr(), v.as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        rc => check(rc),
    }
}

/// Names of the direct subkeys; empty when the key is missing or unreadable.
pub fn subkeys(root: HKEY, key: &str) -> Vec<String> {
    let k = wide(key);
    let mut h: HKEY = null_mut();
    if unsafe { RegOpenKeyExW(root, k.as_ptr(), 0, KEY_READ, &mut h) } != ERROR_SUCCESS {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut name = [0u16; 256];
    for i in 0.. {
        let mut len = name.len() as u32;
        let rc = unsafe { RegEnumKeyExW(h, i, name.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut()) };
        if rc != ERROR_SUCCESS {
            break;
        }
        out.push(String::from_utf16_lossy(&name[..len as usize]));
    }
    unsafe { RegCloseKey(h) };
    out
}
