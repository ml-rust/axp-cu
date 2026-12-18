//! Native Linux X11 screen capture (`GetImage`) and input injection (`XTest`).

use std::time::Duration;

use axp_cu_core::{
    ClickButton, CuError, CuResult, CursorState, DisplayGeometry, ExecResult, InputCoordSpace,
    MonitorInfo, PixelFormat, RawFrame, Rect, WindowInfo,
};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{self, ConnectionExt as _, ImageFormat, ImageOrder, Window};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

const KEYSYM_RETURN: u32 = 0xFF0D;
const KEYSYM_ESCAPE: u32 = 0xFF1B;
const KEYSYM_SHIFT_L: u32 = 0xFFE1;
const DOUBLE_CLICK_DELAY: Duration = Duration::from_millis(50);

/// Maps a normalized X11 key name (from [`crate::input::normalize_x11_key`]) to its X11 keysym.
#[must_use]
pub(crate) fn x11_keysym_from_name(name: &str) -> Option<u32> {
    let sym = match name {
        "Return" => KEYSYM_RETURN,
        "Tab" => 0xFF09,
        "space" => 0x0020,
        "BackSpace" => 0xFF08,
        "Escape" => 0xFF1B,
        "Delete" => 0xFFFF,
        "Insert" => 0xFF63,
        "Home" => 0xFF50,
        "Left" => 0xFF51,
        "Up" => 0xFF52,
        "Right" => 0xFF53,
        "Down" => 0xFF54,
        "Prior" | "Page_Up" => 0xFF55,
        "Next" | "Page_Down" => 0xFF56,
        "End" => 0xFF57,
        "Print" => 0xFF61,
        "Pause" => 0xFF13,
        "Menu" => 0xFF67,
        "Caps_Lock" => 0xFFE5,
        "Num_Lock" => 0xFF7F,
        "Scroll_Lock" => 0xFF14,
        "F1" => 0xFFBE,
        "F2" => 0xFFBF,
        "F3" => 0xFFC0,
        "F4" => 0xFFC1,
        "F5" => 0xFFC2,
        "F6" => 0xFFC3,
        "F7" => 0xFFC4,
        "F8" => 0xFFC5,
        "F9" => 0xFFC6,
        "F10" => 0xFFC7,
        "F11" => 0xFFC8,
        "F12" => 0xFFC9,
        "Shift_L" => KEYSYM_SHIFT_L,
        "Shift_R" => 0xFFE2,
        "Control_L" => 0xFFE3,
        "Control_R" => 0xFFE4,
        "Alt_L" => 0xFFE9,
        "Alt_R" => 0xFFEA,
        "Super_L" => 0xFFEB,
        "Super_R" => 0xFFEC,
        "minus" => 0x002D,
        "equal" => 0x003D,
        "plus" => 0x002B,
        "bracketleft" => 0x005B,
        "bracketright" => 0x005D,
        "backslash" => 0x005C,
        "semicolon" => 0x003B,
        "apostrophe" => 0x0027,
        "comma" => 0x002C,
        "period" => 0x002E,
        "slash" => 0x002F,
        "grave" => 0x0060,
        other => {
            let mut chars = other.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            return x11_keysym_from_char(ch);
        }
    };
    Some(sym)
}

/// Maps a single character to its X11 keysym (printable ASCII, Latin-1, tab, and newline).
#[must_use]
pub(crate) fn x11_keysym_from_char(ch: char) -> Option<u32> {
    match ch {
        '\n' | '\r' => Some(KEYSYM_RETURN),
        '\t' => Some(0xFF09),
        other => {
            let code = u32::from(other);
            if (0x0020..=0x007E).contains(&code) || (0x00A0..=0x00FF).contains(&code) {
                Some(code)
            } else {
                None
            }
        }
    }
}

/// RAII guard that ensures any pressed X11 keycodes are released in reverse order on error or drop.
struct PressedKeysGuard<'a> {
    conn: &'a RustConnection,
    pressed: Vec<u8>,
}

impl<'a> PressedKeysGuard<'a> {
    fn new(conn: &'a RustConnection) -> Self {
        Self {
            conn,
            pressed: Vec::new(),
        }
    }

    fn press(&mut self, keycode: u8) -> CuResult<()> {
        if self.pressed.contains(&keycode) {
            return Ok(());
        }
        self.conn
            .xtest_fake_input(
                xproto::KEY_PRESS_EVENT,
                keycode,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            )
            .map_err(|err| CuError::Transport(format!("XTest key press failed: {err}")))?;
        self.pressed.push(keycode);
        Ok(())
    }

    fn release_all(&mut self) -> CuResult<()> {
        while let Some(keycode) = self.pressed.pop() {
            self.conn
                .xtest_fake_input(
                    xproto::KEY_RELEASE_EVENT,
                    keycode,
                    x11rb::CURRENT_TIME,
                    x11rb::NONE,
                    0,
                    0,
                    0,
                )
                .map_err(|err| CuError::Transport(format!("XTest key release failed: {err}")))?;
        }
        self.conn
            .flush()
            .map_err(|err| CuError::Transport(format!("X11 flush failed: {err}")))?;
        Ok(())
    }
}

impl Drop for PressedKeysGuard<'_> {
    fn drop(&mut self) {
        if self.pressed.is_empty() {
            return;
        }
        while let Some(keycode) = self.pressed.pop() {
            let _ = self.conn.xtest_fake_input(
                xproto::KEY_RELEASE_EVENT,
                keycode,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            );
        }
        let _ = self.conn.flush();
    }
}

