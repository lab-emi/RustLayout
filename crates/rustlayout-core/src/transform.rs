//! Exact D4 dihedral and general 2D affine transforms matching GDSII `STRANS`/`MAG`/`ANGLE`.

use serde::{Deserialize, Serialize};

use crate::rect::{PointI64, RectI64};

/// Exact 8-element dihedral group (`D4`) for orthogonal IC placements.
///
/// GDSII convention: reflection across the X-axis (`y -> -y`) is applied first, followed by
/// counter-clockwise rotation in multiples of 90 degrees.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TransformD4 {
    /// Identity: `(x, y) -> (x, y)`.
    #[default]
    R0 = 0,
    /// 90 deg CCW: `(x, y) -> (-y, x)`.
    R90 = 1,
    /// 180 deg CCW: `(x, y) -> (-x, -y)`.
    R180 = 2,
    /// 270 deg CCW: `(x, y) -> (y, -x)`.
    R270 = 3,
    /// Mirror across X-axis (`STRANS` bit 15, angle 0): `(x, y) -> (x, -y)`.
    MX = 4,
    /// Mirror across X-axis then 90 deg CCW: `(x, y) -> (y, x)`.
    MX90 = 5,
    /// Mirror across X-axis then 180 deg CCW (mirror across Y-axis): `(x, y) -> (-x, y)`.
    MY = 6,
    /// Mirror across X-axis then 270 deg CCW: `(x, y) -> (-y, -x)`.
    MY90 = 7,
}

impl TransformD4 {
    /// All 8 orientations in canonical discriminant order.
    pub const ALL: [Self; 8] = [
        Self::R0,
        Self::R90,
        Self::R180,
        Self::R270,
        Self::MX,
        Self::MX90,
        Self::MY,
        Self::MY90,
    ];

    /// Constructs from GDSII `reflect_x` flag and quarter-turn rotation `rot_q` (`0..4`).
    #[must_use]
    pub const fn from_reflect_and_quarters(reflect_x: bool, rot_q: u8) -> Self {
        let q = rot_q & 3;
        match (reflect_x, q) {
            (false, 0) => Self::R0,
            (false, 1) => Self::R90,
            (false, 2) => Self::R180,
            (false, 3) => Self::R270,
            (true, 0) => Self::MX,
            (true, 1) => Self::MX90,
            (true, 2) => Self::MY,
            _ => Self::MY90,
        }
    }

