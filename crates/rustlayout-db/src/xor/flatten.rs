use std::collections::{BTreeMap, BTreeSet};

use rustlayout_core::{Affine2D, LayerKey, PointI32, PointI64, RectI64, TransformD4};
use rustlayout_gds::{CellId, PathRecord};

use super::{Budget, Polygon, Result, Shapes, XorConfig, XorError, check_limit, sort_factor};
use crate::{CellDb, LayoutDb};

const MAX_HIERARCHY_DEPTH: usize = 256;

#[derive(Debug, Clone, Copy, Default)]
struct Placement {
    orientation: TransformD4,
    origin: PointI64,
}

impl Placement {
    fn reference(self, tf: Affine2D, cell: &CellDb) -> Result<Self> {
        let orientation =
            self.orientation
                .compose(tf.as_d4().ok_or_else(|| XorError::UnsupportedTransform {
                    cell: cell.name.clone(),
                    reason: "expected a unit-scale quarter-turn or reflection",
                })?);
        Ok(Self {
            orientation,
            origin: self.origin_after(i128::from(tf.tx), i128::from(tf.ty))?,
        })
    }

    fn origin_after(self, x: i128, y: i128) -> Result<PointI64> {
        let [a, b, c, d] = self.orientation.matrix_i8().map(i128::from);
        Ok(PointI64::new(
            coordinate(a * x + b * y + i128::from(self.origin.x))?,
            coordinate(c * x + d * y + i128::from(self.origin.y))?,
        ))
    }

    // Cell-local vertices come from i32 or a path outline expanded by i32 dimensions.
    fn local_point(self, point: PointI64) -> Result<PointI64> {
        let point = self.orientation.apply_point(point);
        Ok(PointI64::new(
            add_coordinate(point.x, self.origin.x)?,
            add_coordinate(point.y, self.origin.y)?,
        ))
    }

    fn local_rect(self, rect: RectI64) -> Result<RectI64> {
        let rect = self.orientation.apply_rect(rect);
        Ok(RectI64::new(
            add_coordinate(rect.min_x, self.origin.x)?,
            add_coordinate(rect.min_y, self.origin.y)?,
            add_coordinate(rect.max_x, self.origin.x)?,
            add_coordinate(rect.max_y, self.origin.y)?,
        ))
    }
}

fn coordinate(value: i128) -> Result<i64> {
    i64::try_from(value).map_err(|_| XorError::CoordinateOverflow)
}

fn add_coordinate(a: i64, b: i64) -> Result<i64> {
    a.checked_add(b).ok_or(XorError::CoordinateOverflow)
}

pub(super) fn collect(
    db: &LayoutDb,
    top: Option<CellId>,
    config: &XorConfig,
    side: usize,
    layers: &mut BTreeMap<LayerKey, [Shapes; 2]>,
    shapes: &mut usize,
    budget: &Budget<'_>,
) -> Result<()> {
    let roots = top
        .as_ref()
        .map_or(db.top_cells.as_slice(), std::slice::from_ref);
    if roots.is_empty() && !db.cells.is_empty() {
        return Err(XorError::UnresolvedCell {
            cell: "<no top cell>".to_owned(),
        });
    }
    for &root in roots {
        visit(
            db,
            root,
            Placement::default(),
            config,
            side,
            layers,
            shapes,
            budget,
            0,
        )?;
    }
    Ok(())
}

