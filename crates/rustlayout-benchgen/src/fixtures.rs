//! Canonical geometry correctness fixtures and hostile fuzz fixtures.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use rustlayout_core::{LayoutUnits, PointI32, RectI32};
use serde::{Deserialize, Serialize};

use crate::writer::GdsWriter;

/// Metadata summary for a generated fixture file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureSummary {
    /// Filename relative to the fixture directory.
    pub name: String,
    /// Full output path.
    pub path: PathBuf,
    /// File size in bytes.
    pub bytes: u64,
    /// Short purpose description.
    pub description: String,
}

fn create_writer(path: &Path) -> io::Result<GdsWriter<BufWriter<File>>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(path)?;
    Ok(GdsWriter::new(BufWriter::with_capacity(256 * 1024, file)))
}

/// Writes the canonical `.lyp` KLayout layer properties file matching all canonical fixture layers.
///
/// # Errors
/// Returns any I/O error while creating or writing the file.
pub fn write_canonical_lyp(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lyp = r##"<?xml version="1.0" encoding="utf-8"?>
<layer-properties>
  <properties>
    <frame-color>#4080ff</frame-color>
    <fill-color>#4080ff</fill-color>
    <frame-brightness>0</frame-brightness>
    <fill-brightness>0</fill-brightness>
    <dither-pattern>I5</dither-pattern>
    <line-style/>
    <valid>true</valid>
    <visible>true</visible>
    <transparent>false</transparent>
    <width>1</width>
    <marked>false</marked>
    <xfill>false</xfill>
    <animation>0</animation>
    <name>M1 (1/0)</name>
    <source>1/0@1</source>
  </properties>
  <properties>
    <frame-color>#ff5050</frame-color>
    <fill-color>#ff5050</fill-color>
    <frame-brightness>0</frame-brightness>
    <fill-brightness>0</fill-brightness>
    <dither-pattern>I9</dither-pattern>
    <line-style/>
    <valid>true</valid>
    <visible>true</visible>
    <transparent>false</transparent>
    <width>1</width>
    <marked>false</marked>
    <xfill>false</xfill>
    <animation>0</animation>
    <name>M2 (2/0)</name>
    <source>2/0@1</source>
  </properties>
  <properties>
    <frame-color>#40d080</frame-color>
    <fill-color>#40d080</fill-color>
    <frame-brightness>0</frame-brightness>
    <fill-brightness>0</fill-brightness>
    <dither-pattern>I0</dither-pattern>
    <line-style/>
    <valid>true</valid>
    <visible>true</visible>
    <transparent>false</transparent>
    <width>1</width>
    <marked>false</marked>
    <xfill>false</xfill>
    <animation>0</animation>
    <name>POLY (3/0)</name>
    <source>3/0@1</source>
  </properties>
  <properties>
    <frame-color>#f0b030</frame-color>
    <fill-color>#f0b030</fill-color>
    <frame-brightness>0</frame-brightness>
    <fill-brightness>0</fill-brightness>
    <dither-pattern>I2</dither-pattern>
    <line-style/>
    <valid>true</valid>
    <visible>true</visible>
    <transparent>false</transparent>
    <width>1</width>
    <marked>false</marked>
    <xfill>false</xfill>
    <animation>0</animation>
    <name>VIA (4/0)</name>
    <source>4/0@1</source>
  </properties>
  <properties>
    <frame-color>#c060ff</frame-color>
    <fill-color>#c060ff</fill-color>
    <frame-brightness>0</frame-brightness>
    <fill-brightness>0</fill-brightness>
    <dither-pattern>I7</dither-pattern>
    <line-style/>
    <valid>true</valid>
    <visible>true</visible>
    <transparent>false</transparent>
    <width>1</width>
    <marked>false</marked>
    <xfill>false</xfill>
    <animation>0</animation>
    <name>M3 (5/0)</name>
    <source>5/0@1</source>
  </properties>
  <properties>
    <frame-color>#30d8d8</frame-color>
    <fill-color>#30d8d8</fill-color>
    <frame-brightness>0</frame-brightness>
    <fill-brightness>0</fill-brightness>
    <dither-pattern>I0</dither-pattern>
    <line-style/>
    <valid>true</valid>
    <visible>true</visible>
    <transparent>false</transparent>
    <width>1</width>
    <marked>false</marked>
    <xfill>false</xfill>
    <animation>0</animation>
    <name>SPECIAL (68/20)</name>
    <source>68/20@1</source>
  </properties>
  <properties>
    <frame-color>#ff9840</frame-color>
    <fill-color>#ff9840</fill-color>
    <frame-brightness>0</frame-brightness>
    <fill-brightness>0</fill-brightness>
    <dither-pattern>I1</dither-pattern>
    <line-style/>
    <valid>true</valid>
    <visible>true</visible>
    <transparent>false</transparent>
    <width>1</width>
    <marked>false</marked>
    <xfill>false</xfill>
    <animation>0</animation>
    <name>PIN (68/16)</name>
    <source>68/16@1</source>
  </properties>
</layer-properties>
"##;
    fs::write(path, lyp)
}

