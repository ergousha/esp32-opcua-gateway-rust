//! Host-aware `gethostname` wrapper: stubbed on ESP-IDF and backed by
//! `libc::gethostname` on non-ESP-IDF Unix targets.

use std::ffi::OsString;

#[cfg(target_os = "espidf")]
pub fn gethostname() -> OsString {
    OsString::from("esp32-opcua-gateway")
}

#[cfg(all(unix, not(target_os = "espidf")))]
pub fn gethostname() -> OsString {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStringExt;

    let mut buf = vec![0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc == 0 {
        if let Ok(cstr) = CStr::from_bytes_until_nul(&buf) {
            return OsString::from_vec(cstr.to_bytes().to_vec());
        }
    }
    OsString::from("unknown")
}

#[cfg(all(not(unix), not(target_os = "espidf")))]
pub fn gethostname() -> OsString {
    std::env::var_os("COMPUTERNAME")
        .or_else(|| std::env::var_os("HOSTNAME"))
        .unwrap_or_else(|| OsString::from("unknown"))
}
