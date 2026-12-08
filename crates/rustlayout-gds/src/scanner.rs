//! Phase 0 ultra-fast structural record scanner and intra-cell `ENDEL` chunk splitter.

#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::Read;
use std::ops::Range;

use rustlayout_core::{LayoutError, LayoutUnits, ResourceLimits, Result, decode_ibm_real8};

/// GDSII 16-bit record opcodes.
pub mod op {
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

/// Target byte size per parallel chunk inside giant flat cells (`8 MiB`).
pub const CHUNK_TARGET_BYTES: usize = 8 * 1024 * 1024;

/// Scanned byte span of a single GDSII structure (`BGNSTR..ENDSTR`).
#[derive(Debug, Clone)]
pub struct StructureSpan {
    /// Structure name decoded from `STRNAME`.
    pub name: String,
    /// One or more `ENDEL`-aligned byte ranges covering the structure's elements.
    pub chunks: Vec<Range<usize>>,
}

/// Result of Phase 0 structural scan.
#[derive(Debug, Clone)]
pub struct ScanIndex {
    /// Library name decoded from `LIBNAME`.
    pub lib_name: String,
    /// Unit scaling decoded from `UNITS`.
    pub units: LayoutUnits,
    /// Ordered list of discovered structures and their parallel decode chunks.
    pub structures: Vec<StructureSpan>,
    /// Total number of chunks across all structures.
    pub total_chunks: usize,
}

/// Decodes a GDSII ASCII string record payload, stripping any trailing NUL padding byte.
#[inline]
#[must_use]
pub fn decode_gds_string(payload: &[u8]) -> String {
    let trimmed = match payload.last() {
        Some(0) => &payload[..payload.len() - 1],
        _ => payload,
    };
    let end = trimmed
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(trimmed.len());
    String::from_utf8_lossy(&trimmed[..end]).into_owned()
}

/// Checks whether `slice` (length >= 64) starts with the canonical 64-byte rectangle element:
/// `BOUNDARY(4) + LAYER(6) + DATATYPE(6) + XY(44) + ENDEL(4)`.
#[inline]
pub(crate) fn is_canonical_rect64(slice: &[u8]) -> bool {
    slice.len() >= 64
        && slice[0..4] == [0x00, 0x04, 0x08, 0x00]
        && slice[4..8] == [0x00, 0x06, 0x0D, 0x02]
        && slice[10..14] == [0x00, 0x06, 0x0E, 0x02]
        && slice[16..20] == [0x00, 0x2C, 0x10, 0x03]
        && slice[60..64] == [0x00, 0x04, 0x11, 0x00]
}

/// Streaming Phase 0 scanner state shared by both in-memory slice and buffered-file scanning.
struct ScannerState {
    lib_name: String,
    units: LayoutUnits,
    structures: Vec<StructureSpan>,
    total_chunks: usize,
    in_structure: bool,
    cur_name: Option<String>,
    cur_chunks: Vec<Range<usize>>,
    chunk_start: usize,
    next_split: usize,
    saw_endlib: bool,
}

impl ScannerState {
    fn new() -> Self {
        Self {
            lib_name: String::new(),
            units: LayoutUnits::NANOMETER,
            structures: Vec::new(),
            total_chunks: 0,
            in_structure: false,
            cur_name: None,
            cur_chunks: Vec::new(),
            chunk_start: 0,
            next_split: usize::MAX,
            saw_endlib: false,
        }
    }

