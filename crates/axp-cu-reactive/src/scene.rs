//! Fast pure-Rust structural scene segmentation and candidate saliency weighting.
//!
//! Segments an active window into structural [`UiRegion`]s ([`RegionKind::ForegroundModal`],
//! [`RegionKind::PrimaryContent`], [`RegionKind::Chrome`], [`RegionKind::Peripheral`],
//! [`RegionKind::Background`]), detects dimmed-backdrop foreground modals on a
//! downsampled `32x18` luma grid, inspects visual button borders vs plain headings
//! around OCR bounding boxes, and boosts candidates overlapping [`DirtyRect`]s.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;

use axp_cu_core::{
    CursorState, DirtyRect, DisplayGeometry, InputCoordSpace, PixelFormat, RawFrame, WindowInfo,
};
use serde::{Deserialize, Serialize};

use crate::candidates::{ActionCandidate, CandidateAction, sanitize_prob};
use crate::grounder::BoundingBox;

const GRID_W: usize = 32;
const GRID_H: usize = 18;
const GRID_CELLS: usize = GRID_W * GRID_H;
const BACKDROP_CONTRAST_MIN: f32 = 18.0;

/// Structural UI role of a detected screen region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RegionKind {
    /// Elevated foreground dialog/modal over a dimmed backdrop.
    ForegroundModal,
    /// Main interactive content area of the active window.
    PrimaryContent,
    /// Top browser/application chrome (tabs, address bar, toolbar, titlebar).
    Chrome,
    /// Left/right peripheral strip (sidebar, navigation rail, ad panel).
    Peripheral,
    /// Region outside the active window.
    Background,
}

impl RegionKind {
    const fn tag(self) -> &'static str {
        match self {
            Self::ForegroundModal => "MODAL",
            Self::PrimaryContent => "PRIMARY",
            Self::Chrome => "CHROME",
            Self::Peripheral => "PERIPHERAL",
            Self::Background => "BACKGROUND",
        }
    }
}

/// A structural compartment within the analyzed UI scene.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiRegion {
    /// Stable region identifier (e.g. `"modal"`, `"primary"`, `"chrome"`).
    pub id: String,
    /// Structural classification of this region.
    pub kind: RegionKind,
    /// Region bounding box in physical target coordinates.
    pub bounds: BoundingBox,
    /// Region importance weight in `[0.0, 1.0]`.
    pub importance: f32,
    /// Ordered candidate IDs assigned to this region (descending by weighted prior).
    pub candidate_ids: Vec<String>,
}

/// Tuning parameters for [`analyze_scene`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneConfig {
    /// Top fraction of the active window classified as browser/app chrome.
    pub chrome_top_fraction: f32,
    /// Outer left/right fraction of the active window classified as peripheral.
    pub peripheral_edge_fraction: f32,
    /// Minimum luma gap between an elevated modal card and surround on the `32x18` grid.
    pub modal_contrast_delta: f32,
    /// Minimum fraction of active-window area required for a modal candidate.
    pub modal_min_area_fraction: f32,
    /// Maximum fraction of active-window area allowed for a modal candidate.
    pub modal_max_area_fraction: f32,
    /// Multiplier applied to candidates overlapping a [`DirtyRect`].
    pub dirty_rect_boost: f32,
    /// Multiplier applied to OCR candidates with a detected pill/button border.
    pub border_button_boost: f32,
    /// Multiplier applied to large/tall unbordered heading text inside a modal.
    pub heading_demote: f32,
}

impl Default for SceneConfig {
    fn default() -> Self {
        Self {
            chrome_top_fraction: 0.13,
            peripheral_edge_fraction: 0.24,
            modal_contrast_delta: 28.0,
            modal_min_area_fraction: 0.04,
            modal_max_area_fraction: 0.65,
            dirty_rect_boost: 1.25,
            border_button_boost: 1.25,
            heading_demote: 0.78,
        }
    }
}

/// Borrowed inputs for [`analyze_scene`].
#[derive(Debug, Clone, Default)]
pub struct SceneInput<'a> {
    /// Optional raw screen frame.
    pub frame: Option<&'a RawFrame>,
    /// Dirty rectangles from recent frame deltas.
    pub dirty_rects: &'a [DirtyRect],
    /// Optional active window metadata.
    pub active_window: Option<&'a WindowInfo>,
    /// Optional cursor state.
    pub cursor: Option<&'a CursorState>,
}

/// Segmented scene output containing prioritized regions and re-weighted candidates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiScene {
    /// Structural regions sorted descending by [`UiRegion::importance`].
    pub regions: Vec<UiRegion>,
    /// Input candidates with importance-weighted `prior_confidence`, sorted descending.
    pub candidates: Vec<ActionCandidate>,
    /// Whether an elevated foreground modal over a dimmed backdrop was detected.
    pub modal_detected: bool,
}

impl UiScene {
    /// Returns the highest-importance region, preferring [`RegionKind::ForegroundModal`] when present.
    #[must_use]
    pub fn focus_region(&self) -> Option<&UiRegion> {
        self.regions
            .iter()
            .find(|r| r.kind == RegionKind::ForegroundModal)
            .or_else(|| {
                self.regions
                    .iter()
                    .max_by(|a, b| a.importance.total_cmp(&b.importance))
            })
    }

    /// Formats the scene into concise LLM-friendly compartmented lines, capping
    /// candidates per region to `max_candidates_per_region`.
    #[must_use]
    pub fn to_compact_lines(&self, max_candidates_per_region: usize) -> String {
        let by_id: HashMap<&str, &ActionCandidate> =
            self.candidates.iter().map(|c| (c.id.as_str(), c)).collect();

        let mut out = String::new();
        for region in &self.regions {
            if region.candidate_ids.is_empty() && region.kind != RegionKind::ForegroundModal {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            let x = region.bounds.x.round() as i64;
            let y = region.bounds.y.round() as i64;
            let w = region.bounds.width.round() as i64;
            let h = region.bounds.height.round() as i64;
            let _ = write!(
                out,
                "[{} {:.2} ({x},{y},{w},{h})]",
                region.kind.tag(),
                region.importance
            );

            for cid in region.candidate_ids.iter().take(max_candidates_per_region) {
                if let Some(cand) = by_id.get(cid.as_str()) {
                    out.push(' ');
                    out.push_str(&cand.id);
                    if let Some(label) = cand
                        .label
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        out.push_str(":\"");
                        for ch in label.chars() {
                            match ch {
                                '"' => out.push('\''),
                                '\n' | '\r' => out.push(' '),
                                _ => out.push(ch),
                            }
                        }
                        out.push('"');
                    } else if let Some(role) = cand
                        .role
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let _ = write!(out, ":<{role}>");
                    }
                }
            }
        }
        out
    }
}

