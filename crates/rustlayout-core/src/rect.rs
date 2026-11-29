//! Packed integer DBU point and rectangle primitives.
//!
//! `PointI32` (8 B) and `RectI32` (16 B) are `#[repr(C)]` plain-old-data types suitable for
//! direct GPU storage buffers and zero-copy `.rlay` memory mapping.

use bytemuck::{Pod, Zeroable};
use serde::{Deserialize, Serialize};

use crate::units::{Dbu, Dbu64};

/// 2D cell-local integer DBU point (8 bytes, GPU-uploadable).
#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct PointI32 {
    /// Horizontal coordinate in DBU.
    pub x: Dbu,
    /// Vertical coordinate in DBU.
    pub y: Dbu,
}

/// 2D world-space 64-bit integer DBU point (16 bytes).
#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct PointI64 {
    /// Horizontal coordinate in world DBU.
    pub x: Dbu64,
    /// Vertical coordinate in world DBU.
    pub y: Dbu64,
}

/// Axis-aligned cell-local DBU rectangle (16 bytes, vertex-pulled directly in WGSL).
///
/// An empty/uninitialized accumulator is represented with `min_x > max_x || min_y > max_y`.
#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct RectI32 {
    /// Minimum X coordinate (inclusive).
    pub min_x: Dbu,
    /// Minimum Y coordinate (inclusive).
    pub min_y: Dbu,
    /// Maximum X coordinate (inclusive).
    pub max_x: Dbu,
    /// Maximum Y coordinate (inclusive).
    pub max_y: Dbu,
}

/// Axis-aligned world-space 64-bit DBU rectangle (32 bytes, overflow-free across deep hierarchies).
#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct RectI64 {
    /// Minimum X coordinate (inclusive).
    pub min_x: Dbu64,
    /// Minimum Y coordinate (inclusive).
    pub min_y: Dbu64,
    /// Maximum X coordinate (inclusive).
    pub max_x: Dbu64,
    /// Maximum Y coordinate (inclusive).
    pub max_y: Dbu64,
}

#[expect(
    unsafe_code,
    reason = "Plain #[repr(C)] integer structs with no padding or invalid bit patterns"
)]
mod pod_impls {
    use super::*;

    // SAFETY: PointI32 is #[repr(C)] containing only two i32 fields (8 bytes, no padding).
    unsafe impl Zeroable for PointI32 {}
    unsafe impl Pod for PointI32 {}

    // SAFETY: PointI64 is #[repr(C)] containing only two i64 fields (16 bytes, no padding).
    unsafe impl Zeroable for PointI64 {}
    unsafe impl Pod for PointI64 {}

    // SAFETY: RectI32 is #[repr(C)] containing only four i32 fields (16 bytes, no padding).
    unsafe impl Zeroable for RectI32 {}
    unsafe impl Pod for RectI32 {}

    // SAFETY: RectI64 is #[repr(C)] containing only four i64 fields (32 bytes, no padding).
    unsafe impl Zeroable for RectI64 {}
    unsafe impl Pod for RectI64 {}
}

const _: () = {
    assert!(size_of::<PointI32>() == 8);
    assert!(size_of::<PointI64>() == 16);
    assert!(size_of::<RectI32>() == 16);
    assert!(size_of::<RectI64>() == 32);
};

impl PointI32 {
    /// Constructs a new `PointI32`.
    #[must_use]
    pub const fn new(x: Dbu, y: Dbu) -> Self {
        Self { x, y }
    }

    /// Widens to [`PointI64`].
    #[must_use]
    pub const fn to_i64(self) -> PointI64 {
        PointI64 {
            x: self.x as i64,
            y: self.y as i64,
        }
    }
}

impl PointI64 {
    /// Constructs a new `PointI64`.
    #[must_use]
    pub const fn new(x: Dbu64, y: Dbu64) -> Self {
        Self { x, y }
    }
}

impl RectI32 {
    /// Empty bounding-box accumulator (`min = i32::MAX, max = i32::MIN`).
    pub const EMPTY: Self = Self {
        min_x: i32::MAX,
        min_y: i32::MAX,
        max_x: i32::MIN,
        max_y: i32::MIN,
    };

    /// Constructs a normalized rectangle from two arbitrary corners.
    #[must_use]
    pub const fn from_corners(x0: Dbu, y0: Dbu, x1: Dbu, y1: Dbu) -> Self {
        let (min_x, max_x) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        let (min_y, max_y) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// Constructs a rectangle directly from pre-normalized bounds (`min <= max`).
    #[must_use]
    pub const fn new(min_x: Dbu, min_y: Dbu, max_x: Dbu, max_y: Dbu) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// Returns `true` if this rectangle is empty (inverted bounds).
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.min_x > self.max_x || self.min_y > self.max_y
    }

