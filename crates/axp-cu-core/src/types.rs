use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::CuError;
use crate::frame_delta::{DirtyRect, PixelFormat};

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

/// Text entry strategy for `type_text_with_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeMode {
    #[default]
    Auto,
    Keys,
    Clipboard,
}

impl FromStr for TypeMode {
    type Err = CuError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "keys" => Ok(Self::Keys),
            "clipboard" => Ok(Self::Clipboard),
            other => Err(CuError::InvalidInput(format!(
                "unsupported type mode `{other}`; expected auto, keys, or clipboard"
            ))),
        }
    }
}

/// A held mouse button or keyboard key tracked in press order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldInput {
    Button(ClickButton),
    Key(String),
}

/// Tracks currently held mouse buttons and keyboard keys across calls.
#[derive(Debug, Default, Clone)]
pub struct InputState {
    held_buttons: Vec<ClickButton>,
    held_keys: Vec<String>,
    order: Vec<HeldInput>,
}

impl InputState {
    /// Canonicalizes key aliases into a stable lowercase identifier.
    #[must_use]
    pub fn canonicalize_key(key: &str) -> String {
        if key == " " {
            return "space".to_string();
        }
        let lower = key.trim().to_ascii_lowercase();
        match lower.as_str() {
            "shift" | "lshift" | "shift_l" => "shift".to_string(),
            "ctrl" | "control" | "lctrl" | "ctrl_l" | "control_l" => "ctrl".to_string(),
            "alt" | "option" | "opt" | "lalt" | "alt_l" => "alt".to_string(),
            "meta" | "super" | "cmd" | "command" | "super_l" | "meta_l" | "win" | "windows" => {
                "meta".to_string()
            }
            _ => lower,
        }
    }

    fn is_modifier_canonical(canon: &str) -> bool {
        matches!(
            canon,
            "shift"
                | "ctrl"
                | "alt"
                | "meta"
                | "rshift"
                | "shift_r"
                | "rctrl"
                | "ctrl_r"
                | "control_r"
                | "ralt"
                | "alt_r"
                | "super_r"
                | "meta_r"
        )
    }

    /// Records `button` as held down.
    pub fn set_button_down(&mut self, button: ClickButton) {
        if !self.held_buttons.contains(&button) {
            self.held_buttons.push(button);
            self.order.push(HeldInput::Button(button));
        }
    }

    /// Records `button` as released.
    pub fn set_button_up(&mut self, button: ClickButton) {
        self.held_buttons.retain(|b| *b != button);
        self.order
            .retain(|item| !matches!(item, HeldInput::Button(b) if *b == button));
    }

    /// Records `key` as held down (canonicalized).
    pub fn set_key_down(&mut self, key: &str) {
        let canon = Self::canonicalize_key(key);
        if !canon.is_empty() && !self.held_keys.contains(&canon) {
            self.held_keys.push(canon.clone());
            self.order.push(HeldInput::Key(canon));
        }
    }

    /// Records `key` as released (canonicalized).
    pub fn set_key_up(&mut self, key: &str) {
        let canon = Self::canonicalize_key(key);
        self.held_keys.retain(|k| k != &canon);
        self.order
            .retain(|item| !matches!(item, HeldInput::Key(k) if k == &canon));
    }

    /// Drains all held inputs in reverse press order (LIFO) and clears state.
    pub fn drain_lifo(&mut self) -> Vec<HeldInput> {
        self.held_buttons.clear();
        self.held_keys.clear();
        self.order.drain(..).rev().collect()
    }

    /// Returns currently held mouse buttons.
    #[must_use]
    pub fn held_buttons(&self) -> Vec<ClickButton> {
        self.held_buttons.clone()
    }

    /// Returns currently held canonicalized key names.
    #[must_use]
    pub fn held_keys(&self) -> Vec<String> {
        self.held_keys.clone()
    }

    /// Returns `true` if any modifier key is currently held.
    #[must_use]
    pub fn has_held_modifiers(&self) -> bool {
        self.held_keys
            .iter()
            .any(|k| Self::is_modifier_canonical(k))
    }

    /// Drains and returns all held `(buttons, keys)`.
    pub fn take_all_held(&mut self) -> (Vec<ClickButton>, Vec<String>) {
        (
            std::mem::take(&mut self.held_buttons),
            std::mem::take(&mut self.held_keys),
        )
    }
}

/// Captured desktop screenshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screenshot {
    pub mime_type: String,
    pub bytes: Vec<u8>,
    /// Image width in pixels, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Image height in pixels, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

