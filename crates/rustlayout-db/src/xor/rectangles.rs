use rustlayout_core::RectI64;

use super::{Budget, Result, Tile, sort_factor};

#[derive(Clone, Copy)]
struct Event {
    y: i64,
    span: [usize; 2],
    side: usize,
    enter: bool,
}

pub(super) fn sweep(tile: &Tile<'_>, out: &mut Vec<RectI64>, budget: &Budget<'_>) -> Result<()> {
    let count = tile.rects.iter().map(Vec::len).sum::<usize>();
    let mut xs = budget.vector(count.saturating_mul(2))?;
    for rect in tile.rects.iter().flatten() {
        xs.extend([rect.min_x, rect.max_x]);
    }
    budget.sort(xs.len())?;
    xs.sort_unstable();
    xs.dedup();

    let mut events = budget.vector(count.saturating_mul(2))?;
    budget.work(count.saturating_mul(2 * sort_factor(xs.len())))?;
    for (side, rects) in tile.rects.iter().enumerate() {
        for rect in rects {
            let span = [
                xs.binary_search(&rect.min_x).expect("compressed left edge"),
                xs.binary_search(&rect.max_x)
                    .expect("compressed right edge"),
            ];
            events.push(Event {
                y: rect.min_y.max(tile.y0),
                span,
                side,
                enter: true,
            });
            events.push(Event {
                y: rect.max_y.min(tile.y1),
                span,
                side,
                enter: false,
            });
        }
    }
    budget.sort(events.len())?;
    events.sort_unstable_by_key(|e| e.y);
    budget.work(events.len().saturating_mul(4 * sort_factor(xs.len())))?;

    let mut nodes = budget.vector(xs.len().saturating_mul(4))?;
    nodes.resize(xs.len() * 4, Coverage::default());
    let mut tree = CoverageTree { xs, nodes };
    let domain = [0, tree.xs.len() - 1];
    let mut previous_y = tile.y0;
    for events in events.chunk_by(|a, b| a.y == b.y) {
        let y = events[0].y;
        if previous_y < y {
            let band_start = out.len();
            tree.differences(1, domain, 0, [previous_y, y], out, band_start, budget)?;
        }
        for event in events {
            tree.update(1, domain, *event);
        }
        previous_y = y;
    }
    Ok(())
}

// The four mask bits indicate which coverage states occur under a node: neither, A, B, both.
const XOR_STATES: u8 = 0b0110;

#[derive(Clone, Copy)]
struct Coverage {
    mask: u8,
    counts: [usize; 2],
}

impl Default for Coverage {
    fn default() -> Self {
        Self {
            mask: 1,
            counts: [0; 2],
        }
    }
}

impl Coverage {
    fn covered(self) -> u8 {
        u8::from(self.counts[0] != 0) | (u8::from(self.counts[1] != 0) << 1)
    }
}

fn force_coverage(mut mask: u8, covered: u8) -> u8 {
    if covered & 1 != 0 {
        mask = (mask & 0b1010) | ((mask & 0b0101) << 1);
    }
    if covered & 2 != 0 {
        mask = (mask & 0b1100) | ((mask & 0b0011) << 2);
    }
    mask
}

struct CoverageTree {
    xs: Vec<i64>,
    nodes: Vec<Coverage>,
}

impl CoverageTree {
    fn update(&mut self, node: usize, [lo, hi]: [usize; 2], event: Event) {
        if event.span[0] <= lo && hi <= event.span[1] {
            let count = &mut self.nodes[node].counts[event.side];
            if event.enter {
                *count += 1;
            } else {
                *count -= 1;
            }
        } else {
            let mid = lo + (hi - lo) / 2;
            if event.span[0] < mid {
                self.update(node * 2, [lo, mid], event);
            }
            if mid < event.span[1] {
                self.update(node * 2 + 1, [mid, hi], event);
            }
        }
        let base = if hi - lo == 1 {
            1
        } else {
            self.nodes[node * 2].mask | self.nodes[node * 2 + 1].mask
        };
        self.nodes[node].mask = force_coverage(base, self.nodes[node].covered());
    }

    fn differences(
        &self,
        node: usize,
        [lo, hi]: [usize; 2],
        inherited: u8,
        [y0, y1]: [i64; 2],
        out: &mut Vec<RectI64>,
        band_start: usize,
        budget: &Budget<'_>,
    ) -> Result<()> {
        budget.work(1)?;
        let coverage = self.nodes[node];
        let mask = force_coverage(coverage.mask, inherited);
        if mask & XOR_STATES == 0 {
            return Ok(());
        }
        if mask & !XOR_STATES == 0 {
            let x0 = self.xs[lo];
            let x1 = self.xs[hi];
            if out.len() > band_start
                && let Some(last) = out.last_mut()
                && last.max_x == x0
            {
                last.max_x = x1;
            } else {
                budget.push(out, RectI64::new(x0, y0, x1, y1))?;
            }
            return Ok(());
        }

        let mid = lo + (hi - lo) / 2;
        let covered = inherited | coverage.covered();
        self.differences(
            node * 2,
            [lo, mid],
            covered,
            [y0, y1],
            out,
            band_start,
            budget,
        )?;
        self.differences(
            node * 2 + 1,
            [mid, hi],
            covered,
            [y0, y1],
            out,
            band_start,
            budget,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::XorLimits;

    #[test]
    fn coverage_matches_a_unit_grid_oracle() {
        let limits = XorLimits::default();
        let budget = Budget::new(&limits);
        let mut state = 0x5742_6c3e_u32;
        let mut coordinate = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            i64::from((state >> 16) % 17) - 8
        };
        for _ in 0..64 {
            let inputs = [0, 1].map(|_| {
                (0..20)
                    .map(|_| {
                        RectI64::from_corners(
                            coordinate(),
                            coordinate(),
                            coordinate(),
                            coordinate(),
                        )
                    })
                    .filter(|r| r.width() > 0 && r.height() > 0)
                    .collect::<Vec<_>>()
            });
            let tile = Tile {
                y0: -4,
                y1: 5,
                rects: inputs.each_ref().map(|boxes| {
                    boxes
                        .iter()
                        .filter(|r| r.min_y < 5 && r.max_y > -4)
                        .collect()
                }),
                ..Tile::default()
            };
            let mut pieces = Vec::new();
            sweep(&tile, &mut pieces, &budget).unwrap();
            let covers =
                |r: &RectI64, x, y| r.min_x <= x && x < r.max_x && r.min_y <= y && y < r.max_y;
            for x in -8..8 {
                for y in -4..5 {
                    let [a, b] = inputs
                        .each_ref()
                        .map(|rects| rects.iter().any(|r| covers(r, x, y)));
                    assert_eq!(
                        pieces.iter().filter(|r| covers(r, x, y)).count(),
                        usize::from(a ^ b)
                    );
                }
            }
        }
    }
}