/// Analyzes the screen frame, active window, and dirty rectangles to segment the UI into
/// structural [`UiRegion`]s and re-weight [`ActionCandidate::prior_confidence`].
#[must_use]
pub fn analyze_scene(
    input: &SceneInput<'_>,
    mut candidates: Vec<ActionCandidate>,
    config: &SceneConfig,
) -> UiScene {
    let win_bounds = resolve_active_window_bounds(input, &candidates);
    let chrome_frac = sanitize_unit(config.chrome_top_fraction, 0.13);
    let peripheral_frac = sanitize_unit(config.peripheral_edge_fraction, 0.24);

    let frame_view = input.frame.and_then(FrameView::new);
    let modal = frame_view
        .as_ref()
        .and_then(|fv| detect_modal(fv, win_bounds, chrome_frac, config));
    let modal_detected = modal.is_some();

    let (modal_imp, primary_imp, chrome_imp, peripheral_imp, background_imp) = if modal_detected {
        (0.96_f32, 0.30_f32, 0.25_f32, 0.18_f32, 0.12_f32)
    } else {
        (0.0_f32, 0.85_f32, 0.45_f32, 0.35_f32, 0.20_f32)
    };

    let modal_bounds = modal.as_ref().map(|m| m.bounds);
    let modal_surface_luma = modal.as_ref().map(|m| m.surface_luma);

    let mut assigned_kinds: Vec<RegionKind> = Vec::with_capacity(candidates.len());
    for cand in &candidates {
        let kind = classify_candidate(cand, win_bounds, modal_bounds, chrome_frac, peripheral_frac);
        assigned_kinds.push(kind);
    }

    // Compute median height of OCR-derived candidates inside the modal so we can
    // identify tall/large unbordered headings cleanly.
    let modal_text_stats = compute_modal_text_stats(&candidates, &assigned_kinds);

    let (phys_ox, phys_oy) = frame_view
        .as_ref()
        .map_or((0.0_f32, 0.0_f32), |fv| (fv.phys_ox, fv.phys_oy));

    let border_boost = sanitize_factor(config.border_button_boost, 1.25);
    let heading_demote = sanitize_factor(config.heading_demote, 0.78);
    let dirty_boost = sanitize_factor(config.dirty_rect_boost, 1.25);

    for (idx, cand) in candidates.iter_mut().enumerate() {
        let kind = assigned_kinds[idx];
        let region_imp = match kind {
            RegionKind::ForegroundModal => modal_imp,
            RegionKind::PrimaryContent => primary_imp,
            RegionKind::Chrome => chrome_imp,
            RegionKind::Peripheral => peripheral_imp,
            RegionKind::Background => background_imp,
        };

        let mut visual_mod = 1.0_f32;
        if cand.role.is_none()
            && let (Some(bbox), Some(fv)) = (cand.bbox, frame_view.as_ref())
            && fv.contains_bbox_desktop(bbox)
        {
            let card_bg = if kind == RegionKind::ForegroundModal {
                modal_surface_luma
            } else {
                None
            };
            if has_button_border_or_pill(fv, bbox, card_bg) {
                visual_mod *= border_boost;
            } else if kind == RegionKind::ForegroundModal
                && is_heading_like(bbox, modal_bounds, modal_text_stats)
            {
                visual_mod *= heading_demote;
            }
        }

        if overlaps_dirty_rect(cand, input.dirty_rects, phys_ox, phys_oy) {
            visual_mod *= dirty_boost;
        }

        let base_prior = sanitize_prob(cand.prior_confidence);
        cand.prior_confidence = sanitize_prob(base_prior * region_imp * visual_mod);
    }

    // Pair original indices with region assignments before sorting `candidates`.
    let mut id_kind_pairs: Vec<(usize, RegionKind)> =
        assigned_kinds.into_iter().enumerate().collect();
    // Sort indices by descending weighted `prior_confidence` (stable on ties).
    id_kind_pairs.sort_by(|&(ia, _), &(ib, _)| {
        candidates[ib]
            .prior_confidence
            .total_cmp(&candidates[ia].prior_confidence)
    });

    let mut modal_ids = Vec::new();
    let mut primary_ids = Vec::new();
    let mut chrome_ids = Vec::new();
    let mut peripheral_ids = Vec::new();
    let mut background_ids = Vec::new();
    let mut peripheral_bounds_acc = BoundsAccumulator::new();
    let mut background_bounds_acc = BoundsAccumulator::new();

    let mut sorted_candidates = Vec::with_capacity(candidates.len());
    for (orig_idx, kind) in id_kind_pairs {
        let cand = candidates[orig_idx].clone();
        match kind {
            RegionKind::ForegroundModal => modal_ids.push(cand.id.clone()),
            RegionKind::PrimaryContent => primary_ids.push(cand.id.clone()),
            RegionKind::Chrome => chrome_ids.push(cand.id.clone()),
            RegionKind::Peripheral => {
                peripheral_bounds_acc.include(cand.bbox);
                peripheral_ids.push(cand.id.clone());
            }
            RegionKind::Background => {
                background_bounds_acc.include(cand.bbox);
                background_ids.push(cand.id.clone());
            }
        }
        sorted_candidates.push(cand);
    }

    let mut regions = Vec::with_capacity(5);
    if let Some(mb) = modal_bounds {
        regions.push(UiRegion {
            id: "modal".to_string(),
            kind: RegionKind::ForegroundModal,
            bounds: mb,
            importance: modal_imp,
            candidate_ids: modal_ids,
        });
    }

    let chrome_h = win_bounds.height * chrome_frac;
    let primary_x = win_bounds.x + win_bounds.width * peripheral_frac;
    let primary_w = (win_bounds.width * (1.0 - 2.0 * peripheral_frac)).max(0.0);
    let primary_bounds = BoundingBox {
        x: primary_x,
        y: win_bounds.y + chrome_h,
        width: primary_w,
        height: (win_bounds.height - chrome_h).max(0.0),
    };
    regions.push(UiRegion {
        id: "primary".to_string(),
        kind: RegionKind::PrimaryContent,
        bounds: primary_bounds,
        importance: primary_imp,
        candidate_ids: primary_ids,
    });

    regions.push(UiRegion {
        id: "chrome".to_string(),
        kind: RegionKind::Chrome,
        bounds: BoundingBox {
            x: win_bounds.x,
            y: win_bounds.y,
            width: win_bounds.width,
            height: chrome_h,
        },
        importance: chrome_imp,
        candidate_ids: chrome_ids,
    });

    if !peripheral_ids.is_empty() || win_bounds.width > 0.0 {
        let p_bounds = peripheral_bounds_acc.finish().unwrap_or(BoundingBox {
            x: win_bounds.x,
            y: win_bounds.y + chrome_h,
            width: win_bounds.width * peripheral_frac,
            height: (win_bounds.height - chrome_h).max(0.0),
        });
        regions.push(UiRegion {
            id: "peripheral".to_string(),
            kind: RegionKind::Peripheral,
            bounds: p_bounds,
            importance: peripheral_imp,
            candidate_ids: peripheral_ids,
        });
    }

    if !background_ids.is_empty() {
        let bg_bounds = background_bounds_acc.finish().unwrap_or(BoundingBox {
            x: phys_ox,
            y: phys_oy,
            width: input.frame.map_or(0.0, |f| f.width as f32),
            height: input.frame.map_or(0.0, |f| f.height as f32),
        });
        regions.push(UiRegion {
            id: "background".to_string(),
            kind: RegionKind::Background,
            bounds: bg_bounds,
            importance: background_imp,
            candidate_ids: background_ids,
        });
    }

    regions.sort_by(|a, b| b.importance.total_cmp(&a.importance));

    UiScene {
        regions,
        candidates: sorted_candidates,
        modal_detected,
    }
}

