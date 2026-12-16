//! X11 XInput2 (XI2) physical-vs-synthetic input monitoring.
//!
//! Filters out `XTEST` / virtual slave devices so agent-injected input never
//! triggers user-takeover pauses, while physical mouse/keyboard events are
//! delivered with zero polling overhead.

use std::collections::HashSet;

use axp_cu_core::{CuResult, PhysicalInputEvent, PhysicalInputSubscription};

/// Classifies XI2 devices from `(device_id, name, is_slave)` tuples and returns
/// the set of synthetic/virtual slave device IDs (e.g. `XTEST` or `Virtual`).
#[must_use]
pub fn classify_xi2_devices(devices: &[(u16, String, bool)]) -> HashSet<u16> {
    devices
        .iter()
        .filter(|(_, name, is_slave)| {
            *is_slave && {
                let lower = name.to_ascii_lowercase();
                lower.contains("xtest") || lower.contains("virtual")
            }
        })
        .map(|(id, _, _)| *id)
        .collect()
}

/// Subscribes to XI2 raw physical input events on Linux X11.
///
/// Returns `Ok(None)` when `DISPLAY` is unset, X11 is unavailable (e.g.
/// Wayland-only), or XI2 `< 2.0`.
#[cfg(target_os = "linux")]
pub fn subscribe_xi2_physical_input(
    tx: tokio::sync::mpsc::Sender<PhysicalInputEvent>,
) -> CuResult<Option<PhysicalInputSubscription>> {
    use axp_cu_core::CuError;
    use rustix::event::{PollFd, PollFlags};
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xinput::{self, ConnectionExt as _};

    if std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty()) {
        return Ok(None);
    }

    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return Ok(None);
    };

    let Ok(ver_cookie) = conn.xinput_xi_query_version(2, 0) else {
        return Ok(None);
    };
    let Ok(ver) = ver_cookie.reply() else {
        return Ok(None);
    };
    if ver.major_version < 2 {
        return Ok(None);
    }

    let mut synthetic_devices = query_synthetic_devices(&conn);
    let escape_keycode = resolve_escape_keycode(&conn);

    let root = conn.setup().roots[screen_num].root;
    let mask = xinput::XIEventMask::RAW_MOTION
        | xinput::XIEventMask::RAW_BUTTON_PRESS
        | xinput::XIEventMask::RAW_KEY_PRESS
        | xinput::XIEventMask::RAW_KEY_RELEASE
        | xinput::XIEventMask::HIERARCHY;

    let event_mask = [xinput::EventMask {
        deviceid: u16::from(xinput::Device::ALL_MASTER),
        mask: vec![mask],
    }];

    if conn.xinput_xi_select_events(root, &event_mask).is_err() || conn.flush().is_err() {
        return Ok(None);
    }

    let (stop_rx, stop_tx) =
        std::io::pipe().map_err(|e| CuError::Backend(format!("xi2 pipe failed: {e}")))?;

    let join_handle = std::thread::Builder::new()
        .name("axp-cu-xi2".to_string())
        .spawn(move || {
            let mut escape_held = false;
            loop {
                let mut fds = [
                    PollFd::new(conn.stream(), PollFlags::IN),
                    PollFd::new(&stop_rx, PollFlags::IN),
                ];

                match rustix::event::poll(&mut fds, None) {
                    Ok(_) => {}
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => break,
                }

                if !fds[1].revents().is_empty() {
                    break;
                }

                loop {
                    match conn.poll_for_event() {
                        Ok(Some(Event::XinputRawMotion(ev))) => {
                            if synthetic_devices.contains(&ev.sourceid) {
                                continue;
                            }
                            let (dx, dy) = decode_raw_motion(&ev.valuator_mask, &ev.axisvalues_raw);
                            let _ = tx.try_send(PhysicalInputEvent::MouseMove { dx, dy });
                        }
                        Ok(Some(Event::XinputRawButtonPress(ev))) => {
                            if synthetic_devices.contains(&ev.sourceid) {
                                continue;
                            }
                            let _ = tx.try_send(PhysicalInputEvent::MouseButton {
                                button: ev.detail as u8,
                                pressed: true,
                            });
                        }
                        Ok(Some(Event::XinputRawKeyPress(ev))) => {
                            if synthetic_devices.contains(&ev.sourceid) {
                                continue;
                            }
                            let is_escape = escape_keycode == Some(ev.detail as u8);
                            if is_escape {
                                if escape_held {
                                    continue;
                                }
                                escape_held = true;
                            }
                            let _ = tx.try_send(PhysicalInputEvent::Key {
                                keycode: ev.detail,
                                pressed: true,
                                is_escape,
                            });
                        }
                        Ok(Some(Event::XinputRawKeyRelease(ev))) => {
                            if synthetic_devices.contains(&ev.sourceid) {
                                continue;
                            }
                            if escape_keycode == Some(ev.detail as u8) {
                                escape_held = false;
                                let _ = tx.try_send(PhysicalInputEvent::Key {
                                    keycode: ev.detail,
                                    pressed: false,
                                    is_escape: true,
                                });
                            }
                        }
                        Ok(Some(Event::XinputHierarchy(_))) => {
                            synthetic_devices = query_synthetic_devices(&conn);
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(_) => return,
                    }
                }
            }
        })
        .map_err(|e| CuError::Backend(format!("xi2 thread spawn failed: {e}")))?;

    Ok(Some(PhysicalInputSubscription::new(move || {
        drop(stop_tx);
        let _ = join_handle.join();
    })))
}

