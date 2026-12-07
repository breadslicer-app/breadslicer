//! A layer's pixels as runs: every row is a sorted list of `[from, to)`
//! column ranges, all rows packed into one list.

/// A binary image stored as runs. Row `y` holds
/// `runs[row_ends[y]..row_ends[y + 1]]`, sorted, not touching each other.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sheet {
    pub width: i32,
    row_ends: Vec<u32>,
    runs: Vec<[i32; 2]>,
}

impl Sheet {
    /// An image `width` × `height` with nothing set.
    pub fn blank(width: i32, height: i32) -> Self {
        Self {
            width,
            row_ends: vec![0; height.max(0) as usize + 1],
            runs: Vec::new(),
        }
    }

    /// An image from each row's ranges, in any order and overlapping.
    pub fn from_rows(width: i32, rows: impl IntoIterator<Item = Vec<[i32; 2]>>) -> Self {
        let mut sheet = Self {
            width,
            row_ends: vec![0],
            runs: Vec::new(),
        };
        for row in rows {
            sheet.push_row(row);
        }
        sheet
    }

    fn push_row(&mut self, mut row: Vec<[i32; 2]>) {
        row.retain(|r| r[0] < r[1]);
        row.sort_unstable();
        let start = self.runs.len();
        for r in row {
            if self.runs.len() > start
                && let Some(last) = self.runs.last_mut()
                && r[0] <= last[1]
            {
                last[1] = last[1].max(r[1]);
            } else {
                self.runs.push(r);
            }
        }
        self.row_ends.push(self.runs.len() as u32);
    }

    pub fn height(&self) -> i32 {
        self.row_ends.len() as i32 - 1
    }

    pub fn row(&self, y: i32) -> &[[i32; 2]] {
        if y < 0 || y >= self.height() {
            return &[];
        }
        &self.runs[self.row_ends[y as usize] as usize..self.row_ends[y as usize + 1] as usize]
    }

    /// The index of row `y`'s first run among all runs.
    pub fn row_start(&self, y: i32) -> usize {
        self.row_ends[y.clamp(0, self.height()) as usize] as usize
    }

    /// The row each run lies in, run by run.
    pub fn run_rows(&self) -> impl Iterator<Item = (i32, [i32; 2])> + '_ {
        (0..self.height()).flat_map(move |y| self.row(y).iter().map(move |&r| (y, r)))
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    pub fn run_count(&self) -> usize {
        self.runs.len()
    }

    /// How many pixels are set.
    pub fn area(&self) -> i64 {
        self.runs.iter().map(|r| i64::from(r[1] - r[0])).sum()
    }

    /// Every pixel within `reach` pixels of a set pixel, along rows and
    /// columns at once (a square reach).
    pub fn spread(&self, reach: f64) -> Sheet {
        let r = reach.max(0.0).floor() as i32;
        Sheet::from_rows(
            self.width,
            (0..self.height()).map(|y| {
                (-r..=r)
                    .flat_map(|dy| self.row(y + dy).iter())
                    .map(|run| [(run[0] - r).max(0), (run[1] + r).min(self.width)])
                    .collect()
            }),
        )
    }

    /// This image with every pixel of `other` cleared.
    pub fn without(&self, other: &Sheet) -> Sheet {
        Sheet::from_rows(
            self.width,
            (0..self.height()).map(|y| {
                let cut = other.row(y);
                let mut out = Vec::new();
                let mut k = 0;
                for &[mut from, to] in self.row(y) {
                    while k < cut.len() && cut[k][1] <= from {
                        k += 1;
                    }
                    let mut j = k;
                    while j < cut.len() && cut[j][0] < to {
                        if cut[j][0] > from {
                            out.push([from, cut[j][0]]);
                        }
                        from = from.max(cut[j][1]);
                        j += 1;
                    }
                    if from < to {
                        out.push([from, to]);
                    }
                }
                out
            }),
        )
    }

    /// The image's pieces: set pixels joined through a side (and, with
    /// `diagonal`, through a corner too).
    pub fn pieces(&self, diagonal: bool) -> Pieces {
        let slack = i32::from(diagonal);
        let n = self.runs.len();
        let mut up: Vec<u32> = (0..n as u32).collect();
        for y in 1..self.height() {
            let (lo, hi) = (
                self.row_ends[y as usize - 1] as usize,
                self.row_ends[y as usize] as usize,
            );
            let end = self.row_ends[y as usize + 1] as usize;
            let mut b = lo;
            for a in hi..end {
                let ra = self.runs[a];
                while b < hi && self.runs[b][1] + slack <= ra[0] {
                    b += 1;
                }
                let mut c = b;
                while c < hi && self.runs[c][0] < ra[1] + slack {
                    join(&mut up, a as u32, c as u32);
                    c += 1;
                }
            }
        }
        // Number the pieces in the order of their first run.
        let mut number = vec![u32::MAX; n];
        let mut of_run = vec![0u32; n];
        let mut info: Vec<Piece> = Vec::new();
        for (i, (y, r)) in self.run_rows().enumerate() {
            let root = find(&mut up, i as u32) as usize;
            if number[root] == u32::MAX {
                number[root] = info.len() as u32;
                info.push(Piece::default());
            }
            let id = number[root];
            of_run[i] = id;
            let p = &mut info[id as usize];
            let len = f64::from(r[1] - r[0]);
            p.pixels += i64::from(r[1] - r[0]);
            p.x_total += len * (f64::from(r[0] + r[1]) * 0.5);
            p.y_total += len * (f64::from(y) + 0.5);
        }
        Pieces { of_run, info }
    }

