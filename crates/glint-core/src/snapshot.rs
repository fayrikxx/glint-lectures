use std::mem;

use crate::{BgraFrame, CropArea, RgbaImage};

/// The stored picture's long side stays at or under this, so a 4K area gets halved.
const MAX_SIDE: usize = 2560;

/// The current slide at full size, for what comes after detection: the strip, saving, OCR.
///
/// While the picture is changing, the area of every frame gets copied, since any of them
/// can turn out to be the one a decision is about. A decision then takes the latest copy.
#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    image: RgbaImage,
    /// The area of the latest frame, kept while a decision may still take it.
    last: RgbaImage,
    /// `last` holds a frame that no decision took yet.
    fresh: bool,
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

    /// A decision was made about the latest frame, so its copy becomes the picture.
    pub(crate) fn accept(&mut self) {
        // Without a frame since the last decision, the picture already is the latest one.
        if mem::take(&mut self.fresh) {
            mem::swap(&mut self.image, &mut self.last);
        }
    }
}

/// Copies `area` of `frame` into `out`, shrunk by averaging when it's longer than
/// [`MAX_SIDE`].
fn store(frame: &BgraFrame, area: CropArea, out: &mut RgbaImage) {
    let (columns, rows) = area.pixels(frame.width(), frame.height());
    let factor = columns.len().max(rows.len()).div_ceil(MAX_SIDE).max(1);
    frame.shrink_into(area, factor as u32, out);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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

    fn starting_with(canvas: &Canvas) -> Analysis {
        let mut analysis = Analysis::new();
        push(&mut analysis, canvas, 0.0);
        analysis.tick(at(2.0));
        assert_eq!(analysis.snapshot(), &stored(canvas));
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
}