#[cfg(target_os = "linux")]
fn query_synthetic_devices<C: x11rb::connection::Connection>(conn: &C) -> HashSet<u16> {
    use x11rb::protocol::xinput::{self, ConnectionExt as _};

    let Ok(cookie) = conn.xinput_xi_query_device(xinput::Device::ALL) else {
        return HashSet::new();
    };
    let Ok(reply) = cookie.reply() else {
        return HashSet::new();
    };

    let devices: Vec<(u16, String, bool)> = reply
        .infos
        .into_iter()
        .map(|info| {
            let is_slave = matches!(
                info.type_,
                xinput::DeviceType::SLAVE_POINTER | xinput::DeviceType::SLAVE_KEYBOARD
            );
            let name = String::from_utf8_lossy(&info.name).into_owned();
            (info.deviceid, name, is_slave)
        })
        .collect();

    classify_xi2_devices(&devices)
}

#[cfg(target_os = "linux")]
fn resolve_escape_keycode<C: x11rb::connection::Connection>(conn: &C) -> Option<u8> {
    use x11rb::protocol::xproto::ConnectionExt as _;

    const XK_ESCAPE: u32 = 0xFF1B;
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let reply = conn
        .get_keyboard_mapping(min_kc, count)
        .ok()?
        .reply()
        .ok()?;
    let syms_per_kc = usize::from(reply.keysyms_per_keycode);
    if syms_per_kc == 0 {
        return None;
    }

    for (idx, chunk) in reply.keysyms.chunks(syms_per_kc).enumerate() {
        if chunk.contains(&XK_ESCAPE) {
            return u8::try_from(usize::from(min_kc) + idx).ok();
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn decode_raw_motion(
    valuator_mask: &[u32],
    valuators: &[x11rb::protocol::xinput::Fp3232],
) -> (f64, f64) {
    let to_f64 = |v: &x11rb::protocol::xinput::Fp3232| {
        f64::from(v.integral) + f64::from(v.frac) / 4_294_967_296.0
    };
    let mask = valuator_mask.first().copied().unwrap_or(0);
    let mut idx = 0usize;
    let dx = if (mask & 0x1) != 0 {
        let v = valuators.get(idx).map_or(0.0, to_f64);
        idx += 1;
        v
    } else {
        0.0
    };
    let dy = if (mask & 0x2) != 0 {
        valuators.get(idx).map_or(0.0, to_f64)
    } else {
        0.0
    };
    (dx, dy)
}

/// Stub for non-Linux targets; always returns `Ok(None)`.
#[cfg(not(target_os = "linux"))]
pub fn subscribe_xi2_physical_input(
    _tx: tokio::sync::mpsc::Sender<PhysicalInputEvent>,
) -> CuResult<Option<PhysicalInputSubscription>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_xi2_devices_filters_xtest_and_virtual_slaves() {
        let devices = vec![
            (2, "Virtual core pointer".to_string(), false),
            (3, "Virtual core keyboard".to_string(), false),
            (4, "Virtual core XTEST pointer".to_string(), true),
            (5, "Virtual core XTEST keyboard".to_string(), true),
            (9, "Logitech USB Optical Mouse".to_string(), true),
            (10, "AT Translated Set 2 keyboard".to_string(), true),
            (11, "Some Virtual Touchpad".to_string(), true),
        ];

        let synthetic = classify_xi2_devices(&devices);
        assert!(synthetic.contains(&4));
        assert!(synthetic.contains(&5));
        assert!(synthetic.contains(&11));
        assert!(!synthetic.contains(&2));
        assert!(!synthetic.contains(&3));
        assert!(!synthetic.contains(&9));
        assert!(!synthetic.contains(&10));
    }

    #[test]
    fn subscribe_xi2_returns_none_when_display_unset() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        // Only assert graceful Ok(None) when DISPLAY is not set in the test env.
        if std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty()) {
            let res = subscribe_xi2_physical_input(tx).expect("should not error");
            assert!(res.is_none());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn decode_raw_motion_y_only_mask_reports_dy() {
        let valuators = [x11rb::protocol::xinput::Fp3232 {
            integral: 12,
            frac: 0,
        }];
        let (dx, dy) = decode_raw_motion(&[0b10], &valuators);
        assert_eq!(dx, 0.0);
        assert_eq!(dy, 12.0);
    }
}