fn sanitize_unit(v: f32, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 0.5)
    } else {
        default
    }
}

fn sanitize_factor(v: f32, default: f32) -> f32 {
    if v.is_finite() && v >= 0.0 {
        v
    } else {
        default
    }
}

fn resolve_active_window_bounds(
    input: &SceneInput<'_>,
    candidates: &[ActionCandidate],
) -> BoundingBox {
    if let Some(win) = input.active_window
        && let Some(b) = win.bounds
        && b.width > 0
        && b.height > 0
    {
        let scale = if win.coord_space == InputCoordSpace::LogicalPoints {
            input
                .frame
                .and_then(|f| f.display.as_ref())
                .map(DisplayGeometry::effective_scale)
                .filter(|&s| s.is_finite() && s > 1.0)
                .unwrap_or(1.0)
        } else {
            1.0
        };
        return BoundingBox {
            x: b.x as f32 * scale,
            y: b.y as f32 * scale,
            width: b.width as f32 * scale,
            height: b.height as f32 * scale,
        };
    }

    if let Some(frame) = input.frame {
        let (ox, oy) = frame.display.as_ref().map_or((0.0_f32, 0.0_f32), |d| {
            (d.physical_origin_x as f32, d.physical_origin_y as f32)
        });
        return BoundingBox {
            x: ox,
            y: oy,
            width: frame.width as f32,
            height: frame.height as f32,
        };
    }

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut found = false;
    for cand in candidates {
        if let Some(b) = cand.bbox
            && b.x.is_finite()
            && b.y.is_finite()
            && b.width.is_finite()
            && b.height.is_finite()
            && b.width > 0.0
            && b.height > 0.0
        {
            min_x = min_x.min(b.x);
            min_y = min_y.min(b.y);
            max_x = max_x.max(b.x + b.width);
            max_y = max_y.max(b.y + b.height);
            found = true;
        }
    }
    if found {
        BoundingBox {
            x: min_x,
            y: min_y,
            width: (max_x - min_x).max(0.0),
            height: (max_y - min_y).max(0.0),
        }
    } else {
        BoundingBox {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        }
    }
}

struct BoundsAccumulator {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    any: bool,
}

impl BoundsAccumulator {
    const fn new() -> Self {
        Self {
            min_x: f32::INFINITY,
            min_y: f32::INFINITY,
            max_x: f32::NEG_INFINITY,
            max_y: f32::NEG_INFINITY,
            any: false,
        }
    }

    fn include(&mut self, bbox: Option<BoundingBox>) {
        if let Some(b) = bbox
            && b.x.is_finite()
            && b.y.is_finite()
            && b.width.is_finite()
            && b.height.is_finite()
            && b.width > 0.0
            && b.height > 0.0
        {
            self.min_x = self.min_x.min(b.x);
            self.min_y = self.min_y.min(b.y);
            self.max_x = self.max_x.max(b.x + b.width);
            self.max_y = self.max_y.max(b.y + b.height);
            self.any = true;
        }
    }

    fn finish(self) -> Option<BoundingBox> {
        if self.any {
            Some(BoundingBox {
                x: self.min_x,
                y: self.min_y,
                width: (self.max_x - self.min_x).max(0.0),
                height: (self.max_y - self.min_y).max(0.0),
            })
        } else {
            None
        }
    }
}

fn candidate_center_and_width(cand: &ActionCandidate) -> Option<(f32, f32, f32)> {
    if let Some(b) = cand.bbox
        && b.x.is_finite()
        && b.y.is_finite()
        && b.width.is_finite()
        && b.height.is_finite()
        && b.width > 0.0
        && b.height > 0.0
    {
        return Some((b.x + b.width * 0.5, b.y + b.height * 0.5, b.width));
    }
    match cand.action {
        CandidateAction::Click { x, y }
        | CandidateAction::Type { x, y, .. }
        | CandidateAction::Scroll { x, y, .. }
            if x.is_finite() && y.is_finite() =>
        {
            Some((x, y, 0.0))
        }
        CandidateAction::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
        } if from_x.is_finite() && from_y.is_finite() && to_x.is_finite() && to_y.is_finite() => {
            Some((
                from_x + (to_x - from_x) * 0.5,
                from_y + (to_y - from_y) * 0.5,
                (to_x - from_x).abs(),
            ))
        }
        _ => None,
    }
}

fn classify_candidate(
    cand: &ActionCandidate,
    win: BoundingBox,
    modal: Option<BoundingBox>,
    chrome_frac: f32,
    peripheral_frac: f32,
) -> RegionKind {
    if win.width <= 0.0 || win.height <= 0.0 {
        return RegionKind::PrimaryContent;
    }
    let Some((cx, cy, cw)) = candidate_center_and_width(cand) else {
        return RegionKind::PrimaryContent;
    };

    if cx < win.x || cx > win.x + win.width || cy < win.y || cy > win.y + win.height {
        return RegionKind::Background;
    }

    if let Some(mb) = modal
        && cx >= mb.x
        && cx <= mb.x + mb.width
        && cy >= mb.y
        && cy <= mb.y + mb.height
    {
        return RegionKind::ForegroundModal;
    }

    if cy < win.y + win.height * chrome_frac {
        return RegionKind::Chrome;
    }

    let left_edge = win.x + win.width * peripheral_frac;
    let right_edge = win.x + win.width * (1.0 - peripheral_frac);
    if (cx < left_edge || cx > right_edge) && cw < win.width * 0.35 {
        return RegionKind::Peripheral;
    }

    RegionKind::PrimaryContent
}

struct FrameView<'a> {
    bytes: &'a [u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    bpp: usize,
    phys_ox: f32,
    phys_oy: f32,
}

impl<'a> FrameView<'a> {
    fn new(frame: &'a RawFrame) -> Option<Self> {
        if frame.width == 0 || frame.height == 0 {
            return None;
        }
        let bpp = frame.format.bytes_per_pixel();
        let expected = (frame.width as usize)
            .checked_mul(frame.height as usize)?
            .checked_mul(bpp)?;
        if frame.bytes.len() < expected {
            return None;
        }
        let (phys_ox, phys_oy) = frame.display.as_ref().map_or((0.0_f32, 0.0_f32), |d| {
            (d.physical_origin_x as f32, d.physical_origin_y as f32)
        });
        Some(Self {
            bytes: &frame.bytes,
            width: frame.width,
            height: frame.height,
            format: frame.format,
            bpp,
            phys_ox,
            phys_oy,
        })
    }

