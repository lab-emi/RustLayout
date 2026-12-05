//! Double-precision camera state with exact integer anchor decomposition for jitter-free zoom.

use serde::{Deserialize, Serialize};

use crate::rect::{PointI64, RectI64};

/// 2D orthographic viewport camera in DBU coordinates.
///
/// World coordinates can span `±10^9` DBU (e.g., 300 mm wafer at 1 nm DBU), which exceeds `f32`
/// mantissa precision. [`Self::anchor_dbu`] splits `center_dbu` into an exact `i64` integer origin
/// plus sub-DBU fractional offset so shaders operate strictly in small camera-relative `f32` space.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CameraState {
    /// Viewport center in world DBU (`f64`).
    pub center_x: f64,
    /// Viewport center in world DBU (`f64`).
    pub center_y: f64,
    /// World DBU spanned by one physical pixel.
    pub dbu_per_pixel: f64,
    /// Viewport width in physical pixels.
    pub viewport_width: u32,
    /// Viewport height in physical pixels.
    pub viewport_height: u32,
}

impl CameraState {
    /// Minimum allowed DBU per pixel (supports extreme sub-DBU magnification without NaN).
    pub const MIN_DBU_PER_PIXEL: f64 = 1.0e-4;
    /// Maximum allowed DBU per pixel (full 300 mm+ wafer view).
    pub const MAX_DBU_PER_PIXEL: f64 = 1.0e9;

