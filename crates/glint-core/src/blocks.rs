use crate::RgbaImage;

/// Changes are counted in square blocks of this many analysis-image pixels on a side.
pub(crate) const BLOCK_SIZE: usize = 16;
/// A pixel counts as changed when one of its channels moved by more than this many levels
/// out of 255. Video compression makes still content shimmer by a few levels.
const PIXEL_NOISE: u8 = 12;
/// A block counts as changed when at least this many of its pixels did.
const CHANGED_PIXELS: u32 = 8;
/// For new content, a block's average color also has to move by more than this on some
/// channel.
pub(crate) const MEAN_SHIFT: u32 = 6;

/// Which blocks differ between two analysis images of the same size, row by row, with
/// [`block_columns`] blocks to a row.
pub(crate) fn changed_blocks(before: &RgbaImage, after: &RgbaImage) -> Vec<bool> {
    debug_assert_eq!((before.width, before.height), (after.width, after.height));
    let row_len = after.width as usize * 4;
    if row_len == 0 || before.pixels.len() != after.pixels.len() {
        return Vec::new();
    }

    let band_len = row_len * BLOCK_SIZE;
    let mut counts = vec![0u32; block_columns(after.width)];
    let mut changed = Vec::new();
    for (band_before, band_after) in before
        .pixels
        .chunks(band_len)
        .zip(after.pixels.chunks(band_len))
    {
        counts.fill(0);
        for (row_before, row_after) in band_before.chunks(row_len).zip(band_after.chunks(row_len)) {
            let blocks = row_before
                .chunks(BLOCK_SIZE * 4)
                .zip(row_after.chunks(BLOCK_SIZE * 4));
            for (count, (block_before, block_after)) in counts.iter_mut().zip(blocks) {
                *count += changed_pixels(block_before, block_after);
            }
        }
        changed.extend(counts.iter().map(|&count| count >= CHANGED_PIXELS));
    }
    changed
}

/// Which blocks show different content: enough of their pixels changed, and their average
/// color moved too. A screen share that is still sharpening changes pixels along every
/// edge, but leaves the averages where they were; new text moves them by tens of levels.
pub(crate) fn content_changes(before: &RgbaImage, after: &RgbaImage) -> Vec<bool> {
    let changed = changed_blocks(before, after);
    let (means_before, means_after) = (block_means(before), block_means(after));
    changed
        .iter()
        .zip(means_before.iter().zip(&means_after))
        .map(|(&changed, (a, b))| {
            changed && a.iter().zip(b).any(|(a, b)| a.abs_diff(*b) > MEAN_SHIFT)
        })
        .collect()
}

/// The average red, green and blue of every block, row by row.
fn block_means(image: &RgbaImage) -> Vec<[u32; 3]> {
    let width = image.width as usize;
    let columns = block_columns(image.width);
    let mut sums = vec![[0u32; 4]; block_count(image.width, image.height)];
    if width == 0 {
        return Vec::new();
    }
    for (y, row) in image.pixels.chunks(width * 4).enumerate() {
        for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
            let sum = &mut sums[y / BLOCK_SIZE * columns + x / BLOCK_SIZE];
            sum[0] += u32::from(pixel[0]);
            sum[1] += u32::from(pixel[1]);
            sum[2] += u32::from(pixel[2]);
            sum[3] += 1;
        }
    }
    sums.iter()
        .map(|&[r, g, b, count]| [r, g, b].map(|total| (total + count / 2) / count.max(1)))
        .collect()
}

pub(crate) fn block_columns(width: u32) -> usize {
    (width as usize).div_ceil(BLOCK_SIZE)
}

/// How many blocks a `width` x `height` analysis image has.
pub(crate) fn block_count(width: u32, height: u32) -> usize {
    block_columns(width) * (height as usize).div_ceil(BLOCK_SIZE)
}

fn changed_pixels(before: &[u8], after: &[u8]) -> u32 {
    let before = before.as_chunks::<4>().0;
    let after = after.as_chunks::<4>().0;
    before
        .iter()
        .zip(after)
        .filter(|(a, b)| channel_change(a, b) > PIXEL_NOISE)
        .count() as u32
}