/// RAII guard that ensures a pressed X11 mouse button is released on error or drop.
struct PressedButtonGuard<'a> {
    conn: &'a RustConnection,
    button: Option<u8>,
}

impl<'a> PressedButtonGuard<'a> {
    fn press(conn: &'a RustConnection, button_code: u8) -> CuResult<Self> {
        conn.xtest_fake_input(
            xproto::BUTTON_PRESS_EVENT,
            button_code,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        )
        .map_err(|err| CuError::Transport(format!("XTest button press failed: {err}")))?;
        Ok(Self {
            conn,
            button: Some(button_code),
        })
    }

    fn release(mut self) -> CuResult<()> {
        if let Some(button_code) = self.button.take()
            && let Err(err) = self.conn.xtest_fake_input(
                xproto::BUTTON_RELEASE_EVENT,
                button_code,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            )
        {
            self.button = Some(button_code);
            return Err(CuError::Transport(format!(
                "XTest button release failed: {err}"
            )));
        }
        Ok(())
    }
}

impl Drop for PressedButtonGuard<'_> {
    fn drop(&mut self) {
        if let Some(button_code) = self.button.take() {
            let _ = self.conn.xtest_fake_input(
                xproto::BUTTON_RELEASE_EVENT,
                button_code,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            );
            let _ = self.conn.flush();
        }
    }
}

fn keycode_count(min_keycode: u8, max_keycode: u8) -> CuResult<u8> {
    let count_u16 = u16::from(max_keycode)
        .checked_sub(u16::from(min_keycode))
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| CuError::Backend("invalid X11 keycode range".to_string()))?;
    u8::try_from(count_u16)
        .map_err(|_| CuError::Backend("X11 keycode range exceeds u8".to_string()))
}

struct KeyboardMap {
    min_keycode: u8,
    keysyms_per_keycode: usize,
    keysyms: Vec<u32>,
}

impl KeyboardMap {
    /// Looks up `(keycode, needs_shift)` for `keysym`, preferring an unshifted keycode.
    fn lookup(&self, keysym: u32) -> Option<(u8, bool)> {
        if keysym == 0 || self.keysyms_per_keycode == 0 {
            return None;
        }
        let mut shifted_match: Option<(u8, bool)> = None;
        for (idx, chunk) in self.keysyms.chunks(self.keysyms_per_keycode).enumerate() {
            let keycode_u16 = u16::from(self.min_keycode).checked_add(u16::try_from(idx).ok()?)?;
            let keycode = u8::try_from(keycode_u16).ok()?;
            if chunk.first().copied() == Some(keysym) {
                return Some((keycode, false));
            }
            if shifted_match.is_none()
                && (chunk.get(1).copied() == Some(keysym)
                    || ((0x0041..=0x005A).contains(&keysym)
                        && chunk.get(1).copied().unwrap_or(0) == 0
                        && chunk.first().copied() == Some(keysym + 32)))
            {
                shifted_match = Some((keycode, true));
            }
        }
        shifted_match
    }
}

fn is_keycode_pressed(keys: &[u8; 32], keycode: u8) -> bool {
    let byte_idx = usize::from(keycode / 8);
    let bit_mask = 1u8 << (keycode % 8);
    keys.get(byte_idx).is_some_and(|b| (b & bit_mask) != 0)
}

fn button_to_x11_code(button: ClickButton) -> u8 {
    match button {
        ClickButton::Left => 1,
        ClickButton::Middle => 2,
        ClickButton::Right => 3,
    }
}

/// Persistent native X11 client using `x11rb` (`GetImage` + `XTest`).
pub(crate) struct X11Client {
    conn: RustConnection,
    root: Window,
    min_keycode: u8,
    max_keycode: u8,
    has_xfixes: bool,
    keyboard_map: Option<KeyboardMap>,
}

impl X11Client {
    /// Connects to the default X11 display and verifies that the `XTest` extension is available.
    pub(crate) fn connect() -> CuResult<Self> {
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|err| CuError::Transport(format!("X11 connection failed: {err}")))?;

        let setup = conn.setup();
        let screen = setup.roots.get(screen_num).ok_or_else(|| {
            CuError::Backend(format!("X11 screen {screen_num} not found in setup"))
        })?;
        let root = screen.root;
        let min_keycode = setup.min_keycode;
        let max_keycode = setup.max_keycode;

        let has_xtest = conn
            .extension_information(xtest::X11_EXTENSION_NAME)
            .map_err(|err| CuError::Transport(format!("XTest extension query failed: {err}")))?
            .is_some();
        if !has_xtest {
            return Err(CuError::Backend(
                "XTest extension is not available on X11 server".to_string(),
            ));
        }

        let has_xfixes = x11rb::protocol::xfixes::query_version(&conn, 4, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();

        Ok(Self {
            conn,
            root,
            min_keycode,
            max_keycode,
            has_xfixes,
            keyboard_map: None,
        })
    }

