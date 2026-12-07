use std::mem;
use std::time::Duration;

use crate::blocks::MEAN_SHIFT;
use crate::slides::differing_blocks;
use crate::{BgraFrame, CropArea, RgbaImage};

/// The stored picture's long side stays at or under this, so a 4K area gets halved.
const MAX_SIDE: usize = 2560;
/// For this long after a decision, a sharper frame of the same slide replaces its picture.
/// Every frame that does moves the end to this long after itself.
const REFRESH: Duration = Duration::from_secs(4);
/// However many sharper frames come, none is taken later than this after the decision.
const REFRESH_LIMIT: Duration = Duration::from_secs(15);
/// While sharper frames can come, a frame gets measured at most this often. Measuring a
/// 1080p area takes a few milliseconds.
const MEASURE_GAP: Duration = Duration::from_millis(500);
/// Sharpness is compared in squares of this many pixels of the stored picture.
const BLOCK: usize = 32;
/// Steps between neighboring pixels count only above this many levels out of 255, so the
/// shimmer of video compression adds next to nothing.
const EDGE_NOISE: u8 = 12;
/// On top of 5% more edge energy, a sharper frame needs this much more for every block
/// compared. Noise a good deal heavier than a stream usually has stays under it on a
/// blank slide.
const MIN_GAIN: u64 = 2048;

/// The current slide at full size, for what comes after detection: the strip, saving, OCR.
///
/// While the picture is changing, the area of every frame gets copied, since any of them
/// can turn out to be the one a decision is about. A decision then takes the latest copy.
/// For a few seconds after that, frames of the same slide get copied too and replace the
/// picture when they are sharper: a screen share comes in blurry and sharpens as the
/// stream catches up.
#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    image: RgbaImage,
    /// The analysis picture of the frame `image` came from, to tell whether a later frame
    /// shows the same slide.
    picture: RgbaImage,
    /// How sharp `image` is, block by block.
    blocks: Vec<Block>,
    /// The area of the latest frame, kept while a decision may still take it.
    last: RgbaImage,
    /// `last` holds a frame that no decision took yet.
    fresh: bool,
    last_blocks: Vec<Block>,
    /// `None` before the first decision and after a resize or a new crop.
    refresh: Option<Refresh>,
}

/// When the picture got decided on, and until when sharper frames can replace it.
#[derive(Debug, Clone, Copy)]
struct Refresh {
    decided: Duration,
    until: Duration,
    /// When a frame got measured last, the decision's own included.
    measured: Duration,
}

/// The colors and the edges of one square of a stored picture.
#[derive(Debug, Clone, Copy, Default)]
struct Block {
    /// Red, green and blue, each added up over the block's pixels.
    sums: [u32; 3],
    pixels: u32,
    energy: u32,
}

impl Snapshot {
    pub(crate) fn image(&self) -> &RgbaImage {
        &self.image
    }

    /// Copies the area of the frame the analysis just looked at.
    pub(crate) fn keep(&mut self, frame: &BgraFrame, area: CropArea) {
        store(frame, area, &mut self.last);
        self.fresh = true;
    }

    /// A decision at `at` was about the latest frame, whose analysis picture is `picture`,
    /// so its copy becomes the picture.
    pub(crate) fn accept(&mut self, picture: &RgbaImage, at: Duration) {
        // Without a frame since the last decision, the picture already is the latest one.
        if mem::take(&mut self.fresh) {
            mem::swap(&mut self.image, &mut self.last);
            self.picture.clone_from(picture);
            measure(&self.image, &mut self.blocks);
        }
        self.refresh = Some(Refresh {
            decided: at,
            until: at + REFRESH,
            measured: at,
        });
    }

