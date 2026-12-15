use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::CuError;
use crate::frame_delta::PixelFormat;

/// Mouse button for click actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClickButton {
    Left,
    Right,
    Middle,
}

impl ClickButton {
    /// Returns the lowercase protocol name of the button.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }
}

impl FromStr for ClickButton {
    type Err = CuError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "middle" => Ok(Self::Middle),
            other => Err(CuError::InvalidInput(format!(
                "unsupported click button: {other}"
            ))),
        }
    }
}

/// Captured desktop screenshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screenshot {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// Logical display geometry and HiDPI scale factor for a captured screen.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DisplayGeometry {
    /// Horizontal origin of the display in logical desktop points.
    pub origin_x: i32,
    /// Vertical origin of the display in logical desktop points.
    pub origin_y: i32,
    /// Display width in logical points.
    pub width_pt: u32,
    /// Display height in logical points.
    pub height_pt: u32,
    /// Backing pixel scale factor (e.g. `2.0` on Retina displays).
    pub scale_factor: f32,
}

/// Uncompressed raw pixel frame captured directly from a display backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Pixel channel layout of `bytes`.
    pub format: PixelFormat,
    /// Tightly packed raw pixel bytes.
    pub bytes: Vec<u8>,
    /// Optional logical display geometry associated with this capture.
    pub display: Option<DisplayGeometry>,
}

/// Result of executing a command or input action in the target environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub status: String,
    pub output: String,
    pub error: String,
    pub returncode: i32,
}

/// Single interactive accessibility tree node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yNode {
    pub role: String,
    pub name: String,
    pub text: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Pruned accessibility tree snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11ySnapshot {
    pub nodes: Vec<A11yNode>,
    pub truncated: bool,
}
