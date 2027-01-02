//! Subprocess bridge to the system `espeak-ng` binary.
//!
//! The upstream `espeak-rs` crate statically links eSpeak NG (GPLv3), which is
//! incompatible with distributing Seneschal under its commercial-negotiation
//! license. Invoking the system binary as a separate process keeps the GPL
//! boundary at arm's length and matches the runtime dependency already
//! documented by the project.

use std::io;
use std::process::{Command, Stdio};

/// Convert text to phonemes using the system `espeak-ng --ipa`.
///
/// The signature mirrors the previous `espeak_rs::text_to_phonemes` helper so
/// call sites remain unchanged. `voice`, `preserve_punctuation`, and
/// `with_stress` are accepted for compatibility; espeak-ng's default IPA
/// output includes stress and its `--punct` mode is intentionally not used
/// because Kokoro expects punctuation handled by the caller.
pub fn text_to_phonemes(
    text: &str,
    language: &str,
    _voice: Option<&str>,
    _preserve_punctuation: bool,
    _with_stress: bool,
) -> io::Result<Vec<String>> {
    let mut child = Command::new("espeak-ng")
        .args(["-q", "--ipa", "-v", language, "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "espeak-ng stdin unavailable")
        })?;
        stdin.write_all(text.as_bytes())?;
        stdin.write_all(b"\n")?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!(
                "espeak-ng failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if lines.is_empty() {
        Ok(vec![String::new()])
    } else {
        Ok(lines)
    }
}