fn visit(
    db: &LayoutDb,
    id: CellId,
    place: Placement,
    config: &XorConfig,
    side: usize,
    layers: &mut BTreeMap<LayerKey, [Shapes; 2]>,
    shapes: &mut usize,
    budget: &Budget<'_>,
    depth: usize,
) -> Result<()> {
    check_limit("max_hierarchy_depth", depth, MAX_HIERARCHY_DEPTH)?;
    budget.work(1)?;
    let cell = resolve(db, id)?;
    for bucket in &cell.layers {
        budget.work(1)?;
        if config
            .layers
            .as_ref()
            .is_some_and(|s| !s.contains(&bucket.layer))
        {
            continue;
        }
        let out = match layers.entry(bucket.layer) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                budget.memory(4_096)?;
                entry.insert([Shapes::default(), Shapes::default()])
            }
        };
        let out = &mut out[side];
        let rects = db.bucket_rects(bucket);
        let count = rects.len() + bucket.polys.len() + bucket.paths.len();
        *shapes = shapes.saturating_add(count);
        check_limit("max_shapes", *shapes, budget.limits.max_shapes)?;
        budget.work(count)?;
        budget.reserve(&mut out.rects, rects.len())?;
        for rect in rects {
            if rect.width() > 0 && rect.height() > 0 {
                out.rects.push(place.local_rect(rect.to_i64())?);
            }
        }
        for poly in &bucket.polys {
            let input = db.polygon_vertices(bucket, poly);
            budget.work(input.len())?;
            let mut points = budget.vector(input.len())?;
            for &point in input {
                points.push(place.local_point(point.to_i64())?);
            }
            add_polygon(out, points, bucket.layer, budget)?;
        }
        for path in &bucket.paths {
            add_path(
                out,
                path,
                db.path_vertices(bucket, path),
                place,
                bucket.layer,
                budget,
            )?;
        }
    }

    for sref in &cell.srefs {
        let child = place.reference(sref.transform, cell)?;
        visit(
            db,
            sref.target,
            child,
            config,
            side,
            layers,
            shapes,
            budget,
            depth + 1,
        )?;
    }
    for aref in &cell.arefs {
        if aref.cols == 0 || aref.rows == 0 {
            return Err(XorError::UnsupportedTransform {
                cell: cell.name.clone(),
                reason: "an array dimension is zero",
            });
        }
        let col = array_step(aref.col_vec, aref.cols, cell)?;
        let row = array_step(aref.row_vec, aref.rows, cell)?;
        let mut child = place.reference(aref.transform, cell)?;
        let instances = usize::from(aref.cols) * usize::from(aref.rows);
        let target = resolve(db, aref.target)?;
        budget.work(target.layers.len())?;
        let direct_shapes = target
            .layers
            .iter()
            .filter(|b| config.layers.as_ref().is_none_or(|s| s.contains(&b.layer)))
            .map(|b| b.rects.len as usize + b.polys.len() + b.paths.len())
            .sum::<usize>();
        check_limit(
            "max_shapes",
            shapes.saturating_add(instances.saturating_mul(direct_shapes)),
            budget.limits.max_shapes,
        )?;
        budget.work(instances)?;
        let tx = i128::from(aref.transform.tx);
        let ty = i128::from(aref.transform.ty);
        for r in 0..aref.rows {
            let row_x = tx + i128::from(r) * i128::from(row.x);
            let row_y = ty + i128::from(r) * i128::from(row.y);
            for c in 0..aref.cols {
                child.origin = place.origin_after(
                    row_x + i128::from(c) * i128::from(col.x),
                    row_y + i128::from(c) * i128::from(col.y),
                )?;
                visit(
                    db,
                    aref.target,
                    child,
                    config,
                    side,
                    layers,
                    shapes,
                    budget,
                    depth + 1,
                )?;
            }
        }
    }
    Ok(())
}

fn resolve(db: &LayoutDb, id: CellId) -> Result<&CellDb> {
    let cell = db
        .cells
        .get(id.index())
        .ok_or_else(|| XorError::UnresolvedCell {
            cell: format!("ID {}", id.0),
        })?;
    if cell.is_placeholder {
        return Err(XorError::UnresolvedCell {
            cell: cell.name.clone(),
        });
    }
    Ok(cell)
}

fn array_step(span: PointI64, count: u16, cell: &CellDb) -> Result<PointI64> {
    if count == 1 {
        return Ok(PointI64::default());
    }
    let count = i64::from(count);
    if span.x % count != 0 || span.y % count != 0 {
        return Err(XorError::UnsupportedTransform {
            cell: cell.name.clone(),
            reason: "array pitch is fractional in DBU",
        });
    }
    Ok(PointI64::new(span.x / count, span.y / count))
}