    fn drain_mapping_notify(&mut self) {
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            if matches!(ev, x11rb::protocol::Event::MappingNotify(_)) {
                self.keyboard_map = None;
            }
        }
    }

    fn lookup_keysym(&mut self, keysym: u32) -> CuResult<Option<(u8, bool)>> {
        self.drain_mapping_notify();
        if self.keyboard_map.is_none() {
            self.keyboard_map = Some(self.fetch_keyboard_map()?);
        }
        if let Some(found) = self.keyboard_map.as_ref().and_then(|km| km.lookup(keysym)) {
            return Ok(Some(found));
        }
        let refreshed = self.fetch_keyboard_map()?;
        let found = refreshed.lookup(keysym);
        self.keyboard_map = Some(refreshed);
        Ok(found)
    }

    fn sync(&self) -> CuResult<()> {
        self.conn
            .flush()
            .map_err(|err| CuError::Transport(format!("X11 flush failed: {err}")))?;
        self.conn
            .get_input_focus()
            .map_err(|err| CuError::Transport(format!("X11 sync request failed: {err}")))?
            .reply()
            .map_err(|err| CuError::Transport(format!("X11 sync reply failed: {err}")))?;
        Ok(())
    }

    fn fetch_keyboard_map(&self) -> CuResult<KeyboardMap> {
        let count = keycode_count(self.min_keycode, self.max_keycode)?;

        let reply = self
            .conn
            .get_keyboard_mapping(self.min_keycode, count)
            .map_err(|err| {
                CuError::Transport(format!("X11 keyboard mapping request failed: {err}"))
            })?
            .reply()
            .map_err(|err| {
                CuError::Transport(format!("X11 keyboard mapping reply failed: {err}"))
            })?;

        Ok(KeyboardMap {
            min_keycode: self.min_keycode,
            keysyms_per_keycode: usize::from(reply.keysyms_per_keycode),
            keysyms: reply.keysyms,
        })
    }

    fn move_pointer(&self, x: i32, y: i32) -> CuResult<()> {
        let rx = i16::try_from(x)
            .map_err(|_| CuError::InvalidInput(format!("x coordinate {x} out of i16 range")))?;
        let ry = i16::try_from(y)
            .map_err(|_| CuError::InvalidInput(format!("y coordinate {y} out of i16 range")))?;

        self.conn
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                self.root,
                rx,
                ry,
                0,
            )
            .map_err(|err| CuError::Transport(format!("XTest motion failed: {err}")))?;
        Ok(())
    }

    fn click_button_once(&self, button_code: u8) -> CuResult<()> {
        let guard = PressedButtonGuard::press(&self.conn, button_code)?;
        guard.release()
    }

    /// Enumerates active X11 RandR monitors.
    pub(crate) fn list_monitors_x11(&self) -> CuResult<Vec<MonitorInfo>> {
        let reply = self
            .conn
            .randr_get_monitors(self.root, true)
            .map_err(|err| CuError::Transport(format!("X11 RandR GetMonitors failed: {err}")))?
            .reply()
            .map_err(|err| {
                CuError::Transport(format!("X11 RandR GetMonitors reply failed: {err}"))
            })?;

        let mut monitors = Vec::with_capacity(reply.monitors.len());
        for (idx, mon) in reply.monitors.iter().enumerate() {
            let name = self
                .conn
                .get_atom_name(mon.name)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Monitor {idx}"));

            let x = i32::from(mon.x);
            let y = i32::from(mon.y);
            let width = u32::from(mon.width);
            let height = u32::from(mon.height);

            monitors.push(MonitorInfo {
                id: format!("monitor-{idx}"),
                name,
                is_primary: mon.primary,
                geometry: DisplayGeometry {
                    origin_x: x,
                    origin_y: y,
                    width_pt: width,
                    height_pt: height,
                    scale_factor: 1.0,
                    physical_origin_x: x,
                    physical_origin_y: y,
                    physical_width: width,
                    physical_height: height,
                    input_space: InputCoordSpace::PhysicalPixels,
                },
            });
        }

        if !monitors.is_empty() && !monitors.iter().any(|m| m.is_primary) {
            monitors[0].is_primary = true;
        }
        Ok(monitors)
    }

    /// Captures a specific monitor's rectangle as a raw `Bgra8` frame.
    pub(crate) fn capture_monitor_raw_x11(&self, monitor_id: &str) -> CuResult<RawFrame> {
        let monitors = self.list_monitors_x11()?;
        let monitor = monitors
            .into_iter()
            .find(|m| {
                if monitor_id == "primary" {
                    m.is_primary
                } else {
                    m.id == monitor_id
                }
            })
            .ok_or_else(|| CuError::InvalidInput(format!("unknown monitor id: {monitor_id}")))?;

        let x = i16::try_from(monitor.geometry.origin_x)
            .map_err(|_| CuError::Backend("monitor origin_x out of i16 range".to_string()))?;
        let y = i16::try_from(monitor.geometry.origin_y)
            .map_err(|_| CuError::Backend("monitor origin_y out of i16 range".to_string()))?;
        let width = u16::try_from(monitor.geometry.physical_width)
            .map_err(|_| CuError::Backend("monitor width out of u16 range".to_string()))?;
        let height = u16::try_from(monitor.geometry.physical_height)
            .map_err(|_| CuError::Backend("monitor height out of u16 range".to_string()))?;

        self.capture_rect_raw(x, y, width, height, monitor.geometry)
    }

    /// Captures the current root window as a raw `Bgra8` frame.
    pub(crate) fn capture_raw(&self) -> CuResult<RawFrame> {
        let geom = self
            .conn
            .get_geometry(self.root)
            .map_err(|err| CuError::Transport(format!("X11 GetGeometry request failed: {err}")))?
            .reply()
            .map_err(|err| CuError::Transport(format!("X11 GetGeometry reply failed: {err}")))?;

        let width = u32::from(geom.width);
        let height = u32::from(geom.height);
        self.capture_rect_raw(
            0,
            0,
            geom.width,
            geom.height,
            DisplayGeometry {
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
            },
        )
    }

    fn decode_x11_image(
        &self,
        reply: x11rb::protocol::xproto::GetImageReply,
        width: u32,
        height: u32,
        display: DisplayGeometry,
    ) -> CuResult<RawFrame> {
        if self.conn.setup().image_byte_order != ImageOrder::LSB_FIRST {
            return Err(CuError::Backend(
                "unsupported X11 image byte order (expected LSB_FIRST)".to_string(),
            ));
        }

        if reply.depth != 24 && reply.depth != 32 {
            return Err(CuError::Backend(format!(
                "unsupported X11 image depth {} (expected 24 or 32)",
                reply.depth
            )));
        }

        let bits_per_pixel = self
            .conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|fmt| fmt.depth == reply.depth)
            .map(|fmt| fmt.bits_per_pixel);
        if bits_per_pixel != Some(32) {
            return Err(CuError::Backend(format!(
                "unsupported X11 pixmap bits_per_pixel {bits_per_pixel:?} for depth {} (expected 32)",
                reply.depth
            )));
        }

        if let Some(visual) = self
            .conn
            .setup()
            .roots
            .iter()
            .find(|s| s.root == self.root)
            .and_then(|screen| {
                screen
                    .allowed_depths
                    .iter()
                    .find(|d| d.depth == reply.depth)
            })
            .and_then(|depth| depth.visuals.iter().find(|v| v.visual_id == reply.visual))
            && (visual.red_mask, visual.green_mask, visual.blue_mask)
                != (0x00FF_0000, 0x0000_FF00, 0x0000_00FF)
        {
            return Err(CuError::Backend(format!(
                "unsupported X11 visual RGB masks (R=0x{:08x}, G=0x{:08x}, B=0x{:08x})",
                visual.red_mask, visual.green_mask, visual.blue_mask
            )));
        }

        let expected_len = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| CuError::Backend("X11 image buffer size overflow".to_string()))?;

        if reply.data.len() != expected_len {
            return Err(CuError::Backend(format!(
                "unexpected X11 GetImage byte length {} (expected {expected_len})",
                reply.data.len()
            )));
        }

        Ok(RawFrame {
            width,
            height,
            format: PixelFormat::Bgra8,
            bytes: reply.data,
            display: Some(display),
        })
    }

    fn capture_rect_raw(
        &self,
        x: i16,
        y: i16,
        rect_width: u16,
        rect_height: u16,
        display: DisplayGeometry,
    ) -> CuResult<RawFrame> {
        let width = u32::from(rect_width);
        let height = u32::from(rect_height);
        if width == 0 || height == 0 {
            return Err(CuError::Backend(format!(
                "X11 capture rect has zero dimension ({width}x{height})"
            )));
        }

        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                x,
                y,
                rect_width,
                rect_height,
                !0u32,
            )
            .map_err(|err| CuError::Transport(format!("X11 GetImage request failed: {err}")))?
            .reply()
            .map_err(|err| CuError::Transport(format!("X11 GetImage reply failed: {err}")))?;

        self.decode_x11_image(reply, width, height, display)
    }

    /// Captures a specific X11 window as a raw BGRA frame.
    ///
    /// If `GetImage` on the window fails with `BadMatch` (for example, when a window
    /// is partially off-screen on a non-composited X11 server), falls back to capturing
    /// the clipped intersection from the root window, which may include overlapping windows.
    pub(crate) fn capture_window_raw_x11(&self, window_id: &str) -> CuResult<RawFrame> {
        let parsed = axp_cu_core::parse_window_id_u64(window_id)
            .ok_or_else(|| CuError::InvalidInput(format!("invalid X11 window_id: {window_id}")))?;
        let win = u32::try_from(parsed)
            .ok()
            .filter(|&w| w != 0)
            .ok_or_else(|| CuError::InvalidInput(format!("invalid X11 window_id: {window_id}")))?;

        let geom = self
            .conn
            .get_geometry(win)
            .map_err(|err| CuError::Transport(format!("X11 get_geometry failed: {err}")))?
            .reply()
            .map_err(|err| CuError::Backend(format!("X11 get_geometry reply failed: {err}")))?;
        if geom.width == 0 || geom.height == 0 {
            return Err(CuError::Backend(format!(
                "X11 window {window_id} has zero dimension ({}x{})",
                geom.width, geom.height
            )));
        }

        let (origin_x, origin_y) = self
            .conn
            .translate_coordinates(win, self.root, 0, 0)
            .map_err(|err| CuError::Transport(format!("X11 translate_coordinates failed: {err}")))?
            .reply()
            .map_err(|err| {
                CuError::Backend(format!("X11 translate_coordinates reply failed: {err}"))
            })
            .map(|t| (i32::from(t.dst_x), i32::from(t.dst_y)))?;

        let width = u32::from(geom.width);
        let height = u32::from(geom.height);
        let display = DisplayGeometry {
            origin_x,
            origin_y,
            width_pt: width,
            height_pt: height,
            scale_factor: 1.0,
            physical_origin_x: origin_x,
            physical_origin_y: origin_y,
            physical_width: width,
            physical_height: height,
            input_space: InputCoordSpace::PhysicalPixels,
        };

        let cookie = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                win,
                0,
                0,
                geom.width,
                geom.height,
                !0u32,
            )
            .map_err(|err| CuError::Transport(format!("X11 GetImage request failed: {err}")))?;

        match cookie.reply() {
            Ok(reply) => self.decode_x11_image(reply, width, height, display),
            Err(x11rb::errors::ReplyError::X11Error(e))
                if e.error_kind == x11rb::protocol::ErrorKind::Match =>
            {
                let root_geom = self
                    .conn
                    .get_geometry(self.root)
                    .map_err(|err| {
                        CuError::Transport(format!("X11 root get_geometry failed: {err}"))
                    })?
                    .reply()
                    .map_err(|err| {
                        CuError::Backend(format!("X11 root get_geometry reply failed: {err}"))
                    })?;
                let root_w = i32::from(root_geom.width);
                let root_h = i32::from(root_geom.height);
                let clip_x0 = origin_x.max(0);
                let clip_y0 = origin_y.max(0);
                let clip_x1 = origin_x.saturating_add(width as i32).min(root_w);
                let clip_y1 = origin_y.saturating_add(height as i32).min(root_h);
                if clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
                    return Err(CuError::Backend(
                        "window is off-screen or unmapped".to_string(),
                    ));
                }
                let clip_w = (clip_x1 - clip_x0) as u16;
                let clip_h = (clip_y1 - clip_y0) as u16;
                let clip_display = DisplayGeometry {
                    origin_x: clip_x0,
                    origin_y: clip_y0,
                    width_pt: u32::from(clip_w),
                    height_pt: u32::from(clip_h),
                    scale_factor: 1.0,
                    physical_origin_x: clip_x0,
                    physical_origin_y: clip_y0,
                    physical_width: u32::from(clip_w),
                    physical_height: u32::from(clip_h),
                    input_space: InputCoordSpace::PhysicalPixels,
                };
                self.capture_rect_raw(clip_x0 as i16, clip_y0 as i16, clip_w, clip_h, clip_display)
            }
            Err(err) => Err(CuError::Transport(format!(
                "X11 GetImage reply failed: {err}"
            ))),
        }
    }

    pub(crate) fn cursor_state(&self) -> CuResult<Option<CursorState>> {
        let ptr = self
            .conn
            .query_pointer(self.root)
            .map_err(|err| CuError::Transport(format!("X11 query_pointer failed: {err}")))?
            .reply()
            .map_err(|err| CuError::Backend(format!("X11 query_pointer reply failed: {err}")))?;

        if self.has_xfixes {
            let _ = x11rb::protocol::xfixes::get_cursor_image(&self.conn)
                .ok()
                .and_then(|cookie| cookie.reply().ok());
        }

        Ok(Some(CursorState {
            x: i32::from(ptr.root_x),
            y: i32::from(ptr.root_y),
            coord_space: InputCoordSpace::PhysicalPixels,
            shape: None,
        }))
    }

    /// Queries the X11 server keymap to determine whether Escape (`0xFF1B`) is pressed.
    pub(crate) fn is_escape_pressed(&mut self) -> CuResult<bool> {
        let Some((keycode, _)) = self.lookup_keysym(KEYSYM_ESCAPE)? else {
            return Ok(false);
        };
        let reply = self
            .conn
            .query_keymap()
            .map_err(|err| CuError::Transport(format!("X11 query_keymap request failed: {err}")))?
            .reply()
            .map_err(|err| CuError::Transport(format!("X11 query_keymap reply failed: {err}")))?;
        Ok(is_keycode_pressed(&reply.keys, keycode))
    }

    pub(crate) fn active_window(&self) -> CuResult<Option<WindowInfo>> {
        let net_active = self
            .conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .map_err(|err| CuError::Transport(format!("X11 intern_atom failed: {err}")))?
            .reply()
            .map_err(|err| CuError::Backend(format!("X11 intern_atom reply failed: {err}")))?
            .atom;

        let prop = self
            .conn
            .get_property(
                false,
                self.root,
                net_active,
                x11rb::protocol::xproto::AtomEnum::WINDOW,
                0,
                1,
            )
            .map_err(|err| CuError::Transport(format!("X11 get_property failed: {err}")))?
            .reply()
            .map_err(|err| CuError::Backend(format!("X11 get_property reply failed: {err}")))?;

        let Some(win) = prop.value32().and_then(|mut iter| iter.next()) else {
            return Ok(None);
        };
        if win == 0 {
            return Ok(None);
        }

        let net_wm_name = self
            .conn
            .intern_atom(false, b"_NET_WM_NAME")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom);
        let utf8_string = self
            .conn
            .intern_atom(false, b"UTF8_STRING")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom);

        let mut title = String::new();
        if let (Some(name_atom), Some(utf8_atom)) = (net_wm_name, utf8_string)
            && let Ok(cookie) = self
                .conn
                .get_property(false, win, name_atom, utf8_atom, 0, 1024)
            && let Ok(reply) = cookie.reply()
        {
            title = String::from_utf8_lossy(&reply.value).into_owned();
        }
        if title.is_empty()
            && let Ok(cookie) = self.conn.get_property(
                false,
                win,
                x11rb::protocol::xproto::AtomEnum::WM_NAME,
                x11rb::protocol::xproto::AtomEnum::STRING,
                0,
                1024,
            )
            && let Ok(reply) = cookie.reply()
        {
            title = String::from_utf8_lossy(&reply.value).into_owned();
        }

        let bounds = self
            .conn
            .get_geometry(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|geom| {
                let (x, y) = self
                    .conn
                    .translate_coordinates(win, self.root, 0, 0)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map_or((i32::from(geom.x), i32::from(geom.y)), |t| {
                        (i32::from(t.dst_x), i32::from(t.dst_y))
                    });
                Rect {
                    x,
                    y,
                    width: u32::from(geom.width),
                    height: u32::from(geom.height),
                }
            });

        let pid = self
            .conn
            .intern_atom(false, b"_NET_WM_PID")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .and_then(|pid_atom| {
                self.conn
                    .get_property(
                        false,
                        win,
                        pid_atom,
                        x11rb::protocol::xproto::AtomEnum::CARDINAL,
                        0,
                        1,
                    )
                    .ok()
                    .and_then(|c| c.reply().ok())
            })
            .and_then(|prop| prop.value32().and_then(|mut it| it.next()))
            .filter(|&p| p > 0);
        let process_start_time_ms = pid.and_then(crate::backend::process_start_time_ms);

        Ok(Some(WindowInfo {
            title,
            bounds,
            focused: true,
            coord_space: axp_cu_core::InputCoordSpace::PhysicalPixels,
            window_id: Some(format!("0x{win:08x}")),
            app_name: None,
            pid,
            process_start_time_ms,
        }))
    }

    /// Moves the pointer to `(x, y)` via `XTest`.
    pub(crate) fn mouse_move(&self, x: i32, y: i32) -> CuResult<ExecResult> {
        self.move_pointer(x, y)?;
        self.sync()?;
        Ok(ok_exec_result())
    }

    /// Moves the pointer to `(x, y)` and flushes without a blocking `GetInputFocus` round-trip.
    pub(crate) fn flush_motion(&self, x: i32, y: i32) -> CuResult<()> {
        self.move_pointer(x, y)?;
        self.conn
            .flush()
            .map_err(|err| CuError::Transport(format!("X11 flush failed: {err}")))?;
        Ok(())
    }

    /// Moves the pointer by relative `(dx, dy)` via `XTestFakeRelativeMotionEvent`.
    pub(crate) fn mouse_move_rel(&self, dx: i32, dy: i32) -> CuResult<ExecResult> {
        let rdx = i16::try_from(dx)
            .map_err(|_| CuError::InvalidInput(format!("dx delta {dx} out of i16 range")))?;
        let rdy = i16::try_from(dy)
            .map_err(|_| CuError::InvalidInput(format!("dy delta {dy} out of i16 range")))?;

        self.conn
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                1,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                rdx,
                rdy,
                0,
            )
            .map_err(|err| CuError::Transport(format!("XTest relative motion failed: {err}")))?;
        self.sync()?;
        Ok(ok_exec_result())
    }

    /// Moves the pointer to `(x, y)` and presses `button` via `XTest`.
    pub(crate) fn mouse_down(&self, x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
        let button_code = button_to_x11_code(button);
        self.move_pointer(x, y)?;
        self.conn
            .xtest_fake_input(
                xproto::BUTTON_PRESS_EVENT,
                button_code,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            )
            .map_err(|err| CuError::Transport(format!("XTest button press failed: {err}")))?;
        self.sync()?;
        Ok(ok_exec_result())
    }

    /// Moves the pointer to `(x, y)` and releases `button` via `XTest`.
    pub(crate) fn mouse_up(&self, x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
        self.move_pointer(x, y)?;
        self.mouse_up_current(button)
    }

    /// Releases `button` at the current pointer position via `XTest`.
    pub(crate) fn mouse_up_current(&self, button: ClickButton) -> CuResult<ExecResult> {
        let button_code = button_to_x11_code(button);
        self.conn
            .xtest_fake_input(
                xproto::BUTTON_RELEASE_EVENT,
                button_code,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            )
            .map_err(|err| CuError::Transport(format!("XTest button release failed: {err}")))?;
        self.sync()?;
        Ok(ok_exec_result())
    }

    /// Presses and holds `key` via `XTest`.
    pub(crate) fn key_down(&mut self, key: &str) -> CuResult<ExecResult> {
        let normalized = crate::input::normalize_x11_key(key)?;
        let keysym = x11_keysym_from_name(&normalized).ok_or_else(|| {
            CuError::Backend(format!("unmapped X11 keysym for key {normalized:?}"))
        })?;
        let (keycode, _) = self.lookup_keysym(keysym)?.ok_or_else(|| {
            CuError::Backend(format!("X11 keycode not found for keysym 0x{keysym:04x}"))
        })?;
        self.conn
            .xtest_fake_input(
                xproto::KEY_PRESS_EVENT,
                keycode,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            )
            .map_err(|err| CuError::Transport(format!("XTest key press failed: {err}")))?;
        self.sync()?;
        Ok(ok_exec_result())
    }

    /// Releases `key` via `XTest`.
    pub(crate) fn key_up(&mut self, key: &str) -> CuResult<ExecResult> {
        let normalized = crate::input::normalize_x11_key(key)?;
        let keysym = x11_keysym_from_name(&normalized).ok_or_else(|| {
            CuError::Backend(format!("unmapped X11 keysym for key {normalized:?}"))
        })?;
        let (keycode, _) = self.lookup_keysym(keysym)?.ok_or_else(|| {
            CuError::Backend(format!("X11 keycode not found for keysym 0x{keysym:04x}"))
        })?;
        self.conn
            .xtest_fake_input(
                xproto::KEY_RELEASE_EVENT,
                keycode,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            )
            .map_err(|err| CuError::Transport(format!("XTest key release failed: {err}")))?;
        self.sync()?;
        Ok(ok_exec_result())
    }

    /// Moves the pointer to `(x, y)` and performs a single or double click via `XTest`.
    pub(crate) fn click(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
        double: bool,
    ) -> CuResult<ExecResult> {
        let button_code = button_to_x11_code(button);
        self.move_pointer(x, y)?;
        self.click_button_once(button_code)?;
        if double {
            self.conn
                .flush()
                .map_err(|err| CuError::Transport(format!("X11 flush failed: {err}")))?;
            std::thread::sleep(DOUBLE_CLICK_DELAY);
            self.click_button_once(button_code)?;
        }
        self.sync()?;
        Ok(ok_exec_result())
    }

    /// Moves the pointer to `(x, y)` and scrolls `clicks` notches via `XTest`.
    pub(crate) fn scroll(&self, x: i32, y: i32, clicks: i32) -> CuResult<ExecResult> {
        self.move_pointer(x, y)?;
        if clicks != 0 {
            let button_code = if clicks > 0 { 4 } else { 5 };
            for _ in 0..clicks.unsigned_abs() {
                self.click_button_once(button_code)?;
            }
        }
        self.sync()?;
        Ok(ok_exec_result())
    }

    /// Presses and releases a key chord via `XTest` using [`PressedKeysGuard`].
    pub(crate) fn hotkey(&mut self, keys: &[String]) -> CuResult<ExecResult> {
        let mut resolved = Vec::with_capacity(keys.len());
        let mut needs_extra_shift = false;
        let mut has_shift = false;

        for key in keys {
            let normalized = crate::input::normalize_x11_key(key)?;
            if normalized == "Shift_L" || normalized == "Shift_R" {
                has_shift = true;
            }
            let keysym = x11_keysym_from_name(&normalized).ok_or_else(|| {
                CuError::Backend(format!("unmapped X11 keysym for key {normalized:?}"))
            })?;
            let (keycode, needs_shift) = self.lookup_keysym(keysym)?.ok_or_else(|| {
                CuError::Backend(format!("X11 keycode not found for keysym 0x{keysym:04x}"))
            })?;
            if needs_shift {
                needs_extra_shift = true;
            }
            resolved.push(keycode);
        }

        let shift_keycode = if needs_extra_shift && !has_shift {
            let (kc, _) = self.lookup_keysym(KEYSYM_SHIFT_L)?.ok_or_else(|| {
                CuError::Backend("X11 Shift_L keycode not found in keyboard map".to_string())
            })?;
            Some(kc)
        } else {
            None
        };

        let mut guard = PressedKeysGuard::new(&self.conn);
        if let Some(shift_kc) = shift_keycode {
            guard.press(shift_kc)?;
        }
        for keycode in resolved {
            guard.press(keycode)?;
        }
        guard.release_all()?;
        self.sync()?;
        Ok(ok_exec_result())
    }

    /// Types `text` (and optionally `Return`) via `XTest`.
    ///
    /// Resolves every character to a keycode upfront so unmapped characters
    /// (such as emoji or CJK) fail cleanly before any key is pressed.
    pub(crate) fn type_text(&mut self, text: &str, press_enter: bool) -> CuResult<ExecResult> {
        let mut sequence = Vec::with_capacity(text.len().saturating_add(usize::from(press_enter)));
        let mut any_shift = false;

        for ch in text.chars() {
            let keysym = x11_keysym_from_char(ch)
                .ok_or_else(|| CuError::Backend(format!("unmapped X11 keysym for char {ch:?}")))?;
            let (keycode, needs_shift) = self.lookup_keysym(keysym)?.ok_or_else(|| {
                CuError::Backend(format!("X11 keycode not found for char {ch:?}"))
            })?;
            if needs_shift {
                any_shift = true;
            }
            sequence.push((keycode, needs_shift));
        }

        if press_enter {
            let (keycode, needs_shift) = self.lookup_keysym(KEYSYM_RETURN)?.ok_or_else(|| {
                CuError::Backend("X11 Return keycode not found in keyboard map".to_string())
            })?;
            if needs_shift {
                any_shift = true;
            }
            sequence.push((keycode, needs_shift));
        }

        let shift_keycode = if any_shift {
            let (kc, _) = self.lookup_keysym(KEYSYM_SHIFT_L)?.ok_or_else(|| {
                CuError::Backend("X11 Shift_L keycode not found in keyboard map".to_string())
            })?;
            Some(kc)
        } else {
            None
        };

        for (keycode, needs_shift) in sequence {
            let mut guard = PressedKeysGuard::new(&self.conn);
            if needs_shift && let Some(shift_kc) = shift_keycode {
                guard.press(shift_kc)?;
            }
            guard.press(keycode)?;
            guard.release_all()?;
        }

        self.sync()?;
        Ok(ok_exec_result())
    }
}