/// Generates the full canonical geometry correctness fixture suite into `out_dir`.
///
/// # Errors
/// Propagates any filesystem I/O error.
pub fn generate_canonical_suite(out_dir: &Path) -> io::Result<Vec<FixtureSummary>> {
    fs::create_dir_all(out_dir)?;
    write_canonical_lyp(&out_dir.join("canonical.lyp"))?;

    Ok(vec![
        gen_01_rects_and_boxes(out_dir)?,
        gen_02_polygons_and_keyholes(out_dir)?,
        gen_03_paths_all_types(out_dir)?,
        gen_04_hierarchy_d4_sref(out_dir)?,
        gen_05_aref_transforms(out_dir)?,
        gen_06_text_and_extreme_coords(out_dir)?,
        gen_07_props_and_datatypes(out_dir)?,
    ])
}

fn gen_01_rects_and_boxes(dir: &Path) -> io::Result<FixtureSummary> {
    let name = "01_rects_and_boxes.gds";
    let path = dir.join(name);
    let mut w = create_writer(&path)?;
    w.begin_library("CANON_RECTS", LayoutUnits::NANOMETER)?;
    w.begin_structure("TOP")?;
    // Standard CCW rect
    w.write_rect(1, 0, RectI32::new(0, 0, 2000, 1000))?;
    // Negative coordinates rect
    w.write_rect(2, 0, RectI32::new(-3000, -1500, -500, 500))?;
    // CW rectangle starting at top-right (exercises rect detector for arbitrary winding & start corner)
    w.write_boundary(
        1,
        0,
        &[
            PointI32::new(4000, 2500),
            PointI32::new(4000, 500),
            PointI32::new(2500, 500),
            PointI32::new(2500, 2500),
            PointI32::new(4000, 2500),
        ],
        &[],
    )?;
    // GDSII BOX record
    w.write_box(3, 0, RectI32::new(500, 1500, 2000, 3000))?;
    // Overlapping small via array
    for ix in 0..4 {
        for iy in 0..3 {
            let x = 200 + ix * 400;
            let y = 200 + iy * 250;
            w.write_rect(4, 0, RectI32::new(x, y, x + 180, y + 180))?;
        }
    }
    w.end_structure()?;
    w.end_library()?;
    let bytes = w.bytes_written();
    let _ = w.into_inner()?;
    Ok(FixtureSummary {
        name: name.to_owned(),
        path,
        bytes,
        description: "Axis-aligned rectangles (CCW, CW, negative coords) and GDSII BOX records"
            .to_owned(),
    })
}

