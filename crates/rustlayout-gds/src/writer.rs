// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! High-throughput deterministic GDSII binary stream writer.
//!
//! This is the single GDSII writer in RustLayout: `rustlayout-benchgen` fixtures, the
//! `rustlayout-edit` `.rlayout` exporter, and tests all share it. Output is byte-deterministic:
//! `BGNLIB`/`BGNSTR` carry the canonical `1970-01-01 00:00:00` timestamp, and
//! [`write_parsed_layout`] emits cells children-first with name tie-breaks and elements in a fixed
//! per-layer order.

use std::collections::BTreeSet;
use std::io::{self, Write};

use rustlayout_core::{
    Affine2D, LayoutUnits, Linear2D, PointI32, PointI64, RectI32, TransformD4, encode_ibm_real8,
};

use crate::model::{ParsedLayout, TextRecord};

/// GDSII record type + data type 16-bit opcodes (GDSII Stream Format 6.0).
pub mod opcode {
    pub const HEADER: u16 = 0x0002;
    pub const BGNLIB: u16 = 0x0102;
    pub const LIBNAME: u16 = 0x0206;
    pub const UNITS: u16 = 0x0305;
    pub const ENDLIB: u16 = 0x0400;
    pub const BGNSTR: u16 = 0x0502;
    pub const STRNAME: u16 = 0x0606;
    pub const ENDSTR: u16 = 0x0700;
    pub const BOUNDARY: u16 = 0x0800;
    pub const PATH: u16 = 0x0900;
    pub const SREF: u16 = 0x0A00;
    pub const AREF: u16 = 0x0B00;
    pub const TEXT: u16 = 0x0C00;
    pub const LAYER: u16 = 0x0D02;
    pub const DATATYPE: u16 = 0x0E02;
    pub const WIDTH: u16 = 0x0F03;
    pub const XY: u16 = 0x1003;
    pub const ENDEL: u16 = 0x1100;
    pub const SNAME: u16 = 0x1206;
    pub const COLROW: u16 = 0x1302;
    pub const NODE: u16 = 0x1500;
    pub const TEXTTYPE: u16 = 0x1602;
    pub const PRESENTATION: u16 = 0x1701;
    pub const STRING: u16 = 0x1906;
    pub const STRANS: u16 = 0x1A01;
    pub const MAG: u16 = 0x1B05;
    pub const ANGLE: u16 = 0x1C05;
    pub const PATHTYPE: u16 = 0x2102;
    pub const NODETYPE: u16 = 0x2A02;
    pub const PROPATTR: u16 = 0x2B02;
    pub const PROPVALUE: u16 = 0x2C06;
    pub const BOX: u16 = 0x2D00;
    pub const BOXTYPE: u16 = 0x2E02;
    pub const BGNEXTN: u16 = 0x3003;
    pub const ENDEXTN: u16 = 0x3103;
}

/// Canonical `1970-01-01 00:00:00` modification + access timestamp written into every
/// `BGNLIB`/`BGNSTR` so generated GDSII bytes never depend on wall-clock time.
pub const CANONICAL_TIMESTAMP: [i16; 12] = [1970, 1, 1, 0, 0, 0, 1970, 1, 1, 0, 0, 0];

/// Buffered GDSII stream writer tracking emitted byte count.
#[derive(Debug)]
pub struct GdsWriter<W: Write> {
    inner: W,
    bytes_written: u64,
}