    /// Converts from a `u8` discriminant (`0..8`), returning `None` for out-of-range values.
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::R0),
            1 => Some(Self::R90),
            2 => Some(Self::R180),
            3 => Some(Self::R270),
            4 => Some(Self::MX),
            5 => Some(Self::MX90),
            6 => Some(Self::MY),
            7 => Some(Self::MY90),
            _ => None,
        }
    }

    /// Returns whether this orientation includes a reflection (`det = -1`).
    #[must_use]
    pub const fn is_mirrored(self) -> bool {
        (self as u8) >= 4
    }

    /// Returns the counter-clockwise rotation in quarter-turns (`0..4`) applied after optional X-mirror.
    #[must_use]
    pub const fn rotation_quarters(self) -> u8 {
        (self as u8) & 3
    }

    /// Returns the exact 2x2 integer matrix `[m00, m01, m10, m11]` (row-major).
    #[must_use]
    pub const fn matrix_i8(self) -> [i8; 4] {
        match self {
            Self::R0 => [1, 0, 0, 1],
            Self::R90 => [0, -1, 1, 0],
            Self::R180 => [-1, 0, 0, -1],
            Self::R270 => [0, 1, -1, 0],
            Self::MX => [1, 0, 0, -1],
            Self::MX90 => [0, 1, 1, 0],
            Self::MY => [-1, 0, 0, 1],
            Self::MY90 => [0, -1, -1, 0],
        }
    }

    /// Returns the exact 2x2 `f64` matrix `[m00, m01, m10, m11]` (row-major).
    #[must_use]
    pub const fn matrix_f64(self) -> [f64; 4] {
        let [a, b, c, d] = self.matrix_i8();
        [a as f64, b as f64, c as f64, d as f64]
    }

    /// Applies this orthogonal transform to an exact `PointI64`.
    #[must_use]
    pub const fn apply_point(self, p: PointI64) -> PointI64 {
        match self {
            Self::R0 => p,
            Self::R90 => PointI64::new(-p.y, p.x),
            Self::R180 => PointI64::new(-p.x, -p.y),
            Self::R270 => PointI64::new(p.y, -p.x),
            Self::MX => PointI64::new(p.x, -p.y),
            Self::MX90 => PointI64::new(p.y, p.x),
            Self::MY => PointI64::new(-p.x, p.y),
            Self::MY90 => PointI64::new(-p.y, -p.x),
        }
    }

    /// Applies this orthogonal transform to an axis-aligned [`RectI64`] exactly.
    #[must_use]
    pub const fn apply_rect(self, r: RectI64) -> RectI64 {
        if r.is_empty() {
            return RectI64::EMPTY;
        }
        let p0 = self.apply_point(PointI64::new(r.min_x, r.min_y));
        let p1 = self.apply_point(PointI64::new(r.max_x, r.max_y));
        RectI64::from_corners(p0.x, p0.y, p1.x, p1.y)
    }

    /// Composes `self` after `rhs`: `(self.compose(rhs))(p) == self(rhs(p))`.
    #[must_use]
    pub const fn compose(self, rhs: Self) -> Self {
        let [a00, a01, a10, a11] = self.matrix_i8();
        let [b00, b01, b10, b11] = rhs.matrix_i8();
        let c00 = a00 * b00 + a01 * b10;
        let c01 = a00 * b01 + a01 * b11;
        let c10 = a10 * b00 + a11 * b10;
        let c11 = a10 * b01 + a11 * b11;
        match [c00, c01, c10, c11] {
            [1, 0, 0, 1] => Self::R0,
            [0, -1, 1, 0] => Self::R90,
            [-1, 0, 0, -1] => Self::R180,
            [0, 1, -1, 0] => Self::R270,
            [1, 0, 0, -1] => Self::MX,
            [0, 1, 1, 0] => Self::MX90,
            [-1, 0, 0, 1] => Self::MY,
            [0, -1, -1, 0] => Self::MY90,
            _ => Self::R0,
        }
    }

    /// Returns the group inverse `self^-1`.
    #[must_use]
    pub const fn inverse(self) -> Self {
        match self {
            Self::R90 => Self::R270,
            Self::R270 => Self::R90,
            other => other,
        }
    }
}

/// Linear 2x2 part of an [`Affine2D`], keeping orthogonal unit-scale transforms exact in integer math.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Linear2D {
    /// Exact orthogonal unit-scale orientation.
    ExactD4(TransformD4),
    /// General 2x2 matrix `[m00, m01, m10, m11]` (row-major) for non-90° rotation or magnification.
    General([f64; 4]),
}

impl Default for Linear2D {
    fn default() -> Self {
        Self::ExactD4(TransformD4::R0)
    }
}

impl Linear2D {
    /// Builds a linear transform from GDSII `reflect_x`, `mag`, and `angle_deg`.
    #[must_use]
    pub fn from_gds(reflect_x: bool, mag: f64, angle_deg: f64) -> Self {
        const EPS: f64 = 1.0e-9;
        let norm_angle = angle_deg.rem_euclid(360.0);
        if (mag - 1.0).abs() < EPS {
            let nearest_q = (norm_angle / 90.0).round();
            if (norm_angle - nearest_q * 90.0).abs() < 1.0e-7 {
                let q = (nearest_q as i32).rem_euclid(4) as u8;
                return Self::ExactD4(TransformD4::from_reflect_and_quarters(reflect_x, q));
            }
        }
        let rad = angle_deg.to_radians();
        let cos = rad.cos();
        let sin = rad.sin();
        let sy = if reflect_x { -mag } else { mag };
        // [cos -sin; sin cos] * [mag 0; 0 sy]
        Self::General([cos * mag, -sin * sy, sin * mag, cos * sy])
    }

    /// Returns the row-major 2x2 matrix `[m00, m01, m10, m11]` as `f64`.
    #[must_use]
    pub const fn matrix_f64(self) -> [f64; 4] {
        match self {
            Self::ExactD4(d4) => d4.matrix_f64(),
            Self::General(m) => m,
        }
    }