    /// Whether the frame that came at `now`, with `picture` as its analysis picture, is
    /// worth measuring: sharper frames are still taken, none got measured for
    /// [`MEASURE_GAP`], and it shows the same slide without being the very same picture.
    pub(crate) fn worth_measuring(&self, picture: &RgbaImage, now: Duration) -> bool {
        self.refresh
            .is_some_and(|refresh| now <= refresh.until && now >= refresh.measured + MEASURE_GAP)
            && self.another_frame_of_slide(picture)
    }

    /// Measures the latest frame, which has to be kept already, and puts it in place of
    /// the picture if it is sharper. `picture` is its analysis picture. Returns whether it
    /// did.
    pub(crate) fn take_if_sharper(&mut self, picture: &RgbaImage, now: Duration) -> bool {
        let Some(refresh) = &mut self.refresh else {
            return false;
        };
        refresh.measured = now;
        measure(&self.last, &mut self.last_blocks);
        if !sharper(&self.blocks, &self.last_blocks) {
            return false;
        }
        self.image.clone_from(&self.last);
        self.picture.clone_from(picture);
        mem::swap(&mut self.blocks, &mut self.last_blocks);
        refresh.until = (now + REFRESH).min(refresh.decided + REFRESH_LIMIT);
        true
    }

    /// Stops comparing frames with the picture: after a resize or a new crop they can't be.
    pub(crate) fn end_refresh(&mut self) {
        self.refresh = None;
    }

    /// Whether `picture`, the analysis picture of a later frame, shows the same slide
    /// without being the very same picture.
    fn another_frame_of_slide(&self, picture: &RgbaImage) -> bool {
        // Capture sends a frame whenever anything in the window changes, like a video next
        // to the shared screen, so the area itself often stays exactly the same.
        *picture != self.picture && differing_blocks(&self.picture, picture) == 0
    }
}

/// Looks for frames that would have replaced the picture had they come before the wait
/// for sharper frames ended. Only `replay` runs it, to show whether the wait is long
/// enough: the app never measures these frames.
#[derive(Debug, Default)]
pub(crate) struct LateSharper {
    image: RgbaImage,
    blocks: Vec<Block>,
    measured: Duration,
    /// The decision a late frame was found for already, so that each counts once.
    found: Option<Duration>,
}

impl LateSharper {
    /// Returns how long after the decision `frame` came, if the wait for sharper frames
    /// ended before it and it's the first frame since then that would have replaced the
    /// picture. `picture` is its analysis picture.
    pub(crate) fn find(
        &mut self,
        snapshot: &Snapshot,
        frame: &BgraFrame,
        area: CropArea,
        picture: &RgbaImage,
        now: Duration,
    ) -> Option<Duration> {
        let refresh = snapshot.refresh?;
        if now <= refresh.until
            || self.found == Some(refresh.decided)
            || now < self.measured + MEASURE_GAP
            || !snapshot.another_frame_of_slide(picture)
        {
            return None;
        }
        self.measured = now;
        store(frame, area, &mut self.image);
        measure(&self.image, &mut self.blocks);
        if !sharper(&snapshot.blocks, &self.blocks) {
            return None;
        }
        self.found = Some(refresh.decided);
        Some(now - refresh.decided)
    }
}

/// Copies `area` of `frame` into `out`, shrunk by averaging when it's longer than
/// [`MAX_SIDE`].
fn store(frame: &BgraFrame, area: CropArea, out: &mut RgbaImage) {
    let (columns, rows) = area.pixels(frame.width(), frame.height());
    let factor = columns.len().max(rows.len()).div_ceil(MAX_SIDE).max(1);
    frame.shrink_into(area, factor as u32, out);
}