fn gen_02_polygons_and_keyholes(dir: &Path) -> io::Result<FixtureSummary> {
    let name = "02_polygons_and_keyholes.gds";
    let path = dir.join(name);
    let mut w = create_writer(&path)?;
    w.begin_library("CANON_POLYS", LayoutUnits::NANOMETER)?;
    w.begin_structure("TOP")?;

    // 45-degree chamfered octagon
    w.write_boundary(
        1,
        0,
        &[
            PointI32::new(500, 0),
            PointI32::new(1500, 0),
            PointI32::new(2000, 500),
            PointI32::new(2000, 1500),
            PointI32::new(1500, 2000),
            PointI32::new(500, 2000),
            PointI32::new(0, 1500),
            PointI32::new(0, 500),
        ],
        &[],
    )?;

    // Concave U-shape polygon
    w.write_boundary(
        2,
        0,
        &[
            PointI32::new(3000, 0),
            PointI32::new(5500, 0),
            PointI32::new(5500, 2200),
            PointI32::new(4700, 2200),
            PointI32::new(4700, 700),
            PointI32::new(3800, 700),
            PointI32::new(3800, 2200),
            PointI32::new(3000, 2200),
        ],
        &[],
    )?;

    // GDSII keyhole polygon (square frame with zero-width cut bridge to inner hole)
    w.write_boundary(
        3,
        0,
        &[
            PointI32::new(0, 3000),
            PointI32::new(2400, 3000),
            PointI32::new(2400, 5400),
            PointI32::new(0, 5400),
            PointI32::new(0, 4200),
            PointI32::new(600, 4200),
            PointI32::new(600, 4800),
            PointI32::new(1800, 4800),
            PointI32::new(1800, 3600),
            PointI32::new(600, 3600),
            PointI32::new(600, 4200),
            PointI32::new(0, 4200),
        ],
        &[],
    )?;

    // 64-vertex curvilinear ring-like disc
    let mut disc = Vec::with_capacity(64);
    for i in 0..64 {
        let theta = (i as f64) * std::f64::consts::TAU / 64.0;
        let x = 4200 + (1100.0 * theta.cos()).round() as i32;
        let y = 4200 + (1100.0 * theta.sin()).round() as i32;
        disc.push(PointI32::new(x, y));
    }
    w.write_boundary(5, 0, &disc, &[])?;

    w.end_structure()?;
    w.end_library()?;
    let bytes = w.bytes_written();
    let _ = w.into_inner()?;
    Ok(FixtureSummary {
        name: name.to_owned(),
        path,
        bytes,
        description: "45-deg octagon, concave U-shape, keyhole cutout polygon, and 64-vertex disc"
            .to_owned(),
    })
}

fn gen_03_paths_all_types(dir: &Path) -> io::Result<FixtureSummary> {
    let name = "03_paths_all_types.gds";
    let path = dir.join(name);
    let mut w = create_writer(&path)?;
    w.begin_library("CANON_PATHS", LayoutUnits::NANOMETER)?;
    w.begin_structure("TOP")?;

    // PATHTYPE 0 (flush end) single horizontal segment
    w.write_path(
        1,
        0,
        0,
        300,
        None,
        None,
        &[PointI32::new(0, 0), PointI32::new(2000, 0)],
    )?;
    // PATHTYPE 1 (round end) multi-segment L-path
    w.write_path(
        2,
        0,
        1,
        300,
        None,
        None,
        &[
            PointI32::new(0, 1000),
            PointI32::new(1500, 1000),
            PointI32::new(1500, 2500),
        ],
    )?;
    // PATHTYPE 2 (half-width square extension) vertical segment
    w.write_path(
        3,
        0,
        2,
        400,
        None,
        None,
        &[PointI32::new(2800, 0), PointI32::new(2800, 2200)],
    )?;
    // PATHTYPE 4 (custom BGNEXTN / ENDEXTN) diagonal 45-degree path
    w.write_path(
        5,
        0,
        4,
        260,
        Some(100),
        Some(450),
        &[
            PointI32::new(3800, 200),
            PointI32::new(4800, 1200),
            PointI32::new(6000, 1200),
        ],
    )?;

    w.end_structure()?;
    w.end_library()?;
    let bytes = w.bytes_written();
    let _ = w.into_inner()?;
    Ok(FixtureSummary {
        name: name.to_owned(),
        path,
        bytes,
        description: "PATH elements covering pathtypes 0, 1, 2, and 4 (custom extensions) + bends"
            .to_owned(),
    })
}

