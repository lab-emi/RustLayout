//! High-throughput deterministic GDSII binary stream writer.

use std::io::{self, Write};

use rustlayout_core::{LayoutUnits, PointI32, RectI32, encode_ibm_real8};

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

/// Deterministic timestamp used in `BGNLIB`/`BGNSTR` so generated GDSII bytes are reproducible.
const FIXED_TIMESTAMP: [i16; 12] = [2026, 1, 1, 0, 0, 0, 2026, 1, 1, 0, 0, 0];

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
        for (i, val) in FIXED_TIMESTAMP.iter().enumerate() {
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