impl Screenshot {
    /// Returns `(width, height)` in pixels.
    ///
    /// Uses `self.width` and `self.height` when both are `Some`, otherwise
    /// parses the PNG IHDR or JPEG SOF0/SOF1/SOF2 header directly from
    /// `self.bytes` without allocating or decoding pixels.
    #[must_use]
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        if let (Some(w), Some(h)) = (self.width, self.height) {
            return Some((w, h));
        }
        parse_image_dimensions(&self.bytes)
    }
}

/// Parses `(width, height)` from a PNG IHDR or JPEG SOF0/SOF1/SOF2 header
/// without allocating or decoding pixels.
#[must_use]
pub fn parse_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte signature + 4-byte chunk len + 4-byte "IHDR" + 4-byte width + 4-byte height
    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() >= 24
        && bytes.get(..8) == Some(PNG_MAGIC.as_slice())
        && bytes.get(12..16) == Some(b"IHDR".as_slice())
    {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (w > 0 && h > 0).then_some((w, h));
    }

    // JPEG: SOI (0xFF 0xD8) followed by markers
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut pos = 2;
        while pos < bytes.len() {
            if bytes[pos] != 0xFF {
                pos += 1;
                continue;
            }
            while pos < bytes.len() && bytes[pos] == 0xFF {
                pos += 1;
            }
            if pos >= bytes.len() {
                break;
            }
            let marker = bytes[pos];
            pos += 1;
            if marker == 0x00 || marker == 0xD9 || marker == 0xDA {
                break;
            }
            if matches!(marker, 0x01 | 0xD0..=0xD8) {
                continue;
            }
            if pos + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
            if seg_len < 2 || pos + seg_len > bytes.len() {
                break;
            }
            if matches!(marker, 0xC0..=0xC2) && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]) as u32;
                return (w > 0 && h > 0).then_some((w, h));
            }
            pos += seg_len;
        }
    }

    None
}

/// Coordinate space expected by a backend's input injector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputCoordSpace {
    #[default]
    LogicalPoints,
    PhysicalPixels,
}

/// Coordinate space of an incoming action or query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordSpace {
    #[default]
    Logical,
    Physical,
    Norm1000,
    Image,
    /// `[0.0..=1000.0]` normalized relative to the active window's bounds.
    WindowNorm,
}

/// Stale-target check policy when `frame_seq` is supplied on pointer actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleMode {
    /// Logical-pt scaled structural check (12 pt half-box, rejects when >30% of pixels differ by >12/ch).
    #[default]
    Structural,
    /// Strict per-pixel check (8 pt half-box, rejects when any pixel differs by >8/ch).
    Strict,
    /// Disable stale-target checking.
    Off,
}

impl FromStr for StaleMode {
    type Err = CuError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "structural" => Ok(Self::Structural),
            "strict" => Ok(Self::Strict),
            "off" => Ok(Self::Off),
            other => Err(CuError::InvalidInput(format!(
                "unsupported stale_mode `{other}`; expected structural, strict, or off"
            ))),
        }
    }
}

/// Semantic cursor shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorShape {
    Arrow,
    Pointer,
    Text,
    Crosshair,
    Grab,
    Resize,
    Wait,
    Unknown,
}

/// Current cursor position and optional shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorState {
    pub x: i32,
    pub y: i32,
    pub coord_space: InputCoordSpace,
    pub shape: Option<CursorShape>,
}

/// Axis-aligned integer rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Focused window metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub title: String,
    pub bounds: Option<Rect>,
    pub focused: bool,
    /// Coordinate space of `bounds` (e.g. `LogicalPoints` on macOS, `PhysicalPixels` on Windows/Linux).
    #[serde(default)]
    pub coord_space: InputCoordSpace,
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub app_name: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Unix epoch timestamp in milliseconds when the owning process started, if known.
    /// Used together with `pid` to detect PID reuse across turns.
    #[serde(default)]
    pub process_start_time_ms: Option<u64>,
}

/// Parses a window identifier given as hexadecimal (`0x`/`0X` prefix) or decimal digits into `u64`.
///
/// Trims ASCII whitespace and rejects empty strings, signs (`+`/`-`), and non-digit characters.
#[must_use]
pub fn parse_window_id_u64(window_id: &str) -> Option<u64> {
    let trimmed = window_id.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return u64::from_str_radix(hex, 16).ok();
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

/// Returns `true` when `wid` and `query` match case-insensitively or parse to the same `u64` window ID.
#[must_use]
pub fn window_id_matches(wid: &str, query: &str) -> bool {
    if wid.eq_ignore_ascii_case(query) {
        return true;
    }
    if let (Some(a), Some(b)) = (parse_window_id_u64(wid), parse_window_id_u64(query)) {
        return a == b;
    }
    false
}

/// Matches a window by `window_id` (exact, or normalized hex ID), exact case-insensitive `title`,
/// or case-insensitive substring on `title` or `app_name`.
#[must_use]
pub fn match_window<'a>(windows: &'a [WindowInfo], id_or_title: &str) -> Option<&'a WindowInfo> {
    let query = id_or_title.trim();
    if query.is_empty() {
        return None;
    }
    if let Some(w) = windows.iter().find(|w| {
        w.window_id
            .as_deref()
            .is_some_and(|id| window_id_matches(id, query))
    }) {
        return Some(w);
    }
    let query_lower = query.to_ascii_lowercase();
    if let Some(w) = windows
        .iter()
        .find(|w| w.title.to_ascii_lowercase() == query_lower)
    {
        return Some(w);
    }
    windows.iter().find(|w| {
        w.title.to_ascii_lowercase().contains(&query_lower)
            || w.app_name
                .as_deref()
                .is_some_and(|app| app.to_ascii_lowercase().contains(&query_lower))
    })
}

