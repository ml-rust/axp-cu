//! Cross-platform detached URL/file launcher with input validation.

use std::process::{Command, Stdio};

use base64::Engine as _;

use crate::error::{CuError, CuResult};

/// Validates a URL or filesystem path before passing it to an OS launcher.
///
/// Rejects empty strings, leading `-` (CLI flag injection), NUL/control
/// characters/newlines, and unsafe URI schemes (only `http`, `https`, `file`,
/// and `mailto` are permitted; Windows drive paths such as `C:\...` are
/// allowed).
pub fn validate_open_target(target: &str) -> CuResult<&str> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput(
            "open_target: target cannot be empty".to_string(),
        ));
    }
    if trimmed.starts_with('-') {
        return Err(CuError::InvalidInput(
            "open_target: target cannot start with '-'".to_string(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return Err(CuError::InvalidInput(
            "open_target: target cannot contain control characters".to_string(),
        ));
    }

    // Check URI-like `scheme:...`, excluding Windows drive letters (`C:\...` or `C:/...`).
    if let Some(colon_idx) = trimmed.find(':') {
        let is_windows_drive = colon_idx == 1
            && trimmed
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
            && matches!(trimmed.as_bytes().get(2), Some(b'\\' | b'/'));

        if !is_windows_drive {
            let scheme = &trimmed[..colon_idx];
            if !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            {
                let lower = scheme.to_ascii_lowercase();
                if !matches!(lower.as_str(), "http" | "https" | "file" | "mailto") {
                    return Err(CuError::InvalidInput(format!(
                        "open_target: unsupported URI scheme '{scheme}'"
                    )));
                }
            }
        }
    }

    Ok(trimmed)
}

fn is_ps_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

fn escape_ps_single_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if is_ps_single_quote(ch) {
            out.push(ch);
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

/// Builds the Windows `powershell.exe` invocation for opening `target` via
/// `Start-Process -FilePath '<ps_single_quoted>'` encoded as UTF-16LE base64.
#[must_use]
pub fn build_windows_open_command(target: &str) -> (String, Vec<String>) {
    let escaped = escape_ps_single_quoted(target);
    let script = format!("Start-Process -FilePath '{escaped}'");
    let utf16le: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&utf16le);
    (
        "powershell".to_string(),
        vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-WindowStyle".to_string(),
            "Hidden".to_string(),
            "-EncodedCommand".to_string(),
            encoded,
        ],
    )
}

/// Validates `target` and spawns the platform's default opener detached
/// with `Stdio::null()` for stdin, stdout, and stderr so GUI apps never hang.
pub fn open_target(target: &str) -> CuResult<()> {
    let validated = validate_open_target(target)?;

    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(validated);
        c
    } else if cfg!(target_os = "windows") {
        let (program, args) = build_windows_open_command(validated);
        let mut c = Command::new(program);
        c.args(args);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(validated);
        c
    };

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| CuError::Backend(format!("failed to spawn open_target: {err}")))?;

    #[cfg(unix)]
    {
        let _ = std::thread::Builder::new()
            .name("axp-open-reaper".to_string())
            .spawn(move || {
                let _ = child.wait();
            });
    }
    #[cfg(not(unix))]
    {
        let _ = &mut child;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_open_target_accepts_safe_urls_and_paths() {
        assert_eq!(
            validate_open_target("https://example.com/path?a=1").expect("https"),
            "https://example.com/path?a=1"
        );
        assert_eq!(
            validate_open_target("http://localhost:8080").expect("http"),
            "http://localhost:8080"
        );
        assert_eq!(
            validate_open_target("file:///tmp/doc.pdf").expect("file"),
            "file:///tmp/doc.pdf"
        );
        assert_eq!(
            validate_open_target("mailto:user@example.com").expect("mailto"),
            "mailto:user@example.com"
        );
        assert_eq!(
            validate_open_target("/tmp/foo.pdf").expect("posix path"),
            "/tmp/foo.pdf"
        );
        assert_eq!(
            validate_open_target(r"C:\Users\doc.txt").expect("windows path"),
            r"C:\Users\doc.txt"
        );
    }

    #[test]
    fn validate_open_target_rejects_unsafe_inputs() {
        assert!(validate_open_target("").is_err());
        assert!(validate_open_target("   ").is_err());
        assert!(validate_open_target("-flag").is_err());
        assert!(validate_open_target("javascript:alert(1)").is_err());
        assert!(validate_open_target("foo\nbar").is_err());
        assert!(validate_open_target("foo\0bar").is_err());
    }

    fn decode_utf16le_base64(encoded: &str) -> String {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("valid base64");
        assert_eq!(bytes.len() % 2, 0, "UTF-16LE byte length must be even");
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16(&units).expect("valid UTF-16")
    }

    #[test]
    fn windows_open_command_safely_encodes_metacharacters() {
        let cases = [
            (
                "https://example.com/?a=1&calc.exe",
                "Start-Process -FilePath 'https://example.com/?a=1&calc.exe'",
            ),
            (
                r"C:\Users\o'connor\a&b|c^d\%TEMP%\file.txt",
                r"Start-Process -FilePath 'C:\Users\o''connor\a&b|c^d\%TEMP%\file.txt'",
            ),
            (
                "C:\\Users\\o\u{2019}connor\\doc\u{2018}.txt",
                "Start-Process -FilePath 'C:\\Users\\o\u{2019}\u{2019}connor\\doc\u{2018}\u{2018}.txt'",
            ),
        ];

        for (target, expected_script) in cases {
            let (program, args) = build_windows_open_command(target);
            assert_eq!(program, "powershell");
            assert_ne!(program, "cmd");
            assert_eq!(
                args[..5],
                [
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-EncodedCommand",
                ]
            );
            let decoded = decode_utf16le_base64(&args[5]);
            assert_eq!(decoded, expected_script);
        }
    }
}