    /// Width in DBU (`0` when empty).
    #[must_use]
    pub const fn width(self) -> i64 {
        if self.is_empty() {
            0
        } else {
            self.max_x as i64 - self.min_x as i64
        }
    }

    /// Height in DBU (`0` when empty).
    #[must_use]
    pub const fn height(self) -> i64 {
        if self.is_empty() {
            0
        } else {
            self.max_y as i64 - self.min_y as i64
        }
    }

    /// Area in square DBU (`0` when empty).
    #[must_use]
    pub const fn area_u128(self) -> u128 {
        if self.is_empty() {
            0
        } else {
            (self.width() as u128) * (self.height() as u128)
        }
    }

    /// Returns the union bounding box of `self` and `other`.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            min_x: if self.min_x < other.min_x {
                self.min_x
            } else {
                other.min_x
            },
            min_y: if self.min_y < other.min_y {
                self.min_y
            } else {
                other.min_y
            },
            max_x: if self.max_x > other.max_x {
                self.max_x
            } else {
                other.max_x
            },
            max_y: if self.max_y > other.max_y {
                self.max_y
            } else {
                other.max_y
            },
        }
    }

    /// Expands this rectangle to include `pt`.
    #[must_use]
    pub const fn union_point(self, pt: PointI32) -> Self {
        self.union(Self::new(pt.x, pt.y, pt.x, pt.y))
    }

    /// Returns `true` if `self` and `other` overlap or touch.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.min_x <= other.max_x
            && self.max_x >= other.min_x
            && self.min_y <= other.max_y
            && self.max_y >= other.min_y
    }

    /// Returns `true` if `pt` lies inside or on the boundary of `self`.
    #[must_use]
    pub const fn contains_point(self, pt: PointI32) -> bool {
        !self.is_empty()
            && pt.x >= self.min_x
            && pt.x <= self.max_x
            && pt.y >= self.min_y
            && pt.y <= self.max_y
    }

    /// Center coordinate as `(f64, f64)`.
    #[must_use]
    pub fn center_f64(self) -> (f64, f64) {
        (
            0.5 * (f64::from(self.min_x) + f64::from(self.max_x)),
            0.5 * (f64::from(self.min_y) + f64::from(self.max_y)),
        )
    }

    /// Widens to [`RectI64`], preserving emptiness.
    #[must_use]
    pub const fn to_i64(self) -> RectI64 {
        if self.is_empty() {
            RectI64::EMPTY
        } else {
            RectI64 {
                min_x: self.min_x as i64,
                min_y: self.min_y as i64,
                max_x: self.max_x as i64,
                max_y: self.max_y as i64,
            }
        }
    }
}

impl RectI64 {
    /// Empty bounding-box accumulator (`min = i64::MAX, max = i64::MIN`).
    pub const EMPTY: Self = Self {
        min_x: i64::MAX,
        min_y: i64::MAX,
        max_x: i64::MIN,
        max_y: i64::MIN,
    };

    /// Constructs a normalized 64-bit rectangle from two arbitrary corners.
    #[must_use]
    pub const fn from_corners(x0: Dbu64, y0: Dbu64, x1: Dbu64, y1: Dbu64) -> Self {
        let (min_x, max_x) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        let (min_y, max_y) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// Constructs a 64-bit rectangle directly from pre-normalized bounds.
    #[must_use]
    pub const fn new(min_x: Dbu64, min_y: Dbu64, max_x: Dbu64, max_y: Dbu64) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// Returns `true` if this rectangle is empty (inverted bounds).
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.min_x > self.max_x || self.min_y > self.max_y
    }

    /// Width in DBU (`0` when empty).
    #[must_use]
    pub const fn width(self) -> i128 {
        if self.is_empty() {
            0
        } else {
            self.max_x as i128 - self.min_x as i128
        }
    }

    /// Height in DBU (`0` when empty).
    #[must_use]
    pub const fn height(self) -> i128 {
        if self.is_empty() {
            0
        } else {
            self.max_y as i128 - self.min_y as i128
        }
    }