fn add_polygon(
    shapes: &mut Shapes,
    points: Vec<PointI64>,
    layer: LayerKey,
    budget: &Budget<'_>,
) -> Result<()> {
    let mut bbox = RectI64::EMPTY;
    for &point in &points {
        bbox = bbox.union_point(point);
    }
    if bbox.width() == 0 || bbox.height() == 0 {
        return Ok(());
    }

    let edges = || points.iter().zip(points.iter().cycle().skip(1));
    if edges().any(|(a, b)| a.x != b.x && a.y != b.y) {
        budget.push(&mut shapes.polys, Polygon { bbox, points })?;
        return Ok(());
    }

    // Orthogonal rings (including keyholes) can be filled by toggling the vertical edges.
    // The resulting rectangles use the fast union sweep along with native boxes.
    let mut events = budget.vector(points.len().saturating_mul(2))?;
    for (a, b) in edges().filter(|(a, b)| a.y != b.y) {
        events.push((a.y, a.x));
        events.push((b.y, b.x));
    }
    budget.sort(events.len())?;
    budget.memory(events.len().saturating_mul(64))?;
    events.sort_unstable();
    let mut active = BTreeSet::new();
    let mut previous_y = bbox.min_y;
    for band in events.chunk_by(|a, b| a.0 == b.0) {
        let y = band[0].0;
        budget.work(active.len())?;
        let mut xs = active.iter().copied();
        while let Some(left) = xs.next() {
            let right = xs.next().ok_or(XorError::InvalidPolygon { layer })?;
            budget.push(&mut shapes.rects, RectI64::new(left, previous_y, right, y))?;
        }
        for &(_, x) in band {
            if !active.remove(&x) {
                active.insert(x);
            }
        }
        previous_y = y;
    }
    Ok(())
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct OpaquePath {
    width: u32,
    pathtype: u8,
    extensions: [i32; 2],
    spine: Vec<PointI64>,
}

pub(super) fn normalize_paths(paths: &mut Vec<OpaquePath>, budget: &Budget<'_>) -> Result<()> {
    let points = paths.iter().map(|p| p.spine.len().max(1)).sum::<usize>();
    budget.work(points.saturating_mul(sort_factor(paths.len())))?;
    paths.sort_unstable();
    paths.dedup();
    Ok(())
}

fn add_path(
    shapes: &mut Shapes,
    path: &PathRecord,
    points: &[PointI32],
    place: Placement,
    layer: LayerKey,
    budget: &Budget<'_>,
) -> Result<()> {
    let width = path.width.unsigned_abs();
    if width == 0 {
        return Ok(());
    }
    if !matches!(path.pathtype, 0 | 1 | 2 | 4) {
        return Err(XorError::UnsupportedPath { layer });
    }
    budget.work(points.len())?;
    let mut spine = budget.vector(points.len())?;
    spine.extend(points.iter().map(|p| p.to_i64()));
    spine.dedup();
    let half = i64::from(width / 2);
    let extensions = match path.pathtype {
        0 => Some([0, 0]),
        2 => Some([half, half]),
        4 if path.bgnextn >= 0 && path.endextn >= 0 => {
            Some([i64::from(path.bgnextn), i64::from(path.endextn)])
        }
        _ => None,
    };
    if let Some([begin, end]) = extensions
        && width.is_multiple_of(2)
        && spine.len() >= 2
        && spine
            .windows(2)
            .all(|p| p[0].x == p[1].x || p[0].y == p[1].y)
        && !spine.windows(3).any(|p| {
            let a = direction(p[0], p[1]);
            let b = direction(p[1], p[2]);
            a.x == -b.x && a.y == -b.y
        })
    {
        let mut outline = budget.vector(spine.len().saturating_mul(2))?;
        outline.resize(spine.len() * 2, PointI64::default());
        let last = spine.len() - 1;
        for (i, &p) in spine.iter().enumerate() {
            let (center, tangent) = if i == 0 {
                let d = direction(p, spine[1]);
                (PointI64::new(p.x - begin * d.x, p.y - begin * d.y), d)
            } else if i == last {
                let d = direction(spine[i - 1], p);
                (PointI64::new(p.x + end * d.x, p.y + end * d.y), d)
            } else {
                let a = direction(spine[i - 1], p);
                let b = direction(p, spine[i + 1]);
                (p, PointI64::new((a.x + b.x).signum(), (a.y + b.y).signum()))
            };
            let dx = -tangent.y * half;
            let dy = tangent.x * half;
            outline[i] = place.local_point(PointI64::new(center.x + dx, center.y + dy))?;
            outline[2 * last + 1 - i] =
                place.local_point(PointI64::new(center.x - dx, center.y - dy))?;
        }
        add_polygon(shapes, outline, layer, budget)?;
    } else {
        for p in &mut spine {
            *p = place.local_point(*p)?;
        }
        budget.push(
            &mut shapes.paths,
            OpaquePath {
                width,
                pathtype: path.pathtype,
                extensions: [path.bgnextn, path.endextn],
                spine,
            },
        )?;
    }
    Ok(())
}

fn direction(a: PointI64, b: PointI64) -> PointI64 {
    PointI64::new((b.x - a.x).signum(), (b.y - a.y).signum())
}