    /// Composes `self` after `rhs`.
    #[must_use]
    pub fn compose(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::ExactD4(a), Self::ExactD4(b)) => Self::ExactD4(a.compose(b)),
            _ => {
                let [a00, a01, a10, a11] = self.matrix_f64();
                let [b00, b01, b10, b11] = rhs.matrix_f64();
                Self::General([
                    a00 * b00 + a01 * b10,
                    a00 * b01 + a01 * b11,
                    a10 * b00 + a11 * b10,
                    a10 * b01 + a11 * b11,
                ])
            }
        }
    }

    /// Returns the inverse linear matrix, or `None` if singular.
    #[must_use]
    pub fn inverse(self) -> Option<Self> {
        match self {
            Self::ExactD4(d4) => Some(Self::ExactD4(d4.inverse())),
            Self::General([a, b, c, d]) => {
                let det = a * d - b * c;
                if det.abs() < 1.0e-18 {
                    return None;
                }
                let inv = 1.0 / det;
                Some(Self::General([d * inv, -b * inv, -c * inv, a * inv]))
            }
        }
    }

    /// Returns the maximum singular scale factor (operator norm upper bound via Frobenius/spectral formula).
    #[must_use]
    pub fn max_scale(self) -> f64 {
        match self {
            Self::ExactD4(_) => 1.0,
            Self::General([a, b, c, d]) => {
                let col0 = a.hypot(c);
                let col1 = b.hypot(d);
                col0.max(col1)
            }
        }
    }
}

/// 2D hierarchical placement transform combining a 2x2 linear part and 64-bit DBU translation.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Affine2D {
    /// Linear 2x2 transform (exact D4 when orthogonal and unit-scale).
    pub linear: Linear2D,
    /// Translation X in DBU.
    pub tx: i64,
    /// Translation Y in DBU.
    pub ty: i64,
}

impl Affine2D {
    /// Identity transform.
    pub const IDENTITY: Self = Self {
        linear: Linear2D::ExactD4(TransformD4::R0),
        tx: 0,
        ty: 0,
    };

    /// Creates a pure translation transform.
    #[must_use]
    pub const fn translation(tx: i64, ty: i64) -> Self {
        Self {
            linear: Linear2D::ExactD4(TransformD4::R0),
            tx,
            ty,
        }
    }

    /// Creates an exact D4 placement with integer translation.
    #[must_use]
    pub const fn from_d4(d4: TransformD4, tx: i64, ty: i64) -> Self {
        Self {
            linear: Linear2D::ExactD4(d4),
            tx,
            ty,
        }
    }

    /// Creates a transform from GDSII `STRANS`, `MAG`, `ANGLE`, and origin `(tx, ty)`.
    #[must_use]
    pub fn from_gds(reflect_x: bool, mag: f64, angle_deg: f64, tx: i64, ty: i64) -> Self {
        Self {
            linear: Linear2D::from_gds(reflect_x, mag, angle_deg),
            tx,
            ty,
        }
    }

    /// Returns the exact [`TransformD4`] if this transform is orthogonal and unit-scale.
    #[must_use]
    pub const fn as_d4(self) -> Option<TransformD4> {
        match self.linear {
            Linear2D::ExactD4(d4) => Some(d4),
            Linear2D::General(_) => None,
        }
    }

    /// Applies this transform to an exact `PointI64`, rounding to nearest DBU for general affines.
    #[must_use]
    pub fn transform_point_i64(self, p: PointI64) -> PointI64 {
        match self.linear {
            Linear2D::ExactD4(d4) => {
                let q = d4.apply_point(p);
                PointI64::new(q.x + self.tx, q.y + self.ty)
            }
            Linear2D::General([m00, m01, m10, m11]) => {
                let x = m00 * (p.x as f64) + m01 * (p.y as f64) + (self.tx as f64);
                let y = m10 * (p.x as f64) + m11 * (p.y as f64) + (self.ty as f64);
                PointI64::new(x.round() as i64, y.round() as i64)
            }
        }
    }

    /// Applies this transform in full `f64` precision.
    #[must_use]
    pub fn transform_point_f64(self, x: f64, y: f64) -> (f64, f64) {
        let [m00, m01, m10, m11] = self.linear.matrix_f64();
        (
            m00 * x + m01 * y + self.tx as f64,
            m10 * x + m11 * y + self.ty as f64,
        )
    }

