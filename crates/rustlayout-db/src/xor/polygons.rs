use std::cmp::{max, min};

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{ToPrimitive, Zero};
use rustlayout_core::{LayerKey, PointI64, RectI64};

use super::{
    AngledPiece, Budget, RATIONAL_BYTES, Result, SweepResult, Tile, XorError, sort_factor,
};

// A stripe's non-horizontal edges are affine functions of y. Between consecutive edge
// endpoints or crossings their x-order cannot change, so one interior scanline gives the
// exact coverage of the entire band. Horizontal edges affect only the endpoints.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Line {
    slope: BigRational,
    intercept: BigRational,
}

impl Line {
    fn at(&self, y: &BigRational) -> BigRational {
        if self.slope.is_zero() {
            self.intercept.clone()
        } else {
            &self.intercept + &self.slope * y
        }
    }
}

struct Edge {
    line: Line,
    y0: i64,
    y1: i64,
    x0: i64,
    x1: i64,
    shape: usize,
}

#[derive(Clone, Copy)]
struct Span {
    left: usize,
    right: usize,
    start: usize,
    end: usize,
}

pub(super) fn sweep(
    tile: &Tile<'_>,
    layer: LayerKey,
    out: &mut SweepResult,
    budget: &Budget<'_>,
) -> Result<()> {
    let edge_cap = tile
        .polys
        .iter()
        .flatten()
        .map(|p| p.points.len())
        .sum::<usize>()
        .saturating_add(2 * tile.rects.iter().map(Vec::len).sum::<usize>());
    budget.memory(edge_cap.saturating_mul(2 * RATIONAL_BYTES))?;
    budget.work(edge_cap)?;
    let mut edges = budget.vector(edge_cap)?;
    let mut shapes = 0;
    let a_shapes = tile.rects[0].len() + tile.polys[0].len();
    for (rects, polys) in tile.rects.iter().zip(&tile.polys) {
        for r in rects {
            for x in [r.min_x, r.max_x] {
                edges.push(Edge {
                    line: Line {
                        slope: BigRational::zero(),
                        intercept: int(x),
                    },
                    y0: r.min_y.max(tile.y0),
                    y1: r.max_y.min(tile.y1),
                    x0: x,
                    x1: x,
                    shape: shapes,
                });
            }
            shapes += 1;
        }
        for poly in polys {
            for (&a, &b) in poly.points.iter().zip(poly.points.iter().cycle().skip(1)) {
                if let Some(edge) = clipped_edge(a, b, shapes, tile) {
                    edges.push(edge);
                }
            }
            shapes += 1;
        }
    }

    let mut ys = budget.vector(edges.len().saturating_mul(2))?;
    for edge in &edges {
        ys.extend([int(edge.y0), int(edge.y1)]);
    }
    crossing_events(&edges, &mut ys, budget)?;
    budget.sort(ys.len())?;
    ys.sort_unstable();
    ys.dedup();

    budget.sort(edges.len())?;
    edges.sort_unstable_by_key(|e| e.y0);
    let mut active = budget.vector(edges.len())?;
    let mut crossings = budget.vector(edges.len())?;
    let mut inside = budget.vector(shapes)?;
    inside.resize(shapes, false);
    let mut spans = Vec::new();
    let mut starting = edges.iter().enumerate().peekable();

    for (index, band) in ys.windows(2).enumerate() {
        let low = &band[0];
        let high = &band[1];
        // Edges begin and end at integer DBU, even when a band boundary is a crossing.
        let floor = low
            .floor()
            .to_integer()
            .to_i64()
            .ok_or(XorError::CoordinateOverflow)?;
        while let Some(&(i, edge)) = starting.peek() {
            if edge.y0 > floor {
                break;
            }
            active.push(i);
            starting.next();
        }
        budget.work(active.len())?;
        active.retain(|&i| edges[i].y1 > floor);
        if active.is_empty() {
            continue;
        }
        budget.work(active.len().saturating_mul(4 * sort_factor(active.len())))?;
        let mid = (low + high) / BigInt::from(2);
        crossings.clear();
        crossings.extend(active.iter().map(|&i| (edges[i].line.at(&mid), i)));
        crossings.sort_unstable();
        let mut covered = [0usize; 2];
        let mut start = None;
        for group in crossings.chunk_by(|a, b| a.0 == b.0) {
            let was_xor = (covered[0] != 0) ^ (covered[1] != 0);
            for &(_, i) in group {
                let shape = edges[i].shape;
                let side = usize::from(shape >= a_shapes);
                if inside[shape] {
                    covered[side] -= 1;
                } else {
                    covered[side] += 1;
                }
                inside[shape] = !inside[shape];
            }
            let is_xor = (covered[0] != 0) ^ (covered[1] != 0);
            if is_xor && !was_xor {
                start = Some(group[0].1);
            } else if was_xor && !is_xor {
                let left = start.take().ok_or(XorError::InvalidPolygon { layer })?;
                let right = group[0].1;
                budget.push(
                    &mut spans,
                    Span {
                        left,
                        right,
                        start: index,
                        end: index + 1,
                    },
                )?;
            }
        }
        if covered != [0, 0] {
            return Err(XorError::InvalidPolygon { layer });
        }
    }

    // Merge consecutive trapezoids with the same supporting edges before reporting bounds,
    // including rectangular runs where an unrelated crossing introduced a fractional y event.
    budget.sort(spans.len())?;
    spans.sort_unstable_by(|a, b| {
        (&edges[a.left].line, &edges[a.right].line, a.start).cmp(&(
            &edges[b.left].line,
            &edges[b.right].line,
            b.start,
        ))
    });
    let mut merged: Option<Span> = None;
    for span in spans {
        if let Some(last) = &mut merged
            && last.end == span.start
            && edges[last.left].line == edges[span.left].line
            && edges[last.right].line == edges[span.right].line
        {
            last.end = span.end;
        } else if let Some(last) = merged.replace(span) {
            emit(last, &edges, &ys, out, budget)?;
        }
    }
    if let Some(last) = merged {
        emit(last, &edges, &ys, out, budget)?;
    }
    Ok(())
}