fn gen_04_hierarchy_d4_sref(dir: &Path) -> io::Result<FixtureSummary> {
    let name = "04_hierarchy_d4_sref.gds";
    let path = dir.join(name);
    let mut w = create_writer(&path)?;
    w.begin_library("CANON_HIER_D4", LayoutUnits::NANOMETER)?;

    // Asymmetric F-glyph child cell so all 8 D4 orientations are visibly distinct
    w.begin_structure("F_CELL")?;
    w.write_rect(1, 0, RectI32::new(0, 0, 200, 1000))?;
    w.write_rect(1, 0, RectI32::new(200, 800, 750, 1000))?;
    w.write_rect(1, 0, RectI32::new(200, 420, 550, 620))?;
    w.write_rect(4, 0, RectI32::new(50, 50, 150, 150))?;
    w.end_structure()?;

    // Mid-level wrapper testing nested composition
    w.begin_structure("MID_PAIR")?;
    w.write_sref("F_CELL", PointI32::new(0, 0), false, None, None)?;
    w.write_sref("F_CELL", PointI32::new(1100, 0), true, None, Some(180.0))?;
    w.end_structure()?;

    w.begin_structure("TOP")?;
    // Place all 8 D4 orientations in a 4x2 grid
    let cases: [(bool, Option<f64>, i32, i32); 8] = [
        (false, None, 0, 0),
        (false, Some(90.0), 2500, 0),
        (false, Some(180.0), 5000, 0),
        (false, Some(270.0), 7500, 0),
        (true, None, 0, 3000),
        (true, Some(90.0), 2500, 3000),
        (true, Some(180.0), 5000, 3000),
        (true, Some(270.0), 7500, 3000),
    ];
    for (reflect_x, angle, ox, oy) in cases {
        w.write_sref("F_CELL", PointI32::new(ox, oy), reflect_x, None, angle)?;
    }
    // Magnified & arbitrary angle SREF
    w.write_sref(
        "F_CELL",
        PointI32::new(0, -2800),
        false,
        Some(1.5),
        Some(30.0),
    )?;
    // Nested MID_PAIR rotated 90 deg
    w.write_sref(
        "MID_PAIR",
        PointI32::new(4500, -2500),
        false,
        None,
        Some(90.0),
    )?;
    w.end_structure()?;
    w.end_library()?;

    let bytes = w.bytes_written();
    let _ = w.into_inner()?;
    Ok(FixtureSummary {
        name: name.to_owned(),
        path,
        bytes,
        description: "All 8 D4 SREF orientations, nested SREF composition, and MAG/arbitrary ANGLE"
            .to_owned(),
    })
}

fn gen_05_aref_transforms(dir: &Path) -> io::Result<FixtureSummary> {
    let name = "05_aref_transforms.gds";
    let path = dir.join(name);
    let mut w = create_writer(&path)?;
    w.begin_library("CANON_AREF", LayoutUnits::NANOMETER)?;

    w.begin_structure("BITCELL")?;
    w.write_rect(1, 0, RectI32::new(0, 0, 300, 600))?;
    w.write_rect(2, 0, RectI32::new(80, 120, 260, 480))?;
    w.write_rect(4, 0, RectI32::new(20, 20, 90, 90))?;
    w.end_structure()?;

    w.begin_structure("TOP")?;
    // Standard orthogonal 5x4 AREF
    w.write_aref(
        "BITCELL",
        5,
        4,
        PointI32::new(0, 0),
        PointI32::new(5 * 500, 0),
        PointI32::new(0, 4 * 800),
        false,
        None,
        None,
    )?;
    // Rotated 90 deg 4x3 AREF
    w.write_aref(
        "BITCELL",
        4,
        3,
        PointI32::new(6000, 0),
        PointI32::new(6000, 4 * 500),
        PointI32::new(6000 - 3 * 800, 0),
        false,
        None,
        Some(90.0),
    )?;
    // Mirrored MX 3x3 AREF
    w.write_aref(
        "BITCELL",
        3,
        3,
        PointI32::new(0, -1000),
        PointI32::new(3 * 500, -1000),
        PointI32::new(0, -1000 - 3 * 800),
        true,
        None,
        None,
    )?;
    // Large virtual SRAM bank (64x64) to exercise AREF clamping
    w.write_aref(
        "BITCELL",
        64,
        64,
        PointI32::new(10_000, 0),
        PointI32::new(10_000 + 64 * 400, 0),
        PointI32::new(10_000, 64 * 700),
        false,
        None,
        None,
    )?;
    w.end_structure()?;
    w.end_library()?;

    let bytes = w.bytes_written();
    let _ = w.into_inner()?;
    Ok(FixtureSummary {
        name: name.to_owned(),
        path,
        bytes,
        description: "Orthogonal, rotated, mirrored, and 64x64 SRAM AREF arrays".to_owned(),
    })
}