/// Logical display geometry and HiDPI scale factor for a captured screen.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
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
    /// Horizontal origin of the display in physical pixels.
    pub physical_origin_x: i32,
    /// Vertical origin of the display in physical pixels.
    pub physical_origin_y: i32,
    /// Display width in physical pixels.
    pub physical_width: u32,
    /// Display height in physical pixels.
    pub physical_height: u32,
    /// Coordinate space expected by the backend's input injector.
    pub input_space: InputCoordSpace,
}

impl DisplayGeometry {
    /// Returns `scale_factor` if finite and positive, otherwise `1.0`.
    #[must_use]
    pub fn effective_scale(&self) -> f32 {
        if self.scale_factor.is_finite() && self.scale_factor > 0.0 {
            self.scale_factor
        } else {
            1.0
        }
    }

    /// Returns `(physical_width, physical_height)` if non-zero, otherwise
    /// derives them from `width_pt`/`height_pt` and `effective_scale()`.
    #[must_use]
    pub fn effective_physical_size(&self) -> (u32, u32) {
        if self.physical_width > 0 && self.physical_height > 0 {
            (self.physical_width, self.physical_height)
        } else {
            let scale = f64::from(self.effective_scale());
            (
                (f64::from(self.width_pt) * scale).round() as u32,
                (f64::from(self.height_pt) * scale).round() as u32,
            )
        }
    }

    /// Constructs a `DisplayGeometry` from physical pixel dimensions at `(0, 0)` with scale `1.0`.
    #[must_use]
    pub fn from_dimensions(width: u32, height: u32) -> Self {
        Self {
            origin_x: 0,
            origin_y: 0,
            width_pt: width,
            height_pt: height,
            scale_factor: 1.0,
            physical_origin_x: 0,
            physical_origin_y: 0,
            physical_width: width,
            physical_height: height,
            input_space: InputCoordSpace::PhysicalPixels,
        }
    }

    /// Converts `(x, y)` in `space` directly to frame-local pixel `(px, py)`
    /// without logical round-trip drift. Returns `None` if outside `[0..frame_w, 0..frame_h]`
    /// or if `img_dims` is missing/zero for `CoordSpace::Image`.
    #[must_use]
    pub fn to_frame_pixel(
        &self,
        x: f64,
        y: f64,
        space: CoordSpace,
        frame_w: u32,
        frame_h: u32,
        img_dims: Option<(u32, u32)>,
    ) -> Option<(u32, u32)> {
        if !x.is_finite() || !y.is_finite() || frame_w == 0 || frame_h == 0 {
            return None;
        }
        let (fx, fy) = match space {
            CoordSpace::Logical => {
                let scale = f64::from(self.effective_scale());
                (
                    (x - f64::from(self.origin_x)) * scale,
                    (y - f64::from(self.origin_y)) * scale,
                )
            }
            CoordSpace::Physical => (
                x - f64::from(self.physical_origin_x),
                y - f64::from(self.physical_origin_y),
            ),
            CoordSpace::Norm1000 => (
                (x / 1000.0) * f64::from(frame_w),
                (y / 1000.0) * f64::from(frame_h),
            ),
            CoordSpace::Image => {
                let (iw, ih) = img_dims?;
                if iw == 0 || ih == 0 {
                    return None;
                }
                (
                    (x / f64::from(iw)) * f64::from(frame_w),
                    (y / f64::from(ih)) * f64::from(frame_h),
                )
            }
            CoordSpace::WindowNorm => return None,
        };
        let px = fx.round();
        let py = fy.round();
        if px < 0.0 || py < 0.0 || px >= f64::from(frame_w) || py >= f64::from(frame_h) {
            return None;
        }
        Some((px as u32, py as u32))
    }