    /// Creates a camera centered at `(center_x, center_y)`.
    #[must_use]
    pub fn new(
        center_x: f64,
        center_y: f64,
        dbu_per_pixel: f64,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Self {
        Self {
            center_x,
            center_y,
            dbu_per_pixel: dbu_per_pixel.clamp(Self::MIN_DBU_PER_PIXEL, Self::MAX_DBU_PER_PIXEL),
            viewport_width: viewport_width.max(1),
            viewport_height: viewport_height.max(1),
        }
    }

    /// Creates a camera fitting `world_rect` inside `(viewport_width, viewport_height)` with a
    /// fractional margin (e.g., `0.02` adds 2% breathing room on each side).
    #[must_use]
    pub fn fit_rect(
        world_rect: RectI64,
        viewport_width: u32,
        viewport_height: u32,
        margin_fraction: f64,
    ) -> Self {
        let w = viewport_width.max(1);
        let h = viewport_height.max(1);
        if world_rect.is_empty() {
            return Self::new(0.0, 0.0, 1.0, w, h);
        }
        let (cx, cy) = world_rect.center_f64();
        let rw = (world_rect.width() as f64).max(1.0);
        let rh = (world_rect.height() as f64).max(1.0);
        let scale_factor = 1.0 + 2.0 * margin_fraction.max(0.0);
        let dpp_x = (rw * scale_factor) / f64::from(w);
        let dpp_y = (rh * scale_factor) / f64::from(h);
        Self::new(cx, cy, dpp_x.max(dpp_y), w, h)
    }

    /// Exact integer anchor point `floor(center)` for camera-relative `i64` subtraction.
    #[must_use]
    pub fn anchor_dbu(self) -> PointI64 {
        PointI64::new(self.center_x.floor() as i64, self.center_y.floor() as i64)
    }

    /// Sub-DBU fractional offset `center - floor(center)` in `[0.0, 1.0)`.
    #[must_use]
    pub fn anchor_frac_f32(self) -> [f32; 2] {
        let anchor = self.anchor_dbu();
        [
            (self.center_x - anchor.x as f64) as f32,
            (self.center_y - anchor.y as f64) as f32,
        ]
    }

    /// Half-extents of the viewport in world DBU.
    #[must_use]
    pub fn half_extents_dbu(self) -> (f64, f64) {
        (
            0.5 * f64::from(self.viewport_width) * self.dbu_per_pixel,
            0.5 * f64::from(self.viewport_height) * self.dbu_per_pixel,
        )
    }

    /// Conservative integer world bounding box currently visible in the viewport.
    #[must_use]
    pub fn visible_world_rect(self) -> RectI64 {
        let (hx, hy) = self.half_extents_dbu();
        RectI64::new(
            (self.center_x - hx).floor() as i64,
            (self.center_y - hy).floor() as i64,
            (self.center_x + hx).ceil() as i64,
            (self.center_y + hy).ceil() as i64,
        )
    }

    /// Projects an exact world `PointI64` into WebGPU NDC (`[-1, 1]`, Y-up) with zero high-coord jitter.
    #[must_use]
    pub fn world_to_ndc(self, pt: PointI64) -> [f32; 2] {
        let anchor = self.anchor_dbu();
        let frac = self.anchor_frac_f32();
        let rel_x = (pt.x - anchor.x) as f32 - frac[0];
        let rel_y = (pt.y - anchor.y) as f32 - frac[1];
        let (hx, hy) = self.half_extents_dbu();
        [rel_x / (hx as f32), rel_y / (hy as f32)]
    }

    /// Converts screen pixel coordinates (`(0, 0)` top-left, Y-down) to world DBU `(f64, f64)`.
    #[must_use]
    pub fn screen_to_world(self, px: f64, py: f64) -> (f64, f64) {
        let dx_px = px - 0.5 * f64::from(self.viewport_width);
        let dy_px = 0.5 * f64::from(self.viewport_height) - py;
        (
            self.center_x + dx_px * self.dbu_per_pixel,
            self.center_y + dy_px * self.dbu_per_pixel,
        )
    }

    /// Converts world DBU `(f64, f64)` to screen pixel coordinates (`(0, 0)` top-left, Y-down).
    #[must_use]
    pub fn world_to_screen(self, wx: f64, wy: f64) -> (f64, f64) {
        let dx_px = (wx - self.center_x) / self.dbu_per_pixel;
        let dy_px = (wy - self.center_y) / self.dbu_per_pixel;
        (
            0.5 * f64::from(self.viewport_width) + dx_px,
            0.5 * f64::from(self.viewport_height) - dy_px,
        )
    }

    /// Projects integer DBU to pixel coordinates, subtracting the camera anchor before
    /// converting to floating point so adjacent DBU remain distinct at high coordinates.
    #[must_use]
    pub fn world_dbu_to_screen(self, point: PointI64) -> (f64, f64) {
        let relative = |coordinate: i64, center: f64| {
            let anchor = center.floor();
            let local = i128::from(coordinate).saturating_sub(anchor as i128);
            (local as f64 - (center - anchor)) / self.dbu_per_pixel
        };
        (
            0.5 * f64::from(self.viewport_width) + relative(point.x, self.center_x),
            0.5 * f64::from(self.viewport_height) - relative(point.y, self.center_y),
        )
    }

    /// Zooms by `factor` (`< 1.0` zooms in, `> 1.0` zooms out) keeping the world point under
    /// screen pixel `(cursor_px, cursor_py)` stationary.
    pub fn zoom_at_pixel(&mut self, cursor_px: f64, cursor_py: f64, factor: f64) {
        let (wx_before, wy_before) = self.screen_to_world(cursor_px, cursor_py);
        self.dbu_per_pixel =
            (self.dbu_per_pixel * factor).clamp(Self::MIN_DBU_PER_PIXEL, Self::MAX_DBU_PER_PIXEL);
        let (wx_after, wy_after) = self.screen_to_world(cursor_px, cursor_py);
        self.center_x += wx_before - wx_after;
        self.center_y += wy_before - wy_after;
    }

    /// Pans the camera by screen pixel delta `(dx_px, dy_px)` (positive `dx_px` drags view right).
    pub fn pan_by_pixels(&mut self, dx_px: f64, dy_px: f64) {
        self.center_x -= dx_px * self.dbu_per_pixel;
        self.center_y += dy_px * self.dbu_per_pixel;
    }

    /// Number of physical pixels spanned by `dbu_extent` at the current zoom.
    #[must_use]
    pub fn dbu_extent_to_pixels(self, dbu_extent: f64) -> f64 {
        dbu_extent / self.dbu_per_pixel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extreme_coordinate_camera_relative_precision() {
        // 100 nm x 100 nm box sitting at (100_000_000, 100_000_000) DBU (100 mm wafer edge).
        let base = 100_000_000i64;
        let box_rect = RectI64::new(base, base, base + 100, base + 100);
        let cam = CameraState::fit_rect(box_rect, 1000, 1000, 0.0);

        let ndc_min = cam.world_to_ndc(PointI64::new(base, base));
        let ndc_max = cam.world_to_ndc(PointI64::new(base + 100, base + 100));
        let ndc_mid = cam.world_to_ndc(PointI64::new(base + 50, base + 50));

        assert!((ndc_min[0] + 1.0).abs() < 1e-6);
        assert!((ndc_min[1] + 1.0).abs() < 1e-6);
        assert!((ndc_max[0] - 1.0).abs() < 1e-6);
        assert!((ndc_max[1] - 1.0).abs() < 1e-6);
        assert!(ndc_mid[0].abs() < 1e-6);
        assert!(ndc_mid[1].abs() < 1e-6);
    }

    #[test]
    fn integer_projection_preserves_adjacent_dbu_above_f64_integer_precision() {
        let origin = 1_i64 << 56;
        let cam = CameraState::new(origin as f64, -origin as f64, 0.25, 100, 100);
        assert_eq!(
            cam.world_dbu_to_screen(PointI64::new(origin, -origin)),
            (50.0, 50.0)
        );
        assert_eq!(
            cam.world_dbu_to_screen(PointI64::new(origin + 1, -origin - 1)),
            (54.0, 54.0)
        );
    }

    #[test]
    fn zoom_at_pixel_preserves_world_anchor() {
        let mut cam = CameraState::new(10_000.0, -5_000.0, 25.0, 1920, 1080);
        let before = cam.screen_to_world(420.0, 730.0);
        cam.zoom_at_pixel(420.0, 730.0, 0.25);
        let after = cam.screen_to_world(420.0, 730.0);
        assert!((before.0 - after.0).abs() < 1e-6);
        assert!((before.1 - after.1).abs() < 1e-6);
    }
}
