//! 32-bit 2D Hilbert curve encoding and low-RAM parallel radix spatial sorting.

#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use rustlayout_core::RectI32;

/// Maps a 16-bit `(x, y)` grid coordinate (`0..=65535`) to its 32-bit Hilbert curve distance.
#[inline]
#[must_use]
pub fn hilbert_xy2d_u16(mut x: u32, mut y: u32) -> u32 {
    let mut d: u32 = 0;
    let mut s: u32 = 1 << 15;
    while s > 0 {
        let rx = u32::from((x & s) != 0);
        let ry = u32::from((y & s) != 0);
        d += s * s * ((3 * rx) ^ ry);
        // Rotate/flip quadrant
        if ry == 0 {
            if rx == 1 {
                x = 65535 - x;
                y = 65535 - y;
            }
            std::mem::swap(&mut x, &mut y);
        }
        s >>= 1;
    }
    d
}

/// Computes the 32-bit Hilbert index of a rectangle's centroid inside `bounds`.
#[inline]
#[must_use]
pub fn rect_hilbert_key(
    rect: RectI32,
    origin_x: f64,
    origin_y: f64,
    inv_w: f64,
    inv_h: f64,
) -> u32 {
    let cx = 0.5 * (f64::from(rect.min_x) + f64::from(rect.max_x));
    let cy = 0.5 * (f64::from(rect.min_y) + f64::from(rect.max_y));
    let nx = ((cx - origin_x) * inv_w).clamp(0.0, 65535.0) as u32;
    let ny = ((cy - origin_y) * inv_h).clamp(0.0, 65535.0) as u32;
    hilbert_xy2d_u16(nx, ny)
}

/// Sorts `rects` in place by 32-bit Hilbert curve order using a low-overhead parallel 12-bit
/// MSB radix scatter followed by L1-cache-resident per-bucket sorting for large layers.
pub fn sort_rects_hilbert(rects: &mut Vec<RectI32>, bounds: RectI32) {
    let n = rects.len();
    if n <= 32 || bounds.is_empty() {
        return;
    }
    let origin_x = f64::from(bounds.min_x);
    let origin_y = f64::from(bounds.min_y);
    let span_x = (bounds.width() as f64).max(1.0);
    let span_y = (bounds.height() as f64).max(1.0);
    let inv_w = 65535.0 / span_x;
    let inv_h = 65535.0 / span_y;

    if n < 65_536 {
        rects.sort_unstable_by_key(|&r| rect_hilbert_key(r, origin_x, origin_y, inv_w, inv_h));
        return;
    }

    // Step 1: Compute 32-bit Hilbert keys (parallel on native, serial on wasm32).
    #[cfg(not(target_arch = "wasm32"))]
    let keys: Vec<u32> = rects
        .par_iter()
        .map(|&r| rect_hilbert_key(r, origin_x, origin_y, inv_w, inv_h))
        .collect();
    #[cfg(target_arch = "wasm32")]
    let keys: Vec<u32> = rects
        .iter()
        .map(|&r| rect_hilbert_key(r, origin_x, origin_y, inv_w, inv_h))
        .collect();

    // Step 2: 12-bit MSB histogram (4096 buckets).
    const BUCKETS: usize = 4096;
    const SHIFT: u32 = 20;
    #[cfg(not(target_arch = "wasm32"))]
    let counts = keys
        .par_chunks(65_536)
        .fold(
            || vec![0usize; BUCKETS],
            |mut hist, chunk| {
                for &k in chunk {
                    hist[(k >> SHIFT) as usize] += 1;
                }
                hist
            },
        )
        .reduce(
            || vec![0usize; BUCKETS],
            |mut a, b| {
                for (dst, src) in a.iter_mut().zip(b) {
                    *dst += src;
                }
                a
            },
        );
    #[cfg(target_arch = "wasm32")]
    let counts = {
        let mut hist = vec![0usize; BUCKETS];
        for &k in &keys {
            hist[(k >> SHIFT) as usize] += 1;
        }
        hist
    };

    let mut offsets = vec![0usize; BUCKETS];
    let mut sum = 0usize;
    for b in 0..BUCKETS {
        offsets[b] = sum;
        sum += counts[b];
    }

    // Step 3: Scatter rects and keys into bucket-grouped contiguous buffers.
    let mut out_rects = vec![RectI32::EMPTY; n];
    let mut out_keys = vec![0u32; n];
    let mut write_pos = offsets.clone();
    for (&r, &k) in rects.iter().zip(&keys) {
        let b = (k >> SHIFT) as usize;
        let dst = write_pos[b];
        out_rects[dst] = r;
        out_keys[dst] = k;
        write_pos[b] = dst + 1;
    }
    drop(keys);

    // Swap into caller's Vec immediately and release the pre-sort allocation!
    *rects = out_rects;

    // Step 4: Sort each ~512-item bucket in parallel in L1 cache.
    let mut rect_slices: Vec<&mut [RectI32]> = Vec::with_capacity(BUCKETS);
    let mut rem_r = rects.as_mut_slice();
    let mut key_slices: Vec<&mut [u32]> = Vec::with_capacity(BUCKETS);
    let mut rem_k = out_keys.as_mut_slice();
    for &cnt in &counts {
        let (hr, tr) = rem_r.split_at_mut(cnt);
        rect_slices.push(hr);
        rem_r = tr;
        let (hk, tk) = rem_k.split_at_mut(cnt);
        key_slices.push(hk);
        rem_k = tk;
    }

    #[cfg(not(target_arch = "wasm32"))]
    rect_slices
        .into_par_iter()
        .zip(key_slices.into_par_iter())
        .for_each(|(rs, ks)| {
            if rs.len() <= 1 {
                return;
            }
            let mut order: Vec<u32> = (0..rs.len() as u32).collect();
            order.sort_unstable_by_key(|&i| ks[i as usize]);
            let tmp: Vec<RectI32> = order.iter().map(|&i| rs[i as usize]).collect();
            rs.copy_from_slice(&tmp);
        });
    #[cfg(target_arch = "wasm32")]
    for (rs, ks) in rect_slices.into_iter().zip(key_slices) {
        if rs.len() <= 1 {
            continue;
        }
        let mut order: Vec<u32> = (0..rs.len() as u32).collect();
        order.sort_unstable_by_key(|&i| ks[i as usize]);
        let tmp: Vec<RectI32> = order.iter().map(|&i| rs[i as usize]).collect();
        rs.copy_from_slice(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hilbert_sort_preserves_multiset_and_orders_spatially() {
        let mut rects: Vec<RectI32> = (0..2000)
            .map(|i| {
                let x = ((i * 73) % 1000) * 10;
                let y = ((i * 197) % 1000) * 10;
                RectI32::new(x, y, x + 50, y + 50)
            })
            .collect();
        let before_sum: i64 = rects
            .iter()
            .map(|r| i64::from(r.min_x) + i64::from(r.min_y))
            .sum();
        let bounds = RectI32::new(0, 0, 10_050, 10_050);
        sort_rects_hilbert(&mut rects, bounds);
        let after_sum: i64 = rects
            .iter()
            .map(|r| i64::from(r.min_x) + i64::from(r.min_y))
            .sum();
        assert_eq!(before_sum, after_sum);

        let inv = 65535.0 / 10_050.0;
        for pair in rects.windows(2) {
            let k0 = rect_hilbert_key(pair[0], 0.0, 0.0, inv, inv);
            let k1 = rect_hilbert_key(pair[1], 0.0, 0.0, inv, inv);
            assert!(k0 <= k1, "Hilbert keys must be monotonic: {k0} > {k1}");
        }
    }
}
