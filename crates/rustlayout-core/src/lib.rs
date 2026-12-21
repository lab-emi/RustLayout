// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Core DBU-exact geometry, transform, camera, layer, and error types for RustLayout.

#![deny(unsafe_code)]

pub mod camera;
pub mod error;
pub mod layer;
pub mod limits;
pub mod overlay;
pub mod rect;
pub mod transform;
pub mod units;

pub use camera::CameraState;
pub use error::{LayoutError, Result};
pub use layer::LayerKey;
pub use limits::ResourceLimits;
pub use overlay::{
    Heatmap, HeatmapTile, LayoutOverlay, MarkerSeverity, OverlayFrame, OverlayKind, OverlayLimits,
    OverlayMarker, OverlaySchema, thermal_rgba,
};
pub use rect::{PointI32, PointI64, RectI32, RectI64};
pub use transform::{Affine2D, Linear2D, TransformD4};
pub use units::{Dbu, Dbu64, LayoutUnits, decode_ibm_real8, encode_ibm_real8};
