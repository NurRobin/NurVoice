//! Windows security for the daemon's named pipe: the user's SID for the pipe
//! name, a security descriptor that lets only that user in, and the check
//! that a pipe really belongs to that user before a client talks to it.
//!
//! Pipe names are global, so without these another account on the same
//! machine could create `\\.\pipe\nurvoice-<sid>` first and receive the
//! dictations, or connect to the real daemon and start recordings.

use std::io;
use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::ptr::null_mut;

use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use widestring::U16CString;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// The `TOKEN_USER` of this process, kept in its buffer so the SID pointer
/// inside stays valid.
struct CurrentUser {
    buf: Vec<u64>,
}

impl CurrentUser {
    fn query() -> io::Result<Self> {
        let mut token: HANDLE = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0u32;
        unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len) };
        // u64 keeps the buffer aligned for TOKEN_USER
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        let ok = unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len) };
        let err = io::Error::last_os_error();
        unsafe { CloseHandle(token) };
        if ok == 0 {
            return Err(err);
        }
        Ok(Self { buf })
    }

    fn sid(&self) -> PSID {
        // SAFETY: GetTokenInformation(TokenUser) filled the buffer with a TOKEN_USER
        unsafe { (*(self.buf.as_ptr() as *const TOKEN_USER)).User.Sid }
    }

    fn sid_string(&self) -> io::Result<String> {
        let mut s: *mut u16 = null_mut();
        if unsafe { ConvertSidToStringSidW(self.sid(), &mut s) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let out = unsafe { U16CString::from_ptr_str(s) }.to_string_lossy();
        unsafe { LocalFree(s.cast()) };
        Ok(out)
    }
}

/// The SID of the user this process runs as, e.g. `S-1-5-21-…-1001`.
pub fn current_user_sid() -> io::Result<String> {
    CurrentUser::query()?.sid_string()
}

/// Owner and only entry of a protected DACL: this user, full access. No
/// inherited entries, so neither other users nor Everyone can open the pipe.
pub fn owner_only_descriptor() -> io::Result<SecurityDescriptor> {
    let sid = current_user_sid()?;
    let sddl = U16CString::from_str(crate::owner_only_sddl(&sid))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    SecurityDescriptor::deserialize(&sddl)
}

/// Whether the kernel object behind `handle` is owned by this process's user.
pub fn owned_by_current_user(handle: BorrowedHandle<'_>) -> io::Result<bool> {
    let me = CurrentUser::query()?;
    let mut owner: PSID = null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    let rc = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle() as HANDLE,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    let same = !owner.is_null() && unsafe { EqualSid(owner, me.sid()) } != 0;
    unsafe { LocalFree(sd) };
    Ok(same)
}

/// Opens the client end of the daemon's pipe at `path` (`\\.\pipe\...`)
/// for identification only: whoever is on the other end may learn who
/// connects but cannot act as that user (`SECURITY_IDENTIFICATION`). Opened
/// without that flag, a pipe server of another account could impersonate
/// the client once it has read from it.
pub fn connect_pipe(path: &str) -> io::Result<interprocess::local_socket::Stream> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    };
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

    let wide = U16CString::from_str(path).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    loop {
        // SAFETY: a NUL-terminated path, no security attributes, no template
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            // SAFETY: a handle this call just opened and nothing else owns
            let owned = unsafe { OwnedHandle::from_raw_handle(h) };
            let pipe = interprocess::os::windows::named_pipe::local_socket::Stream::try_from(owned)
                .map_err(|e| io::Error::other(e.to_string()))?;
            return Ok(interprocess::local_socket::Stream::NamedPipe(pipe));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(err);
        }
        // every instance is taken: wait for one, as interprocess does
        // SAFETY: the same path
        if unsafe { WaitNamedPipeW(wide.as_ptr(), 5000) } == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_SEM_TIMEOUT as i32) {
                return Err(err);
            }
        }
    }
}
