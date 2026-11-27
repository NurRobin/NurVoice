//! The system language, as a code from `nurvoice_base::lang`; the default
//! recognition language when the config sets none.

/// `None` when the system names no language (a "C" locale, or the call fails).
/// POSIX systems other than macOS: the gettext order over the environment.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn system_language() -> Option<String> {
    nurvoice_base::lang::from_env(|k| std::env::var(k).ok())
}

/// `None` when the system names no language or the call fails.
#[cfg(not(all(unix, not(target_os = "macos"))))]
pub fn system_language() -> Option<String> {
    nurvoice_base::lang::from_locale(&raw()?)
}

/// Whether the system writes the time of day with 12 hours ("3:05 pm").
/// POSIX systems other than macOS: the locale that formats times.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn hour12() -> bool {
    let set = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    set("LC_ALL").or_else(|| set("LC_TIME")).or_else(|| set("LANG")).is_some_and(|l| nurvoice_base::datetime::hour12_of_locale(&l))
}

/// Windows: the user's time format, which may differ from what the region
/// suggests ("h:mm tt" against "HH:mm").
#[cfg(windows)]
pub fn hour12() -> bool {
    use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_STIMEFORMAT};
    let mut buf = [0u16; 80];
    // SAFETY: a null name is the user's default locale; the call writes at most buf.len() units
    let n = unsafe { GetLocaleInfoEx(std::ptr::null(), LOCALE_STIMEFORMAT, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 1 {
        return raw().is_some_and(|l| nurvoice_base::datetime::hour12_of_locale(&l));
    }
    // "h" is the 12-hour clock, "H" the 24-hour one; quoted literals do not count
    let format = String::from_utf16_lossy(&buf[..n as usize - 1]);
    format.split('\'').step_by(2).any(|part| part.contains('h'))
}

/// macOS: the region of the current locale; a 24-hour override in the
/// system settings is not read.
#[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
pub fn hour12() -> bool {
    raw().is_some_and(|l| nurvoice_base::datetime::hour12_of_locale(&l))
}

/// Windows: the user's locale ("de-DE").
#[cfg(windows)]
fn raw() -> Option<String> {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
    const LOCALE_NAME_MAX_LENGTH: usize = 85;
    let mut buf = [0u16; LOCALE_NAME_MAX_LENGTH];
    // SAFETY: the buffer is valid for its length; the call writes at most that many units
    let n = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    (n > 1).then(|| String::from_utf16_lossy(&buf[..n as usize - 1]))
}

/// macOS: the identifier of the current CFLocale ("de_DE", "en_DE"); its
/// language is the first of the user's preferred languages.
#[cfg(target_os = "macos")]
fn raw() -> Option<String> {
    use std::ffi::{c_char, c_void};
    type CFTypeRef = *const c_void;
    const UTF8: u32 = 0x0800_0100;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyCurrent() -> CFTypeRef;
        fn CFLocaleGetIdentifier(locale: CFTypeRef) -> CFTypeRef;
        fn CFStringGetCString(s: CFTypeRef, buf: *mut c_char, len: isize, encoding: u32) -> u8;
        fn CFRelease(cf: CFTypeRef);
    }
    // SAFETY: CFLocaleCopyCurrent returns an owned locale released below; the
    // identifier is borrowed from it and copied into the buffer before that
    unsafe {
        let locale = CFLocaleCopyCurrent();
        if locale.is_null() {
            return None;
        }
        let id = CFLocaleGetIdentifier(locale);
        let mut buf = [0 as c_char; 64];
        let ok = !id.is_null() && CFStringGetCString(id, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0;
        CFRelease(locale);
        ok.then(|| std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
    }
}

#[cfg(not(any(unix, windows)))]
fn raw() -> Option<String> {
    None
}