    /// Converts `(x, y)` in `space` directly to backend native `self.input_space`
    /// in `f64` before `.round() as i32`.
    #[must_use]
    pub fn to_input_coords(
        &self,
        x: f64,
        y: f64,
        space: CoordSpace,
        img_dims: Option<(u32, u32)>,
    ) -> (i32, i32) {
        let scale = f64::from(self.effective_scale());
        let (phys_w, phys_h) = self.effective_physical_size();
        let (tx, ty) = match (self.input_space, space) {
            (InputCoordSpace::LogicalPoints, CoordSpace::Logical)
            | (InputCoordSpace::PhysicalPixels, CoordSpace::Physical) => (x, y),
            (InputCoordSpace::LogicalPoints, CoordSpace::Physical) => (
                f64::from(self.origin_x) + (x - f64::from(self.physical_origin_x)) / scale,
                f64::from(self.origin_y) + (y - f64::from(self.physical_origin_y)) / scale,
            ),
            (InputCoordSpace::LogicalPoints, CoordSpace::Norm1000) => (
                f64::from(self.origin_x) + (x / 1000.0) * f64::from(self.width_pt),
                f64::from(self.origin_y) + (y / 1000.0) * f64::from(self.height_pt),
            ),
            (InputCoordSpace::LogicalPoints, CoordSpace::Image) => {
                if let Some((iw, ih)) = img_dims
                    && iw > 0
                    && ih > 0
                {
                    (
                        f64::from(self.origin_x) + (x / f64::from(iw)) * f64::from(self.width_pt),
                        f64::from(self.origin_y) + (y / f64::from(ih)) * f64::from(self.height_pt),
                    )
                } else {
                    (x, y)
                }
            }
            (InputCoordSpace::PhysicalPixels, CoordSpace::Logical) => (
                f64::from(self.physical_origin_x) + (x - f64::from(self.origin_x)) * scale,
                f64::from(self.physical_origin_y) + (y - f64::from(self.origin_y)) * scale,
            ),
            (InputCoordSpace::PhysicalPixels, CoordSpace::Norm1000) => (
                f64::from(self.physical_origin_x) + (x / 1000.0) * f64::from(phys_w),
                f64::from(self.physical_origin_y) + (y / 1000.0) * f64::from(phys_h),
            ),
            (InputCoordSpace::PhysicalPixels, CoordSpace::Image) => {
                if let Some((iw, ih)) = img_dims
                    && iw > 0
                    && ih > 0
                {
                    (
                        f64::from(self.physical_origin_x) + (x / f64::from(iw)) * f64::from(phys_w),
                        f64::from(self.physical_origin_y) + (y / f64::from(ih)) * f64::from(phys_h),
                    )
                } else {
                    (x, y)
                }
            }
            // WindowNorm requires active WindowInfo context via `map_window_norm_to_input`.
            (_, CoordSpace::WindowNorm) => (x, y),
        };
        (tx.round() as i32, ty.round() as i32)
    }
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

/// Post-action visual delta computed between pre-action and post-action frames.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualDiff {
    pub pre_seq: u64,
    pub post_seq: u64,
    pub settled_ms: u64,
    pub changed_anywhere: bool,
    pub changed_ratio: f32,
    pub dirty_rects: Vec<DirtyRect>,
    pub changed_near_target: Option<bool>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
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
    #[serde(default, skip_serializing_if = "is_false")]
    pub editable: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub focused: bool,
}

/// Pruned accessibility tree snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11ySnapshot {
    pub nodes: Vec<A11yNode>,
    pub truncated: bool,
}

fn is_static_text_role(role: &str, editable: bool) -> bool {
    let trimmed = role.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return false;
    }
    let stripped = if let (Some(prefix), Some(rest)) = (trimmed.get(..12), trimmed.get(12..))
        && prefix.eq_ignore_ascii_case("ControlType.")
    {
        rest
    } else if let (Some(prefix), Some(rest)) = (trimmed.get(..2), trimmed.get(2..))
        && prefix.eq_ignore_ascii_case("AX")
    {
        rest
    } else {
        trimmed
    };
    let mut buf = [0u8; 32];
    if stripped.len() > buf.len() {
        return false;
    }
    for (dst, &src) in buf.iter_mut().zip(stripped.as_bytes()) {
        *dst = if src == b' ' || src == b'_' {
            b'-'
        } else {
            src.to_ascii_lowercase()
        };
    }
    let normalized = &buf[..stripped.len()];
    matches!(
        normalized,
        b"static-text"
            | b"statictext"
            | b"label"
            | b"heading"
            | b"caption"
            | b"tooltip"
            | b"description"
            | b"status"
            | b"statusbar"
            | b"status-bar"
            | b"headeritem"
            | b"header-item"
            | b"paragraph"
    ) || (normalized == b"text" && !editable)
}

