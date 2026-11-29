//! Clean-room pure-Rust earcut polygon triangulator with GDSII keyhole cutout & fallback support.

use rustlayout_core::PointI32;

/// Triangulates a simple or keyhole-cutout polygon into triangle vertex indices into `verts`.
///
/// Handles arbitrary CW/CCW winding, concave shapes, 45-degree octagons, curvilinear discs,
/// and GDSII zero-width keyhole bridges (outer ring linked to inner holes). Returns flattened
/// triples `[i0, i1, i2, ...]`.
#[must_use]
pub fn triangulate_polygon(verts: &[PointI32]) -> Vec<u32> {
    let n = verts.len();
    if n < 3 {
        return Vec::new();
    }
    if n == 3 {
        return vec![0, 1, 2];
    }

    // Build initial index ring, stripping only consecutive exact duplicates (preserving keyhole bridges!).
    let mut ring: Vec<usize> = Vec::with_capacity(n);
    for i in 0..n {
        if ring.last().is_none_or(|&prev| verts[prev] != verts[i]) {
            ring.push(i);
        }
    }
    while ring.len() > 1
        && verts[*ring.first().expect("non-empty")] == verts[*ring.last().expect("non-empty")]
    {
        ring.pop();
    }
    if ring.len() < 3 {
        return Vec::new();
    }

    // Normalize orientation to CCW via exact i128 signed double area.
    let area2 = signed_double_area(&ring, verts);
    if area2 == 0 {
        return Vec::new();
    }
    if area2 < 0 {
        ring.reverse();
    }

    // Fast path for convex polygons (e.g., 45-deg octagons and 64-vertex curvilinear discs!):
    // O(N) fan triangulation without any O(N^2) point-in-triangle checks.
    if is_strictly_convex_ccw(&ring, verts) {
        let mut tris = Vec::with_capacity((ring.len() - 2) * 3);
        let v0 = ring[0] as u32;
        for i in 1..(ring.len() - 1) {
            tris.push(v0);
            tris.push(ring[i] as u32);
            tris.push(ring[i + 1] as u32);
        }
        return tris;
    }

    // General earcut with keyhole-safe point-in-triangle predicate and relaxed fallback.
    let mut tris = Vec::with_capacity((ring.len() - 2) * 3);
    let mut guard = ring.len() * ring.len() + 64;
    let mut cursor = 0usize;

    while ring.len() > 3 && guard > 0 {
        guard -= 1;
        let len = ring.len();
        let mut clipped = false;

        // Pass 1: Look for a strictly valid convex ear.
        for step in 0..len {
            let idx = (cursor + step) % len;
            let prev = ring[(idx + len - 1) % len];
            let curr = ring[idx];
            let next = ring[(idx + 1) % len];

            let a = verts[prev];
            let b = verts[curr];
            let c = verts[next];

            let cross = cross_i64(a, b, c);
            if cross <= 0 {
                // Reflex or collinear corner (skip unless degenerate pinch)
                continue;
            }
            if is_ear_clear(&ring, idx, a, b, c, verts) {
                tris.push(prev as u32);
                tris.push(curr as u32);
                tris.push(next as u32);
                ring.remove(idx);
                cursor = idx % ring.len();
                clipped = true;
                break;
            }
        }

        if clipped {
            continue;
        }

        // Pass 2: Collapse zero-area collinear spikes or keyhole bridge hairpins (`a == c` or `cross == 0`).
        let mut removed_degenerate = false;
        for idx in 0..len {
            let prev = ring[(idx + len - 1) % len];
            let curr = ring[idx];
            let next = ring[(idx + 1) % len];
            if verts[prev] == verts[next] || cross_i64(verts[prev], verts[curr], verts[next]) == 0 {
                ring.remove(idx);
                cursor = idx % ring.len();
                removed_degenerate = true;
                break;
            }
        }
        if removed_degenerate {
            continue;
        }

        // Pass 3: Fallback for pathological / self-intersecting polygons — clip sharpest convex corner.
        let mut best_idx = None;
        let mut best_area = i128::MAX;
        for idx in 0..len {
            let prev = ring[(idx + len - 1) % len];
            let curr = ring[idx];
            let next = ring[(idx + 1) % len];
            let cr = cross_i64(verts[prev], verts[curr], verts[next]);
            if cr > 0 && cr < best_area {
                best_area = cr;
                best_idx = Some(idx);
            }
        }
        let chosen = best_idx.unwrap_or(0);
        let prev = ring[(chosen + len - 1) % len];
        let curr = ring[chosen];
        let next = ring[(chosen + 1) % len];
        if cross_i64(verts[prev], verts[curr], verts[next]) != 0 {
            tris.push(prev as u32);
            tris.push(curr as u32);
            tris.push(next as u32);
        }
        ring.remove(chosen);
        cursor = chosen % ring.len();
    }

    if ring.len() == 3 && cross_i64(verts[ring[0]], verts[ring[1]], verts[ring[2]]) != 0 {
        tris.push(ring[0] as u32);
        tris.push(ring[1] as u32);
        tris.push(ring[2] as u32);
    }

    tris
}