impl<W: Write> GdsWriter<W> {
    /// Wraps any [`Write`] sink.
    #[must_use]
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            bytes_written: 0,
        }
    }

    /// Total bytes written so far.
    #[must_use]
    pub const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Flushes the underlying writer and returns it.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn into_inner(mut self) -> io::Result<W> {
        self.inner.flush()?;
        Ok(self.inner)
    }

    /// Writes raw bytes directly (useful for crafting hostile fixtures).
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_raw(&mut self, data: &[u8]) -> io::Result<()> {
        self.inner.write_all(data)?;
        self.bytes_written += data.len() as u64;
        Ok(())
    }

    fn write_empty_record(&mut self, op: u16) -> io::Result<()> {
        let mut buf = [0u8; 4];
        buf[0..2].copy_from_slice(&4u16.to_be_bytes());
        buf[2..4].copy_from_slice(&op.to_be_bytes());
        self.write_raw(&buf)
    }

    fn write_i16_record(&mut self, op: u16, val: i16) -> io::Result<()> {
        let mut buf = [0u8; 6];
        buf[0..2].copy_from_slice(&6u16.to_be_bytes());
        buf[2..4].copy_from_slice(&op.to_be_bytes());
        buf[4..6].copy_from_slice(&val.to_be_bytes());
        self.write_raw(&buf)
    }

    fn write_u16_record(&mut self, op: u16, val: u16) -> io::Result<()> {
        let mut buf = [0u8; 6];
        buf[0..2].copy_from_slice(&6u16.to_be_bytes());
        buf[2..4].copy_from_slice(&op.to_be_bytes());
        buf[4..6].copy_from_slice(&val.to_be_bytes());
        self.write_raw(&buf)
    }

    fn write_i32_record(&mut self, op: u16, val: i32) -> io::Result<()> {
        let mut buf = [0u8; 8];
        buf[0..2].copy_from_slice(&8u16.to_be_bytes());
        buf[2..4].copy_from_slice(&op.to_be_bytes());
        buf[4..8].copy_from_slice(&val.to_be_bytes());
        self.write_raw(&buf)
    }

    fn write_real8_record(&mut self, op: u16, val: f64) -> io::Result<()> {
        let mut buf = [0u8; 12];
        buf[0..2].copy_from_slice(&12u16.to_be_bytes());
        buf[2..4].copy_from_slice(&op.to_be_bytes());
        buf[4..12].copy_from_slice(&encode_ibm_real8(val));
        self.write_raw(&buf)
    }

    fn write_string_record(&mut self, op: u16, text: &str) -> io::Result<()> {
        let raw = text.as_bytes();
        let pad = raw.len() & 1;
        let rec_len = u16::try_from(4 + raw.len() + pad)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "GDSII string too long"))?;
        let mut hdr = [0u8; 4];
        hdr[0..2].copy_from_slice(&rec_len.to_be_bytes());
        hdr[2..4].copy_from_slice(&op.to_be_bytes());
        self.write_raw(&hdr)?;
        self.write_raw(raw)?;
        if pad == 1 {
            self.write_raw(&[0u8])?;
        }
        Ok(())
    }

    fn write_timestamp_record(&mut self, op: u16) -> io::Result<()> {
        let mut buf = [0u8; 28];
        buf[0..2].copy_from_slice(&28u16.to_be_bytes());
        buf[2..4].copy_from_slice(&op.to_be_bytes());
        for (i, val) in CANONICAL_TIMESTAMP.iter().enumerate() {
            let start = 4 + i * 2;
            buf[start..start + 2].copy_from_slice(&val.to_be_bytes());
        }
        self.write_raw(&buf)
    }

    /// Writes `HEADER`, `BGNLIB`, `LIBNAME`, and `UNITS`.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn begin_library(&mut self, lib_name: &str, units: LayoutUnits) -> io::Result<()> {
        self.write_i16_record(opcode::HEADER, 600)?;
        self.write_timestamp_record(opcode::BGNLIB)?;
        self.write_string_record(opcode::LIBNAME, lib_name)?;
        let mut buf = [0u8; 20];
        buf[0..2].copy_from_slice(&20u16.to_be_bytes());
        buf[2..4].copy_from_slice(&opcode::UNITS.to_be_bytes());
        buf[4..12].copy_from_slice(&encode_ibm_real8(units.user_unit_per_dbu));
        buf[12..20].copy_from_slice(&encode_ibm_real8(units.meters_per_dbu));
        self.write_raw(&buf)
    }

    /// Writes `ENDLIB`.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn end_library(&mut self) -> io::Result<()> {
        self.write_empty_record(opcode::ENDLIB)
    }

    /// Writes `BGNSTR` and `STRNAME`.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn begin_structure(&mut self, name: &str) -> io::Result<()> {
        self.write_timestamp_record(opcode::BGNSTR)?;
        self.write_string_record(opcode::STRNAME, name)
    }

    /// Writes `ENDSTR`.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn end_structure(&mut self) -> io::Result<()> {
        self.write_empty_record(opcode::ENDSTR)
    }

    /// Writes an axis-aligned rectangle as a compact 64-byte `BOUNDARY` sequence.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_rect(&mut self, layer: u16, datatype: u16, rect: RectI32) -> io::Result<()> {
        let mut buf = [0u8; 64];
        // BOUNDARY (0..4)
        buf[0..4].copy_from_slice(&[0x00, 0x04, 0x08, 0x00]);
        // LAYER (4..10)
        buf[4..8].copy_from_slice(&[0x00, 0x06, 0x0D, 0x02]);
        buf[8..10].copy_from_slice(&layer.to_be_bytes());
        // DATATYPE (10..16)
        buf[10..14].copy_from_slice(&[0x00, 0x06, 0x0E, 0x02]);
        buf[14..16].copy_from_slice(&datatype.to_be_bytes());
        // XY: 4 + 5*8 = 44 bytes (16..60)
        buf[16..20].copy_from_slice(&[0x00, 0x2C, 0x10, 0x03]);
        let x0 = rect.min_x.to_be_bytes();
        let y0 = rect.min_y.to_be_bytes();
        let x1 = rect.max_x.to_be_bytes();
        let y1 = rect.max_y.to_be_bytes();
        buf[20..24].copy_from_slice(&x0);
        buf[24..28].copy_from_slice(&y0);
        buf[28..32].copy_from_slice(&x1);
        buf[32..36].copy_from_slice(&y0);
        buf[36..40].copy_from_slice(&x1);
        buf[40..44].copy_from_slice(&y1);
        buf[44..48].copy_from_slice(&x0);
        buf[48..52].copy_from_slice(&y1);
        buf[52..56].copy_from_slice(&x0);
        buf[56..60].copy_from_slice(&y0);
        // ENDEL (60..64)
        buf[60..64].copy_from_slice(&[0x00, 0x04, 0x11, 0x00]);
        self.write_raw(&buf)
    }

    /// Writes a GDSII `BOX` element (closed 5-vertex rectangle).
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_box(&mut self, layer: u16, boxtype: u16, rect: RectI32) -> io::Result<()> {
        self.write_empty_record(opcode::BOX)?;
        self.write_u16_record(opcode::LAYER, layer)?;
        self.write_u16_record(opcode::BOXTYPE, boxtype)?;
        let pts = [
            PointI32::new(rect.min_x, rect.min_y),
            PointI32::new(rect.max_x, rect.min_y),
            PointI32::new(rect.max_x, rect.max_y),
            PointI32::new(rect.min_x, rect.max_y),
            PointI32::new(rect.min_x, rect.min_y),
        ];
        self.write_xy(&pts)?;
        self.write_empty_record(opcode::ENDEL)
    }

    /// Writes a `BOUNDARY` polygon with optional property pairs. Automatically closes the ring if needed.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_boundary(
        &mut self,
        layer: u16,
        datatype: u16,
        points: &[PointI32],
        props: &[(u16, &str)],
    ) -> io::Result<()> {
        self.write_empty_record(opcode::BOUNDARY)?;
        self.write_u16_record(opcode::LAYER, layer)?;
        self.write_u16_record(opcode::DATATYPE, datatype)?;
        if !points.is_empty() && points.first() != points.last() {
            let mut closed = Vec::with_capacity(points.len() + 1);
            closed.extend_from_slice(points);
            closed.push(points[0]);
            self.write_xy(&closed)?;
        } else {
            self.write_xy(points)?;
        }
        for &(attr, val) in props {
            self.write_u16_record(opcode::PROPATTR, attr)?;
            self.write_string_record(opcode::PROPVALUE, val)?;
        }
        self.write_empty_record(opcode::ENDEL)
    }

    /// Writes a GDSII `PATH` element with explicit `pathtype`, `width`, and optional `bgnextn`/`endextn`.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_path(
        &mut self,
        layer: u16,
        datatype: u16,
        pathtype: i16,
        width: i32,
        bgnextn: Option<i32>,
        endextn: Option<i32>,
        points: &[PointI32],
    ) -> io::Result<()> {
        self.write_empty_record(opcode::PATH)?;
        self.write_u16_record(opcode::LAYER, layer)?;
        self.write_u16_record(opcode::DATATYPE, datatype)?;
        self.write_i16_record(opcode::PATHTYPE, pathtype)?;
        self.write_i32_record(opcode::WIDTH, width)?;
        if let Some(bgn) = bgnextn {
            self.write_i32_record(opcode::BGNEXTN, bgn)?;
        }
        if let Some(end) = endextn {
            self.write_i32_record(opcode::ENDEXTN, end)?;
        }
        self.write_xy(points)?;
        self.write_empty_record(opcode::ENDEL)
    }

    /// Writes a GDSII `SREF` structure reference.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_sref(
        &mut self,
        sname: &str,
        origin: PointI32,
        reflect_x: bool,
        mag: Option<f64>,
        angle_deg: Option<f64>,
    ) -> io::Result<()> {
        self.write_empty_record(opcode::SREF)?;
        self.write_string_record(opcode::SNAME, sname)?;
        if reflect_x || mag.is_some() || angle_deg.is_some() {
            let strans: u16 = if reflect_x { 0x8000 } else { 0 };
            self.write_u16_record(opcode::STRANS, strans)?;
            if let Some(m) = mag {
                self.write_real8_record(opcode::MAG, m)?;
            }
            if let Some(a) = angle_deg {
                self.write_real8_record(opcode::ANGLE, a)?;
            }
        }
        self.write_xy(&[origin])?;
        self.write_empty_record(opcode::ENDEL)
    }

    /// Writes a GDSII `AREF` array reference.
    ///
    /// Per GDSII 6.0 spec, `col_end = origin + cols * col_step` and `row_end = origin + rows * row_step`.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_aref(
        &mut self,
        sname: &str,
        cols: u16,
        rows: u16,
        origin: PointI32,
        col_end: PointI32,
        row_end: PointI32,
        reflect_x: bool,
        mag: Option<f64>,
        angle_deg: Option<f64>,
    ) -> io::Result<()> {
        self.write_empty_record(opcode::AREF)?;
        self.write_string_record(opcode::SNAME, sname)?;
        if reflect_x || mag.is_some() || angle_deg.is_some() {
            let strans: u16 = if reflect_x { 0x8000 } else { 0 };
            self.write_u16_record(opcode::STRANS, strans)?;
            if let Some(m) = mag {
                self.write_real8_record(opcode::MAG, m)?;
            }
            if let Some(a) = angle_deg {
                self.write_real8_record(opcode::ANGLE, a)?;
            }
        }
        let mut colrow = [0u8; 8];
        colrow[0..2].copy_from_slice(&8u16.to_be_bytes());
        colrow[2..4].copy_from_slice(&opcode::COLROW.to_be_bytes());
        colrow[4..6].copy_from_slice(&cols.to_be_bytes());
        colrow[6..8].copy_from_slice(&rows.to_be_bytes());
        self.write_raw(&colrow)?;
        self.write_xy(&[origin, col_end, row_end])?;
        self.write_empty_record(opcode::ENDEL)
    }

    /// Writes a GDSII `TEXT` element.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_text(
        &mut self,
        layer: u16,
        texttype: u16,
        position: PointI32,
        text: &str,
        presentation: Option<u16>,
        mag: Option<f64>,
        angle_deg: Option<f64>,
    ) -> io::Result<()> {
        self.write_empty_record(opcode::TEXT)?;
        self.write_u16_record(opcode::LAYER, layer)?;
        self.write_u16_record(opcode::TEXTTYPE, texttype)?;
        if let Some(pres) = presentation {
            self.write_u16_record(opcode::PRESENTATION, pres)?;
        }
        if mag.is_some() || angle_deg.is_some() {
            self.write_u16_record(opcode::STRANS, 0)?;
            if let Some(m) = mag {
                self.write_real8_record(opcode::MAG, m)?;
            }
            if let Some(a) = angle_deg {
                self.write_real8_record(opcode::ANGLE, a)?;
            }
        }
        self.write_xy(&[position])?;
        self.write_string_record(opcode::STRING, text)?;
        self.write_empty_record(opcode::ENDEL)
    }

    /// Writes a GDSII `NODE` element.
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_node(&mut self, layer: u16, nodetype: u16, points: &[PointI32]) -> io::Result<()> {
        self.write_empty_record(opcode::NODE)?;
        self.write_u16_record(opcode::LAYER, layer)?;
        self.write_u16_record(opcode::NODETYPE, nodetype)?;
        self.write_xy(points)?;
        self.write_empty_record(opcode::ENDEL)
    }

    /// Writes one or more `XY` records (splitting automatically when a polygon exceeds 8191 vertices
    /// per GDSII 16-bit record length cap).
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_xy(&mut self, points: &[PointI32]) -> io::Result<()> {
        // Max bytes in a single GDSII record = 65535 -> 4-byte header + 8191 * 8 = 65532 bytes.
        const MAX_PTS_PER_RECORD: usize = 8191;
        if points.is_empty() {
            return self.write_empty_record(opcode::XY);
        }
        let mut scratch = Vec::with_capacity(4 + points.len().min(MAX_PTS_PER_RECORD) * 8);
        for chunk in points.chunks(MAX_PTS_PER_RECORD) {
            scratch.clear();
            let rec_len = (4 + chunk.len() * 8) as u16;
            scratch.extend_from_slice(&rec_len.to_be_bytes());
            scratch.extend_from_slice(&opcode::XY.to_be_bytes());
            for pt in chunk {
                scratch.extend_from_slice(&pt.x.to_be_bytes());
                scratch.extend_from_slice(&pt.y.to_be_bytes());
            }
            self.write_raw(&scratch)?;
        }
        Ok(())
    }
}