/// The biggest difference between the color channels of two pixels. Mixing the channels
/// into one brightness value first would make some colors look alike: in (R + 2G + B) / 4
/// pure red and pure blue are both 64.
pub(crate) fn channel_change(a: &[u8; 4], b: &[u8; 4]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CropArea;
    use crate::synth::{Canvas, Rng};

    fn image(width: u32, height: u32, color: [u8; 4]) -> RgbaImage {
        RgbaImage {
            width,
            height,
            pixels: color.repeat(width as usize * height as usize),
        }
    }

    fn set(image: &mut RgbaImage, x: usize, y: usize, color: [u8; 4]) {
        let at = (y * image.width as usize + x) * 4;
        image.pixels[at..at + 4].copy_from_slice(&color);
    }

    fn shrunk(canvas: &Canvas) -> RgbaImage {
        let mut image = RgbaImage::default();
        canvas.frame().shrink_into(CropArea::WHOLE, 2, &mut image);
        image
    }

    fn count(blocks: Vec<bool>) -> usize {
        blocks.into_iter().filter(|&changed| changed).count()
    }

    fn biggest_change(before: &RgbaImage, after: &RgbaImage) -> u8 {
        let before = before.pixels.as_chunks::<4>().0;
        let after = after.pixels.as_chunks::<4>().0;
        before
            .iter()
            .zip(after)
            .map(|(a, b)| channel_change(a, b))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn same_images_have_no_changed_blocks() {
        let gray = image(40, 40, [90, 90, 90, 255]);
        assert_eq!(count(changed_blocks(&gray, &gray.clone())), 0);
    }

    #[test]
    fn a_block_needs_enough_changed_pixels() {
        let before = image(32, 16, [100, 100, 100, 255]);
        let mut after = before.clone();
        for x in 0..7 {
            set(&mut after, x, 0, [100, 113, 100, 255]);
        }
        assert_eq!(count(changed_blocks(&before, &after)), 0);
        set(&mut after, 7, 0, [100, 113, 100, 255]);
        assert_eq!(changed_blocks(&before, &after), [true, false]);
    }

    #[test]
    fn noise_up_to_the_threshold_is_ignored() {
        let before = image(16, 16, [100, 100, 100, 255]);
        let after = image(16, 16, [112, 88, 112, 255]);
        assert_eq!(changed_blocks(&before, &after), [false]);
    }

    #[test]
    fn partial_blocks_at_the_edges_count() {
        // 20x20 makes a 2x2 grid whose right column and bottom row are 4 pixels thin.
        let before = image(20, 20, [0, 0, 0, 255]);
        let mut after = before.clone();
        for y in 16..20 {
            for x in 16..20 {
                set(&mut after, x, y, [255, 255, 255, 255]);
            }
        }
        assert_eq!(changed_blocks(&before, &after), [false, false, false, true]);
    }

    #[test]
    fn colored_text_on_colored_backgrounds_shows_up() {
        // Pure red and pure blue weigh the same in a common brightness formula, and blue
        // weighs little in all of them, so these would be easy to miss in grayscale.
        for (background, ink) in [([0, 0, 255], [255, 0, 0]), ([0, 0, 0], [0, 0, 255])] {
            let plain = Canvas::new(320, 180, background);
            let mut text = plain.clone();
            text.text_line(20, 40, 200, 14, ink, &mut Rng::new(5));

            let (before, after) = (shrunk(&plain), shrunk(&text));
            assert!(biggest_change(&before, &after) >= 200);
            assert!(count(changed_blocks(&before, &after)) > 0);
        }
    }

    #[test]
    fn empty_images_have_no_blocks() {
        let empty = RgbaImage::default();
        assert!(changed_blocks(&empty, &empty).is_empty());
        assert!(content_changes(&empty, &empty).is_empty());
    }

    #[test]
    fn a_sharper_edge_is_not_new_content() {
        // Black on the left, white on the right of one block; blurred, the edge spreads
        // over a few columns but the block's average stays where it was.
        let mut sharp = image(16, 16, [255, 255, 255, 255]);
        let mut blurred = sharp.clone();
        for y in 0..16 {
            for x in 0..8 {
                set(&mut sharp, x, y, [0, 0, 0, 255]);
                set(&mut blurred, x, y, [0, 0, 0, 255]);
            }
            for (x, value) in [(6, 64), (7, 128), (8, 128), (9, 192)] {
                set(&mut blurred, x, y, [value, value, value, 255]);
            }
        }
        assert_eq!(changed_blocks(&blurred, &sharp), [true]);
        assert_eq!(content_changes(&blurred, &sharp), [false]);
    }

    #[test]
    fn new_text_is_new_content() {
        let plain = image(32, 16, [250, 250, 250, 255]);
        let mut text = plain.clone();
        for y in 4..10 {
            for x in 2..14 {
                set(&mut text, x, y, [30, 30, 60, 255]);
            }
        }
        assert_eq!(content_changes(&plain, &text), [true, false]);
    }
}