    /// Returns the union bounding box of `self` and `other`.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            min_x: if self.min_x < other.min_x {
                self.min_x
            } else {
                other.min_x
            },
            min_y: if self.min_y < other.min_y {
                self.min_y
            } else {
                other.min_y
            },
            max_x: if self.max_x > other.max_x {
                self.max_x
            } else {
                other.max_x
            },
            max_y: if self.max_y > other.max_y {
                self.max_y
            } else {
                other.max_y
            },
        }
    }

    /// Expands this rectangle to include `pt`.
    #[must_use]
    pub const fn union_point(self, pt: PointI64) -> Self {
        self.union(Self::new(pt.x, pt.y, pt.x, pt.y))
    }

    /// Returns `true` if `self` and `other` overlap or touch.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.min_x <= other.max_x
            && self.max_x >= other.min_x
            && self.min_y <= other.max_y
            && self.max_y >= other.min_y
    }

    /// Returns `true` if `pt` lies inside or on the boundary of `self`.
    #[must_use]
    pub const fn contains_point(self, pt: PointI64) -> bool {
        !self.is_empty()
            && pt.x >= self.min_x
            && pt.x <= self.max_x
            && pt.y >= self.min_y
            && pt.y <= self.max_y
    }

    /// Returns the intersection of `self` and `other`, or [`Self::EMPTY`] when disjoint.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        if !self.intersects(other) {
            return Self::EMPTY;
        }
        Self {
            min_x: if self.min_x > other.min_x {
                self.min_x
            } else {
                other.min_x
            },
            min_y: if self.min_y > other.min_y {
                self.min_y
            } else {
                other.min_y
            },
            max_x: if self.max_x < other.max_x {
                self.max_x
            } else {
                other.max_x
            },
            max_y: if self.max_y < other.max_y {
                self.max_y
            } else {
                other.max_y
            },
        }
    }

    /// Center coordinate as `(f64, f64)`.
    #[must_use]
    pub fn center_f64(self) -> (f64, f64) {
        (
            0.5 * (self.min_x as f64 + self.max_x as f64),
            0.5 * (self.min_y as f64 + self.max_y as f64),
        )
    }

    /// Translates the rectangle by `(dx, dy)` using saturating addition.
    #[must_use]
    pub const fn translate(self, dx: i64, dy: i64) -> Self {
        if self.is_empty() {
            return Self::EMPTY;
        }
        Self {
            min_x: self.min_x.saturating_add(dx),
            min_y: self.min_y.saturating_add(dy),
            max_x: self.max_x.saturating_add(dx),
            max_y: self.max_y.saturating_add(dy),
        }
    }

    /// Clamps this rectangle into `i32` bounds (preserving emptiness).
    #[must_use]
    pub const fn clamp_to_i32(self) -> RectI32 {
        if self.is_empty() {
            return RectI32::EMPTY;
        }
        const fn clamp(v: i64) -> i32 {
            if v < i32::MIN as i64 {
                i32::MIN
            } else if v > i32::MAX as i64 {
                i32::MAX
            } else {
                v as i32
            }
        }
        RectI32 {
            min_x: clamp(self.min_x),
            min_y: clamp(self.min_y),
            max_x: clamp(self.max_x),
            max_y: clamp(self.max_y),
        }
    }

    /// Converts to `Option<[i64; 4]>` (`[min_x, min_y, max_x, max_y]`), returning `None` if empty.
    #[must_use]
    pub const fn to_array(self) -> Option<[i64; 4]> {
        if self.is_empty() {
            None
        } else {
            Some([self.min_x, self.min_y, self.max_x, self.max_y])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_operations_and_empty_identity() {
        let r1 = RectI32::from_corners(10, 20, -5, 40);
        assert_eq!(r1, RectI32::new(-5, 20, 10, 40));
        assert_eq!(r1.width(), 15);
        assert_eq!(r1.height(), 20);
        assert_eq!(r1.area_u128(), 300);
        assert_eq!(RectI32::EMPTY.union(r1), r1);
        assert_eq!(r1.union(RectI32::EMPTY), r1);
        assert!(!RectI32::EMPTY.intersects(r1));
        assert!(r1.contains_point(PointI32::new(0, 30)));
        assert!(!r1.contains_point(PointI32::new(11, 30)));
    }

    #[test]
    fn rect_i64_large_coordinates_do_not_overflow() {
        let r = RectI64::new(-2_000_000_000, -1_500_000_000, 2_000_000_000, 1_500_000_000);
        assert_eq!(r.width(), 4_000_000_000);
        assert_eq!(r.height(), 3_000_000_000);
        assert_eq!(r.center_f64(), (0.0, 0.0));
    }
}
