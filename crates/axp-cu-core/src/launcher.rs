//! Cross-platform detached URL/file launcher with input validation.

use std::process::{Command, Stdio};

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

/// Validates `target` and spawns the platform's default opener detached
/// with `Stdio::null()` for stdin, stdout, and stderr so GUI apps never hang.
pub fn open_target(target: &str) -> CuResult<()> {
    let validated = validate_open_target(target)?;

    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(validated);
        c
    } else if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", validated]);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(validated);
        c
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| CuError::Backend(format!("failed to spawn open_target: {err}")))?;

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
}