#[inline]
fn cross_i64(a: PointI32, b: PointI32, c: PointI32) -> i128 {
    let abx = i128::from(b.x) - i128::from(a.x);
    let aby = i128::from(b.y) - i128::from(a.y);
    let acx = i128::from(c.x) - i128::from(a.x);
    let acy = i128::from(c.y) - i128::from(a.y);
    abx * acy - aby * acx
}

fn signed_double_area(ring: &[usize], verts: &[PointI32]) -> i128 {
    let len = ring.len();
    let mut sum = 0i128;
    for i in 0..len {
        let a = verts[ring[i]];
        let b = verts[ring[(i + 1) % len]];
        sum += i128::from(a.x) * i128::from(b.y) - i128::from(b.x) * i128::from(a.y);
    }
    sum
}

fn is_strictly_convex_ccw(ring: &[usize], verts: &[PointI32]) -> bool {
    let len = ring.len();
    let mut has_pos = false;
    for i in 0..len {
        let a = verts[ring[i]];
        let b = verts[ring[(i + 1) % len]];
        let c = verts[ring[(i + 2) % len]];
        let cr = cross_i64(a, b, c);
        if cr < 0 {
            return false;
        }
        if cr > 0 {
            has_pos = true;
        }
    }
    has_pos
}

/// Checks that no other vertex in `ring` lies inside or on the boundary of CCW triangle `(a, b, c)`,
/// ignoring vertices coincident with `a`, `b`, or `c` (critical for GDSII keyhole bridges!).
fn is_ear_clear(
    ring: &[usize],
    ear_pos: usize,
    a: PointI32,
    b: PointI32,
    c: PointI32,
    verts: &[PointI32],
) -> bool {
    let len = ring.len();
    let prev_pos = (ear_pos + len - 1) % len;
    let next_pos = (ear_pos + 1) % len;

    let min_x = a.x.min(b.x).min(c.x);
    let max_x = a.x.max(b.x).max(c.x);
    let min_y = a.y.min(b.y).min(c.y);
    let max_y = a.y.max(b.y).max(c.y);

    for (pos, &vi) in ring.iter().enumerate() {
        if pos == ear_pos || pos == prev_pos || pos == next_pos {
            continue;
        }
        let p = verts[vi];
        if p.x < min_x || p.x > max_x || p.y < min_y || p.y > max_y {
            continue;
        }
        if p == a || p == b || p == c {
            continue;
        }
        let c1 = cross_i64(a, b, p);
        let c2 = cross_i64(b, c, p);
        let c3 = cross_i64(c, a, p);
        if c1 >= 0 && c2 >= 0 && c3 >= 0 {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangles_area2(verts: &[PointI32], tris: &[u32]) -> i128 {
        let mut total = 0i128;
        for tri in tris.as_chunks::<3>().0 {
            total += cross_i64(
                verts[tri[0] as usize],
                verts[tri[1] as usize],
                verts[tri[2] as usize],
            )
            .abs();
        }
        total
    }

    #[test]
    fn triangulates_concave_u_and_gds_keyhole_with_exact_area() {
        // Concave U-shape: area = 2500*2200 - 900*1500 = 5,500,000 - 1,350,000 = 4,150,000
        let u_shape = [
            PointI32::new(3000, 0),
            PointI32::new(5500, 0),
            PointI32::new(5500, 2200),
            PointI32::new(4700, 2200),
            PointI32::new(4700, 700),
            PointI32::new(3800, 700),
            PointI32::new(3800, 2200),
            PointI32::new(3000, 2200),
        ];
        let u_tris = triangulate_polygon(&u_shape);
        assert_eq!(triangles_area2(&u_shape, &u_tris), 2 * 4_150_000);

        // Keyhole frame from canonical 02: outer 2400x2400 = 5,760,000 minus inner 1200x1200 = 1,440,000 -> 4,320,000!
        let keyhole = [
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
        ];
        let k_tris = triangulate_polygon(&keyhole);
        assert_eq!(triangles_area2(&keyhole, &k_tris), 2 * 4_320_000);
    }
}