/// Measures every [`BLOCK`]-pixel square of `image`, row by row. Only neighbors inside the
/// same block count towards its edges, so an edge right on the border of a block that
/// stays out of a comparison stays out with it.
fn measure(image: &RgbaImage, out: &mut Vec<Block>) {
    out.clear();
    let row_len = image.width as usize * 4;
    if row_len == 0 {
        return;
    }
    let part_len = BLOCK * 4;
    for band in image.pixels.chunks(row_len * BLOCK) {
        let start = out.len();
        out.resize(start + row_len.div_ceil(part_len), Block::default());
        let blocks = &mut out[start..];
        let mut rows = band.chunks_exact(row_len).peekable();
        while let Some(row) = rows.next() {
            let below = rows.peek().copied();
            for (index, (block, part)) in blocks.iter_mut().zip(row.chunks(part_len)).enumerate() {
                block.energy += edge_energy(&part[4..], &part[..part.len() - 4]);
                if let Some(below) = below {
                    let start = index * part_len;
                    block.energy += edge_energy(part, &below[start..start + part.len()]);
                }
                for pixel in part.as_chunks::<4>().0 {
                    for (sum, &value) in block.sums.iter_mut().zip(pixel) {
                        *sum += u32::from(value);
                    }
                }
                block.pixels += (part.len() / 4) as u32;
            }
        }
    }
}

/// How much edge there is between two equally long runs of RGBA bytes: their channels'
/// differences above [`EDGE_NOISE`], squared and added up.
///
/// Squared, because a blur keeps the plain sum of the steps across an edge: 220 levels
/// spread over three pixels still add up to 220, while their squares add up to a third
/// of what the sharp edge gives. Channel by channel for the same reason as
/// [`channel_change`](crate::blocks::channel_change).
fn edge_energy(pixels: &[u8], neighbors: &[u8]) -> u32 {
    pixels
        .iter()
        .zip(neighbors)
        .map(|(&a, &b)| {
            let step = u32::from(a.abs_diff(b).saturating_sub(EDGE_NOISE));
            step * step
        })
        .sum()
}