    fn luma_at(&self, px: i32, py: i32) -> Option<f32> {
        if px < 0 || py < 0 || px >= self.width as i32 || py >= self.height as i32 {
            return None;
        }
        let idx = (py as usize * self.width as usize + px as usize) * self.bpp;
        let slice = self.bytes.get(idx..idx + self.bpp)?;
        let (r, g, b) = match self.format {
            PixelFormat::Rgb8 | PixelFormat::Rgba8 => (slice[0], slice[1], slice[2]),
            PixelFormat::Bgra8 => (slice[2], slice[1], slice[0]),
        };
        let luma = (77 * u16::from(r) + 150 * u16::from(g) + 29 * u16::from(b)) >> 8;
        Some(f32::from(luma))
    }

    fn contains_bbox_desktop(&self, bbox: BoundingBox) -> bool {
        let lx = bbox.x - self.phys_ox;
        let ly = bbox.y - self.phys_oy;
        lx >= 0.0
            && ly >= 0.0
            && bbox.width > 0.0
            && bbox.height > 0.0
            && lx + bbox.width <= self.width as f32
            && ly + bbox.height <= self.height as f32
    }
}

struct DetectedModal {
    bounds: BoundingBox,
    surface_luma: f32,
}

fn median_f32(vals: &mut [f32]) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(f32::total_cmp);
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        0.5 * (vals[mid - 1] + vals[mid])
    }
}

fn detect_modal(
    fv: &FrameView<'_>,
    win_bounds: BoundingBox,
    chrome_frac: f32,
    config: &SceneConfig,
) -> Option<DetectedModal> {
    // Clip active window to frame-local pixels.
    let lx0 = (win_bounds.x - fv.phys_ox).max(0.0);
    let ly0 = (win_bounds.y - fv.phys_oy).max(0.0);
    let lx1 = (win_bounds.x - fv.phys_ox + win_bounds.width).min(fv.width as f32);
    let ly1 = (win_bounds.y - fv.phys_oy + win_bounds.height).min(fv.height as f32);
    let ww = lx1 - lx0;
    let wh = ly1 - ly0;
    if ww < 32.0 || wh < 18.0 {
        return None;
    }

    let mut grid = [0.0_f32; GRID_CELLS];
    let cell_w = ww / GRID_W as f32;
    let cell_h = wh / GRID_H as f32;

    for gy in 0..GRID_H {
        let cy_base = ly0 + (gy as f32 + 0.5) * cell_h;
        let dy = (cell_h * 0.25).max(0.0);
        for gx in 0..GRID_W {
            let cx_base = lx0 + (gx as f32 + 0.5) * cell_w;
            let dx = (cell_w * 0.25).max(0.0);
            let mut samples = [0.0_f32; 5];
            let mut n = 0usize;
            let pts = [
                (cx_base, cy_base),
                (cx_base - dx, cy_base - dy),
                (cx_base + dx, cy_base - dy),
                (cx_base - dx, cy_base + dy),
                (cx_base + dx, cy_base + dy),
            ];
            for (sx, sy) in pts {
                if let Some(luma) = fv.luma_at(sx.round() as i32, sy.round() as i32) {
                    samples[n] = luma;
                    n += 1;
                }
            }
            if n > 0 {
                grid[gy * GRID_W + gx] = median_f32(&mut samples[..n]);
            }
        }
    }

    let top_gy = ((chrome_frac * GRID_H as f32).ceil() as usize).clamp(1, GRID_H / 3);
    let bot_gy = ((0.88 * GRID_H as f32).floor() as usize).clamp(top_gy + 4, GRID_H - 1);

    // Sample outer columns and top/bottom rows within the interior content band
    // so dark top window chrome and bottom taskbar/player bars do not skew backdrop luma.
    let mut content_samples = Vec::with_capacity(GRID_CELLS);
    for gy in top_gy..bot_gy {
        for gx in 0..GRID_W {
            if gx <= 4 || gx >= GRID_W - 5 || gy == top_gy || gy == bot_gy - 1 {
                content_samples.push(grid[gy * GRID_W + gx]);
            }
        }
    }
    let content_luma = median_f32(&mut content_samples);

    let contrast_delta =
        if config.modal_contrast_delta.is_finite() && config.modal_contrast_delta > 0.0 {
            config.modal_contrast_delta
        } else {
            28.0
        };
    let min_area = sanitize_unit_range(config.modal_min_area_fraction, 0.04, 0.01, 0.5);
    let max_area = sanitize_unit_range(config.modal_max_area_fraction, 0.65, min_area, 0.95);

    let mut best: Option<(f32, DetectedModal)> = None;

    for bright in [true, false] {
        let mut active = [false; GRID_CELLS];
        for gy in top_gy..bot_gy {
            for gx in 1..(GRID_W - 1) {
                let idx = gy * GRID_W + gx;
                let diff = if bright {
                    grid[idx] - content_luma
                } else {
                    content_luma - grid[idx]
                };
                if diff >= contrast_delta {
                    active[idx] = true;
                }
            }
        }

        let mut visited = [false; GRID_CELLS];
        let mut queue = VecDeque::new();

        for start_y in top_gy..bot_gy {
            for start_x in 1..(GRID_W - 1) {
                let start_idx = start_y * GRID_W + start_x;
                if !active[start_idx] || visited[start_idx] {
                    continue;
                }
                visited[start_idx] = true;
                queue.push_back((start_x, start_y));

                let mut min_gx = start_x;
                let mut max_gx = start_x;
                let mut min_gy = start_y;
                let mut max_gy = start_y;
                let mut cell_lumas = Vec::new();

                while let Some((gx, gy)) = queue.pop_front() {
                    min_gx = min_gx.min(gx);
                    max_gx = max_gx.max(gx);
                    min_gy = min_gy.min(gy);
                    max_gy = max_gy.max(gy);
                    cell_lumas.push(grid[gy * GRID_W + gx]);

                    for dy in -1_isize..=1 {
                        for dx in -1_isize..=1 {
                            if dx == 0 && dy == 0 {
                                continue;
                            }
                            let nx = gx as isize + dx;
                            let ny = gy as isize + dy;
                            if nx < 0 || ny < 0 || nx >= GRID_W as isize || ny >= GRID_H as isize {
                                continue;
                            }
                            let ux = nx as usize;
                            let uy = ny as usize;
                            let n_idx = uy * GRID_W + ux;
                            if active[n_idx] && !visited[n_idx] {
                                visited[n_idx] = true;
                                queue.push_back((ux, uy));
                            }
                        }
                    }
                }

                // Island must be strictly interior to the content band.
                if min_gx == 0 || max_gx >= GRID_W - 1 || min_gy < top_gy || max_gy >= bot_gy {
                    continue;
                }

                let bw_cells = max_gx - min_gx + 1;
                let bh_cells = max_gy - min_gy + 1;
                let bbox_area_frac = (bw_cells * bh_cells) as f32 / GRID_CELLS as f32;
                if bbox_area_frac < min_area || bbox_area_frac > max_area {
                    continue;
                }

                // Rectangular compactness: reject irregular blobs / normal non-modal layouts.
                let fill_ratio = cell_lumas.len() as f32 / (bw_cells * bh_cells) as f32;
                if fill_ratio < 0.65 {
                    continue;
                }

                // Must be reasonably centered/interior within the active window.
                let center_x_frac = (min_gx as f32 + max_gx as f32 + 1.0) * 0.5 / GRID_W as f32;
                let center_y_frac = (min_gy as f32 + max_gy as f32 + 1.0) * 0.5 / GRID_H as f32;
                if !(0.18..=0.82).contains(&center_x_frac)
                    || !(0.18..=0.85).contains(&center_y_frac)
                {
                    continue;
                }

                let island_luma = median_f32(&mut cell_lumas);
                if !bright && island_luma >= 128.0 {
                    continue;
                }

                // Check backdrop band immediately around all 4 sides of the island's perimeter.
                let mut perim_all = Vec::new();
                let mut top_band = Vec::new();
                let mut bot_band = Vec::new();
                let mut left_band = Vec::new();
                let mut right_band = Vec::new();

                let py_top = min_gy - 1;
                let py_bot = max_gy + 1;
                let px_left = min_gx - 1;
                let px_right = max_gx + 1;

                for gx in min_gx..=max_gx {
                    let tv = grid[py_top * GRID_W + gx];
                    top_band.push(tv);
                    perim_all.push(tv);
                    let bv = grid[py_bot * GRID_W + gx];
                    bot_band.push(bv);
                    perim_all.push(bv);
                }
                for gy in min_gy..=max_gy {
                    let lv = grid[gy * GRID_W + px_left];
                    left_band.push(lv);
                    perim_all.push(lv);
                    let rv = grid[gy * GRID_W + px_right];
                    right_band.push(rv);
                    perim_all.push(rv);
                }

                let perim_luma = median_f32(&mut perim_all);
                let top_med = median_f32(&mut top_band);
                let bot_med = median_f32(&mut bot_band);
                let left_med = median_f32(&mut left_band);
                let right_med = median_f32(&mut right_band);

                let sign = if bright { 1.0_f32 } else { -1.0_f32 };
                let backdrop_contrast = sign * (island_luma - perim_luma);
                let side_min = BACKDROP_CONTRAST_MIN * 0.8;
                let all_sides_contrast = sign * (island_luma - top_med) >= side_min
                    && sign * (island_luma - bot_med) >= side_min
                    && sign * (island_luma - left_med) >= side_min
                    && sign * (island_luma - right_med) >= side_min;
                if backdrop_contrast < BACKDROP_CONTRAST_MIN || !all_sides_contrast {
                    continue;
                }

                let modal_bounds = BoundingBox {
                    x: fv.phys_ox + lx0 + min_gx as f32 * cell_w,
                    y: fv.phys_oy + ly0 + min_gy as f32 * cell_h,
                    width: bw_cells as f32 * cell_w,
                    height: bh_cells as f32 * cell_h,
                };

                let score = backdrop_contrast * (1.0 + bbox_area_frac);
                let replace = best
                    .as_ref()
                    .is_none_or(|(best_score, _)| score > *best_score);
                if replace {
                    best = Some((
                        score,
                        DetectedModal {
                            bounds: modal_bounds,
                            surface_luma: island_luma,
                        },
                    ));
                }
            }
        }
    }

    best.map(|(_, m)| m)
}