fn gen_06_text_and_extreme_coords(dir: &Path) -> io::Result<FixtureSummary> {
    let name = "06_text_and_extreme_coords.gds";
    let path = dir.join(name);
    let mut w = create_writer(&path)?;
    w.begin_library("CANON_EXTREME", LayoutUnits::NANOMETER)?;

    w.begin_structure("TOP")?;
    // Tiny 100 nm x 100 nm feature at (100_000_000, 100_000_000) DBU (100 mm wafer coordinate)
    let base = 100_000_000i32;
    w.write_rect(1, 0, RectI32::new(base, base, base + 100, base + 100))?;
    w.write_rect(
        2,
        0,
        RectI32::new(base + 20, base + 20, base + 80, base + 80),
    )?;
    w.write_rect(
        4,
        0,
        RectI32::new(base + 40, base + 40, base + 60, base + 60),
    )?;
    w.write_text(
        68,
        16,
        PointI32::new(base + 50, base + 50),
        "VDD_100MM",
        Some(0x0005),
        Some(1.0),
        None,
    )?;
    // Companion feature at negative extreme (-500_000_000, -500_000_000)
    let neg = -500_000_000i32;
    w.write_rect(3, 0, RectI32::new(neg, neg, neg + 200, neg + 100))?;
    w.write_text(
        68,
        16,
        PointI32::new(neg + 100, neg + 50),
        "VSS_NEG",
        Some(0x0005),
        None,
        Some(90.0),
    )?;
    w.end_structure()?;
    w.end_library()?;

    let bytes = w.bytes_written();
    let _ = w.into_inner()?;
    Ok(FixtureSummary {
        name: name.to_owned(),
        path,
        bytes,
        description: "TEXT labels and 100 nm features at ±1e8..5e8 DBU extreme coordinates"
            .to_owned(),
    })
}

fn gen_07_props_and_datatypes(dir: &Path) -> io::Result<FixtureSummary> {
    let name = "07_props_and_datatypes.gds";
    let path = dir.join(name);
    let mut w = create_writer(&path)?;
    w.begin_library("CANON_PROPS", LayoutUnits::NANOMETER)?;

    w.begin_structure("EMPTY_CELL")?;
    w.end_structure()?;

    w.begin_structure("UNREF_CELL")?;
    w.write_rect(1, 0, RectI32::new(0, 0, 100, 100))?;
    w.end_structure()?;

    w.begin_structure("TOP")?;
    w.write_boundary(
        68,
        20,
        &[
            PointI32::new(0, 0),
            PointI32::new(1000, 0),
            PointI32::new(1000, 500),
            PointI32::new(0, 500),
        ],
        &[(1, "net=clk"), (2, "role=drawing")],
    )?;
    w.write_rect(68, 16, RectI32::new(100, 100, 300, 400))?;
    w.write_node(68, 20, &[PointI32::new(500, 250), PointI32::new(700, 250)])?;
    w.write_sref("EMPTY_CELL", PointI32::new(0, 0), false, None, None)?;
    w.end_structure()?;
    w.end_library()?;

    let bytes = w.bytes_written();
    let _ = w.into_inner()?;
    Ok(FixtureSummary {
        name: name.to_owned(),
        path,
        bytes,
        description: "Multiple datatypes (68/20, 68/16), PROPATTR/PROPVALUE, NODE, and empty cells"
            .to_owned(),
    })
}

