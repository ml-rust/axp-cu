use axp_cu_core::{CuError, CuResult, ExecResult};

/// PowerShell executable name on Windows.
pub const POWERSHELL_BIN: &str = "powershell";

#[cfg(not(target_os = "windows"))]
pub(crate) const WINDOWS_ONLY_ERROR: &str = "axp-cu-windows requires Windows";

#[cfg(target_os = "windows")]
const DEFAULT_POWERSHELL_TIMEOUT_SECS: u64 = 30;

/// Returns the standard non-interactive PowerShell invocation arguments.
#[must_use]
pub fn powershell_args(command: &str) -> [&str; 4] {
    ["-NoProfile", "-NonInteractive", "-Command", command]
}

#[cfg(target_os = "windows")]
pub(crate) async fn run_powershell(script: &str, timeout_secs: u64) -> CuResult<ExecResult> {
    use std::time::Duration;
    use tokio::process::Command;

    let fut = Command::new(POWERSHELL_BIN)
        .args(powershell_args(script))
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
        .await
        .map_err(|_| CuError::Backend("powershell command timed out".to_string()))?
        .map_err(|e| CuError::Backend(format!("failed to spawn powershell: {e}")))?;

    let returncode = output.status.code().unwrap_or(-1);
    let status = if returncode == 0 { "ok" } else { "error" };
    Ok(ExecResult {
        status: status.to_string(),
        output: String::from_utf8_lossy(&output.stdout).into_owned(),
        error: String::from_utf8_lossy(&output.stderr).into_owned(),
        returncode,
    })
}

/// Executes a PowerShell command on Windows.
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

    #[cfg(target_os = "windows")]
    {
        run_powershell(command, DEFAULT_POWERSHELL_TIMEOUT_SECS).await
    }

    #[cfg(not(target_os = "windows"))]
    {
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_non_interactive_powershell_args() {
        let args = powershell_args("Get-Date");
        assert_eq!(
            args,
            ["-NoProfile", "-NonInteractive", "-Command", "Get-Date"]
        );
    }

    #[tokio::test]
    async fn rejects_empty_shell_command() {
        let err = exec_shell("   ").await.unwrap_err();
        assert!(matches!(err, CuError::InvalidInput(_)));
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn non_windows_returns_backend_error() {
        let err = exec_shell("Write-Output ok").await.unwrap_err();
        assert!(matches!(err, CuError::Backend(msg) if msg == WINDOWS_ONLY_ERROR));
    }
}
