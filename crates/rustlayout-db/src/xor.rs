//! Exact layer-union XOR in DBU. Coordinates stay integral until a polygon edge
//! intersection requires a rational value. Each sweep compares filled area, as in a mask layer.

#![deny(unsafe_code)]

mod flatten;
mod polygons;
mod rectangles;

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{ToPrimitive, Zero};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use rustlayout_core::{LayerKey, PointI64, RectI64};
use rustlayout_gds::CellId;
use serde::Serialize;
use web_time::Instant;

use crate::LayoutDb;

/// Bounds the combined work on both layouts, in addition to the limits used to load each DB.
#[derive(Debug, Clone, Copy)]
pub struct XorLimits {
    /// Maximum number of flattened input shapes, including duplicates.
    pub max_shapes: usize,
    /// Maximum number of independently checked layer stripes.
    pub max_tiles: usize,
    /// Maximum number of records retained in the report. Totals remain complete.
    pub max_diff_records: usize,
    /// Cumulative allocation budget for verifier-owned storage, excluding both input DBs.
    pub max_memory_bytes: usize,
    /// Budget for hierarchy visits, edge/shape processing, sorting and sweep operations.
    pub max_work: usize,
}

impl Default for XorLimits {
    fn default() -> Self {
        Self {
            max_shapes: 16_000_000,
            max_tiles: 16_384,
            max_diff_records: 1_000,
            max_memory_bytes: 1 << 30,
            max_work: 500_000_000,
        }
    }
}

/// Selects the geometry included in the comparison.
#[derive(Debug, Default, Clone)]
pub struct XorConfig {
    /// Root of A. By default all top cells contribute to the union at their original coordinates.
    pub top_a: Option<CellId>,
    /// Root of B. By default all top cells contribute to the union at their original coordinates.
    pub top_b: Option<CellId>,
    /// If supplied, only these layer/datatype pairs are compared.
    pub layers: Option<HashSet<LayerKey>>,
}

/// Failure to verify a comparison. No partial result is reported as identical.
#[derive(Debug, thiserror::Error, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum XorError {
    #[error("exact XOR limit {limit} exceeded (observed at least {observed}, maximum {maximum})")]
    LimitExceeded {
        limit: &'static str,
        observed: usize,
        maximum: usize,
    },
    #[error("exact XOR requires both layouts to use the same physical DBU")]
    DbuMismatch,
    #[error("unsupported reference placement in cell '{cell}': {reason}")]
    UnsupportedTransform { cell: String, reason: &'static str },
    #[error("exact XOR cannot resolve cell '{cell}'")]
    UnresolvedCell { cell: String },
    #[error("exact XOR cannot expand the PATH geometry on layer {layer}")]
    UnsupportedPath { layer: LayerKey },
    #[error("invalid polygon fill on layer {layer}")]
    InvalidPolygon { layer: LayerKey },
    #[error("exact XOR coordinate exceeds the i64 DBU range")]
    CoordinateOverflow,
    #[error("exact XOR area exceeds the u128 DBU² range")]
    AreaOverflow,
    #[error("could not allocate exact XOR workspace")]
    WorkspaceAllocation,
}

/// An exact fractional DBU² remainder, expressed with decimal integers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FractionalDbu2 {
    pub numerator: String,
    pub denominator: String,
}

/// One disjoint piece of the symmetric difference and its integer enclosing box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct XorDiffRecord {
    pub layer: u16,
    pub datatype: u16,
    /// Integer DBU bbox. Rounded outwards when the piece has fractional vertices.
    pub bbox_dbu: [i64; 4],
    /// Whole DBU² in the piece.
    pub area_dbu2: u128,
    /// Add this exact remainder to `area_dbu2` for angled polygons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area_fraction_dbu2: Option<FractionalDbu2>,
}

/// Full, uncapped XOR summary for one layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LayerXorSummary {
    pub diff_boxes: usize,
    pub bbox_dbu: [i64; 4],
    /// Whole DBU² of XOR area on this layer.
    pub diff_area_dbu2: u128,
    /// Add this exact remainder to `diff_area_dbu2` for angled polygons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_area_fraction_dbu2: Option<FractionalDbu2>,
}