impl<W: Write> GdsWriter<W> {
    /// Writes an `SREF` from an exact [`Affine2D`] placement (`STRANS`/`MAG`/`ANGLE` derived via
    /// [`gds_strans_of`]; identity placements emit no `STRANS`).
    ///
    /// # Errors
    /// Propagates any underlying I/O error, or [`io::ErrorKind::InvalidInput`] if the origin does
    /// not fit the GDSII 32-bit coordinate range.
    pub fn write_sref_affine(&mut self, sname: &str, transform: Affine2D) -> io::Result<()> {
        let origin = point_i32(PointI64::new(transform.tx, transform.ty))?;
        let (reflect_x, mag, angle) = gds_strans_of(transform.linear);
        self.write_sref(sname, origin, reflect_x, mag, angle)
    }

    /// Writes an `AREF` from an exact [`Affine2D`] element-`(0, 0)` placement and the total
    /// column/row displacement vectors (`p1 - p0`, `p2 - p0`).
    ///
    /// # Errors
    /// Propagates any underlying I/O error, or [`io::ErrorKind::InvalidInput`] if a lattice point
    /// does not fit the GDSII 32-bit coordinate range.
    pub fn write_aref_affine(
        &mut self,
        sname: &str,
        cols: u16,
        rows: u16,
        transform: Affine2D,
        col_vec: PointI64,
        row_vec: PointI64,
    ) -> io::Result<()> {
        let origin = PointI64::new(transform.tx, transform.ty);
        let p0 = point_i32(origin)?;
        let p1 = point_i32(PointI64::new(
            origin.x.saturating_add(col_vec.x),
            origin.y.saturating_add(col_vec.y),
        ))?;
        let p2 = point_i32(PointI64::new(
            origin.x.saturating_add(row_vec.x),
            origin.y.saturating_add(row_vec.y),
        ))?;
        let (reflect_x, mag, angle) = gds_strans_of(transform.linear);
        self.write_aref(sname, cols, rows, p0, p1, p2, reflect_x, mag, angle)
    }

