use std::time::Duration;

use axp_cu_core::{CuError, CuResult, ExecResult};
use tokio::process::Command;

/// Default timeout for local shell command execution.
pub const SHELL_TIMEOUT: Duration = Duration::from_secs(60);

/// Executes `command` locally via `sh -c` with a 60-second timeout.
pub async fn exec_local_shell(command: &str) -> CuResult<ExecResult> {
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

    let fut = Command::new("sh")
        .arg("-c")
        .arg(command)
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(SHELL_TIMEOUT, fut)
        .await
        .map_err(|_| {
            CuError::Backend(format!(
                "shell command timed out after {}s",
                SHELL_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| CuError::Backend(format!("failed to execute shell command: {e}")))?;

    let returncode = output.status.code().unwrap_or(-1);
    let status = if output.status.success() {
        "ok".to_string()
    } else {
        "error".to_string()
    };

    Ok(ExecResult {
        status,
        output: String::from_utf8_lossy(&output.stdout).into_owned(),
        error: String::from_utf8_lossy(&output.stderr).into_owned(),
        returncode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn executes_local_shell_command() {
        let res = exec_local_shell("echo axp-linux-ok").await.unwrap();
        assert_eq!(res.status, "ok");
        assert_eq!(res.returncode, 0);
        assert_eq!(res.output.trim(), "axp-linux-ok");
        assert!(res.error.is_empty());
    }

    #[tokio::test]
    async fn rejects_empty_shell_command() {
        assert!(exec_local_shell("   ").await.is_err());
    }
}
