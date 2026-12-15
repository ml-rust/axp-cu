use axp_cu_core::{CuError, CuResult, Screenshot};

/// Builds command-line arguments for macOS `screencapture` into `out_path`.
#[must_use]
pub fn build_screencapture_args(out_path: &str) -> Vec<String> {
    vec![
        "-x".to_string(),
        "-t".to_string(),
        "png".to_string(),
        out_path.to_string(),
    ]
}

/// Captures the primary display as PNG bytes.
pub async fn capture_screen() -> CuResult<Screenshot> {
    #[cfg(target_os = "macos")]
    {
        capture_screen_macos().await
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(CuError::Backend("axp-cu-macos requires macOS".into()))
    }
}

#[cfg(target_os = "macos")]
struct TempFileGuard(std::path::PathBuf);

#[cfg(target_os = "macos")]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(target_os = "macos")]
async fn capture_screen_macos() -> CuResult<Screenshot> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::process::Command;

    static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(0);

    let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "axp-cu-screencapture-{}-{seq}.png",
        std::process::id()
    ));
    let path_str = path
        .to_str()
        .ok_or_else(|| CuError::Backend("non-UTF-8 temp path for screencapture".into()))?
        .to_string();
    let args = build_screencapture_args(&path_str);
    let _guard = TempFileGuard(path.clone());

    let fut = Command::new("screencapture")
        .args(&args)
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .map_err(|_| CuError::Backend("screencapture timed out after 10s".into()))?
        .map_err(|e| CuError::Backend(format!("failed to invoke screencapture: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CuError::Backend(format!(
            "screencapture failed with {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    let bytes = tokio::fs::read(&path).await.map_err(|e| {
        CuError::Backend(format!(
            "failed to read screenshot at {}: {e}",
            path.display()
        ))
    })?;

    Ok(Screenshot {
        mime_type: "image/png".to_string(),
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_silent_png_screencapture_args() {
        assert_eq!(
            build_screencapture_args("/tmp/axp-shot.png"),
            vec!["-x", "-t", "png", "/tmp/axp-shot.png"]
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn capture_returns_backend_error_off_macos() {
        let err = capture_screen()
            .await
            .expect_err("capture should fail off macOS");
        assert!(matches!(err, CuError::Backend(msg) if msg == "axp-cu-macos requires macOS"));
    }
}