fn sanitize_unit_range(v: f32, default: f32, min: f32, max: f32) -> f32 {
    if v.is_finite() {
        v.clamp(min, max)
    } else {
        default
    }
}

/// Checks whether an OCR text candidate has a coherent horizontal top+bottom border
/// or filled-pill contrast in the 2-6 px band outside its text bounding box.
fn has_button_border_or_pill(
    fv: &FrameView<'_>,
    bbox: BoundingBox,
    card_bg_hint: Option<f32>,
) -> bool {
    let bx = bbox.x - fv.phys_ox;
    let by = bbox.y - fv.phys_oy;
    let bw = bbox.width;
    let bh = bbox.height;
    if bw < 6.0 || bh < 4.0 {
        return false;
    }

    const NUM_X: usize = 9;
    let mut xs = [0_i32; NUM_X];
    for (i, slot) in xs.iter_mut().enumerate() {
        let frac = 0.12 + 0.76 * (i as f32 / (NUM_X - 1) as f32);
        *slot = (bx + bw * frac).round() as i32;
    }

    let top_edge_y = by.round() as i32;
    let bot_edge_y = (by + bh).round() as i32;

    // Method 1: Local coherent horizontal step edge in the immediate border band (top & bottom).
    let has_top_edge = has_coherent_horizontal_edge(fv, &xs, top_edge_y, -6, 1);
    let has_bot_edge = has_coherent_horizontal_edge(fv, &xs, bot_edge_y, -1, 6);
    if has_top_edge && has_bot_edge {
        return true;
    }

    // Method 2: Filled-pill contrast against the surrounding card/region luma at 2-5 px outside text.
    if let Some(bg_luma) = card_bg_hint {
        let top_pill = has_coherent_strip_contrast(fv, &xs, top_edge_y, -5, -2, bg_luma);
        let bot_pill = has_coherent_strip_contrast(fv, &xs, bot_edge_y, 2, 5, bg_luma);
        if top_pill && bot_pill {
            return true;
        }
    }

    false
}

fn has_coherent_horizontal_edge(
    fv: &FrameView<'_>,
    xs: &[i32],
    anchor_y: i32,
    d_start: i32,
    d_end: i32,
) -> bool {
    for d in d_start..=d_end {
        let y = anchor_y + d;
        // Require stronger horizontal coverage if sampling directly on the box edge (d in -1..=0)
        // so normal text glyphs with inter-letter gaps do not false-trigger.
        let required_frac = if (-1..=0).contains(&d) { 0.85 } else { 0.65 };

        let mut row_vals = [0.0_f32; 9];
        let mut diff_prev = 0usize;
        let mut diff_next = 0usize;
        let mut count = 0usize;

        for &px in xs {
            if let Some(cur) = fv.luma_at(px, y) {
                row_vals[count] = cur;
                count += 1;
                if let Some(prev) = fv.luma_at(px, y - 2)
                    && (cur - prev).abs() >= 18.0
                {
                    diff_prev += 1;
                }
                if let Some(next) = fv.luma_at(px, y + 2)
                    && (cur - next).abs() >= 18.0
                {
                    diff_next += 1;
                }
            }
        }
        if count < 5 {
            continue;
        }
        let max_diff = diff_prev.max(diff_next);
        if (max_diff as f32 / count as f32) < required_frac {
            continue;
        }
        // Check that pixels along the horizontal border/fill have coherent luma (low spread).
        let (min_v, max_v) = row_vals[..count]
            .iter()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &v| {
                (lo.min(v), hi.max(v))
            });
        if max_v - min_v <= 40.0 {
            return true;
        }
    }
    false
}