    /// The runs of `pieces` whose piece is `id`, with their rows.
    pub fn runs_of<'a>(
        &'a self,
        pieces: &'a Pieces,
        id: u32,
    ) -> impl Iterator<Item = (i32, [i32; 2])> + 'a {
        self.run_rows()
            .zip(&pieces.of_run)
            .filter(move |(_, p)| **p == id)
            .map(|(r, _)| r)
    }
}

/// Which piece each run of a [`Sheet`] belongs to, and each piece's size.
#[derive(Debug, Clone, Default)]
pub struct Pieces {
    /// Piece of each run, in the sheet's run order.
    pub of_run: Vec<u32>,
    pub info: Vec<Piece>,
}

/// A piece's pixel count and the sums of its pixel centres (in pixels, from
/// the image's corner), for its middle.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Piece {
    pub pixels: i64,
    pub x_total: f64,
    pub y_total: f64,
}

impl Piece {
    pub fn middle(&self) -> (f64, f64) {
        let n = self.pixels.max(1) as f64;
        (self.x_total / n, self.y_total / n)
    }
}

/// Pairs `(a, b)` of a piece of `lower` and a piece of `upper` that share a
/// pixel, sorted and without repeats. With `slack` pixels, pieces up to that
/// far apart (in rows and columns) count too.
pub fn touching(
    lower: &Sheet,
    lower_pieces: &Pieces,
    upper: &Sheet,
    upper_pieces: &Pieces,
    slack: i32,
) -> Vec<(u32, u32)> {
    let mut pairs = Vec::new();
    let mut index = 0usize;
    for y in 0..upper.height() {
        for &u in upper.row(y) {
            let up = upper_pieces.of_run[index];
            index += 1;
            for ly in (y - slack).max(0)..=(y + slack).min(lower.height() - 1) {
                let row = lower.row(ly);
                let base = lower.row_start(ly);
                let first = row.partition_point(|l| l[1] + slack <= u[0]);
                for (k, l) in row.iter().enumerate().skip(first) {
                    if l[0] >= u[1] + slack {
                        break;
                    }
                    pairs.push((lower_pieces.of_run[base + k], up));
                }
            }
        }
    }
    pairs.sort_unstable();
    pairs.dedup();
    pairs
}

fn find(up: &mut [u32], mut i: u32) -> u32 {
    while up[i as usize] != i {
        let next = up[up[i as usize] as usize];
        up[i as usize] = next;
        i = next;
    }
    i
}

fn join(up: &mut [u32], a: u32, b: u32) {
    let (a, b) = (find(up, a), find(up, b));
    if a != b {
        up[a.max(b) as usize] = a.min(b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet(width: i32, rows: &[&[[i32; 2]]]) -> Sheet {
        Sheet::from_rows(width, rows.iter().map(|r| r.to_vec()))
    }

    #[test]
    fn rows_merge_what_overlaps_or_touches() {
        let s = sheet(20, &[&[[5, 8], [0, 3], [3, 4]], &[], &[[1, 2]]]);
        assert_eq!(s.row(0), &[[0, 4], [5, 8]]);
        assert!(s.row(1).is_empty());
        assert_eq!(s.row(2), &[[1, 2]]);
        assert_eq!(s.area(), 8);
    }

    #[test]
    fn a_spread_reaches_as_far_along_rows_columns_and_diagonals() {
        let s = sheet(21, &[&[], &[], &[], &[[10, 11]], &[], &[], &[]]);
        let grown = s.spread(2.0);
        assert_eq!(grown.row(3), &[[8, 13]]);
        assert_eq!(grown.row(1), &[[8, 13]]);
        assert!(grown.row(0).is_empty());
    }

    #[test]
    fn clearing_leaves_what_the_other_does_not_cover() {
        let a = sheet(20, &[&[[0, 10], [12, 18]]]);
        let b = sheet(20, &[&[[2, 4], [6, 13], [17, 30]]]);
        assert_eq!(a.without(&b).row(0), &[[0, 2], [4, 6], [13, 17]]);
    }

    #[test]
    fn pieces_join_by_sides_and_by_corners_when_asked() {
        let s = sheet(10, &[&[[0, 2]], &[[2, 4]], &[[6, 7]]]);
        let sides = s.pieces(false);
        assert_eq!(sides.info.len(), 3);
        let corners = s.pieces(true);
        assert_eq!(corners.info.len(), 2);
        assert_eq!(corners.info[0].pixels, 4);
        let (x, y) = sides.info[2].middle();
        assert_eq!((x, y), (6.5, 2.5));
    }

    #[test]
    fn touching_pieces_are_found_with_their_slack() {
        let lower = sheet(10, &[&[[0, 2]], &[]]);
        let upper = sheet(10, &[&[[3, 4]], &[[0, 1]]]);
        let (lp, up) = (lower.pieces(false), upper.pieces(false));
        assert_eq!(touching(&lower, &lp, &upper, &up, 0), vec![]);
        // Column 3 is two away from column 1; the pixel diagonally above is one.
        assert_eq!(touching(&lower, &lp, &upper, &up, 1), vec![(0, 1)]);
        assert_eq!(touching(&lower, &lp, &upper, &up, 2), vec![(0, 0), (0, 1)]);
    }
}