/// Complete XOR totals and a bounded, sorted sample of the difference pieces.
#[derive(Debug, Clone, Serialize)]
pub struct ExactXorReport {
    pub identical: bool,
    pub total_diff_boxes: usize,
    /// Whole DBU² of XOR area across all layers.
    pub total_diff_area_dbu2: u128,
    /// Add this exact remainder to `total_diff_area_dbu2` for angled polygons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_diff_area_fraction_dbu2: Option<FractionalDbu2>,
    pub layers_checked: usize,
    pub diff_layers: BTreeMap<String, LayerXorSummary>,
    pub diffs: Vec<XorDiffRecord>,
    pub truncated: bool,
    pub tiles_checked: usize,
    pub tiles_pruned_identical: usize,
    /// Wall-clock verification time. Kept out of the deterministic report serialization.
    #[serde(skip)]
    pub elapsed_ms: f64,
}

type Result<T> = std::result::Result<T, XorError>;

/// Compares the geometric symmetric difference of the selected layer unions.
///
/// Text and nodes carry no filled area. Reference placements must be unit-scale D4 transforms
/// with integral translations and array pitches. PATH expansion supports even-width, square-ended
/// Manhattan paths. If a changed layer contains other paths, the verifier can still prove equality
/// when both the ordinary geometry and the unexpanded path sets agree.
///
/// # Errors
/// Returns a coded error when geometry cannot be verified or a resource or arithmetic limit is hit.
pub fn exact_xor(
    a: &LayoutDb,
    b: &LayoutDb,
    config: &XorConfig,
    limits: &XorLimits,
) -> Result<ExactXorReport> {
    let start = Instant::now();
    if a.units.meters_per_dbu.to_bits() != b.units.meters_per_dbu.to_bits() {
        return Err(XorError::DbuMismatch);
    }
    let budget = Budget::new(limits);
    let mut layers = BTreeMap::new();
    let mut shapes = 0;
    flatten::collect(
        a,
        config.top_a,
        config,
        0,
        &mut layers,
        &mut shapes,
        &budget,
    )?;
    flatten::collect(
        b,
        config.top_b,
        config,
        1,
        &mut layers,
        &mut shapes,
        &budget,
    )?;

    let mut report = ExactXorReport {
        identical: true,
        total_diff_boxes: 0,
        total_diff_area_dbu2: 0,
        total_diff_area_fraction_dbu2: None,
        layers_checked: layers.len(),
        diff_layers: BTreeMap::new(),
        diffs: Vec::new(),
        truncated: false,
        tiles_checked: 0,
        tiles_pruned_identical: 0,
        elapsed_ms: 0.0,
    };
    let mut total_area = Area::default();
    for (layer, [mut a, mut b]) in layers {
        if a == b {
            add_tiles(&mut report, 1, limits)?;
            report.tiles_pruned_identical += 1;
            continue;
        }
        if a.paths != b.paths {
            flatten::normalize_paths(&mut a.paths, &budget)?;
            flatten::normalize_paths(&mut b.paths, &budget)?;
            if a.paths != b.paths {
                return Err(XorError::UnsupportedPath { layer });
            }
        }

        let mut tiles = make_tiles([&a, &b], &mut report, &budget)?;
        let mut results = budget.vector(tiles.len())?;
        results.resize_with(tiles.len(), SweepResult::default);
        #[cfg(not(target_arch = "wasm32"))]
        tiles
            .par_iter_mut()
            .zip(results.par_iter_mut())
            .try_for_each(|(tile, result)| tile.sweep(layer, result, &budget))?;
        #[cfg(target_arch = "wasm32")]
        tiles
            .iter_mut()
            .zip(results.iter_mut())
            .try_for_each(|(tile, result)| tile.sweep(layer, result, &budget))?;
        drop(tiles);

        let mut merged = SweepResult::default();
        for mut tile in results {
            report.tiles_pruned_identical += usize::from(tile.pruned);
            budget.reserve(&mut merged.rects, tile.rects.len())?;
            budget.reserve(&mut merged.angled, tile.angled.len())?;
            merged.rects.append(&mut tile.rects);
            merged.angled.append(&mut tile.angled);
        }
        if merged.rects.is_empty() && merged.angled.is_empty() {
            continue;
        }
        if !a.paths.is_empty() {
            // The common path coverage could mask a difference in the other geometry.
            return Err(XorError::UnsupportedPath { layer });
        }

        let (summary, area) = merged.summarize(layer, &mut report.diffs, &budget)?;
        total_area.add(&area)?;
        report.total_diff_boxes += summary.diff_boxes;
        budget.memory(2_048)?;
        report.diff_layers.insert(layer.to_string(), summary);
    }
    report.identical = report.total_diff_boxes == 0;
    report.total_diff_area_dbu2 = total_area.whole;
    if total_area.fraction.is_some() {
        budget.memory(RATIONAL_BYTES * 8)?;
        report.total_diff_area_fraction_dbu2 = total_area.fraction();
    }
    report.truncated = report.total_diff_boxes > report.diffs.len();
    report.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok(report)
}

