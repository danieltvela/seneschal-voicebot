//! Redirect libjack's stderr diagnostics into `tracing`.
//!
//! ALSA ships a `jack` PCM plugin. CPAL enumerates every ALSA hint (including
//! `jack`) and some plugin probing can load `libjack.so`. Without a running
//! JACK server, libjack writes `Cannot connect to server socket` and
//! `JackShmReadWritePtr` lines straight to stderr, which corrupts the TUI's
//! alternate screen even though the app then falls back to the real device.
//!
//! The ALSA silencer only covers `snd_lib_error_set_handler`; libjack has its
//! own global error/info callbacks. Install them before any PCM is opened.
//! Only compiled on Linux (the JACK ALSA plugin is a Linux package here).

use std::ffi::{CStr, c_char};
use tracing::trace;

type JackMessageFn = unsafe extern "C" fn(*const c_char);
type JackSetFn = unsafe extern "C" fn(JackMessageFn);

/// Install no-op libjack error/info callbacks. Idempotent; absent libjack is
/// fine (the system simply has no JACK plugin).
pub fn install() {
    // The app never uses JACK. Do not let ALSA's `jack` plugin launch a server
    // while it probes the device graph.
    // SAFETY: called at startup before any audio thread exists.
    unsafe {
        std::env::set_var("JACK_NO_START_SERVER", "1");
    }
    // SAFETY: dlopen/dlsym are standard loader calls. The callbacks only read
    // the C string before returning and never unwind across the FFI boundary.
    unsafe {
        let mut handle = libc::dlopen(
            c"libjack.so.0".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_GLOBAL,
        );
        if handle.is_null() {
            handle = libc::dlopen(c"libjack.so".as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL);
        }
        if handle.is_null() {
            return;
        }
        for symbol in [c"jack_set_error_function", c"jack_set_info_function"] {
            let ptr = libc::dlsym(handle, symbol.as_ptr());
            if ptr.is_null() {
                continue;
            }
            let set: JackSetFn = std::mem::transmute(ptr);
            set(route);
        }
    }
}

unsafe extern "C" fn route(message: *const c_char) {
    if message.is_null() {
        return;
    }
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let message = message.trim_end_matches(['\r', '\n']);
    if !message.is_empty() {
        trace!(target: "jack", "{message}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn install_is_safe_without_a_jack_server() {
        super::install();
    }
}