    /// Writes a parsed [`TextRecord`] verbatim (`PRESENTATION` when non-zero; `STRANS` bits plus
    /// `MAG`/`ANGLE` only when they differ from the GDSII defaults).
    ///
    /// # Errors
    /// Propagates any underlying I/O error.
    pub fn write_text_record(
        &mut self,
        layer: u16,
        texttype: u16,
        text: &TextRecord,
    ) -> io::Result<()> {
        self.write_empty_record(opcode::TEXT)?;
        self.write_u16_record(opcode::LAYER, layer)?;
        self.write_u16_record(opcode::TEXTTYPE, texttype)?;
        if text.presentation != 0 {
            self.write_u16_record(opcode::PRESENTATION, text.presentation)?;
        }
        let has_mag = text.mag != 1.0;
        let has_angle = text.angle_deg != 0.0;
        if text.strans != 0 || has_mag || has_angle {
            self.write_u16_record(opcode::STRANS, text.strans)?;
            if has_mag {
                self.write_real8_record(opcode::MAG, text.mag)?;
            }
            if has_angle {
                self.write_real8_record(opcode::ANGLE, text.angle_deg)?;
            }
        }
        self.write_xy(&[text.position])?;
        self.write_string_record(opcode::STRING, &text.text)?;
        self.write_empty_record(opcode::ENDEL)
    }
}