fn has_coherent_strip_contrast(
    fv: &FrameView<'_>,
    xs: &[i32],
    anchor_y: i32,
    d_start: i32,
    d_end: i32,
    bg_luma: f32,
) -> bool {
    for d in d_start..=d_end {
        let y = anchor_y + d;
        let mut row_vals = [0.0_f32; 9];
        let mut contrast_hits = 0usize;
        let mut count = 0usize;
        for &px in xs {
            if let Some(cur) = fv.luma_at(px, y) {
                row_vals[count] = cur;
                count += 1;
                if (cur - bg_luma).abs() >= 20.0 {
                    contrast_hits += 1;
                }
            }
        }
        if count < 5 {
            continue;
        }
        if (contrast_hits as f32 / count as f32) >= 0.65 {
            let (min_v, max_v) = row_vals[..count]
                .iter()
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &v| {
                    (lo.min(v), hi.max(v))
                });
            if max_v - min_v <= 40.0 {
                return true;
            }
        }
    }
    false
}

#[derive(Clone, Copy)]
struct ModalTextStats {
    median_height: f32,
    min_height: f32,
    count: usize,
}

fn compute_modal_text_stats(
    candidates: &[ActionCandidate],
    kinds: &[RegionKind],
) -> ModalTextStats {
    let mut heights: Vec<f32> = candidates
        .iter()
        .zip(kinds.iter())
        .filter(|(c, k)| **k == RegionKind::ForegroundModal && c.role.is_none())
        .filter_map(|(c, _)| c.bbox.map(|b| b.height))
        .filter(|h| h.is_finite() && *h > 0.0)
        .collect();

    if heights.is_empty() {
        return ModalTextStats {
            median_height: 0.0,
            min_height: 0.0,
            count: 0,
        };
    }

    let min_height = heights.iter().copied().fold(f32::INFINITY, f32::min);
    let median_height = median_f32(&mut heights);
    ModalTextStats {
        median_height,
        min_height,
        count: heights.len(),
    }
}

fn is_heading_like(
    bbox: BoundingBox,
    modal_bounds: Option<BoundingBox>,
    stats: ModalTextStats,
) -> bool {
    if stats.count >= 2
        && bbox.height > stats.min_height * 1.12
        && bbox.height >= stats.median_height
    {
        return true;
    }
    if let Some(mb) = modal_bounds {
        return bbox.height >= (mb.height * 0.13).max(14.0);
    }
    false
}