    /// Computes the tight axis-aligned bounding box of a transformed [`RectI64`].
    #[must_use]
    pub fn transform_rect_i64(self, r: RectI64) -> RectI64 {
        if r.is_empty() {
            return RectI64::EMPTY;
        }
        match self.linear {
            Linear2D::ExactD4(d4) => d4.apply_rect(r).translate(self.tx, self.ty),
            Linear2D::General(_) => {
                let corners = [
                    self.transform_point_i64(PointI64::new(r.min_x, r.min_y)),
                    self.transform_point_i64(PointI64::new(r.max_x, r.min_y)),
                    self.transform_point_i64(PointI64::new(r.max_x, r.max_y)),
                    self.transform_point_i64(PointI64::new(r.min_x, r.max_y)),
                ];
                let mut out = RectI64::EMPTY;
                for c in corners {
                    out = out.union_point(c);
                }
                out
            }
        }
    }

    /// Composes `self` after `rhs`: `(self.compose(rhs))(p) == self(rhs(p))`.
    #[must_use]
    pub fn compose(self, rhs: Self) -> Self {
        let linear = self.linear.compose(rhs.linear);
        let t = self.transform_point_i64(PointI64::new(rhs.tx, rhs.ty));
        Self {
            linear,
            tx: t.x,
            ty: t.y,
        }
    }

    /// Returns the inverse affine transform, or `None` if singular.
    #[must_use]
    pub fn inverse(self) -> Option<Self> {
        let inv_lin = self.linear.inverse()?;
        match inv_lin {
            Linear2D::ExactD4(d4) => {
                let nt = d4.apply_point(PointI64::new(-self.tx, -self.ty));
                Some(Self {
                    linear: inv_lin,
                    tx: nt.x,
                    ty: nt.y,
                })
            }
            Linear2D::General([m00, m01, m10, m11]) => {
                let tx = -(m00 * self.tx as f64 + m01 * self.ty as f64);
                let ty = -(m10 * self.tx as f64 + m11 * self.ty as f64);
                Some(Self {
                    linear: inv_lin,
                    tx: tx.round() as i64,
                    ty: ty.round() as i64,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn d4_group_laws_hold_for_all_pairs() {
        let p = PointI64::new(17, -41);
        for a in TransformD4::ALL {
            let inv = a.inverse();
            assert_eq!(a.compose(inv), TransformD4::R0, "a={a:?}");
            assert_eq!(inv.compose(a), TransformD4::R0, "a={a:?}");
            assert_eq!(inv.apply_point(a.apply_point(p)), p, "a={a:?}");
            for b in TransformD4::ALL {
                let composed = a.compose(b);
                assert_eq!(
                    composed.apply_point(p),
                    a.apply_point(b.apply_point(p)),
                    "a={a:?}, b={b:?}"
                );
            }
        }
    }

    #[test]
    fn affine_gds_exact_and_general() {
        let mx90 = Affine2D::from_gds(true, 1.0, 90.0, 100, 200);
        assert_eq!(mx90.as_d4(), Some(TransformD4::MX90));
        assert_eq!(
            mx90.transform_point_i64(PointI64::new(10, 30)),
            PointI64::new(130, 210)
        );

        let rot45_mag2 = Affine2D::from_gds(false, 2.0, 45.0, 50, -25);
        assert_eq!(rot45_mag2.as_d4(), None);
        let (x, y) = rot45_mag2.transform_point_f64(10.0, 0.0);
        let expected = 20.0 * std::f64::consts::FRAC_1_SQRT_2;
        assert!((x - (50.0 + expected)).abs() < 1e-9);
        assert!((y - (-25.0 + expected)).abs() < 1e-9);
    }

    #[test]
    fn affine_compose_and_inverse_exact() {
        let a = Affine2D::from_d4(TransformD4::MX90, 500, -300);
        let b = Affine2D::from_d4(TransformD4::R270, -120, 80);
        let c = a.compose(b);
        let p = PointI64::new(33, -77);
        assert_eq!(
            c.transform_point_i64(p),
            a.transform_point_i64(b.transform_point_i64(p))
        );
        let inv = c.inverse().expect("invertible");
        assert_eq!(inv.transform_point_i64(c.transform_point_i64(p)), p);
    }
}