    fn process_record(
        &mut self,
        abs_pos: usize,
        opcode: u16,
        payload: &[u8],
        next_abs_pos: usize,
        limits: &ResourceLimits,
    ) -> Result<()> {
        if self.in_structure && opcode >= op::BOUNDARY {
            if next_abs_pos >= self.next_split && opcode == op::ENDEL {
                self.cur_chunks.push(self.chunk_start..next_abs_pos);
                self.chunk_start = next_abs_pos;
                self.next_split = next_abs_pos.saturating_add(CHUNK_TARGET_BYTES);
            }
            return Ok(());
        }

        match opcode {
            op::LIBNAME => {
                self.lib_name = decode_gds_string(payload);
            }
            op::UNITS => {
                if payload.len() != 16 {
                    return Err(LayoutError::InvalidGdsRecord {
                        offset: abs_pos as u64,
                        message: format!("UNITS payload must be 16 bytes, got {}", payload.len()),
                    });
                }
                let u0 = decode_ibm_real8(payload[0..8].try_into().expect("8 bytes"));
                let u1 = decode_ibm_real8(payload[8..16].try_into().expect("8 bytes"));
                self.units =
                    LayoutUnits::try_new(u0, u1).ok_or_else(|| LayoutError::InvalidGdsRecord {
                        offset: abs_pos as u64,
                        message: format!("invalid UNITS values: ({u0}, {u1})"),
                    })?;
            }
            op::BGNSTR => {
                if self.in_structure {
                    return Err(LayoutError::InvalidGdsRecord {
                        offset: abs_pos as u64,
                        message: "nested BGNSTR without closing ENDSTR".to_owned(),
                    });
                }
                ResourceLimits::check_u64(
                    "max_cells",
                    (self.structures.len() + 1) as u64,
                    limits.max_cells as u64,
                )?;
                self.in_structure = true;
                self.cur_name = None;
                self.cur_chunks.clear();
                self.chunk_start = next_abs_pos;
                self.next_split = next_abs_pos.saturating_add(CHUNK_TARGET_BYTES);
            }
            op::STRNAME => {
                if !self.in_structure {
                    return Err(LayoutError::InvalidGdsRecord {
                        offset: abs_pos as u64,
                        message: "STRNAME outside BGNSTR".to_owned(),
                    });
                }
                self.cur_name = Some(decode_gds_string(payload));
                self.chunk_start = next_abs_pos;
                self.next_split = next_abs_pos.saturating_add(CHUNK_TARGET_BYTES);
            }
            op::ENDSTR => {
                if !self.in_structure {
                    return Err(LayoutError::InvalidGdsRecord {
                        offset: abs_pos as u64,
                        message: "ENDSTR without matching BGNSTR".to_owned(),
                    });
                }
                if self.chunk_start < abs_pos {
                    self.cur_chunks.push(self.chunk_start..abs_pos);
                }
                let name = self
                    .cur_name
                    .take()
                    .ok_or_else(|| LayoutError::InvalidGdsRecord {
                        offset: abs_pos as u64,
                        message: "structure missing STRNAME before ENDSTR".to_owned(),
                    })?;
                self.total_chunks += self.cur_chunks.len();
                self.structures.push(StructureSpan {
                    name,
                    chunks: std::mem::take(&mut self.cur_chunks),
                });
                self.in_structure = false;
                self.next_split = usize::MAX;
            }
            op::ENDLIB => {
                if self.in_structure {
                    return Err(LayoutError::InvalidGdsRecord {
                        offset: abs_pos as u64,
                        message: "ENDLIB encountered inside open structure".to_owned(),
                    });
                }
                self.saw_endlib = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self, total_bytes: usize) -> Result<ScanIndex> {
        if self.in_structure {
            return Err(LayoutError::UnexpectedEof {
                offset: total_bytes as u64,
                context: "unclosed structure (missing ENDSTR)".to_owned(),
            });
        }
        if !self.saw_endlib {
            return Err(LayoutError::UnexpectedEof {
                offset: total_bytes as u64,
                context: "missing ENDLIB marker".to_owned(),
            });
        }
        Ok(ScanIndex {
            lib_name: self.lib_name,
            units: self.units,
            structures: self.structures,
            total_chunks: self.total_chunks,
        })
    }
}

/// Scans a contiguous byte buffer starting at absolute stream offset `base_offset`, returning
/// the number of complete bytes consumed.
fn scan_buffer_chunk(
    state: &mut ScannerState,
    buf: &[u8],
    base_offset: usize,
    is_eof: bool,
    limits: &ResourceLimits,
) -> Result<usize> {
    let mut local = 0usize;
    let len = buf.len();

    while local < len && !state.saw_endlib {
        // Ultra-fast 64-byte canonical rectangle skip (5 GDS records in 1 check!)
        if state.in_structure {
            while local + 64 <= len && is_canonical_rect64(&buf[local..]) {
                local += 64;
                let abs_end = base_offset + local;
                if abs_end >= state.next_split {
                    state.cur_chunks.push(state.chunk_start..abs_end);
                    state.chunk_start = abs_end;
                    state.next_split = abs_end.saturating_add(CHUNK_TARGET_BYTES);
                }
            }
            if local >= len {
                break;
            }
        }

        if local + 4 > len {
            if is_eof {
                return Err(LayoutError::UnexpectedEof {
                    offset: (base_offset + local) as u64,
                    context: "record header".to_owned(),
                });
            }
            break;
        }

        let rec_len = u16::from_be_bytes([buf[local], buf[local + 1]]) as usize;
        let opcode = u16::from_be_bytes([buf[local + 2], buf[local + 3]]);

        if rec_len < 4 {
            return Err(LayoutError::InvalidGdsRecord {
                offset: (base_offset + local) as u64,
                message: format!("record length {rec_len} is less than 4"),
            });
        }
        if (rec_len & 1) != 0 {
            return Err(LayoutError::InvalidGdsRecord {
                offset: (base_offset + local) as u64,
                message: format!("record length {rec_len} is odd (GDSII requires even bytes)"),
            });
        }
        if local + rec_len > len {
            if is_eof {
                return Err(LayoutError::UnexpectedEof {
                    offset: (base_offset + local) as u64,
                    context: format!("record 0x{opcode:04X} requires {rec_len} bytes"),
                });
            }
            break;
        }

        let abs_pos = base_offset + local;
        let next_abs_pos = abs_pos + rec_len;
        let payload = &buf[local + 4..local + rec_len];
        state.process_record(abs_pos, opcode, payload, next_abs_pos, limits)?;
        local += rec_len;
    }

    Ok(local)
}

/// Executes Phase 0 fast structural scanning over an in-memory GDSII byte slice.
///
/// # Errors
/// Returns [`LayoutError::UnexpectedEof`], [`LayoutError::InvalidGdsRecord`], or
/// [`LayoutError::ResourceLimitExceeded`] on malformed or oversized input.
pub fn scan_gds_structure(data: &[u8], limits: &ResourceLimits) -> Result<ScanIndex> {
    if data.is_empty() {
        return Err(LayoutError::UnexpectedEof {
            offset: 0,
            context: "empty GDSII stream".to_owned(),
        });
    }
    ResourceLimits::check_u64("max_file_bytes", data.len() as u64, limits.max_file_bytes)?;

    let mut state = ScannerState::new();
    let _ = scan_buffer_chunk(&mut state, data, 0, true, limits)?;
    state.finish(data.len())
}

/// Executes Phase 0 structural scanning directly from a [`File`] using a small reusable `4 MiB`
/// streaming buffer (zero `mmap` RSS footprint on multi-GB files!).
///
/// # Errors
/// Returns [`LayoutError`] on I/O, syntax, or limit failures.
#[cfg(not(target_arch = "wasm32"))]
pub fn scan_gds_file_streaming(
    file: &mut File,
    file_len: u64,
    limits: &ResourceLimits,
) -> Result<ScanIndex> {
    if file_len == 0 {
        return Err(LayoutError::UnexpectedEof {
            offset: 0,
            context: "empty GDSII stream".to_owned(),
        });
    }
    ResourceLimits::check_u64("max_file_bytes", file_len, limits.max_file_bytes)?;

    const BUF_CAP: usize = 4 * 1024 * 1024;
    let mut buf = vec![0u8; BUF_CAP];
    let mut valid = 0usize;
    let mut base_offset = 0usize;
    let mut state = ScannerState::new();

    loop {
        let n = file.read(&mut buf[valid..])?;
        valid += n;
        let is_eof = n == 0;
        let consumed = scan_buffer_chunk(&mut state, &buf[..valid], base_offset, is_eof, limits)?;
        base_offset += consumed;
        if state.saw_endlib {
            break;
        }
        let leftover = valid - consumed;
        if leftover > 0 && consumed > 0 {
            buf.copy_within(consumed..valid, 0);
        }
        valid = leftover;
        if is_eof {
            break;
        }
    }

    state.finish(file_len as usize)
}