fn overlaps_dirty_rect(
    cand: &ActionCandidate,
    dirty_rects: &[DirtyRect],
    phys_ox: f32,
    phys_oy: f32,
) -> bool {
    if dirty_rects.is_empty() {
        return false;
    }
    if let Some(b) = cand.bbox
        && b.x.is_finite()
        && b.y.is_finite()
        && b.width.is_finite()
        && b.height.is_finite()
        && b.width > 0.0
        && b.height > 0.0
    {
        return dirty_rects.iter().any(|dr| {
            if dr.width == 0 || dr.height == 0 {
                return false;
            }
            let dx0 = phys_ox + dr.x as f32;
            let dy0 = phys_oy + dr.y as f32;
            let dx1 = dx0 + dr.width as f32;
            let dy1 = dy0 + dr.height as f32;
            b.x < dx1 && b.x + b.width > dx0 && b.y < dy1 && b.y + b.height > dy0
        });
    }

    if let Some((cx, cy, _)) = candidate_center_and_width(cand) {
        return dirty_rects.iter().any(|dr| {
            if dr.width == 0 || dr.height == 0 {
                return false;
            }
            let dx0 = phys_ox + dr.x as f32;
            let dy0 = phys_oy + dr.y as f32;
            let dx1 = dx0 + dr.width as f32;
            let dy1 = dy0 + dr.height as f32;
            cx >= dx0 && cx <= dx1 && cy >= dy0 && cy <= dy1
        });
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidates::{CandidateSource, PolicyState};
    use crate::policy::{ActionPolicy, LabelMatchPolicy};

    fn make_rgb_frame(width: u32, height: u32, fill: [u8; 3]) -> RawFrame {
        let mut bytes = Vec::with_capacity(width as usize * height as usize * 3);
        for _ in 0..(width as usize * height as usize) {
            bytes.extend_from_slice(&fill);
        }
        RawFrame {
            width,
            height,
            format: PixelFormat::Rgb8,
            bytes,
            display: None,
        }
    }

    fn fill_rect(frame: &mut RawFrame, x: u32, y: u32, w: u32, h: u32, color: [u8; 3]) {
        let x1 = (x + w).min(frame.width);
        let y1 = (y + h).min(frame.height);
        for py in y..y1 {
            for px in x..x1 {
                let idx = (py as usize * frame.width as usize + px as usize) * 3;
                frame.bytes[idx..idx + 3].copy_from_slice(&color);
            }
        }
    }

    fn stroke_rect(frame: &mut RawFrame, x: u32, y: u32, w: u32, h: u32, color: [u8; 3]) {
        if w == 0 || h == 0 {
            return;
        }
        fill_rect(frame, x, y, w, 1, color);
        fill_rect(frame, x, y + h - 1, w, 1, color);
        fill_rect(frame, x, y, 1, h, color);
        fill_rect(frame, x + w - 1, y, 1, h, color);
    }

    fn draw_fake_text_strokes(
        frame: &mut RawFrame,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        color: [u8; 3],
    ) {
        let x1 = (x + w).min(frame.width);
        let y1 = (y + h).min(frame.height);
        for py in (y + 1)..y1.saturating_sub(1) {
            for px in (x + 1)..x1.saturating_sub(1) {
                // Sparse glyph-like vertical strokes (40% density) so it mimics real text.
                if (px - x) % 5 < 2 {
                    let idx = (py as usize * frame.width as usize + px as usize) * 3;
                    frame.bytes[idx..idx + 3].copy_from_slice(&color);
                }
            }
        }
    }

    fn make_ocr_candidate(
        id: &str,
        label: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        prior: f32,
    ) -> ActionCandidate {
        ActionCandidate {
            id: id.to_string(),
            action: CandidateAction::Click {
                x: x + w * 0.5,
                y: y + h * 0.5,
            },
            source: CandidateSource::Visual,
            role: None,
            label: Some(label.to_string()),
            bbox: Some(BoundingBox {
                x,
                y,
                width: w,
                height: h,
            }),
            prior_confidence: prior,
        }
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = std::pin::pin!(fut);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("test future unexpectedly returned Pending"),
        }
    }

    #[test]
    fn detects_modal_and_ranks_modal_button_above_dimmed_bg_and_ad() {
        // 320x180 dimmed 2048 game (luma ~85) + top chrome + dark sidebar ad (luma ~40)
        // + bright centered "New Game" modal card (luma ~235).
        let mut frame = make_rgb_frame(320, 180, [85, 85, 85]);
        // Top chrome (13% of 180 = ~23px)
        fill_rect(&mut frame, 0, 0, 320, 23, [50, 50, 50]);
        // Left sidebar ad (24% of 320 = ~76px)
        fill_rect(&mut frame, 0, 23, 76, 157, [40, 40, 40]);
        // Centered modal card (140x100 = 24.3% area)
        fill_rect(&mut frame, 90, 40, 140, 100, [235, 235, 235]);

        // Plain heading "New Game" directly on bright card (no border, taller text)
        draw_fake_text_strokes(&mut frame, 115, 48, 90, 16, [30, 30, 30]);

        // "Start New Game" dark-filled pill button
        fill_rect(&mut frame, 105, 76, 110, 20, [45, 45, 45]);
        draw_fake_text_strokes(&mut frame, 113, 80, 94, 12, [240, 240, 240]);

        // "Cancel" outlined pill button
        stroke_rect(&mut frame, 125, 108, 70, 20, [60, 60, 60]);
        draw_fake_text_strokes(&mut frame, 133, 112, 54, 12, [40, 40, 40]);

        let candidates = vec![
            make_ocr_candidate("ocr:bg_new_game", "New Game", 185.0, 25.0, 52.0, 12.0, 0.90),
            make_ocr_candidate("ocr:ad_trade", "Trade Now", 12.0, 88.0, 50.0, 12.0, 0.92),
            make_ocr_candidate(
                "ocr:modal_heading",
                "New Game",
                115.0,
                48.0,
                90.0,
                16.0,
                0.90,
            ),
            make_ocr_candidate(
                "ocr:start_btn",
                "Start New Game",
                113.0,
                80.0,
                94.0,
                12.0,
                0.85,
            ),
            make_ocr_candidate("ocr:cancel_btn", "Cancel", 133.0, 112.0, 54.0, 12.0, 0.80),
        ];

        let input = SceneInput {
            frame: Some(&frame),
            dirty_rects: &[],
            active_window: None,
            cursor: None,
        };
        let scene = analyze_scene(&input, candidates, &SceneConfig::default());

        assert!(
            scene.modal_detected,
            "expected dimmed-backdrop modal to be detected"
        );
        assert_eq!(
            scene.focus_region().expect("focus region").kind,
            RegionKind::ForegroundModal
        );

        let start = scene
            .candidates
            .iter()
            .find(|c| c.id == "ocr:start_btn")
            .expect("start btn");
        let heading = scene
            .candidates
            .iter()
            .find(|c| c.id == "ocr:modal_heading")
            .expect("modal heading");
        let dimmed = scene
            .candidates
            .iter()
            .find(|c| c.id == "ocr:bg_new_game")
            .expect("dimmed bg");
        let ad = scene
            .candidates
            .iter()
            .find(|c| c.id == "ocr:ad_trade")
            .expect("ad");
        let cancel = scene
            .candidates
            .iter()
            .find(|c| c.id == "ocr:cancel_btn")
            .expect("cancel");

        assert_eq!(scene.candidates[0].id, "ocr:start_btn");
        assert!(start.prior_confidence > heading.prior_confidence);
        assert!(start.prior_confidence > dimmed.prior_confidence);
        assert!(start.prior_confidence > ad.prior_confidence);
        assert!(cancel.prior_confidence > heading.prior_confidence);

        let policy = LabelMatchPolicy::new();
        let state = PolicyState::new("Start New Game");
        let dec = block_on(policy.decide(&state, &scene.candidates)).expect("decide");
        assert_eq!(dec.escalate_prob, 0.0);
        assert_eq!(
            dec.top_action().map(|a| a.candidate_id.as_str()),
            Some("ocr:start_btn")
        );
    }

    #[test]
    fn classifies_chrome_primary_and_peripheral_without_modal() {
        // Normal browser window: dark chrome, dark left sidebar, bright 2048 page + darker game board.
        let mut frame = make_rgb_frame(320, 180, [245, 243, 236]);
        fill_rect(&mut frame, 0, 0, 320, 23, [48, 52, 58]);
        fill_rect(&mut frame, 0, 23, 76, 157, [38, 40, 44]);
        // Centered 2048 board (darker than page background, NOT a bright foreground modal)
        fill_rect(&mut frame, 110, 46, 110, 100, [187, 173, 160]);

        let candidates = vec![
            make_ocr_candidate("ocr:tab", "2048 Game", 20.0, 6.0, 60.0, 12.0, 0.90),
            make_ocr_candidate("ocr:sidebar", "Leaderboard", 10.0, 70.0, 52.0, 12.0, 0.90),
            make_ocr_candidate("ocr:new_game", "New Game", 150.0, 30.0, 60.0, 12.0, 0.90),
        ];

        let input = SceneInput {
            frame: Some(&frame),
            dirty_rects: &[],
            active_window: None,
            cursor: None,
        };
        let scene = analyze_scene(&input, candidates, &SceneConfig::default());

        assert!(!scene.modal_detected, "normal page must not trigger modal");
        assert_eq!(
            scene.focus_region().expect("focus region").kind,
            RegionKind::PrimaryContent
        );

        let primary = scene
            .regions
            .iter()
            .find(|r| r.kind == RegionKind::PrimaryContent)
            .expect("primary");
        let chrome = scene
            .regions
            .iter()
            .find(|r| r.kind == RegionKind::Chrome)
            .expect("chrome");
        let peripheral = scene
            .regions
            .iter()
            .find(|r| r.kind == RegionKind::Peripheral)
            .expect("peripheral");

        assert_eq!(primary.candidate_ids, vec!["ocr:new_game"]);
        assert_eq!(chrome.candidate_ids, vec!["ocr:tab"]);
        assert_eq!(peripheral.candidate_ids, vec!["ocr:sidebar"]);
        assert_eq!(scene.candidates[0].id, "ocr:new_game");
    }

    #[test]
    fn dirty_rect_boosts_newly_changed_candidate() {
        let frame = make_rgb_frame(320, 180, [240, 240, 240]);
        let candidates = vec![
            make_ocr_candidate("ocr:old", "Apply", 110.0, 70.0, 50.0, 14.0, 0.75),
            make_ocr_candidate("ocr:fresh", "Confirm", 170.0, 70.0, 60.0, 14.0, 0.75),
        ];
        let dirty = [DirtyRect {
            x: 165,
            y: 65,
            width: 70,
            height: 24,
        }];
        let input = SceneInput {
            frame: Some(&frame),
            dirty_rects: &dirty,
            active_window: None,
            cursor: None,
        };
        let scene = analyze_scene(&input, candidates, &SceneConfig::default());

        assert!(!scene.modal_detected);
        assert_eq!(scene.candidates[0].id, "ocr:fresh");
        assert!(scene.candidates[0].prior_confidence > scene.candidates[1].prior_confidence);
    }

    #[test]
    fn compact_lines_formats_compartments() {
        let mut frame = make_rgb_frame(320, 180, [85, 85, 85]);
        fill_rect(&mut frame, 0, 0, 320, 23, [50, 50, 50]);
        fill_rect(&mut frame, 90, 40, 140, 100, [235, 235, 235]);

        let candidates = vec![
            make_ocr_candidate("m1", "One", 110.0, 50.0, 40.0, 12.0, 0.95),
            make_ocr_candidate("m2", "Two", 110.0, 66.0, 40.0, 12.0, 0.90),
            make_ocr_candidate("m3", "Three", 110.0, 82.0, 40.0, 12.0, 0.85),
            make_ocr_candidate("m4", "Four", 110.0, 98.0, 40.0, 12.0, 0.80),
            make_ocr_candidate("m5", "Five", 110.0, 114.0, 40.0, 12.0, 0.75),
            make_ocr_candidate("p1", "Board", 250.0, 50.0, 40.0, 12.0, 0.90),
            make_ocr_candidate("c1", "Address", 100.0, 6.0, 80.0, 12.0, 0.90),
        ];

        let input = SceneInput {
            frame: Some(&frame),
            dirty_rects: &[],
            active_window: None,
            cursor: None,
        };
        let scene = analyze_scene(&input, candidates, &SceneConfig::default());
        let text = scene.to_compact_lines(4);
        let lines: Vec<&str> = text.lines().collect();

        assert!(lines[0].starts_with("[MODAL 0.96 "));
        assert!(lines[0].contains("m1:\"One\""));
        assert!(lines[0].contains("m4:\"Four\""));
        assert!(!lines[0].contains("m5:\"Five\""));
        assert!(lines.iter().any(|l| l.starts_with("[CHROME ")));
        assert!(lines.iter().any(|l| l.starts_with("[PERIPHERAL ")));
    }

    #[test]
    fn active_window_logical_hidpi_maps_bounds_and_separates_background() {
        let frame = RawFrame {
            width: 640,
            height: 360,
            format: PixelFormat::Rgb8,
            bytes: vec![240; 640 * 360 * 3],
            display: Some(DisplayGeometry {
                scale_factor: 2.0,
                width_pt: 320,
                height_pt: 180,
                physical_width: 640,
                physical_height: 360,
                ..DisplayGeometry::default()
            }),
        };
        let win = WindowInfo {
            title: "Browser".to_string(),
            bounds: Some(axp_cu_core::Rect {
                x: 40,
                y: 20,
                width: 240,
                height: 140,
            }),
            focused: true,
            coord_space: InputCoordSpace::LogicalPoints,
            window_id: None,
            app_name: None,
            pid: None,
            process_start_time_ms: None,
        };
        let candidates = vec![
            make_ocr_candidate("inside", "Submit", 260.0, 180.0, 60.0, 20.0, 0.9),
            make_ocr_candidate("outside", "Desktop Icon", 20.0, 20.0, 40.0, 20.0, 0.9),
        ];
        let input = SceneInput {
            frame: Some(&frame),
            dirty_rects: &[],
            active_window: Some(&win),
            cursor: None,
        };
        let scene = analyze_scene(&input, candidates, &SceneConfig::default());

        let bg = scene
            .regions
            .iter()
            .find(|r| r.kind == RegionKind::Background)
            .expect("background region");
        assert_eq!(bg.candidate_ids, vec!["outside"]);
        let primary = scene
            .regions
            .iter()
            .find(|r| r.kind == RegionKind::PrimaryContent)
            .expect("primary region");
        assert_eq!(primary.candidate_ids, vec!["inside"]);
        assert_eq!(scene.candidates[0].id, "inside");
    }

    #[test]
    fn detects_dark_mode_modal_over_lighter_backdrop() {
        // Lighter dimmed page backdrop (luma 160) with dark top chrome (luma 40)
        // and centered dark-mode modal card (luma 38).
        let mut frame = make_rgb_frame(320, 180, [160, 160, 160]);
        fill_rect(&mut frame, 0, 0, 320, 23, [40, 40, 40]);
        fill_rect(&mut frame, 90, 40, 140, 100, [36, 38, 42]);

        // Outlined light button inside dark modal
        stroke_rect(&mut frame, 110, 92, 100, 22, [210, 210, 210]);
        draw_fake_text_strokes(&mut frame, 120, 96, 80, 14, [235, 235, 235]);

        let candidates = vec![
            make_ocr_candidate("ocr:bg_link", "Continue", 250.0, 50.0, 50.0, 12.0, 0.92),
            make_ocr_candidate("ocr:dark_confirm", "Confirm", 120.0, 96.0, 80.0, 14.0, 0.85),
        ];

        let input = SceneInput {
            frame: Some(&frame),
            dirty_rects: &[],
            active_window: None,
            cursor: None,
        };
        let scene = analyze_scene(&input, candidates, &SceneConfig::default());

        assert!(
            scene.modal_detected,
            "expected dark-mode modal over lighter backdrop to be detected"
        );
        assert_eq!(
            scene.focus_region().expect("focus region").kind,
            RegionKind::ForegroundModal
        );
        assert_eq!(scene.candidates[0].id, "ocr:dark_confirm");
    }

    #[test]
    fn detects_modal_inside_dark_browser_chrome_and_player_bar() {
        // Real browser/desktop layout: dark top chrome (luma ~30), dark bottom taskbar/player bar
        // (luma ~30), dimmed page backdrop in the content band (luma ~115), and centered bright modal.
        let mut frame = make_rgb_frame(320, 180, [115, 115, 115]);
        fill_rect(&mut frame, 0, 0, 320, 24, [30, 32, 36]);
        fill_rect(&mut frame, 0, 150, 320, 30, [28, 30, 34]);
        fill_rect(&mut frame, 90, 45, 140, 90, [242, 242, 242]);

        fill_rect(&mut frame, 110, 95, 100, 22, [45, 95, 210]);
        draw_fake_text_strokes(&mut frame, 120, 99, 80, 14, [245, 245, 245]);

        let candidates = vec![
            make_ocr_candidate("ocr:bg_btn", "Background", 20.0, 60.0, 60.0, 12.0, 0.94),
            make_ocr_candidate("ocr:modal_ok", "Allow", 120.0, 99.0, 80.0, 14.0, 0.85),
        ];

        let input = SceneInput {
            frame: Some(&frame),
            dirty_rects: &[],
            active_window: None,
            cursor: None,
        };
        let scene = analyze_scene(&input, candidates, &SceneConfig::default());

        assert!(
            scene.modal_detected,
            "expected bright modal to be detected despite dark top chrome and bottom bar"
        );
        assert_eq!(
            scene.focus_region().expect("focus region").kind,
            RegionKind::ForegroundModal
        );
        assert_eq!(scene.candidates[0].id, "ocr:modal_ok");
    }
}