fn point_i32(p: PointI64) -> io::Result<PointI32> {
    match (i32::try_from(p.x), i32::try_from(p.y)) {
        (Ok(x), Ok(y)) => Ok(PointI32::new(x, y)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "coordinate ({}, {}) exceeds the GDSII 32-bit DBU range",
                p.x, p.y
            ),
        )),
    }
}

/// Exact GDSII `UNITS` for an integer `dbu_per_um` grid (`1000` = 1 nm DBU, 1 um user unit).
///
/// `1000` maps to [`LayoutUnits::NANOMETER`] bit-for-bit so `.rlayout` compiles and GDS read-back
/// agree on `meters_per_dbu` exactly. Returns `None` for `0`.
#[must_use]
pub fn layout_units_from_dbu_per_um(dbu_per_um: u32) -> Option<LayoutUnits> {
    match dbu_per_um {
        0 => None,
        1000 => Some(LayoutUnits::NANOMETER),
        n => LayoutUnits::try_new(1.0 / f64::from(n), 1.0e-6 / f64::from(n)),
    }
}

/// Decomposes a placement's linear part into GDSII `(reflect_x, MAG, ANGLE)`.
///
/// Exact D4 orientations return `MAG = None` and `ANGLE = Some(90 * q)` (or `None` for `0`).
/// General matrices are decomposed as `R(angle) * S(mag) * Mx?`.
#[must_use]
pub fn gds_strans_of(linear: Linear2D) -> (bool, Option<f64>, Option<f64>) {
    match linear {
        Linear2D::ExactD4(d4) => {
            let q = d4.rotation_quarters();
            let angle = (q != 0).then(|| f64::from(q) * 90.0);
            (d4.is_mirrored(), None, angle)
        }
        Linear2D::General([m00, m01, m10, m11]) => {
            let det = m00 * m11 - m01 * m10;
            let reflect_x = det < 0.0;
            let mag = m00.hypot(m10);
            let mut angle = m10.atan2(m00).to_degrees();
            if angle < 0.0 {
                angle += 360.0;
            }
            let mag = ((mag - 1.0).abs() > 1.0e-12).then_some(mag);
            let angle = (angle.abs() > 1.0e-12).then_some(angle);
            (reflect_x, mag, angle)
        }
    }
}

