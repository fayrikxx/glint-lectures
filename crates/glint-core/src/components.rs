/// Spots up to this many blocks wide and tall are dropped.
const SMALL: usize = 2;

/// Changed blocks split into the ones that count and the small spots that were dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Blocks {
    pub(crate) kept: Vec<bool>,
    pub(crate) dropped: Vec<bool>,
}

impl Blocks {
    pub(crate) fn kept_count(&self) -> usize {
        self.kept.iter().filter(|&&kept| kept).count()
    }
}

/// Drops small spots from a map of changed blocks, `columns` blocks to a row: groups of
/// touching blocks, corners included, that fit in 2x2 blocks. A presenter's cursor or a
/// laser dot is that small; a word or a line of text isn't.
pub(crate) fn drop_small(changed: &[bool], columns: usize) -> Blocks {
    let mut blocks = Blocks {
        kept: changed.to_vec(),
        dropped: vec![false; changed.len()],
    };
    if columns == 0 {
        return blocks;
    }
    let rows = changed.len().div_ceil(columns);
    let mut seen = vec![false; changed.len()];
    let mut group = Vec::new();
    let mut stack = Vec::new();

    for start in 0..changed.len() {
        if !changed[start] || seen[start] {
            continue;
        }
        seen[start] = true;
        stack.push(start);
        group.clear();
        let (mut left, mut right) = (start % columns, start % columns);
        let (mut top, mut bottom) = (start / columns, start / columns);

        while let Some(index) = stack.pop() {
            group.push(index);
            let (x, y) = (index % columns, index / columns);
            left = left.min(x);
            right = right.max(x);
            top = top.min(y);
            bottom = bottom.max(y);
            for ny in y.saturating_sub(1)..=(y + 1).min(rows - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(columns - 1) {
                    let neighbor = ny * columns + nx;
                    if neighbor < changed.len() && changed[neighbor] && !seen[neighbor] {
                        seen[neighbor] = true;
                        stack.push(neighbor);
                    }
                }
            }
        }

        if right - left < SMALL && bottom - top < SMALL {
            for &index in &group {
                blocks.kept[index] = false;
                blocks.dropped[index] = true;
            }
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A map from rows of `#` (changed) and `.` (unchanged).
    fn map(rows: &[&str]) -> (Vec<bool>, usize) {
        let columns = rows[0].len();
        let changed = rows
            .iter()
            .flat_map(|row| row.chars().map(|cell| cell == '#'))
            .collect();
        (changed, columns)
    }

    fn kept(rows: &[&str]) -> usize {
        let (changed, columns) = map(rows);
        drop_small(&changed, columns).kept_count()
    }

    #[test]
    fn a_single_block_is_dropped() {
        assert_eq!(kept(&["....", ".#..", "...."]), 0);
    }

    #[test]
    fn two_by_two_is_still_small() {
        assert_eq!(kept(&["....", ".##.", ".##.", "...."]), 0);
    }

    #[test]
    fn three_in_a_row_is_kept() {
        assert_eq!(kept(&["....", "###.", "...."]), 3);
    }

    #[test]
    fn corners_join_blocks() {
        // A diagonal pair fits in 2x2 and goes; a diagonal of three spans 3x3 and stays.
        assert_eq!(kept(&["#...", ".#..", "...."]), 0);
        assert_eq!(kept(&["#...", ".#..", "..#."]), 3);
    }

    #[test]
    fn far_apart_spots_are_dropped_one_by_one() {
        let (changed, columns) = map(&["#.....#", ".......", "##....."]);
        let blocks = drop_small(&changed, columns);
        assert_eq!(blocks.kept_count(), 0);
        assert_eq!(blocks.dropped.iter().filter(|&&dropped| dropped).count(), 4);
    }

    #[test]
    fn a_small_spot_next_to_a_line_belongs_to_the_line() {
        assert_eq!(kept(&["####", "#..."]), 5);
    }

    #[test]
    fn an_empty_map_stays_empty() {
        assert_eq!(drop_small(&[], 0), Blocks::default());
        assert_eq!(drop_small(&[], 4), Blocks::default());
    }
}
