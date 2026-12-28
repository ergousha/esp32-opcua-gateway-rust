//! Platform-gated `signal-hook-registry`: ESP-IDF keeps a no-op stub while
//! host targets (macOS, Linux, Windows) use the real upstream 1.4.8 logic so
//! `tokio::signal` handles `SIGINT`/`SIGTERM` cleanly.

#[cfg(target_os = "espidf")]
mod espidf_stub {
    pub type SigId = usize;
    pub const FORBIDDEN: &[std::os::raw::c_int] = &[];

    pub unsafe fn register(
        _signal: std::os::raw::c_int,
        _action: impl Fn() + Send + Sync + 'static,
    ) -> Result<SigId, std::io::Error> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "signals not supported on espidf",
        ))
    }

    pub unsafe fn register_signal_unchecked(
        _signal: std::os::raw::c_int,
        _action: impl Fn() + Send + Sync + 'static,
    ) -> Result<SigId, std::io::Error> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "signals not supported on espidf",
        ))
    }

    pub fn unregister(_id: SigId) -> bool {
        false
    }
}

#[cfg(target_os = "espidf")]
pub use espidf_stub::*;

#[cfg(not(target_os = "espidf"))]
#[path = "upstream.rs"]
mod upstream;

#[cfg(not(target_os = "espidf"))]
pub use upstream::*;
