use axp_cu_core::{
    A11yReader, A11ySnapshot, BoxFuture, ClickButton, CuError, CuResult, ExecResult, InputInjector,
    RawFrame, ScreenCapture, Screenshot, ShellExecutor,
};
use axp_cu_linux::LinuxBackend;
use axp_cu_macos::MacOsBackend;
use axp_cu_osworld::OsWorldBackend;
use axp_cu_windows::WindowsBackend;
use clap::ValueEnum;

pub const DEFAULT_VM_URL: &str = "http://127.0.0.1:5000";

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendArg {
    Auto,
    Osworld,
    Linux,
    Macos,
    Windows,
}

pub enum CuBackend {
    OsWorld(OsWorldBackend),
    Linux(LinuxBackend),
    MacOs(MacOsBackend),
    Windows(WindowsBackend),
}

impl CuBackend {
    pub fn label(&self) -> &'static str {
        match self {
            Self::OsWorld(_) => "osworld",
            Self::Linux(_) => "linux",
            Self::MacOs(_) => "macos",
            Self::Windows(_) => "windows",
        }
    }

    pub fn resolve(arg: BackendArg, vm_url: Option<&str>, host_os: &str) -> CuResult<Self> {
        match arg {
            BackendArg::Osworld => {
                let url = vm_url.unwrap_or(DEFAULT_VM_URL);
                Ok(Self::OsWorld(OsWorldBackend::new(url.to_string())?))
            }
            BackendArg::Linux => Ok(Self::Linux(LinuxBackend::new())),
            BackendArg::Macos => Ok(Self::MacOs(MacOsBackend::new())),
            BackendArg::Windows => Ok(Self::Windows(WindowsBackend::new())),
            BackendArg::Auto => {
                if let Some(url) = vm_url {
                    return Ok(Self::OsWorld(OsWorldBackend::new(url.to_string())?));
                }
                match host_os {
                    "linux" => Ok(Self::Linux(LinuxBackend::new())),
                    "macos" => Ok(Self::MacOs(MacOsBackend::new())),
                    "windows" => Ok(Self::Windows(WindowsBackend::new())),
                    other => Err(CuError::Backend(format!(
                        "unsupported host OS for auto backend: {other}"
                    ))),
                }
            }
        }
    }
}

impl ScreenCapture for CuBackend {
    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        match self {
            Self::OsWorld(b) => b.capture_screen(),
            Self::Linux(b) => b.capture_screen(),
            Self::MacOs(b) => b.capture_screen(),
            Self::Windows(b) => b.capture_screen(),
        }
    }

    fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
        match self {
            Self::OsWorld(b) => b.capture_raw(),
            Self::Linux(b) => b.capture_raw(),
            Self::MacOs(b) => b.capture_raw(),
            Self::Windows(b) => b.capture_raw(),
        }
    }
}

impl InputInjector for CuBackend {
    fn click(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
        double: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.click(x, y, button, double),
            Self::Linux(b) => b.click(x, y, button, double),
            Self::MacOs(b) => b.click(x, y, button, double),
            Self::Windows(b) => b.click(x, y, button, double),
        }
    }

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.type_text(text, press_enter),
            Self::Linux(b) => b.type_text(text, press_enter),
            Self::MacOs(b) => b.type_text(text, press_enter),
            Self::Windows(b) => b.type_text(text, press_enter),
        }
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.hotkey(keys),
            Self::Linux(b) => b.hotkey(keys),
            Self::MacOs(b) => b.hotkey(keys),
            Self::Windows(b) => b.hotkey(keys),
        }
    }

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.scroll(x, y, clicks),
            Self::Linux(b) => b.scroll(x, y, clicks),
            Self::MacOs(b) => b.scroll(x, y, clicks),
            Self::Windows(b) => b.scroll(x, y, clicks),
        }
    }
}

impl A11yReader for CuBackend {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        match self {
            Self::OsWorld(b) => b.read_a11y(),
            Self::Linux(b) => b.read_a11y(),
            Self::MacOs(b) => b.read_a11y(),
            Self::Windows(b) => b.read_a11y(),
        }
    }
}

impl ShellExecutor for CuBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.exec_shell(command),
            Self::Linux(b) => b.exec_shell(command),
            Self::MacOs(b) => b.exec_shell(command),
            Self::Windows(b) => b.exec_shell(command),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_backend_resolves_vm_url_to_osworld_and_host_os_otherwise() {
        let with_url = CuBackend::resolve(BackendArg::Auto, Some("http://127.0.0.1:5000"), "linux")
            .expect("auto with vm_url");
        assert_eq!(with_url.label(), "osworld");

        let linux = CuBackend::resolve(BackendArg::Auto, None, "linux").expect("auto linux");
        assert_eq!(linux.label(), "linux");

        let macos = CuBackend::resolve(BackendArg::Auto, None, "macos").expect("auto macos");
        assert_eq!(macos.label(), "macos");

        let windows = CuBackend::resolve(BackendArg::Auto, None, "windows").expect("auto windows");
        assert_eq!(windows.label(), "windows");
    }
}
