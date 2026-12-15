use axp_cu_core::{CuError, CuResult, ExecResult};

/// Executes a shell command via `sh -c` on macOS.
pub async fn exec_shell(command: &str) -> CuResult<ExecResult> {
    if command.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "shell command must not be empty".to_string(),
        ));
    }
    if command.contains('\0') {
        return Err(CuError::InvalidInput(
            "shell command must not contain NUL bytes".to_string(),
        ));
    }

    #[cfg(target_os = "macos")]
    {
        exec_shell_macos(command).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(CuError::Backend("axp-cu-macos requires macOS".into()))
    }
}

#[cfg(target_os = "macos")]
async fn exec_shell_macos(command: &str) -> CuResult<ExecResult> {
    use std::time::Duration;
    use tokio::process::Command;

    let fut = Command::new("sh")
        .args(["-c", command])
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(Duration::from_secs(30), fut)
        .await
        .map_err(|_| CuError::Backend("shell command timed out after 30s".into()))?
        .map_err(|e| CuError::Backend(format!("failed to execute sh: {e}")))?;

    let returncode = output.status.code().unwrap_or(-1);
    let status = if output.status.success() {
        "ok"
    } else {
        "error"
    };
    Ok(ExecResult {
        status: status.to_string(),
        output: String::from_utf8_lossy(&output.stdout).into_owned(),
        error: String::from_utf8_lossy(&output.stderr).into_owned(),
        returncode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_empty_shell_command() {
        let err = exec_shell("   ")
            .await
            .expect_err("empty command must fail");
        assert!(matches!(err, CuError::InvalidInput(_)));
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn shell_returns_backend_error_off_macos() {
        let err = exec_shell("echo hi")
            .await
            .expect_err("shell should fail off macOS");
        assert!(matches!(err, CuError::Backend(msg) if msg == "axp-cu-macos requires macOS"));
    }
}