/// Returns the exact D4 orientation for GDSII `(reflect_x, angle_deg)` when `angle_deg` is a
/// multiple of 90 degrees.
#[must_use]
pub fn d4_from_gds(reflect_x: bool, angle_deg: i64) -> Option<TransformD4> {
    if angle_deg.rem_euclid(90) != 0 {
        return None;
    }
    let q = (angle_deg.rem_euclid(360) / 90) as u8;
    Some(TransformD4::from_reflect_and_quarters(reflect_x, q))
}

/// Deterministic definition order: every cell after all cells it references (children first),
/// unresolved external placeholders omitted. Hierarchies are visited from `layout.top_cells`
/// in order (so the primary top cell, and the relative order of top cells, survive a
/// write/parse round trip), then from any remaining cells by name; children are visited by name.
#[must_use]
pub fn canonical_cell_order(layout: &ParsedLayout) -> Vec<usize> {
    let n = layout.cells.len();
    let mut by_name: Vec<usize> = (0..n).collect();
    by_name.sort_by(|&a, &b| {
        layout.cells[a]
            .name
            .cmp(&layout.cells[b].name)
            .then(a.cmp(&b))
    });
    let roots: Vec<usize> = layout
        .top_cells
        .iter()
        .map(|id| id.index())
        .filter(|&i| i < n)
        .chain(by_name)
        .collect();
    let children = |idx: usize| -> Vec<usize> {
        let cell = &layout.cells[idx];
        let set: BTreeSet<(&str, usize)> = cell
            .srefs
            .iter()
            .map(|s| s.target.index())
            .chain(cell.arefs.iter().map(|a| a.target.index()))
            .filter(|&t| t < n)
            .map(|t| (layout.cells[t].name.as_str(), t))
            .collect();
        set.into_iter().map(|(_, t)| t).collect()
    };
    let mut state = vec![0u8; n];
    let mut order = Vec::with_capacity(n);
    for &root in &roots {
        if state[root] != 0 {
            continue;
        }
        state[root] = 1;
        let mut stack: Vec<(usize, Vec<usize>, usize)> = vec![(root, children(root), 0)];
        while let Some((node, kids, cursor)) = stack.last_mut() {
            if let Some(&child) = kids.get(*cursor) {
                *cursor += 1;
                if state[child] == 0 {
                    state[child] = 1;
                    let grand = children(child);
                    stack.push((child, grand, 0));
                }
            } else {
                let done = *node;
                state[done] = 2;
                stack.pop();
                if !layout.cells[done].is_placeholder {
                    order.push(done);
                }
            }
        }
    }
    order
}