/// Generates the hostile/corrupted GDSII fixture suite for zero-panic parser safety testing.
///
/// # Errors
/// Propagates any filesystem I/O error.
pub fn generate_hostile_suite(out_dir: &Path) -> io::Result<Vec<FixtureSummary>> {
    fs::create_dir_all(out_dir)?;
    let mut out = vec![
        // 1. Zero-byte file
        write_raw_hostile(out_dir, "01_zero_bytes.gds", &[], "Empty 0-byte input")?,
        // 2. Truncated header (3 bytes)
        write_raw_hostile(
            out_dir,
            "02_truncated_header.gds",
            &[0x00, 0x06, 0x00],
            "Truncated 3-byte record header",
        )?,
        // 3. Invalid record length < 4 (len = 2)
        write_raw_hostile(
            out_dir,
            "03_record_len_lt4.gds",
            &[0x00, 0x02, 0x00, 0x02, 0x02, 0x58],
            "Malformed record claiming length 2 (< 4)",
        )?,
        // 4. Odd record length (len = 5)
        write_raw_hostile(
            out_dir,
            "04_odd_record_len.gds",
            &[0x00, 0x05, 0x00, 0x02, 0x00],
            "Malformed record with odd byte length",
        )?,
    ];

    // 5. Truncated mid-XY payload
    {
        let mut buf = Vec::new();
        {
            let mut w = GdsWriter::new(&mut buf);
            w.begin_library("TRUNC_XY", LayoutUnits::NANOMETER)?;
            w.begin_structure("TOP")?;
            w.write_rect(1, 0, RectI32::new(0, 0, 100, 100))?;
        }
        buf.truncate(buf.len() - 18);
        out.push(write_raw_hostile(
            out_dir,
            "05_truncated_mid_xy.gds",
            &buf,
            "Stream truncated inside XY payload",
        )?);
    }

    // 6. Cyclic SREF: A -> B -> A
    {
        let path = out_dir.join("06_cyclic_sref_ab.gds");
        let mut w = create_writer(&path)?;
        w.begin_library("CYCLIC_AB", LayoutUnits::NANOMETER)?;
        w.begin_structure("CELL_A")?;
        w.write_rect(1, 0, RectI32::new(0, 0, 100, 100))?;
        w.write_sref("CELL_B", PointI32::new(200, 0), false, None, None)?;
        w.end_structure()?;
        w.begin_structure("CELL_B")?;
        w.write_sref("CELL_A", PointI32::new(200, 0), false, None, None)?;
        w.end_structure()?;
        w.end_library()?;
        let bytes = w.bytes_written();
        let _ = w.into_inner()?;
        out.push(FixtureSummary {
            name: "06_cyclic_sref_ab.gds".to_owned(),
            path,
            bytes,
            description: "Two-cell cyclic SREF (CELL_A -> CELL_B -> CELL_A)".to_owned(),
        });
    }

    // 7. Self-cyclic SREF: A -> A
    {
        let path = out_dir.join("07_self_cyclic_sref.gds");
        let mut w = create_writer(&path)?;
        w.begin_library("CYCLIC_SELF", LayoutUnits::NANOMETER)?;
        w.begin_structure("SELF_CELL")?;
        w.write_sref("SELF_CELL", PointI32::new(10, 10), false, None, None)?;
        w.end_structure()?;
        w.end_library()?;
        let bytes = w.bytes_written();
        let _ = w.into_inner()?;
        out.push(FixtureSummary {
            name: "07_self_cyclic_sref.gds".to_owned(),
            path,
            bytes,
            description: "Direct self-referencing SREF (SELF_CELL -> SELF_CELL)".to_owned(),
        });
    }

    // 8. Extreme AREF (32767 x 32767 = 1.07 billion virtual instances!)
    {
        let path = out_dir.join("08_extreme_aref_32767.gds");
        let mut w = create_writer(&path)?;
        w.begin_library("EXTREME_AREF", LayoutUnits::NANOMETER)?;
        w.begin_structure("UNIT")?;
        w.write_rect(1, 0, RectI32::new(0, 0, 10, 10))?;
        w.end_structure()?;
        w.begin_structure("TOP")?;
        w.write_aref(
            "UNIT",
            32_767,
            32_767,
            PointI32::new(0, 0),
            PointI32::new(32_767 * 20, 0),
            PointI32::new(0, 32_767 * 20),
            false,
            None,
            None,
        )?;
        w.end_structure()?;
        w.end_library()?;
        let bytes = w.bytes_written();
        let _ = w.into_inner()?;
        out.push(FixtureSummary {
            name: "08_extreme_aref_32767.gds".to_owned(),
            path,
            bytes,
            description: "Valid extreme 32767x32767 AREF testing unexpanded virtual storage"
                .to_owned(),
        });
    }

    // 9. Unclosed structure (missing ENDSTR and ENDLIB)
    {
        let mut buf = Vec::new();
        {
            let mut w = GdsWriter::new(&mut buf);
            w.begin_library("UNCLOSED", LayoutUnits::NANOMETER)?;
            w.begin_structure("TOP")?;
            w.write_rect(1, 0, RectI32::new(0, 0, 50, 50))?;
        }
        out.push(write_raw_hostile(
            out_dir,
            "09_unclosed_structure.gds",
            &buf,
            "Missing ENDSTR and ENDLIB markers",
        )?);
    }

    Ok(out)
}

fn write_raw_hostile(
    dir: &Path,
    name: &str,
    data: &[u8],
    description: &str,
) -> io::Result<FixtureSummary> {
    let path = dir.join(name);
    let mut file = File::create(&path)?;
    file.write_all(data)?;
    file.flush()?;
    Ok(FixtureSummary {
        name: name.to_owned(),
        path,
        bytes: data.len() as u64,
        description: description.to_owned(),
    })
}