fn ok_exec_result() -> ExecResult {
    ExecResult {
        status: "ok".to_string(),
        output: String::new(),
        error: String::new(),
        returncode: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LinuxBackend;
    use crate::capture::{DisplayServer, encode_raw_frame_png};

    #[test]
    fn keysym_from_name_covers_modifiers_fkeys_and_navigation() {
        assert_eq!(x11_keysym_from_name("Control_L"), Some(0xFFE3));
        assert_eq!(x11_keysym_from_name("Alt_L"), Some(0xFFE9));
        assert_eq!(x11_keysym_from_name("Shift_L"), Some(0xFFE1));
        assert_eq!(x11_keysym_from_name("Super_L"), Some(0xFFEB));
        assert_eq!(x11_keysym_from_name("Return"), Some(0xFF0D));
        assert_eq!(x11_keysym_from_name("Tab"), Some(0xFF09));
        assert_eq!(x11_keysym_from_name("space"), Some(0x0020));
        assert_eq!(x11_keysym_from_name("BackSpace"), Some(0xFF08));
        assert_eq!(x11_keysym_from_name("Escape"), Some(0xFF1B));
        assert_eq!(x11_keysym_from_name("Delete"), Some(0xFFFF));
        assert_eq!(x11_keysym_from_name("Page_Up"), Some(0xFF55));
        assert_eq!(x11_keysym_from_name("Page_Down"), Some(0xFF56));
        assert_eq!(x11_keysym_from_name("F1"), Some(0xFFBE));
        assert_eq!(x11_keysym_from_name("F12"), Some(0xFFC9));
        assert_eq!(x11_keysym_from_name("a"), Some(u32::from('a')));
        assert_eq!(x11_keysym_from_name("Z"), Some(u32::from('Z')));
        assert_eq!(x11_keysym_from_name("unknown_key"), None);
    }

    #[test]
    fn w3c_keys_resolve_end_to_end_to_x11_keysyms() {
        let cases = [
            ("ArrowUp", 0xFF52),
            ("ArrowDown", 0xFF54),
            ("ArrowLeft", 0xFF51),
            ("ArrowRight", 0xFF53),
            ("Enter", 0xFF0D),
            ("Escape", 0xFF1B),
            ("Spacebar", 0x0020),
            (" ", 0x0020),
            ("PageUp", 0xFF55),
            ("PageDown", 0xFF56),
            ("ContextMenu", 0xFF67),
            ("Control", 0xFFE3),
            ("Meta", 0xFFEB),
            ("primary", 0xFFE3),
            ("AltGraph", 0xFFEA),
            ("OS", 0xFFEB),
            ("CapsLock", 0xFFE5),
            ("NumLock", 0xFF7F),
            ("ScrollLock", 0xFF14),
            ("PrintScreen", 0xFF61),
            ("Pause", 0xFF13),
        ];

        for (raw, expected_sym) in cases {
            let normalized = crate::input::normalize_x11_key(raw).unwrap();
            assert_eq!(
                x11_keysym_from_name(&normalized),
                Some(expected_sym),
                "keysym mismatch for {raw:?} (normalized {normalized:?})"
            );
        }
    }

    #[test]
    fn keysym_from_char_handles_ascii_latin1_and_rejects_emoji() {
        assert_eq!(x11_keysym_from_char(' '), Some(0x0020));
        assert_eq!(x11_keysym_from_char('~'), Some(0x007E));
        assert_eq!(x11_keysym_from_char('\u{00E9}'), Some(0x00E9)); // é
        assert_eq!(x11_keysym_from_char('\n'), Some(0xFF0D));
        assert_eq!(x11_keysym_from_char('\t'), Some(0xFF09));
        assert_eq!(x11_keysym_from_char('🚀'), None);
        assert_eq!(x11_keysym_from_char('中'), None);
    }

    #[test]
    fn encode_raw_frame_png_produces_valid_opaque_png_from_bgra_zero_alpha() {
        // 2x1 BGRA8 frame with alpha = 0 (common for 24-bit X11 ZPixmap)
        let frame = RawFrame {
            width: 2,
            height: 1,
            format: PixelFormat::Bgra8,
            bytes: vec![
                0x10, 0x20, 0x30, 0x00, // pixel 0: B=0x10, G=0x20, R=0x30, A=0
                0x40, 0x50, 0x60, 0x00, // pixel 1: B=0x40, G=0x50, R=0x60, A=0
            ],
            display: Some(DisplayGeometry {
                origin_x: 0,
                origin_y: 0,
                width_pt: 2,
                height_pt: 1,
                scale_factor: 1.0,
                physical_origin_x: 0,
                physical_origin_y: 0,
                physical_width: 2,
                physical_height: 1,
                input_space: InputCoordSpace::PhysicalPixels,
            }),
        };

        let shot = encode_raw_frame_png(&frame).expect("encode PNG");
        assert_eq!(shot.mime_type, "image/png");
        assert!(shot.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let decoded = image::load_from_memory(&shot.bytes)
            .expect("decode PNG")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.get_pixel(0, 0).0, [0x30, 0x20, 0x10, 0xFF]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0x60, 0x50, 0x40, 0xFF]);
    }

    #[test]
    fn keycode_count_rejects_overflow_and_inverted_ranges() {
        assert_eq!(keycode_count(8, 255).expect("standard range"), 248);
        assert_eq!(keycode_count(8, 8).expect("single keycode"), 1);
        assert!(keycode_count(0, 255).is_err());
        assert!(keycode_count(100, 50).is_err());
    }

    #[test]
    fn keyboard_map_lookup_handles_shifted_nosymbol_and_empty() {
        let empty = KeyboardMap {
            min_keycode: 8,
            keysyms_per_keycode: 0,
            keysyms: vec![],
        };
        assert_eq!(empty.lookup(u32::from('a')), None);

        let kmap = KeyboardMap {
            min_keycode: 38,
            keysyms_per_keycode: 2,
            keysyms: vec![
                u32::from('a'),
                0, // NoSymbol: X11 single-keysym case rule maps 'A' -> shifted 'a'
                u32::from('1'),
                u32::from('!'),
            ],
        };
        assert_eq!(kmap.lookup(0), None);
        assert_eq!(kmap.lookup(u32::from('a')), Some((38, false)));
        assert_eq!(kmap.lookup(u32::from('A')), Some((38, true)));
        assert_eq!(kmap.lookup(u32::from('!')), Some((39, true)));
    }

    #[test]
    fn is_keycode_pressed_checks_keymap_bit_and_byte() {
        let mut keys = [0u8; 32];
        assert!(!is_keycode_pressed(&keys, 9));
        // Keycode 9 lives in byte 1 (9 / 8 = 1), bit 1 (9 % 8 = 1 -> 0x02).
        keys[1] = 1 << 1;
        assert!(is_keycode_pressed(&keys, 9));
        assert!(!is_keycode_pressed(&keys, 8));
        assert!(!is_keycode_pressed(&keys, 10));
    }

    #[test]
    fn linux_backend_debug_clone_and_session() {
        let backend = LinuxBackend::with_session(DisplayServer::X11);
        let cloned = backend.clone();
        assert_eq!(cloned.session(), DisplayServer::X11);
        let dbg = format!("{backend:?}");
        assert!(dbg.contains("LinuxBackend"));
        assert!(dbg.contains("X11"));
    }
}