/// Serializes a complete [`ParsedLayout`] as a byte-deterministic GDSII stream.
///
/// Cells follow [`canonical_cell_order`]. Inside each cell, layers are emitted in [`LayerKey`]
/// order and, per layer, rectangles (`BOUNDARY`), polygons, paths, then texts in arena order;
/// `SREF`s and `AREF`s follow in record order. `NODE` elements and per-shape properties are not
/// re-emitted (the parsed model only keeps their counts / an ambiguous shape index).
///
/// Returns the number of bytes written.
///
/// # Errors
/// Propagates I/O errors and rejects coordinates outside the GDSII 32-bit range.
///
/// [`LayerKey`]: rustlayout_core::LayerKey
pub fn write_parsed_layout<W: Write>(sink: W, layout: &ParsedLayout) -> io::Result<u64> {
    let mut w = GdsWriter::new(sink);
    w.begin_library(&layout.lib_name, layout.units)?;
    for idx in canonical_cell_order(layout) {
        let cell = &layout.cells[idx];
        w.begin_structure(&cell.name)?;
        for (key, shapes) in &cell.layers {
            for &rect in &shapes.rects {
                w.write_rect(key.layer, key.datatype, rect)?;
            }
            for poly in &shapes.polys {
                let start = poly.vertex_start as usize;
                let end = start + poly.vertex_len as usize;
                let pts = shapes.poly_vertices.get(start..end).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "polygon vertex span out of range",
                    )
                })?;
                w.write_boundary(key.layer, key.datatype, pts, &[])?;
            }
            for path in &shapes.paths {
                let start = path.vertex_start as usize;
                let end = start + path.vertex_len as usize;
                let pts = shapes.path_vertices.get(start..end).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "path vertex span out of range")
                })?;
                let custom = path.pathtype == 4;
                w.write_path(
                    key.layer,
                    key.datatype,
                    i16::from(path.pathtype),
                    path.width,
                    custom.then_some(path.bgnextn),
                    custom.then_some(path.endextn),
                    pts,
                )?;
            }
            for text in &shapes.texts {
                w.write_text_record(key.layer, key.datatype, text)?;
            }
        }
        for sref in &cell.srefs {
            let target = layout.cells.get(sref.target.index()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "SREF target out of range")
            })?;
            w.write_sref_affine(&target.name, sref.transform)?;
        }
        for aref in &cell.arefs {
            let target = layout.cells.get(aref.target.index()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "AREF target out of range")
            })?;
            w.write_aref_affine(
                &target.name,
                aref.cols,
                aref.rows,
                aref.transform,
                aref.col_vec,
                aref.row_vec,
            )?;
        }
        w.end_structure()?;
    }
    w.end_library()?;
    let written = w.bytes_written();
    w.into_inner()?;
    Ok(written)
}