impl A11ySnapshot {
    /// Returns nearby static text / label snippets within `radius_px` of `(x, y)`,
    /// ordered nearest-first and truncated to `max_chars` Unicode scalar values.
    #[must_use]
    pub fn nearby_text(&self, x: i32, y: i32, radius_px: i32, max_chars: usize) -> Option<String> {
        if radius_px < 0 || max_chars == 0 {
            return None;
        }
        let r = u128::try_from(radius_px).unwrap_or(0);
        let r_sq = r.saturating_mul(r);
        let (px, py) = (i64::from(x), i64::from(y));

        let mut matches: Vec<(u128, usize, String)> = Vec::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if node.w <= 0 || node.h <= 0 || !is_static_text_role(&node.role, node.editable) {
                continue;
            }
            let name = node.name.trim();
            let text = node.text.trim();
            if name.is_empty() && text.is_empty() {
                continue;
            }

            let (x0, y0) = (i64::from(node.x), i64::from(node.y));
            let x1 = x0 + i64::from(node.w);
            let y1 = y0 + i64::from(node.h);
            let dx = if px < x0 {
                x0 - px
            } else if px > x1 {
                px - x1
            } else {
                0
            } as u128;
            let dy = if py < y0 {
                y0 - py
            } else if py > y1 {
                py - y1
            } else {
                0
            } as u128;
            let dist_sq = dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy));
            if dist_sq > r_sq {
                continue;
            }

            let snippet = if text.is_empty() {
                name.to_string()
            } else if name.is_empty() || name == text {
                text.to_string()
            } else {
                format!("{name}: {text}")
            };
            matches.push((dist_sq, idx, snippet));
        }

        if matches.is_empty() {
            return None;
        }
        matches.sort_by_key(|(dist_sq, idx, _)| (*dist_sq, *idx));

        let mut seen: Vec<String> = Vec::new();
        let mut out = String::new();
        let mut used_chars = 0usize;

        for (_, _, snippet) in matches {
            let trimmed = snippet.trim();
            if trimmed.is_empty() || seen.iter().any(|s| s == trimmed) {
                continue;
            }
            seen.push(trimmed.to_string());

            let snip_chars = trimmed.chars().count();
            if out.is_empty() {
                if snip_chars <= max_chars {
                    out.push_str(trimmed);
                    used_chars = snip_chars;
                } else {
                    out.extend(trimmed.chars().take(max_chars));
                    break;
                }
            } else {
                const SEP: &str = " | ";
                const SEP_LEN: usize = 3;
                let remaining = max_chars.saturating_sub(used_chars);
                if remaining <= SEP_LEN {
                    break;
                }
                let room = remaining - SEP_LEN;
                out.push_str(SEP);
                if snip_chars <= room {
                    out.push_str(trimmed);
                    used_chars = used_chars.saturating_add(SEP_LEN + snip_chars);
                } else {
                    out.extend(trimmed.chars().take(room));
                    break;
                }
            }
        }

        if out.is_empty() { None } else { Some(out) }
    }

    /// Returns the most specific focused node (smallest positive-area focused node,
    /// falling back to the first focused node if none have positive bounds).
    #[must_use]
    pub fn focused_node(&self) -> Option<&A11yNode> {
        let mut best: Option<(&A11yNode, u64)> = None;
        for node in &self.nodes {
            if !node.focused || node.w <= 0 || node.h <= 0 {
                continue;
            }
            let area = (i64::from(node.w) as u64).saturating_mul(i64::from(node.h) as u64);
            if best.is_none_or(|(_, best_area)| area <= best_area) {
                best = Some((node, area));
            }
        }
        best.map(|(node, _)| node)
            .or_else(|| self.nodes.iter().find(|n| n.focused))
    }
}

