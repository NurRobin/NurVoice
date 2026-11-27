//! The system's HTTP proxy for a URL, for the model downloader.
//!
//! Environment variables (`HTTPS_PROXY`, `NO_PROXY`) are the caller's job;
//! this module only covers what the OS configures beyond them. On Windows
//! that is WinHTTP: the user's Internet Options (manual proxy with bypass
//! list, a PAC file URL or automatic detection via WPAD), and as the last
//! step the machine-wide `netsh winhttp` setting. Linux and macOS return
//! None: there the environment is the convention (macOS system settings are
//! not read yet).

/// `http://host:port` of the proxy for `url`, or None to connect directly.
/// May block for seconds while Windows runs WPAD or a PAC script, so call it
/// off the UI thread.
pub fn system_proxy(url: &str) -> Option<String> {
    #[cfg(windows)]
    return winhttp::proxy_for(url);
    #[cfg(not(windows))]
    {
        let _ = url;
        None
    }
}

/// The scheme and host of a URL (`https://user@host:443/p` → ("https", "host")).
pub fn scheme_and_host(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = hostport.strip_prefix('[') {
        v6.split(']').next()?
    } else {
        hostport.split(':').next()?
    };
    (!host.is_empty()).then_some((scheme, host))
}

/// Picks the proxy for `scheme` from a WinHTTP proxy list: entries separated
/// by `;` or spaces, each `host:port`, `scheme=host:port` or with an
/// `http://` prefix. A `scheme=` entry wins over a plain one; `socks=` is
/// skipped (ureq would need a socks URL, Windows means SOCKS4 there).
/// Returns `http://host:port`.
pub fn pick_from_list(list: &str, scheme: &str) -> Option<String> {
    let entries = list.split([';', ' ', '\t', '\r', '\n']).map(str::trim).filter(|e| !e.is_empty());
    let mut plain = None;
    for e in entries {
        match e.split_once('=') {
            Some((s, target)) if s.eq_ignore_ascii_case(scheme) => return normalize(target),
            Some(_) => {}
            None if plain.is_none() => plain = normalize(e),
            None => {}
        }
    }
    plain
}

fn normalize(target: &str) -> Option<String> {
    let t = target.trim();
    let t = t.strip_prefix("http://").or_else(|| t.strip_prefix("HTTP://")).unwrap_or(t);
    let t = t.trim_end_matches('/');
    if t.is_empty() || t.contains("://") || t.eq_ignore_ascii_case("direct") {
        return None;
    }
    Some(format!("http://{t}"))
}

/// Whether `host` is on a WinHTTP bypass list: `<local>` matches names
/// without a dot, `*` is a wildcard, comparison ignores case. Entries are
/// separated by `;`, `,` or spaces.
pub fn bypassed(host: &str, list: &str) -> bool {
    let host = host.to_ascii_lowercase();
    list.split([';', ',', ' ', '\t', '\r', '\n']).map(str::trim).filter(|e| !e.is_empty()).any(|e| {
        if e.eq_ignore_ascii_case("<local>") {
            return !host.contains('.') || host == "127.0.0.1" || host == "::1";
        }
        // a scheme prefix in the entry ("https://*.corp") only narrows it further
        let pat = e.split_once("://").map_or(e, |(_, p)| p).to_ascii_lowercase();
        glob(&pat, &host)
    })
}