/// Serializes a [`ParsedLayout`] to an in-memory byte-deterministic GDSII stream.
///
/// # Errors
/// See [`write_parsed_layout`].
pub fn parsed_layout_to_gds_bytes(layout: &ParsedLayout) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    write_parsed_layout(&mut out, layout)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_gds_bytes;
    use rustlayout_core::ResourceLimits;

    #[test]
    fn timestamp_is_canonical_epoch() {
        let mut buf = Vec::new();
        let mut w = GdsWriter::new(&mut buf);
        w.begin_library("LIB", LayoutUnits::NANOMETER).expect("lib");
        // HEADER(6) then BGNLIB(28): year at offset 6 + 4.
        assert_eq!(&buf[10..12], &1970i16.to_be_bytes());
        assert_eq!(&buf[22..24], &1970i16.to_be_bytes());
    }

    #[test]
    fn dbu_units_roundtrip_bit_exact() {
        for d in [1000u32, 2000, 100, 1, 4000] {
            let units = layout_units_from_dbu_per_um(d).expect("units");
            let mut buf = Vec::new();
            let mut w = GdsWriter::new(&mut buf);
            w.begin_library("LIB", units).expect("lib");
            w.begin_structure("TOP").expect("str");
            w.write_rect(1, 0, RectI32::new(0, 0, 10, 10))
                .expect("rect");
            w.end_structure().expect("end");
            w.end_library().expect("endlib");
            let parsed = parse_gds_bytes(&buf, &ResourceLimits::standard()).expect("parse");
            assert_eq!(
                parsed.units.meters_per_dbu.to_bits(),
                units.meters_per_dbu.to_bits(),
                "dbu_per_um {d}"
            );
            assert_eq!(
                parsed.units.user_unit_per_dbu.to_bits(),
                units.user_unit_per_dbu.to_bits()
            );
        }
        assert!(layout_units_from_dbu_per_um(0).is_none());
    }

    #[test]
    fn parsed_layout_roundtrip_is_byte_identical() {
        let mut buf = Vec::new();
        let mut w = GdsWriter::new(&mut buf);
        w.begin_library("RT", LayoutUnits::NANOMETER).expect("lib");
        w.begin_structure("LEAF").expect("leaf");
        w.write_rect(1, 0, RectI32::new(0, 0, 100, 50))
            .expect("rect");
        w.write_boundary(
            2,
            3,
            &[
                PointI32::new(0, 0),
                PointI32::new(40, 0),
                PointI32::new(40, 10),
                PointI32::new(10, 30),
            ],
            &[],
        )
        .expect("poly");
        w.write_path(
            3,
            0,
            4,
            20,
            Some(5),
            Some(7),
            &[PointI32::new(0, 0), PointI32::new(0, 90)],
        )
        .expect("path");
        w.write_text(4, 1, PointI32::new(5, 5), "A", Some(5), None, Some(90.0))
            .expect("text");
        w.end_structure().expect("end");
        w.begin_structure("TOP").expect("top");
        w.write_sref("LEAF", PointI32::new(10, 20), true, None, Some(270.0))
            .expect("sref");
        w.write_aref(
            "LEAF",
            3,
            2,
            PointI32::new(0, 0),
            PointI32::new(600, 0),
            PointI32::new(0, 400),
            false,
            None,
            Some(90.0),
        )
        .expect("aref");
        w.end_structure().expect("end");
        w.end_library().expect("endlib");

        let limits = ResourceLimits::standard();
        let a = parse_gds_bytes(&buf, &limits).expect("parse a");
        let bytes_a = parsed_layout_to_gds_bytes(&a).expect("write a");
        let b = parse_gds_bytes(&bytes_a, &limits).expect("parse b");
        let bytes_b = parsed_layout_to_gds_bytes(&b).expect("write b");
        assert_eq!(
            bytes_a, bytes_b,
            "canonical re-serialization is a fixed point"
        );
        assert_eq!(
            bytes_a, buf,
            "children-first canonical order matches hand-written stream"
        );
        let top = b.cell_id("TOP").expect("TOP");
        let sref = b.cells[top.index()].srefs[0];
        assert_eq!(sref.transform.as_d4(), Some(TransformD4::MY90));
    }
}
