//! Small helpers.

/// Best-effort conversion of an HTML snippet to plain text: tags are removed
/// (`<br>` becomes a space) and the common entities decoded.
///
/// Mumble (1.4+) HTML-escapes everything a plugin passes to `log()`, so markup
/// would show up literally in the chat log.
pub fn html_to_text(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(['<', '&']) {
        o.push_str(&rest[..i]);
        rest = &rest[i..];
        if rest.starts_with('<') {
            match rest.find('>') {
                Some(end) => {
                    let tag = rest[1..end].trim().to_ascii_lowercase();
                    if tag.starts_with("br") || tag == "p" || tag == "/p" {
                        o.push(' ');
                    }
                    rest = &rest[end + 1..];
                }
                None => {
                    o.push_str(rest);
                    rest = "";
                }
            }
        } else {
            const ENTITIES: [(&str, char); 6] = [
                ("&amp;", '&'),
                ("&lt;", '<'),
                ("&gt;", '>'),
                ("&quot;", '"'),
                ("&#39;", '\''),
                ("&nbsp;", ' '),
            ];
            match ENTITIES.iter().find(|(e, _)| rest.starts_with(e)) {
                Some((e, c)) => {
                    o.push(*c);
                    rest = &rest[e.len()..];
                }
                None => {
                    o.push('&');
                    rest = &rest[1..];
                }
            }
        }
    }
    o.push_str(rest);
    let collapsed: Vec<&str> = o.split_whitespace().collect();
    collapsed.join(" ")
}

/// Keep this library mapped for the rest of the process lifetime.
///
/// Used when the worker thread could not be stopped in time: it still runs
/// code from this image, so Mumble must not be able to unmap it (plugin
/// unload, "reload plugins", exit). Returns whether pinning worked.
pub fn pin_library() -> bool {
    pin_impl()
}

#[cfg(unix)]
fn pin_impl() -> bool {
    // SAFETY: dladdr only inspects the address of one of our own functions;
    // dlopen(RTLD_NOLOAD) on our own path just bumps the reference count and
    // sets RTLD_NODELETE. The handle is deliberately leaked.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        let addr = pin_impl as *const () as *const libc::c_void;
        if libc::dladdr(addr, &mut info) == 0 || info.dli_fname.is_null() {
            return false;
        }
        let h = libc::dlopen(
            info.dli_fname,
            libc::RTLD_NOW | libc::RTLD_NOLOAD | libc::RTLD_NODELETE,
        );
        !h.is_null()
    }
}

#[cfg(windows)]
fn pin_impl() -> bool {
    use std::ffi::c_void;
    const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 0x0000_0001;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *mut c_void) -> i32;
    }
    let mut module: *mut c_void = std::ptr::null_mut();
    // SAFETY: FROM_ADDRESS interprets `name` as an address inside the module
    // to look up (one of our functions); PIN keeps it loaded until exit.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            pin_impl as *const () as *const u16,
            &mut module,
        ) != 0
    }
}

#[cfg(not(any(unix, windows)))]
fn pin_impl() -> bool {
    false
}

/// 128 random bits as 32 lowercase hex characters.
pub fn random_token() -> std::io::Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Constant-time string comparison (for the IPC token).
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A value that differs across restarts: low bits of the wall clock mixed
/// with the process id.
pub fn clock_seed() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let x = (nanos as u64) ^ ((nanos >> 64) as u64) ^ (u64::from(std::process::id()) << 32);
    // splitmix64 finalizer
    let mut z = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    ((z ^ (z >> 31)) as u32).max(1)
}

/// Seconds since the Unix epoch (monotonic enough across restarts to seed
/// `State` sequence numbers).
pub fn unix_secs() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_to_text_strips_markup() {
        assert_eq!(
            html_to_text(
                "<b>Tom &amp; Jerry</b> said<br/>hi &lt;3 &unknown; <a href=\"x\">link</a>"
            ),
            "Tom & Jerry said hi <3 &unknown; link"
        );
        assert_eq!(html_to_text("plain text"), "plain text");
        assert_eq!(html_to_text("a < b"), "a < b");
    }

    #[test]
    fn pinning_does_not_fail_in_tests() {
        // The test binary is not a dlopen()ed image. macOS still resolves the
        // main executable's path through dlopen(RTLD_NOLOAD), so pinning
        // succeeds there; glibc's main program has no name in its link map,
        // so on Linux it finds nothing and reports false (the real plugin is
        // a dlopen()ed .so, where it works). Either way it must be harmless.
        #[cfg(unix)]
        {
            let pinned = pin_library();
            #[cfg(target_os = "macos")]
            assert!(pinned);
            #[cfg(not(target_os = "macos"))]
            let _ = pinned;
        }
    }

    #[test]
    fn tokens() {
        let t = random_token().unwrap();
        assert_eq!(t.len(), 32);
        assert!(t.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(t, random_token().unwrap());
        assert!(ct_eq(&t, &t.clone()));
        assert!(!ct_eq(&t, &t[1..]));
        assert!(!ct_eq("abc", "abd"));
    }
}
