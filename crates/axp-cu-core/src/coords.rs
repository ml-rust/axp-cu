//! Coordinate mapping helpers.

use crate::error::CuError;
use crate::types::{DisplayGeometry, InputCoordSpace, WindowInfo};

/// Maps `[0.0..=1000.0]` window-normalized coordinates `(x, y)` relative to
/// `win.bounds` into the backend's `geom.input_space` integer coordinates.
///
/// Rejects non-finite or out-of-range (`< 0.0` or `> 1000.0`) coordinates,
/// missing `win.bounds`, or zero-sized window bounds.
pub fn map_window_norm_to_input(
    x: f64,
    y: f64,
    win: &WindowInfo,
    geom: &DisplayGeometry,
) -> Result<(i32, i32), CuError> {
    if !x.is_finite() || !y.is_finite() {
        return Err(CuError::InvalidInput(format!(
            "window_norm coordinates must be finite, got ({x}, {y})"
        )));
    }
    if !(0.0..=1000.0).contains(&x) || !(0.0..=1000.0).contains(&y) {
        return Err(CuError::InvalidInput(format!(
            "window_norm coordinates must be in [0, 1000], got ({x}, {y})"
        )));
    }
    let bounds = win.bounds.ok_or_else(|| {
        CuError::InvalidInput("active window has no bounds for window_norm mapping".to_string())
    })?;
    if bounds.width == 0 || bounds.height == 0 {
        return Err(CuError::InvalidInput(format!(
            "active window has zero-sized bounds ({}x{})",
            bounds.width, bounds.height
        )));
    }

    let raw_x = f64::from(bounds.x) + (x / 1000.0) * f64::from(bounds.width);
    let raw_y = f64::from(bounds.y) + (y / 1000.0) * f64::from(bounds.height);

    let scale = f64::from(geom.effective_scale());
    let (mapped_x, mapped_y) = match (win.coord_space, geom.input_space) {
        (InputCoordSpace::LogicalPoints, InputCoordSpace::LogicalPoints)
        | (InputCoordSpace::PhysicalPixels, InputCoordSpace::PhysicalPixels) => (raw_x, raw_y),
        (InputCoordSpace::LogicalPoints, InputCoordSpace::PhysicalPixels) => {
            (raw_x * scale, raw_y * scale)
        }
        (InputCoordSpace::PhysicalPixels, InputCoordSpace::LogicalPoints) => {
            (raw_x / scale, raw_y / scale)
        }
    };

    Ok((mapped_x.round() as i32, mapped_y.round() as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Rect;

    fn make_geom(input_space: InputCoordSpace, scale_factor: f32) -> DisplayGeometry {
        DisplayGeometry {
            origin_x: 0,
            origin_y: 0,
            width_pt: 1440,
            height_pt: 900,
            scale_factor,
            physical_origin_x: 0,
            physical_origin_y: 0,
            physical_width: (1440.0 * scale_factor) as u32,
            physical_height: (900.0 * scale_factor) as u32,
            input_space,
        }
    }

    fn make_win(coord_space: InputCoordSpace) -> WindowInfo {
        WindowInfo {
            title: "Test".to_string(),
            bounds: Some(Rect {
                x: 100,
                y: 200,
                width: 800,
                height: 600,
            }),
            focused: true,
            coord_space,
            window_id: None,
            app_name: None,
            pid: None,
            process_start_time_ms: None,
        }
    }

    #[test]
    fn same_space_logical() {
        let win = make_win(InputCoordSpace::LogicalPoints);
        let geom = make_geom(InputCoordSpace::LogicalPoints, 2.0);
        assert_eq!(
            map_window_norm_to_input(0.0, 0.0, &win, &geom).unwrap(),
            (100, 200)
        );
        assert_eq!(
            map_window_norm_to_input(500.0, 500.0, &win, &geom).unwrap(),
            (500, 500)
        );
        assert_eq!(
            map_window_norm_to_input(1000.0, 1000.0, &win, &geom).unwrap(),
            (900, 800)
        );
    }

    #[test]
    fn same_space_physical() {
        let win = make_win(InputCoordSpace::PhysicalPixels);
        let geom = make_geom(InputCoordSpace::PhysicalPixels, 2.0);
        assert_eq!(
            map_window_norm_to_input(500.0, 250.0, &win, &geom).unwrap(),
            (500, 350)
        );
    }

    #[test]
    fn mixed_space_logical_to_physical() {
        let win = make_win(InputCoordSpace::LogicalPoints);
        let geom = make_geom(InputCoordSpace::PhysicalPixels, 2.0);
        assert_eq!(
            map_window_norm_to_input(500.0, 500.0, &win, &geom).unwrap(),
            (1000, 1000)
        );
    }

    #[test]
    fn mixed_space_physical_to_logical() {
        let win = make_win(InputCoordSpace::PhysicalPixels);
        let geom = make_geom(InputCoordSpace::LogicalPoints, 2.0);
        assert_eq!(
            map_window_norm_to_input(500.0, 500.0, &win, &geom).unwrap(),
            (250, 250)
        );
    }

    #[test]
    fn rejects_invalid_inputs() {
        let win = make_win(InputCoordSpace::LogicalPoints);
        let geom = make_geom(InputCoordSpace::LogicalPoints, 1.0);
        assert!(map_window_norm_to_input(-1.0, 500.0, &win, &geom).is_err());
        assert!(map_window_norm_to_input(1000.1, 500.0, &win, &geom).is_err());
        assert!(map_window_norm_to_input(f64::NAN, 500.0, &win, &geom).is_err());

        let zero_win = WindowInfo {
            bounds: Some(Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 100,
            }),
            ..win.clone()
        };
        assert!(map_window_norm_to_input(500.0, 500.0, &zero_win, &geom).is_err());
    }
}
