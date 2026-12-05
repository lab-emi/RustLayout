//! Shared pixel-space painting for validated layout overlays.

mod legend;

use rustlayout_core::{CameraState, LayoutError, LayoutOverlay, PointI64, Result, thermal_rgba};
use serde::Serialize;

const TILE_ALPHA: u8 = 116;
const MARKER_MIN_PX: i64 = 3;

/// Visible overlay primitives submitted for drawing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OverlayStats {
    /// Number of tiles covering at least one viewport pixel.
    pub overlay_tiles_drawn: usize,
    /// Number of markers whose outline reaches the viewport.
    pub overlay_markers_drawn: usize,
}

/// Emits the heatmap fills, marker outlines, and colorbar legends as clipped pixel rectangles.
///
/// Pass validated overlays on the camera's DBU grid. Coordinates passed to `paint` are
/// half-open `[left, top, right, bottom]` in physical pixels, with straight sRGB alpha.
pub fn paint_overlays(
    camera: &CameraState,
    overlays: &[LayoutOverlay],
    mut paint: impl FnMut([u32; 4], [u8; 4]),
) -> OverlayStats {
    let mut stats = OverlayStats::default();
    let width = i64::from(camera.viewport_width);
    let height = i64::from(camera.viewport_height);
    let mut emit = |[left, top, right, bottom]: [i64; 4], color| {
        let [left, right] = [left, right].map(|x| x.clamp(0, width) as u32);
        let [top, bottom] = [top, bottom].map(|y| y.clamp(0, height) as u32);
        if left < right && top < bottom {
            paint([left, top, right, bottom], color);
            true
        } else {
            false
        }
    };

    for heatmap in overlays
        .iter()
        .filter_map(|overlay| overlay.heatmap.as_ref())
    {
        for tile in &heatmap.tiles {
            let bounds = project(camera, tile.bbox_dbu).map(pixel_edge);
            let color = thermal_rgba(heatmap.normalized_value(tile.value), TILE_ALPHA);
            stats.overlay_tiles_drawn += usize::from(emit(bounds, color));
        }
    }
    legend::paint_legends(width, height, overlays, |bounds, color| {
        emit(bounds, color);
    });
    for marker in overlays.iter().flat_map(|overlay| &overlay.markers) {
        let [x0, y0, x1, y1] = project(camera, marker.bbox_dbu);
        let (Some((left, right)), Some((top, bottom))) =
            (marker_span(x0, x1, width), marker_span(y0, y1, height))
        else {
            continue;
        };
        // Clip the individual edges so panning across a large marker never adds a new border.
        let mut drawn = false;
        for bounds in [
            [left, top, right, top + 1],
            [left, bottom - 1, right, bottom],
            [left, top + 1, left + 1, bottom - 1],
            [right - 1, top + 1, right, bottom - 1],
        ] {
            drawn |= emit(bounds, marker.severity.rgba());
        }
        stats.overlay_markers_drawn += usize::from(drawn);
    }
    stats
}

/// Blends overlays into an existing straight RGBA8 viewport buffer.
///
/// # Errors
/// Returns [`LayoutError::Render`] if the buffer size differs from the camera viewport.
pub fn composite_overlays_rgba(
    rgba: &mut [u8],
    camera: &CameraState,
    overlays: &[LayoutOverlay],
) -> Result<OverlayStats> {
    let Some(stride) = (camera.viewport_width as usize)
        .checked_mul(4)
        .filter(|stride| stride.checked_mul(camera.viewport_height as usize) == Some(rgba.len()))
    else {
        return Err(LayoutError::Render(
            "overlay target must match the camera's RGBA8 viewport".to_owned(),
        ));
    };
    Ok(paint_overlays(
        camera,
        overlays,
        |[left, top, right, bottom], color| {
            let from = left as usize * 4;
            let to = right as usize * 4;
            for y in top as usize..bottom as usize {
                let (pixels, _) = rgba[y * stride + from..y * stride + to].as_chunks_mut::<4>();
                for pixel in pixels {
                    blend_over(pixel, color);
                }
            }
        },
    ))
}

fn project(camera: &CameraState, [x0, y0, x1, y1]: [i64; 4]) -> [f64; 4] {
    let (left, top) = camera.world_dbu_to_screen(PointI64::new(x0, y1));
    let (right, bottom) = camera.world_dbu_to_screen(PointI64::new(x1, y0));
    [left, top, right, bottom]
}

// Use pixel centers with a half-open edge rule so adjacent tiles share an edge without overdraw.
fn pixel_edge(coordinate: f64) -> i64 {
    (coordinate - 0.5).ceil() as i64
}

fn marker_span(min: f64, max: f64, extent: i64) -> Option<(i64, i64)> {
    if max < 0.0 || min > extent as f64 || extent == 0 {
        return None;
    }
    let start = pixel_edge(min);
    let end = pixel_edge(max);
    let minimum = MARKER_MIN_PX.min(extent);
    if end.saturating_sub(start) < minimum {
        let center = min.midpoint(max).floor() as i64;
        let start = (center - minimum / 2).clamp(0, extent - minimum);
        Some((start, start + minimum))
    } else {
        Some((start, end))
    }
}

fn blend_over(dst: &mut [u8; 4], src: [u8; 4]) {
    if src[3] == 255 {
        *dst = src;
        return;
    }
    let alpha = u32::from(src[3]) * 255;
    let old_alpha = u32::from(dst[3]) * (255 - u32::from(src[3]));
    let out_alpha = alpha + old_alpha;
    for i in 0..3 {
        let sum = u32::from(src[i]) * alpha + u32::from(dst[i]) * old_alpha;
        dst[i] = ((sum + out_alpha / 2) / out_alpha) as u8;
    }
    dst[3] = ((out_alpha + 127) / 255) as u8;
}