/// Metadata for a single display monitor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    /// Stable backend-assigned monitor identifier (e.g. `"monitor-0"` or `"primary"`).
    pub id: String,
    /// Human-readable monitor or output name.
    pub name: String,
    /// Whether this monitor is the primary display.
    pub is_primary: bool,
    /// Display geometry and coordinate mapping metadata for this monitor.
    pub geometry: DisplayGeometry,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidpi_2x_frame_pixel_and_input_coords() {
        let geom = DisplayGeometry {
            origin_x: 0,
            origin_y: 0,
            width_pt: 1440,
            height_pt: 900,
            scale_factor: 2.0,
            physical_origin_x: 0,
            physical_origin_y: 0,
            physical_width: 2880,
            physical_height: 1800,
            input_space: InputCoordSpace::LogicalPoints,
        };
        assert_eq!(geom.effective_scale(), 2.0);
        assert_eq!(geom.effective_physical_size(), (2880, 1800));
        assert_eq!(
            geom.to_frame_pixel(100.0, 200.0, CoordSpace::Logical, 2880, 1800, None),
            Some((200, 400))
        );
        assert_eq!(
            geom.to_frame_pixel(200.0, 400.0, CoordSpace::Physical, 2880, 1800, None),
            Some((200, 400))
        );
        assert_eq!(
            geom.to_input_coords(200.0, 400.0, CoordSpace::Physical, None),
            (100, 200)
        );
    }

    #[test]
    fn negative_origin_multi_monitor() {
        let geom = DisplayGeometry {
            origin_x: -1920,
            origin_y: 0,
            width_pt: 1920,
            height_pt: 1080,
            scale_factor: 1.0,
            physical_origin_x: -1920,
            physical_origin_y: 0,
            physical_width: 1920,
            physical_height: 1080,
            input_space: InputCoordSpace::PhysicalPixels,
        };
        assert_eq!(
            geom.to_frame_pixel(-960.0, 540.0, CoordSpace::Logical, 1920, 1080, None),
            Some((960, 540))
        );
        assert_eq!(
            geom.to_input_coords(500.0, 500.0, CoordSpace::Norm1000, None),
            (-960, 540)
        );
    }

    #[test]
    fn norm1000_float_precision_and_image_space() {
        let geom = DisplayGeometry::from_dimensions(2880, 1800);
        assert_eq!(
            geom.to_frame_pixel(333.5, 500.0, CoordSpace::Norm1000, 2880, 1800, None),
            Some((960, 900))
        );
        assert_eq!(
            geom.to_frame_pixel(
                720.0,
                450.0,
                CoordSpace::Image,
                2880,
                1800,
                Some((1440, 900))
            ),
            Some((1440, 900))
        );
        assert_eq!(
            geom.to_frame_pixel(720.0, 450.0, CoordSpace::Image, 2880, 1800, None),
            None
        );
        assert_eq!(
            geom.to_frame_pixel(720.0, 450.0, CoordSpace::Image, 2880, 1800, Some((0, 900))),
            None
        );
    }

    #[test]
    fn type_mode_from_str_parses_and_rejects_invalid() {
        assert_eq!(TypeMode::from_str("auto").unwrap(), TypeMode::Auto);
        assert_eq!(TypeMode::from_str(" KEYS ").unwrap(), TypeMode::Keys);
        assert_eq!(
            TypeMode::from_str("Clipboard").unwrap(),
            TypeMode::Clipboard
        );
        assert!(TypeMode::from_str("unknown").is_err());
    }

    #[test]
    fn input_state_canonicalizes_keys_and_releases_all() {
        assert_eq!(InputState::canonicalize_key("Shift"), "shift");
        assert_eq!(InputState::canonicalize_key("lshift"), "shift");
        assert_eq!(InputState::canonicalize_key("Shift_L"), "shift");
        assert_eq!(InputState::canonicalize_key("CTRL"), "ctrl");
        assert_eq!(InputState::canonicalize_key("Control"), "ctrl");
        assert_eq!(InputState::canonicalize_key("control_l"), "ctrl");
        assert_eq!(InputState::canonicalize_key("Alt"), "alt");
        assert_eq!(InputState::canonicalize_key("Option"), "alt");
        assert_eq!(InputState::canonicalize_key("alt_l"), "alt");
        assert_eq!(InputState::canonicalize_key("Meta"), "meta");
        assert_eq!(InputState::canonicalize_key("Super"), "meta");
        assert_eq!(InputState::canonicalize_key("cmd"), "meta");
        assert_eq!(InputState::canonicalize_key("Command"), "meta");
        assert_eq!(InputState::canonicalize_key("super_l"), "meta");
        assert_eq!(InputState::canonicalize_key("  F5 "), "f5");

        let mut state = InputState::default();
        assert!(!state.has_held_modifiers());
        assert!(state.held_buttons().is_empty());
        assert!(state.held_keys().is_empty());

        state.set_key_down("a");
        assert!(!state.has_held_modifiers());
        assert_eq!(state.held_keys(), vec!["a"]);

        state.set_key_down("Control_L");
        state.set_key_down("ctrl"); // deduplicated
        state.set_key_down("Option");
        assert!(state.has_held_modifiers());
        assert_eq!(state.held_keys(), vec!["a", "ctrl", "alt"]);

        state.set_key_up("control");
        assert_eq!(state.held_keys(), vec!["a", "alt"]);
        assert!(state.has_held_modifiers());

        state.set_button_down(ClickButton::Left);
        state.set_button_down(ClickButton::Left); // deduplicated
        state.set_button_down(ClickButton::Right);
        assert_eq!(
            state.held_buttons(),
            vec![ClickButton::Left, ClickButton::Right]
        );

        state.set_button_up(ClickButton::Left);
        assert_eq!(state.held_buttons(), vec![ClickButton::Right]);

        let (buttons, keys) = state.take_all_held();
        assert_eq!(buttons, vec![ClickButton::Right]);
        assert_eq!(keys, vec!["a", "alt"]);
        assert!(state.held_buttons().is_empty());
        assert!(state.held_keys().is_empty());
        assert!(!state.has_held_modifiers());
    }

    #[test]
    fn screenshot_dimensions_from_fields_and_headers() {
        let with_fields = Screenshot {
            mime_type: "image/png".into(),
            bytes: vec![],
            width: Some(1280),
            height: Some(720),
        };
        assert_eq!(with_fields.dimensions(), Some((1280, 720)));

        // Minimal PNG header (24 bytes): 1920x1080
        let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
        png.extend_from_slice(&1920u32.to_be_bytes());
        png.extend_from_slice(&1080u32.to_be_bytes());
        let from_png = Screenshot {
            mime_type: "image/png".into(),
            bytes: png,
            width: None,
            height: None,
        };
        assert_eq!(from_png.dimensions(), Some((1920, 1080)));

        // Minimal JPEG SOF0 header: 640x480
        let jpeg = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, // APP0
            0xFF, 0xC0, 0x00, 0x0B, 0x08, // SOF0, len=11, precision=8
            0x01, 0xE0, // height = 480
            0x02, 0x80, // width = 640
            0x03, 0x01, 0x11, 0x00,
        ];
        assert_eq!(parse_image_dimensions(&jpeg), Some((640, 480)));
        assert_eq!(parse_image_dimensions(b"not-an-image"), None);

        // Corrupt PNG first chunk (not IHDR)
        let mut bad_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bad_png.extend_from_slice(&13u32.to_be_bytes());
        bad_png.extend_from_slice(b"XXXX");
        bad_png.extend_from_slice(&1920u32.to_be_bytes());
        bad_png.extend_from_slice(&1080u32.to_be_bytes());
        assert_eq!(parse_image_dimensions(&bad_png), None);
    }

    #[test]
    fn match_window_priority_and_hex_id() {
        let windows = vec![
            WindowInfo {
                title: "Terminal - bash".to_string(),
                bounds: None,
                focused: false,
                coord_space: InputCoordSpace::PhysicalPixels,
                window_id: Some("0x01a00003".to_string()),
                app_name: Some("gnome-terminal".to_string()),
                pid: Some(1234),
                process_start_time_ms: None,
            },
            WindowInfo {
                title: "Firefox".to_string(),
                bounds: None,
                focused: true,
                coord_space: InputCoordSpace::PhysicalPixels,
                window_id: Some("0x02000001".to_string()),
                app_name: Some("firefox".to_string()),
                pid: Some(5678),
                process_start_time_ms: None,
            },
        ];

        assert!(match_window(&windows, "").is_none());
        assert!(match_window(&windows, "   ").is_none());

        // Normalized hex ID match
        let m = match_window(&windows, "0x1A00003").expect("hex match");
        assert_eq!(m.title, "Terminal - bash");

        // Exact title match (case-insensitive)
        let m = match_window(&windows, "firefox").expect("exact title");
        assert_eq!(m.pid, Some(5678));

        // Substring match on title
        let m = match_window(&windows, "bash").expect("title substring");
        assert_eq!(m.pid, Some(1234));

        // Substring match on app_name
        let m = match_window(&windows, "gnome").expect("app_name substring");
        assert_eq!(m.pid, Some(1234));

        assert!(match_window(&windows, "nonexistent").is_none());
    }

    #[test]
    fn window_info_serde_roundtrip_and_compat() {
        let info = WindowInfo {
            title: "Editor".to_string(),
            bounds: Some(Rect {
                x: 10,
                y: 20,
                width: 800,
                height: 600,
            }),
            focused: true,
            coord_space: InputCoordSpace::PhysicalPixels,
            window_id: Some("0x04000003".to_string()),
            app_name: Some("editor".to_string()),
            pid: Some(42),
            process_start_time_ms: Some(1_700_000_000_123),
        };
        let json = serde_json::to_string(&info).expect("serialize WindowInfo");
        let decoded: WindowInfo = serde_json::from_str(&json).expect("deserialize WindowInfo");
        assert_eq!(decoded, info);

        let legacy = r#"{"title":"Old","bounds":null,"focused":false}"#;
        let decoded_legacy: WindowInfo =
            serde_json::from_str(legacy).expect("deserialize legacy WindowInfo");
        assert_eq!(decoded_legacy.process_start_time_ms, None);
    }

    #[test]
    fn parse_window_id_u64_valid_and_invalid() {
        assert_eq!(parse_window_id_u64("0x04000003"), Some(67_108_867));
        assert_eq!(parse_window_id_u64("0X1a"), Some(0x1a));
        assert_eq!(parse_window_id_u64("12345"), Some(12_345));
        assert_eq!(parse_window_id_u64(" 42 "), Some(42));
        assert_eq!(parse_window_id_u64(""), None);
        assert_eq!(parse_window_id_u64("0x"), None);
        assert_eq!(parse_window_id_u64("+123"), None);
        assert_eq!(parse_window_id_u64("+0x1"), None);
        assert_eq!(parse_window_id_u64("-1"), None);
        assert_eq!(parse_window_id_u64("123; rm -rf /"), None);
    }

    #[test]
    fn match_window_cross_matches_hex_and_decimal_ids() {
        let windows = vec![WindowInfo {
            title: "App".to_string(),
            bounds: None,
            focused: true,
            coord_space: InputCoordSpace::PhysicalPixels,
            window_id: Some("0x04000003".to_string()),
            app_name: None,
            pid: None,
            process_start_time_ms: None,
        }];
        assert!(match_window(&windows, "67108867").is_some());
        assert!(match_window(&windows, "0x4000003").is_some());
    }

    #[test]
    fn monitor_info_serde_round_trip() {
        let info = MonitorInfo {
            id: "monitor-0".to_string(),
            name: "DP-1".to_string(),
            is_primary: true,
            geometry: DisplayGeometry::default(),
        };
        let json = serde_json::to_string(&info).expect("serialize MonitorInfo");
        let decoded: MonitorInfo = serde_json::from_str(&json).expect("deserialize MonitorInfo");
        assert_eq!(decoded, info);
    }

    fn make_a11y_node(
        role: &str,
        name: &str,
        text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> A11yNode {
        A11yNode {
            role: role.to_string(),
            name: name.to_string(),
            text: text.to_string(),
            x,
            y,
            w,
            h,
            editable: false,
            focused: false,
        }
    }

    #[test]
    fn nearby_text_extremes_utf8_statusbar_and_editable_exclusion() {
        let mut editable_text = make_a11y_node("text", "Input", "secret", 10, 10, 40, 20);
        editable_text.editable = true;

        let snap = A11ySnapshot {
            truncated: false,
            nodes: vec![
                editable_text,
                make_a11y_node("statusbar", "Ready", "", 15, 15, 50, 12),
                make_a11y_node("AXStaticText", "", "héllo 🌍", 20, 20, 30, 10),
                make_a11y_node("label", "Far", "", i32::MAX - 10, i32::MAX - 10, 5, 5),
            ],
        };

        // Editable "text" is excluded; statusbar and AXStaticText are included.
        let near = snap.nearby_text(15, 15, 20, 100).expect("nearby text");
        assert_eq!(near, "Ready | héllo 🌍");

        // First-snippet truncation on multibyte UTF-8 boundary without trailing " | ".
        let snap_utf8 = A11ySnapshot {
            truncated: false,
            nodes: vec![
                make_a11y_node("label", "", "héllo 🌍", 0, 0, 20, 10),
                make_a11y_node("label", "", "world", 0, 12, 20, 10),
            ],
        };
        assert_eq!(
            snap_utf8.nearby_text(0, 0, 50, 7).as_deref(),
            Some("héllo 🌍")
        );
        assert_eq!(
            snap_utf8.nearby_text(0, 0, 50, 8).as_deref(),
            Some("héllo 🌍")
        );

        // Extreme i32::MIN / i32::MAX coordinates do not overflow.
        assert!(snap.nearby_text(i32::MIN, i32::MIN, 5, 50).is_none());
        assert_eq!(
            snap.nearby_text(i32::MAX, i32::MAX, 20, 50).as_deref(),
            Some("Far")
        );
    }

    #[test]
    fn focused_node_prefers_smallest_positive_area() {
        let mut container = make_a11y_node("window", "App", "", 0, 0, 800, 600);
        container.focused = true;
        let mut leaf = make_a11y_node("text-field", "Search", "", 20, 20, 200, 30);
        leaf.focused = true;

        let snap = A11ySnapshot {
            truncated: false,
            nodes: vec![container, leaf],
        };
        let focused = snap.focused_node().expect("focused node");
        assert_eq!(focused.name, "Search");

        let empty_snap = A11ySnapshot {
            truncated: false,
            nodes: vec![make_a11y_node("button", "OK", "", 0, 0, 50, 20)],
        };
        assert!(empty_snap.focused_node().is_none());
    }

    #[test]
    fn nearby_text_multibyte_role_and_usize_max_chars_do_not_panic() {
        let snap = A11ySnapshot {
            truncated: false,
            nodes: vec![
                make_a11y_node("€€", "Currency", "", 10, 10, 20, 10),
                make_a11y_node("label", "First", "", 10, 10, 20, 10),
                make_a11y_node("label", "Second", "", 12, 10, 20, 10),
            ],
        };
        assert_eq!(
            snap.nearby_text(10, 10, 50, usize::MAX).as_deref(),
            Some("First | Second")
        );
    }
}