/// `*` matches any run of characters, everything else itself.
fn glob(pat: &str, s: &str) -> bool {
    let (p, s) = (pat.as_bytes(), s.as_bytes());
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

#[cfg(windows)]
mod winhttp {
    use std::ptr::null;

    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTO_DETECT_TYPE_DHCP,
        WINHTTP_AUTO_DETECT_TYPE_DNS_A, WINHTTP_AUTOPROXY_AUTO_DETECT, WINHTTP_AUTOPROXY_CONFIG_URL,
        WINHTTP_AUTOPROXY_OPTIONS, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO, WinHttpCloseHandle,
        WinHttpGetDefaultProxyConfiguration, WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl, WinHttpOpen,
    };

    use super::{bypassed, pick_from_list, scheme_and_host};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// Reads a string WinHTTP allocated with GlobalAlloc and frees it.
    unsafe fn take(p: *mut u16) -> Option<String> {
        if p.is_null() {
            return None;
        }
        let mut n = 0;
        // SAFETY: WinHTTP returns NUL-terminated strings
        while unsafe { *p.add(n) } != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) });
        unsafe { GlobalFree(p.cast()) };
        Some(s)
    }

    pub(super) fn proxy_for(url: &str) -> Option<String> {
        let (scheme, host) = scheme_and_host(url)?;
        let mut ie = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
        let (auto_detect, pac, manual, bypass) = if unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut ie) } != 0 {
            unsafe { (ie.fAutoDetect != 0, take(ie.lpszAutoConfigUrl), take(ie.lpszProxy), take(ie.lpszProxyBypass)) }
        } else {
            (false, None, None, None)
        };
        // an explicitly configured PAC file first, then WPAD; when both fail,
        // Windows itself falls back to the manual setting
        if let Some(found) = pac.as_deref().and_then(|p| auto_proxy(url, scheme, Some(p))) {
            return found;
        }
        if auto_detect && let Some(found) = auto_proxy(url, scheme, None) {
            return found;
        }
        if let Some(list) = manual {
            if bypass.as_deref().is_some_and(|b| bypassed(host, b)) {
                return None;
            }
            return pick_from_list(&list, scheme);
        }
        // `netsh winhttp set proxy`, set by some company images instead
        let mut info = WINHTTP_PROXY_INFO::default();
        if unsafe { WinHttpGetDefaultProxyConfiguration(&mut info) } == 0 {
            return None;
        }
        let (list, bypass) = unsafe { (take(info.lpszProxy), take(info.lpszProxyBypass)) };
        if info.dwAccessType != WINHTTP_ACCESS_TYPE_NAMED_PROXY || bypass.as_deref().is_some_and(|b| bypassed(host, b)) {
            return None;
        }
        pick_from_list(&list?, scheme)
    }

    /// Runs the configured PAC file, or WPAD detection when `pac` is None.
    /// Some(None) means "connect directly", None means it failed.
    fn auto_proxy(url: &str, scheme: &str, pac: Option<&str>) -> Option<Option<String>> {
        let agent = wide("NurVoice");
        let session = unsafe { WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_NO_PROXY, null(), null(), 0) };
        if session.is_null() {
            return None;
        }
        let pac_w = pac.map(wide);
        let mut opts = WINHTTP_AUTOPROXY_OPTIONS::default();
        match &pac_w {
            Some(p) => {
                opts.dwFlags = WINHTTP_AUTOPROXY_CONFIG_URL;
                opts.lpszAutoConfigUrl = p.as_ptr();
                // only a PAC server the admin entered gets the Windows login;
                // a host found through WPAD could be anyone on the network
                opts.fAutoLogonIfChallenged = 1;
            }
            None => {
                opts.dwFlags = WINHTTP_AUTOPROXY_AUTO_DETECT;
                opts.dwAutoDetectFlags = WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A;
            }
        }
        let url_w = wide(url);
        let mut info = WINHTTP_PROXY_INFO::default();
        let ok = unsafe { WinHttpGetProxyForUrl(session, url_w.as_ptr(), &mut opts, &mut info) } != 0;
        unsafe { WinHttpCloseHandle(session) };
        if !ok {
            return None;
        }
        let (list, _bypass) = unsafe { (take(info.lpszProxy), take(info.lpszProxyBypass)) };
        if info.dwAccessType != WINHTTP_ACCESS_TYPE_NAMED_PROXY {
            return Some(None);
        }
        Some(list.and_then(|l| pick_from_list(&l, scheme)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_of_urls() {
        assert_eq!(scheme_and_host("https://huggingface.co/x/y"), Some(("https", "huggingface.co")));
        assert_eq!(scheme_and_host("http://u:p@10.0.0.1:8080?q"), Some(("http", "10.0.0.1")));
        assert_eq!(scheme_and_host("https://[::1]:443/"), Some(("https", "::1")));
        assert_eq!(scheme_and_host("huggingface.co"), None);
        assert_eq!(scheme_and_host("https:///x"), None);
    }

    #[test]
    fn winhttp_proxy_lists() {
        assert_eq!(pick_from_list("proxy.corp:8080", "https").as_deref(), Some("http://proxy.corp:8080"));
        assert_eq!(pick_from_list("http=a:1;https=b:2", "https").as_deref(), Some("http://b:2"));
        assert_eq!(pick_from_list("http=a:1;https=b:2", "http").as_deref(), Some("http://a:1"));
        assert_eq!(pick_from_list("http=a:1", "https"), None);
        assert_eq!(pick_from_list("socks=s:1080", "https"), None);
        // PAC answers come as a list; the first usable entry wins
        assert_eq!(pick_from_list("p1.corp:3128; p2.corp:3128", "https").as_deref(), Some("http://p1.corp:3128"));
        assert_eq!(pick_from_list("http://p.corp:80/", "https").as_deref(), Some("http://p.corp:80"));
        assert_eq!(pick_from_list("  ", "https"), None);
    }

    #[test]
    fn bypass_lists() {
        assert!(bypassed("intranet", "<local>"));
        assert!(!bypassed("huggingface.co", "<local>"));
        assert!(bypassed("cdn.Corp.example", "*.corp.example;10.*"));
        assert!(bypassed("10.1.2.3", "*.corp.example;10.*"));
        assert!(!bypassed("huggingface.co", "*.corp.example;10.*"));
        assert!(bypassed("huggingface.co", "https://huggingface.co"));
        assert!(bypassed("a.b", "*"));
        assert!(!bypassed("a.b", ""));
    }

    #[test]
    fn no_system_proxy_outside_windows() {
        if !cfg!(windows) {
            assert_eq!(system_proxy("https://huggingface.co"), None);
        }
    }
}