#[derive(Default, PartialEq, Eq)]
struct Shapes {
    rects: Vec<RectI64>,
    polys: Vec<Polygon>,
    paths: Vec<flatten::OpaquePath>,
}

#[derive(PartialEq, Eq)]
struct Polygon {
    bbox: RectI64,
    points: Vec<PointI64>,
}

#[derive(Default)]
struct Tile<'a> {
    y0: i64,
    y1: i64,
    rects: [Vec<&'a RectI64>; 2],
    polys: [Vec<&'a Polygon>; 2],
}

impl Tile<'_> {
    fn sweep(&mut self, layer: LayerKey, out: &mut SweepResult, budget: &Budget<'_>) -> Result<()> {
        if self.rects[0] != self.rects[1] {
            for rects in &mut self.rects {
                budget.sort(rects.len())?;
                rects.sort_unstable();
                rects.dedup();
            }
        }
        if self.polys[0] != self.polys[1] {
            for polys in &mut self.polys {
                let vertices = polys.iter().map(|p| p.points.len()).sum::<usize>();
                budget.work(vertices.saturating_mul(sort_factor(polys.len())))?;
                // Ordering by the bbox first keeps the common comparison constant-time.
                polys.sort_unstable_by(|a, b| (&a.bbox, &a.points).cmp(&(&b.bbox, &b.points)));
                polys.dedup();
            }
        }
        if self.rects[0] == self.rects[1] && self.polys[0] == self.polys[1] {
            out.pruned = true;
        } else if self.polys.iter().all(Vec::is_empty) {
            rectangles::sweep(self, &mut out.rects, budget)?;
        } else {
            polygons::sweep(self, layer, out, budget)?;
        }
        Ok(())
    }
}

fn add_tiles(report: &mut ExactXorReport, n: usize, limits: &XorLimits) -> Result<()> {
    let tiles = report.tiles_checked.saturating_add(n);
    check_limit("max_tiles", tiles, limits.max_tiles)?;
    report.tiles_checked = tiles;
    Ok(())
}

fn make_tiles<'a>(
    shapes: [&'a Shapes; 2],
    report: &mut ExactXorReport,
    budget: &Budget<'_>,
) -> Result<Vec<Tile<'a>>> {
    let bounds = |s: &'a Shapes| s.rects.iter().chain(s.polys.iter().map(|p| &p.bbox));
    let mut bbox = RectI64::EMPTY;
    let mut total_height = 0i128;
    let mut count = 0;
    for shape in shapes.into_iter().flat_map(bounds) {
        bbox = bbox.union(*shape);
        total_height += shape.height();
        count += 1usize;
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    budget.work(count.saturating_mul(5))?;
    let span = bbox.height();
    // Bound replication for layers dominated by tall shapes. Each shape then contributes
    // to at most four stripes on average, even before identical sets are pruned.
    let by_height = (2 * span * count as i128 / total_height).clamp(1, 512) as usize;
    let desired = count.div_ceil(1024).min(by_height);
    let stride = (span + desired as i128 - 1) / desired as i128;
    let count = ((span + stride - 1) / stride) as usize;
    add_tiles(report, count, budget.limits)?;
    let base = i128::from(bbox.min_y);
    let mut tiles = budget.vector(count)?;
    for tile in 0..count {
        let start = stride * tile as i128;
        tiles.push(Tile {
            y0: (base + start) as i64,
            y1: (base + (start + stride).min(span)) as i64,
            ..Tile::default()
        });
    }
    let stripe_range = |rect: RectI64| {
        let first = ((i128::from(rect.min_y) - base) / stride) as usize;
        let last = ((i128::from(rect.max_y) - base - 1) / stride) as usize;
        first..last + 1
    };
    for (side, shapes) in shapes.into_iter().enumerate() {
        for rect in &shapes.rects {
            for tile in &mut tiles[stripe_range(*rect)] {
                budget.push(&mut tile.rects[side], rect)?;
            }
        }
        for poly in &shapes.polys {
            let range = stripe_range(poly.bbox);
            budget.work(range.len().saturating_mul(poly.points.len()))?;
            for tile in &mut tiles[range] {
                budget.push(&mut tile.polys[side], poly)?;
            }
        }
    }
    Ok(tiles)
}