fn clipped_edge(mut a: PointI64, mut b: PointI64, shape: usize, tile: &Tile<'_>) -> Option<Edge> {
    if a.y > b.y {
        std::mem::swap(&mut a, &mut b);
    }
    let y0 = a.y.max(tile.y0);
    let y1 = b.y.min(tile.y1);
    if y0 >= y1 {
        return None;
    }
    let slope = BigRational::new(
        BigInt::from(i128::from(b.x) - i128::from(a.x)),
        BigInt::from(i128::from(b.y) - i128::from(a.y)),
    );
    let intercept = int(a.x) - &slope * BigInt::from(a.y);
    Some(Edge {
        line: Line { slope, intercept },
        y0,
        y1,
        x0: a.x.min(b.x),
        x1: a.x.max(b.x),
        shape,
    })
}

fn crossing_events(edges: &[Edge], ys: &mut Vec<BigRational>, budget: &Budget<'_>) -> Result<()> {
    for (i, edge) in edges
        .iter()
        .enumerate()
        .filter(|(_, edge)| !edge.line.slope.is_zero())
    {
        budget.work(edges.len())?;
        for (j, other) in edges.iter().enumerate() {
            if (j <= i && !other.line.slope.is_zero()) || edge.x0 > other.x1 || other.x0 > edge.x1 {
                continue;
            }
            let lo = edge.y0.max(other.y0);
            let hi = edge.y1.min(other.y1);
            if lo >= hi || edge.line.slope == other.line.slope {
                continue;
            }
            budget.work(16)?;
            let y = (&other.line.intercept - &edge.line.intercept)
                / (&edge.line.slope - &other.line.slope);
            if int(lo) < y && y < int(hi) {
                budget.memory(RATIONAL_BYTES)?;
                budget.push(ys, y)?;
            }
        }
    }
    Ok(())
}

fn emit(
    span: Span,
    edges: &[Edge],
    ys: &[BigRational],
    out: &mut SweepResult,
    budget: &Budget<'_>,
) -> Result<()> {
    budget.work(16)?;
    let y0 = &ys[span.start];
    let y1 = &ys[span.end];
    let left = &edges[span.left].line;
    let right = &edges[span.right].line;
    let bottom_left = left.at(y0);
    let bottom_right = right.at(y0);
    let top_left = left.at(y1);
    let top_right = right.at(y1);
    let bbox = RectI64::new(
        dbu(min(&bottom_left, &top_left).floor())?,
        dbu(y0.floor())?,
        dbu(max(&bottom_right, &top_right).ceil())?,
        dbu(y1.ceil())?,
    );
    if left.slope.is_zero() && right.slope.is_zero() && y0.is_integer() && y1.is_integer() {
        budget.push(&mut out.rects, bbox)?;
    } else {
        let area =
            (bottom_right - bottom_left + top_right - top_left) * (y1 - y0) / BigInt::from(2);
        budget.memory(RATIONAL_BYTES)?;
        budget.push(&mut out.angled, AngledPiece { bbox, area })?;
    }
    Ok(())
}

fn int(value: i64) -> BigRational {
    BigRational::from_integer(BigInt::from(value))
}

fn dbu(value: BigRational) -> Result<i64> {
    value
        .to_integer()
        .to_i64()
        .ok_or(XorError::CoordinateOverflow)
}