/// Whether `after` clearly has more edge than `before`, in the blocks whose colors stayed
/// where they were. A cursor or a popup moves the colors of its blocks, so its edges stay
/// out of it.
fn sharper(before: &[Block], after: &[Block]) -> bool {
    if before.is_empty() || before.len() != after.len() {
        return false;
    }
    let (mut compared, mut then, mut now) = (0, 0u64, 0u64);
    for (a, b) in before.iter().zip(after) {
        let shift = MEAN_SHIFT * a.pixels;
        if a.sums
            .iter()
            .zip(&b.sums)
            .all(|(x, y)| x.abs_diff(*y) <= shift)
        {
            compared += 1;
            then += u64::from(a.energy);
            now += u64::from(b.energy);
        }
    }
    // With most of the picture moved, more edge says nothing about sharpness.
    compared * 2 >= before.len() && now >= then + then / 20 + MIN_GAIN * compared as u64
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use crate::SlideKind::{self, Edit, New, Sharper};
    use crate::synth::{Canvas, Rng, blend, slide, slide_in};
    use crate::{Analysis, CropArea, RgbaImage};

    const WHITE: [u8; 3] = [250, 250, 250];
    const INK: [u8; 3] = [30, 30, 60];
    const DARK: [u8; 3] = [40, 40, 40];

    fn at(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    fn wide(lines: u32, seed: u64) -> Canvas {
        slide(1280, 720, WHITE, INK, lines, seed)
    }

    fn push(analysis: &mut Analysis, canvas: &Canvas, seconds: f64) {
        analysis.push(&canvas.frame(), CropArea::WHOLE, at(seconds));
    }

    /// The canvas the way a snapshot stores it when it needs no shrinking.
    fn stored(canvas: &Canvas) -> RgbaImage {
        let mut image = RgbaImage::default();
        canvas.frame().shrink_into(CropArea::WHOLE, 1, &mut image);
        image
    }

    /// When and what, for every event since the last call.
    fn story(analysis: &mut Analysis) -> Vec<(Duration, SlideKind)> {
        analysis
            .take_events()
            .iter()
            .map(|event| (event.at, event.kind))
            .collect()
    }

    /// An analysis that has seen `canvas` at 0 s and decided on it at 1.5 s.
    fn starting_with(canvas: &Canvas) -> Analysis {
        let mut analysis = Analysis::new();
        push(&mut analysis, canvas, 0.0);
        analysis.tick(at(2.0));
        assert_eq!(analysis.snapshot(), &stored(canvas));
        analysis.take_events();
        analysis
    }

    /// An analysis that decided on a first slide, then on `canvas`, shown at 10 s, at
    /// 11.5 s.
    fn decided_on(canvas: &Canvas) -> Analysis {
        let mut analysis = starting_with(&wide(3, 1));
        push(&mut analysis, canvas, 10.0);
        analysis.tick(at(11.5));
        assert_eq!(story(&mut analysis), [(at(11.5), New)]);
        analysis
    }

    #[test]
    fn nothing_is_stored_before_the_first_slide() {
        let mut analysis = Analysis::new();
        assert_eq!(analysis.snapshot().width, 0);
        push(&mut analysis, &wide(3, 1), 0.0);
        assert_eq!(analysis.snapshot().width, 0);
    }

    #[test]
    fn a_new_slide_is_stored_at_full_size() {
        let (a, b) = (wide(3, 1), wide(5, 2));
        let mut analysis = starting_with(&a);
        push(&mut analysis, &b, 10.0);
        // Not decided yet, so the picture is still the old slide.
        assert_eq!(analysis.snapshot(), &stored(&a));
        analysis.tick(at(20.0));
        assert_eq!(analysis.snapshot(), &stored(&b));
    }

    #[test]
    fn a_fade_or_a_slide_in_is_stored_where_it_ends() {
        let (a, b) = (wide(3, 1), wide(5, 2));
        let mut analysis = starting_with(&a);
        // A frame every 0.25 s, the way capture sends them.
        for step in 1..=4 {
            let seconds = 10.0 + 0.25 * f64::from(step - 1);
            push(
                &mut analysis,
                &blend(&a, &b, f64::from(step) / 4.0),
                seconds,
            );
        }
        analysis.tick(at(20.0));
        assert_eq!(analysis.snapshot(), &stored(&b));

        for step in 1..=3 {
            let seconds = 30.0 + 0.25 * f64::from(step - 1);
            push(
                &mut analysis,
                &slide_in(&b, &a, f64::from(step) / 3.0),
                seconds,
            );
        }
        analysis.tick(at(40.0));
        assert_eq!(analysis.snapshot(), &stored(&a));
    }

    #[test]
    fn a_fade_too_slow_to_see_between_frames_is_stored_where_it_ends() {
        let before = slide(1280, 720, [60, 60, 60], [100, 100, 100], 4, 3);
        let after = slide(1280, 720, [140, 140, 140], [100, 100, 100], 4, 3);
        let mut analysis = starting_with(&before);
        for step in 1..=10 {
            let t = f64::from(step) / 10.0;
            push(&mut analysis, &blend(&before, &after, t), 10.0 + 2.5 * t);
        }
        analysis.tick(at(20.0));
        assert_eq!(analysis.slide_count(), 2);
        assert_eq!(analysis.snapshot(), &stored(&after));
    }

    #[test]
    fn long_areas_are_shrunk_and_crops_cut_out() {
        // Thin frames keep the test quick: only the long side decides.
        let long = slide(3000, 200, WHITE, INK, 2, 1);
        let mut analysis = Analysis::new();
        push(&mut analysis, &long, 0.0);
        analysis.tick(at(2.0));
        let mut halved = RgbaImage::default();
        long.frame().shrink_into(CropArea::WHOLE, 2, &mut halved);
        assert_eq!((halved.width, halved.height), (1500, 100));
        assert_eq!(analysis.snapshot(), &halved);

        let just_fits = slide(2560, 200, WHITE, INK, 2, 1);
        push(&mut analysis, &just_fits, 10.0);
        analysis.tick(at(20.0));
        assert_eq!(analysis.snapshot(), &stored(&just_fits));

        let right_half = CropArea::new(0.5, 0.0, 1.0, 1.0).unwrap();
        let page = wide(4, 2);
        analysis.push(&page.frame(), right_half, at(30.0));
        analysis.tick(at(40.0));
        let mut cut = RgbaImage::default();
        page.frame().shrink_into(right_half, 1, &mut cut);
        assert_eq!((cut.width, cut.height), (640, 720));
        assert_eq!(analysis.snapshot(), &cut);
    }

    #[test]
    fn an_edit_updates_the_picture() {
        let canvas = wide(4, 7);
        let mut edited = canvas.clone();
        edited.text_line(900, 500, 120, 26, INK, &mut Rng::new(3));
        let mut analysis = starting_with(&canvas);
        push(&mut analysis, &edited, 10.0);
        analysis.tick(at(20.0));
        assert_eq!(analysis.slide_count(), 1);
        assert_eq!(analysis.snapshot(), &stored(&edited));
    }

    #[test]
    fn a_tooltip_that_closes_again_leaves_the_picture_clean() {
        let canvas = wide(5, 7);
        let mut tooltip = canvas.clone();
        tooltip.fill(320, 480, 128, 40, DARK);
        let mut analysis = starting_with(&canvas);
        push(&mut analysis, &tooltip, 10.0);
        analysis.tick(at(15.0));
        assert_eq!(analysis.snapshot(), &stored(&tooltip));
        push(&mut analysis, &canvas, 20.0);
        analysis.tick(at(25.0));
        assert_eq!(analysis.snapshot(), &stored(&canvas));
    }

    #[test]
    fn closing_right_after_a_change_stores_the_last_slide() {
        let (a, b) = (wide(3, 1), wide(5, 2));
        let mut analysis = starting_with(&a);
        push(&mut analysis, &b, 10.0);
        analysis.finish(at(11.0));
        assert_eq!(analysis.snapshot(), &stored(&b));
    }

    #[test]
    fn frames_of_a_still_slide_leave_the_picture_alone() {
        let canvas = wide(5, 3);
        let mut analysis = starting_with(&canvas);
        let mut rng = Rng::new(11);
        for step in 0..8 {
            let frame = canvas.noisy_frame(3.0, 0.0, &mut rng);
            analysis.push(&frame, CropArea::WHOLE, at(30.0 + f64::from(step) * 0.25));
        }
        analysis.tick(at(40.0));
        assert_eq!(analysis.snapshot(), &stored(&canvas));
    }

    #[test]
    fn a_slide_that_sharpens_in_steps_ends_up_with_its_sharpest_frame() {
        let b = wide(5, 2);
        let blurry = b.blurred();
        let mut analysis = decided_on(&blurry);
        for step in 1..=4 {
            let sharper = blend(&blurry, &b, f64::from(step) / 4.0);
            push(&mut analysis, &sharper, 10.0 + 2.0 * f64::from(step));
            assert_eq!(analysis.snapshot(), &stored(&sharper), "step {step}");
        }
        analysis.tick(at(30.0));
        assert_eq!(analysis.slide_count(), 2);
        assert_eq!(
            story(&mut analysis),
            [
                (at(12.0), Sharper),
                (at(14.0), Sharper),
                (at(16.0), Sharper),
                (at(18.0), Sharper),
            ]
        );
    }

    #[test]
    fn a_frame_that_sharpens_soon_after_the_decision_takes_its_place() {
        let b = wide(5, 2);
        let mut analysis = decided_on(&b.blurred());
        push(&mut analysis, &b, 14.5);
        assert_eq!(story(&mut analysis), [(at(14.5), Sharper)]);
        assert_eq!(analysis.snapshot(), &stored(&b));
    }

    #[test]
    fn each_sharper_frame_extends_the_wait_up_to_a_limit() {
        let b = wide(5, 2);
        let blurry = b.blurred();
        let steps: Vec<Canvas> = (1..=5)
            .map(|step| blend(&blurry, &b, f64::from(step) / 5.0))
            .collect();
        let mut analysis = decided_on(&blurry);
        // 3 to 12 s after the decision, each one later than the first 4 s only because the
        // one before extended them.
        for (canvas, seconds) in steps.iter().zip([14.5, 17.5, 20.5, 23.5]) {
            push(&mut analysis, canvas, seconds);
        }
        // 3.5 s after the last one taken, but 15.5 s after the decision.
        push(&mut analysis, &steps[4], 27.0);
        assert_eq!(
            story(&mut analysis),
            [
                (at(14.5), Sharper),
                (at(17.5), Sharper),
                (at(20.5), Sharper),
                (at(23.5), Sharper),
            ]
        );
        assert_eq!(analysis.snapshot(), &stored(&steps[3]));
    }

    #[test]
    fn a_sharper_frame_long_after_a_quiet_decision_is_left_out() {
        let b = wide(5, 2);
        let blurry = b.blurred();
        let mut analysis = decided_on(&blurry);
        // A still window sends no frames at all.
        analysis.tick(at(15.0));
        assert_eq!(analysis.snapshot(), &stored(&blurry));
        push(&mut analysis, &b, 16.0);
        analysis.tick(at(30.0));
        assert!(story(&mut analysis).is_empty());
        assert_eq!(analysis.snapshot(), &stored(&blurry));
    }

    #[test]
    fn a_blurry_frame_after_a_sharp_one_leaves_the_sharp_one() {
        // A stream that lost a packet asks for a keyframe, which can come in blurry again.
        let b = wide(5, 2);
        let blurry = b.blurred();
        let mut analysis = decided_on(&blurry);
        push(&mut analysis, &b, 12.0);
        push(&mut analysis, &blurry, 13.0);
        push(&mut analysis, &b, 14.0);
        assert_eq!(story(&mut analysis), [(at(12.0), Sharper)]);
        assert_eq!(analysis.snapshot(), &stored(&b));
    }

    #[test]
    fn frames_get_measured_at_most_twice_a_second() {
        let b = wide(5, 2);
        let blurry = b.blurred();
        let mut analysis = decided_on(&blurry);
        // The very same picture isn't measured at all, so it doesn't count.
        push(&mut analysis, &blurry, 11.75);
        // Too soon after the decision, which measured its own frame at 11.5 s.
        push(&mut analysis, &b, 11.9);
        assert!(story(&mut analysis).is_empty());
        push(&mut analysis, &b, 12.0);
        assert_eq!(story(&mut analysis), [(at(12.0), Sharper)]);
    }

    #[test]
    fn a_cursor_or_a_small_spot_is_not_sharper() {
        // A blank slide has no edges of its own, so the edges of the spot would make any
        // frame with it look a lot sharper.
        let canvas = Canvas::new(1280, 720, WHITE);
        // A cursor inside one block of the stored picture, one across four, one with its
        // left and top edges right on block borders, and a spot as big as the analysis
        // still leaves out.
        let spots = [
            (392, 292, 16, 24),
            (376, 300, 16, 24),
            (384, 288, 16, 24),
            (392, 300, 48, 48),
        ];
        for (x, y, width, height) in spots {
            let mut analysis = starting_with(&canvas);
            let mut spot = canvas.clone();
            spot.fill(x, y, width, height, DARK);
            push(&mut analysis, &spot, 3.0);
            assert!(story(&mut analysis).is_empty(), "spot at {x}, {y}");
            assert_eq!(analysis.snapshot(), &stored(&canvas));
        }
    }

    #[test]
    fn a_frame_that_only_got_brighter_is_not_sharper() {
        // Too little for the analysis to see a change, but the colors of every block moved,
        // so nothing is left to compare.
        let canvas = slide(1280, 720, [200, 200, 200], INK, 5, 3);
        let mut analysis = starting_with(&canvas);
        let brighter = canvas.noisy_frame(0.0, 9.0, &mut Rng::new(1));
        analysis.push(&brighter, CropArea::WHOLE, at(3.0));
        assert!(story(&mut analysis).is_empty());
        assert_eq!(analysis.snapshot(), &stored(&canvas));
    }

    #[test]
    fn codec_noise_is_not_sharper() {
        // Noise that comes up after a clean frame adds small steps everywhere, and on a
        // blank slide those are all the edges there are.
        for canvas in [wide(5, 3), Canvas::new(1280, 720, WHITE)] {
            let mut rng = Rng::new(11);
            let mut analysis = starting_with(&canvas);
            for step in 0..16 {
                // Every 2 s a keyframe shifts the whole picture by a few levels.
                let offset = if step % 8 == 0 { 3.0 } else { 0.0 };
                let frame = canvas.noisy_frame(3.0, offset, &mut rng);
                analysis.push(&frame, CropArea::WHOLE, at(2.0 + 0.25 * f64::from(step)));
            }
            analysis.tick(at(30.0));
            assert!(story(&mut analysis).is_empty());
            assert_eq!(analysis.snapshot(), &stored(&canvas));
        }
    }

    #[test]
    fn a_resize_while_waiting_for_sharper_frames_starts_over() {
        let b = wide(5, 2);
        let mut analysis = decided_on(&b.blurred());
        let smaller = slide(1200, 675, WHITE, INK, 5, 2);
        push(&mut analysis, &smaller, 12.0);
        analysis.tick(at(20.0));
        let events = analysis.take_events();
        let story: Vec<_> = events
            .iter()
            .map(|event| (event.at, event.kind, event.after_geometry_change))
            .collect();
        assert_eq!(story, [(at(13.5), New, true)]);
        assert_eq!(analysis.snapshot(), &stored(&smaller));
    }

    #[test]
    fn an_edit_while_waiting_for_sharper_frames_is_decided_as_usual() {
        let b = wide(5, 2);
        let mut analysis = decided_on(&b.blurred());
        let mut edited = b.clone();
        edited.text_line(900, 500, 120, 26, INK, &mut Rng::new(3));
        push(&mut analysis, &edited, 12.0);
        analysis.tick(at(20.0));
        assert_eq!(story(&mut analysis), [(at(13.5), Edit)]);
        assert_eq!(analysis.snapshot(), &stored(&edited));
    }

    #[test]
    #[ignore = "measures speed; run cargo test -p glint-core --release -- --ignored timing --nocapture"]
    fn timing_while_waiting_for_sharper_frames() {
        for (width, height) in [(1920, 1080), (2560, 1440), (3840, 2160)] {
            let canvas = slide(width, height, WHITE, INK, 6, 1);
            let mut rng = Rng::new(5);
            let frames = [
                canvas.noisy_frame(3.0, 0.0, &mut rng),
                canvas.noisy_frame(3.0, 0.0, &mut rng),
            ];
            let mut analysis = Analysis::new();
            analysis.push(&frames[0], CropArea::WHOLE, at(0.0));
            // A frame every 0.25 s, and every other one gets measured.
            let mut time = |from: f64| {
                let times: Vec<f64> = (0..16u32)
                    .map(|step| {
                        let now = at(from + 0.25 * f64::from(step));
                        let started = Instant::now();
                        analysis.push(&frames[step as usize % 2], CropArea::WHOLE, now);
                        started.elapsed().as_secs_f64() * 1000.0
                    })
                    .collect();
                let average = times.iter().sum::<f64>() / times.len() as f64;
                (average, times.iter().copied().fold(0.0, f64::max))
            };
            // The slide gets decided at 1.5 s, so frames until 5.5 s get compared with it.
            let (waiting, slowest) = time(1.75);
            let (after, _) = time(20.0);
            println!(
                "{width}x{height}: {waiting:.2} ms per frame on average while sharper frames \
                 can come, slowest {slowest:.2} ms; {after:.2} ms after"
            );
        }
    }
}