#[derive(Default)]
struct SweepResult {
    pruned: bool,
    rects: Vec<RectI64>,
    angled: Vec<AngledPiece>,
}

struct AngledPiece {
    bbox: RectI64,
    area: BigRational,
}

impl SweepResult {
    fn summarize(
        mut self,
        layer: LayerKey,
        records: &mut Vec<XorDiffRecord>,
        budget: &Budget<'_>,
    ) -> Result<(LayerXorSummary, Area)> {
        coalesce(&mut self.rects, budget)?;
        budget.sort(self.angled.len())?;
        self.angled.sort_unstable_by_key(|piece| piece.bbox);
        let count = self.rects.len() + self.angled.len();
        let mut rects = self.rects.into_iter().peekable();
        let mut angled = self.angled.into_iter().peekable();
        let mut bounds = RectI64::EMPTY;
        let mut total_area = Area::default();
        loop {
            let (bbox, area) = if let Some(&rect) = rects.peek()
                && angled.peek().is_none_or(|piece| rect <= piece.bbox)
            {
                rects.next();
                let area = Area {
                    whole: rect.width() as u128 * rect.height() as u128,
                    fraction: None,
                };
                (rect, area)
            } else if let Some(piece) = angled.next() {
                (piece.bbox, Area::from_ratio(piece.area)?)
            } else {
                break;
            };
            bounds = bounds.union(bbox);
            total_area.add(&area)?;
            if records.len() < budget.limits.max_diff_records {
                if area.fraction.is_some() {
                    budget.memory(RATIONAL_BYTES)?;
                }
                budget.push(
                    records,
                    XorDiffRecord {
                        layer: layer.layer,
                        datatype: layer.datatype,
                        bbox_dbu: bbox.to_array().expect("nonempty XOR piece"),
                        area_dbu2: area.whole,
                        area_fraction_dbu2: area.fraction(),
                    },
                )?;
            }
        }
        if total_area.fraction.is_some() {
            budget.memory(RATIONAL_BYTES * 8)?;
        }
        Ok((
            LayerXorSummary {
                diff_boxes: count,
                bbox_dbu: bounds.to_array().expect("nonempty XOR layer"),
                diff_area_dbu2: total_area.whole,
                diff_area_fraction_dbu2: total_area.fraction(),
            },
            total_area,
        ))
    }
}

fn coalesce(rects: &mut Vec<RectI64>, budget: &Budget<'_>) -> Result<()> {
    budget.sort(rects.len().saturating_mul(2))?;
    rects.sort_unstable_by_key(|r| (r.min_x, r.max_x, r.min_y, r.max_y));
    let mut kept = 0;
    for i in 0..rects.len() {
        let rect = rects[i];
        if kept > 0 {
            let previous = &mut rects[kept - 1];
            if previous.min_x == rect.min_x
                && previous.max_x == rect.max_x
                && previous.max_y >= rect.min_y
            {
                previous.max_y = previous.max_y.max(rect.max_y);
                continue;
            }
        }
        rects[kept] = rect;
        kept += 1;
    }
    rects.truncate(kept);
    rects.sort_unstable();
    Ok(())
}

// The inputs to one intersection are i64 and their intermediate rational sizes are bounded.
// Sums of unrelated areas may have large denominators, so cap those separately.
const RATIONAL_BYTES: usize = 512;
const MAX_AREA_BITS: usize = 4_096;

#[derive(Default)]
struct Area {
    whole: u128,
    fraction: Option<BigRational>,
}

impl Area {
    fn from_ratio(area: BigRational) -> Result<Self> {
        let whole = area.to_integer().to_u128().ok_or(XorError::AreaOverflow)?;
        let fraction = area.fract();
        Ok(Self {
            whole,
            fraction: (!fraction.is_zero()).then_some(fraction),
        })
    }

    fn add(&mut self, other: &Self) -> Result<()> {
        self.whole = self
            .whole
            .checked_add(other.whole)
            .ok_or(XorError::AreaOverflow)?;
        if let Some(fraction) = &other.fraction {
            let sum = match self.fraction.take() {
                Some(previous) => previous + fraction,
                None => fraction.clone(),
            };
            check_limit("max_area_bits", sum.denom().bits() as usize, MAX_AREA_BITS)?;
            let carry = u128::from(sum.numer() >= sum.denom());
            self.whole = self
                .whole
                .checked_add(carry)
                .ok_or(XorError::AreaOverflow)?;
            let rest = if carry == 0 {
                sum
            } else {
                sum - BigInt::from(1)
            };
            self.fraction = (!rest.is_zero()).then_some(rest);
        }
        Ok(())
    }

    fn fraction(&self) -> Option<FractionalDbu2> {
        self.fraction.as_ref().map(|f| FractionalDbu2 {
            numerator: f.numer().to_string(),
            denominator: f.denom().to_string(),
        })
    }
}

struct Budget<'a> {
    limits: &'a XorLimits,
    work: AtomicUsize,
    memory: AtomicUsize,
}

impl<'a> Budget<'a> {
    fn new(limits: &'a XorLimits) -> Self {
        Self {
            limits,
            work: AtomicUsize::new(0),
            memory: AtomicUsize::new(0),
        }
    }

    fn work(&self, n: usize) -> Result<()> {
        charge(&self.work, n, "max_work", self.limits.max_work)
    }

    fn sort(&self, n: usize) -> Result<()> {
        self.work(n.saturating_mul(sort_factor(n)))
    }

    fn memory(&self, bytes: usize) -> Result<()> {
        charge(
            &self.memory,
            bytes,
            "max_memory_bytes",
            self.limits.max_memory_bytes,
        )
    }

    fn vector<T>(&self, capacity: usize) -> Result<Vec<T>> {
        let mut vector = Vec::new();
        self.reserve(&mut vector, capacity)?;
        Ok(vector)
    }

    fn reserve<T>(&self, vector: &mut Vec<T>, additional: usize) -> Result<()> {
        let needed = vector.len().saturating_add(additional);
        if needed > vector.capacity() {
            let capacity = needed.max(vector.capacity().saturating_mul(2));
            self.memory(capacity.saturating_mul(size_of::<T>()))?;
            vector
                .try_reserve_exact(capacity - vector.len())
                .map_err(|_| XorError::WorkspaceAllocation)?;
        }
        Ok(())
    }

    fn push<T>(&self, vector: &mut Vec<T>, item: T) -> Result<()> {
        self.reserve(vector, 1)?;
        vector.push(item);
        Ok(())
    }
}

fn sort_factor(n: usize) -> usize {
    n.checked_ilog2().unwrap_or(0) as usize + 1
}

fn charge(counter: &AtomicUsize, n: usize, limit: &'static str, maximum: usize) -> Result<()> {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(n).filter(|&next| next <= maximum)
        })
        .map(|_| ())
        .map_err(|used| XorError::LimitExceeded {
            limit,
            observed: used.saturating_add(n),
            maximum,
        })
}

fn check_limit(limit: &'static str, observed: usize, maximum: usize) -> Result<()> {
    if observed > maximum {
        Err(XorError::LimitExceeded {
            limit,
            observed,
            maximum,
        })
    } else {
        Ok(())
    }
}
