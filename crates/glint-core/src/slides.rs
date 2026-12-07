use std::mem;
use std::time::Duration;

use crate::RgbaImage;
use crate::blocks::{block_columns, block_count, content_changes};
use crate::components::drop_small;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlideKind {
    /// A slide that wasn't there before.
    New,
    /// The same slide with something added or changed, like a word or a line of ink.
    Edit,
    /// The same slide in a sharper frame, which replaced its picture. A screen share often
    /// comes in blurry and sharpens over the next few seconds.
    Sharper,
}

/// What a picture that stopped changing turned out to be, or a sharper frame of the
/// current slide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlideEvent {
    /// When the picture counted as still, or when the capture ended. For a sharper frame,
    /// when that frame came.
    pub at: Duration,
    /// When the picture last changed before that, which is when the slide showed up. For a
    /// sharper frame, the same as `at`.
    pub changed_at: Duration,
    /// The slide's number, counting from 1. Edits and sharper frames keep the number of
    /// their slide.
    pub number: u64,
    pub kind: SlideKind,
    /// The window size or crop changed since the slide before, so this may be a copy of it.
    pub after_geometry_change: bool,
    /// How many blocks differed from the slide before. Zero for a sharper frame.
    pub blocks: usize,
}

/// The current slide and the decisions made so far.
#[derive(Debug, Default)]
pub(crate) struct Slides {
    /// The analysis picture of the current slide, with its edits.
    picture: Option<RgbaImage>,
    /// The picture from before the last edit, so an edit that goes away again, like a
    /// tooltip, can be undone without an event.
    before_edit: Option<RgbaImage>,
    count: u64,
    geometry_changed: bool,
    events: Vec<SlideEvent>,
}

impl Slides {
    /// Decides what `candidate`, a picture that stopped changing, is: nothing new, an edit
    /// of the current slide, or a new slide. Returns whether the current slide's picture is
    /// now the candidate, which an edit that went away again also makes it.
    pub(crate) fn decide(
        &mut self,
        candidate: &RgbaImage,
        at: Duration,
        changed_at: Duration,
    ) -> bool {
        let Some(picture) = &self.picture else {
            let blocks = block_count(candidate.width, candidate.height);
            self.new_slide(candidate, at, changed_at, blocks);
            return true;
        };
        let blocks = differing_blocks(picture, candidate);
        if blocks == 0 {
            return false;
        }
        if self
            .before_edit
            .as_ref()
            .is_some_and(|before| differing_blocks(before, candidate) == 0)
        {
            self.picture = self.before_edit.take();
            return true;
        }
        if blocks >= new_slide_floor(candidate) {
            self.new_slide(candidate, at, changed_at, blocks);
        } else {
            self.before_edit = self.picture.replace(candidate.clone());
            self.events.push(SlideEvent {
                at,
                changed_at,
                number: self.count,
                kind: SlideKind::Edit,
                after_geometry_change: false,
                blocks,
            });
        }
        true
    }

    /// Forgets the current slide's picture. After a resize or a new crop the next picture
    /// can't be compared with it.
    pub(crate) fn forget(&mut self) {
        if self.picture.take().is_some() {
            self.geometry_changed = true;
        }
        self.before_edit = None;
    }

    /// Notes that a sharper frame of the current slide came at `at`.
    pub(crate) fn sharper(&mut self, at: Duration) {
        self.events.push(SlideEvent {
            at,
            changed_at: at,
            number: self.count,
            kind: SlideKind::Sharper,
            after_geometry_change: false,
            blocks: 0,
        });
    }

    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    pub(crate) fn take_events(&mut self) -> Vec<SlideEvent> {
        mem::take(&mut self.events)
    }

    fn new_slide(
        &mut self,
        candidate: &RgbaImage,
        at: Duration,
        changed_at: Duration,
        blocks: usize,
    ) {
        self.count += 1;
        self.picture = Some(candidate.clone());
        self.before_edit = None;
        self.events.push(SlideEvent {
            at,
            changed_at,
            number: self.count,
            kind: SlideKind::New,
            after_geometry_change: mem::take(&mut self.geometry_changed),
            blocks,
        });
    }
}

/// How many blocks show different content, small spots aside.
pub(crate) fn differing_blocks(before: &RgbaImage, after: &RgbaImage) -> usize {
    if (before.width, before.height) != (after.width, after.height) {
        return block_count(after.width, after.height);
    }
    drop_small(&content_changes(before, after), block_columns(after.width)).kept_count()
}

/// A new slide needs 1.5% of the blocks to differ, and never fewer than 8: in a small crop
/// 1.5% is only a few blocks, about what a resting cursor next to its old spot covers.
fn new_slide_floor(picture: &RgbaImage) -> usize {
    (block_count(picture.width, picture.height) * 3)
        .div_ceil(200)
        .max(8)
}

#[cfg(test)]
mod tests {
    use super::SlideKind::{Edit, New, Sharper};
    use super::*;
    use crate::analysis::analysis_image;
    use crate::synth::{Canvas, Rng, blend, slide, slide_in};
    use crate::{Analysis, CropArea};

    const WHITE: [u8; 3] = [250, 250, 250];
    const INK: [u8; 3] = [30, 30, 60];
    const DARK: [u8; 3] = [40, 40, 40];

    fn at(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    /// A slide in a 1280x720 window. Its analysis picture is 640x360, the same as for a
    /// 1080p window, so block counts are the real ones.
    fn wide(lines: u32, seed: u64) -> Canvas {
        slide(1280, 720, WHITE, INK, lines, seed)
    }

    fn push(analysis: &mut Analysis, canvas: &Canvas, seconds: f64) {
        analysis.push(&canvas.frame(), CropArea::WHOLE, at(seconds));
    }

    fn picture_of(canvas: &Canvas) -> RgbaImage {
        let mut picture = RgbaImage::default();
        analysis_image(&canvas.frame(), CropArea::WHOLE, &mut picture);
        picture
    }

    /// When, which slide and what kind, for every decision since the last call.
    fn story(analysis: &mut Analysis) -> Vec<(Duration, u64, SlideKind)> {
        analysis
            .take_events()
            .iter()
            .map(|event| (event.at, event.number, event.kind))
            .collect()
    }

    /// An analysis that has seen `canvas` at 0 s and made it slide 1.
    fn starting_with(canvas: &Canvas) -> Analysis {
        let mut analysis = Analysis::new();
        push(&mut analysis, canvas, 0.0);
        analysis.tick(at(2.0));
        assert_eq!(story(&mut analysis), [(at(1.5), 1, New)]);
        analysis
    }

    /// `canvas` with a 16x24 cursor at `x`: 8x12 pixels of the analysis picture.
    fn with_cursor(canvas: &Canvas, x: u32) -> Canvas {
        let mut frame = canvas.clone();
        frame.fill(x, 300, 16, 24, DARK);
        frame
    }

    #[test]
    fn a_slide_change_makes_a_new_slide() {
        let mut analysis = Analysis::new();
        push(&mut analysis, &wide(3, 1), 0.0);
        push(&mut analysis, &wide(5, 2), 10.0);
        analysis.tick(at(20.0));
        let events = analysis.take_events();
        let story: Vec<_> = events
            .iter()
            .map(|event| (event.at, event.number, event.kind))
            .collect();
        assert_eq!(story, [(at(1.5), 1, New), (at(11.5), 2, New)]);
        assert_eq!(events[1].changed_at, at(10.0));
    }

    #[test]
    fn a_decision_is_timed_when_the_picture_settled() {
        let mut analysis = Analysis::new();
        push(&mut analysis, &wide(3, 1), 0.0);
        analysis.tick(at(5.0));
        let events = analysis.take_events();
        assert_eq!((events[0].at, events[0].changed_at), (at(1.5), at(0.0)));
    }

    #[test]
    fn a_fade_makes_one_slide_from_where_it_ends() {
        let (a, b) = (wide(3, 1), wide(5, 2));
        let mut analysis = starting_with(&a);
        for step in 1..=4 {
            let seconds = 10.0 + 0.25 * f64::from(step - 1);
            push(
                &mut analysis,
                &blend(&a, &b, f64::from(step) / 4.0),
                seconds,
            );
        }
        analysis.tick(at(20.0));
        assert_eq!(story(&mut analysis), [(at(12.25), 2, New)]);
        assert_eq!(analysis.latest_picture(), &picture_of(&b));
    }

    #[test]
    fn a_slide_sliding_in_makes_one_slide() {
        let (a, b) = (wide(3, 1), wide(5, 2));
        let mut analysis = starting_with(&a);
        for step in 1..=3 {
            let seconds = 10.0 + 0.25 * f64::from(step - 1);
            push(
                &mut analysis,
                &slide_in(&a, &b, f64::from(step) / 3.0),
                seconds,
            );
        }
        analysis.tick(at(20.0));
        assert_eq!(story(&mut analysis), [(at(12.0), 2, New)]);
    }

    #[test]
    fn a_slide_shown_for_less_than_the_settle_time_is_skipped() {
        let mut analysis = starting_with(&wide(3, 1));
        push(&mut analysis, &wide(4, 2), 10.0);
        push(&mut analysis, &wide(5, 3), 11.0);
        push(&mut analysis, &wide(6, 4), 20.0);
        push(&mut analysis, &wide(3, 5), 22.0);
        analysis.tick(at(30.0));
        assert_eq!(
            story(&mut analysis),
            [(at(12.5), 2, New), (at(21.5), 3, New), (at(23.5), 4, New)]
        );
    }

    #[test]
    fn a_fade_too_slow_to_see_between_frames_makes_one_slide() {
        let before = slide(1280, 720, [60, 60, 60], [100, 100, 100], 4, 3);
        let after = slide(1280, 720, [140, 140, 140], [100, 100, 100], 4, 3);
        let mut analysis = starting_with(&before);
        for step in 1..=10 {
            let seconds = 10.0 + 0.25 * f64::from(step);
            push(
                &mut analysis,
                &blend(&before, &after, f64::from(step) / 10.0),
                seconds,
            );
        }
        analysis.tick(at(20.0));
        assert_eq!(story(&mut analysis), [(at(14.0), 2, New)]);
    }

    #[test]
    fn a_picture_that_only_gets_sharper_stays_the_same_slide() {
        // Each step comes after the picture settled, so each one gets decided on.
        let (a, b) = (wide(3, 1), wide(5, 2));
        let blurry = b.blurred();
        let mut analysis = starting_with(&a);
        push(&mut analysis, &blurry, 10.0);
        for step in 1..=4 {
            let seconds = 10.0 + 2.0 * f64::from(step);
            push(
                &mut analysis,
                &blend(&blurry, &b, f64::from(step) / 4.0),
                seconds,
            );
        }
        analysis.tick(at(30.0));
        assert_eq!(
            story(&mut analysis),
            [
                (at(11.5), 2, New),
                (at(12.0), 2, Sharper),
                (at(14.0), 2, Sharper),
                (at(16.0), 2, Sharper),
                (at(18.0), 2, Sharper),
            ]
        );
    }

    #[test]
    fn a_picture_that_sharpens_quickly_makes_one_slide() {
        let (a, b) = (wide(3, 1), wide(5, 2));
        let blurry = b.blurred();
        let mut analysis = starting_with(&a);
        push(&mut analysis, &blurry, 10.0);
        for step in 1..=4 {
            let seconds = 10.0 + 0.6 * f64::from(step);
            push(
                &mut analysis,
                &blend(&blurry, &b, f64::from(step) / 4.0),
                seconds,
            );
        }
        analysis.tick(at(30.0));
        let story = story(&mut analysis);
        assert_eq!(story.len(), 1);
        assert_eq!((story[0].1, story[0].2), (2, New));
    }

    #[test]
    fn minutes_without_frames_decide_nothing_more() {
        let mut analysis = starting_with(&wide(3, 1));
        analysis.tick(at(600.0));
        assert!(story(&mut analysis).is_empty());
    }

    #[test]
    fn codec_noise_on_a_still_slide_decides_nothing_more() {
        let canvas = wide(5, 3);
        let mut rng = Rng::new(11);
        let mut analysis = Analysis::new();
        for step in 0..80 {
            // Every 2 s a keyframe shifts the whole picture by a few levels.
            let offset = if step % 8 == 0 { 3.0 } else { 0.0 };
            let frame = canvas.noisy_frame(3.0, offset, &mut rng);
            analysis.push(&frame, CropArea::WHOLE, at(f64::from(step) * 0.25));
        }
        analysis.tick(at(30.0));
        assert_eq!(story(&mut analysis), [(at(1.5), 1, New)]);
    }

    #[test]
    fn dark_and_colored_slides_are_told_apart() {
        let themes = [
            ([25, 25, 25], [85, 85, 85]),
            ([0, 0, 0], [0, 0, 255]),
            ([0, 0, 255], [255, 0, 0]),
        ];
        for (background, ink) in themes {
            let mut analysis = starting_with(&slide(1280, 720, background, ink, 3, 1));
            push(
                &mut analysis,
                &slide(1280, 720, background, ink, 5, 2),
                10.0,
            );
            analysis.tick(at(20.0));
            assert_eq!(story(&mut analysis), [(at(11.5), 2, New)], "{background:?}");
        }
    }

    #[test]
    fn a_changed_word_is_an_edit() {
        let canvas = wide(4, 7);
        let mut edited = canvas.clone();
        edited.text_line(900, 500, 120, 26, INK, &mut Rng::new(3));
        let mut analysis = starting_with(&canvas);
        push(&mut analysis, &edited, 10.0);
        analysis.tick(at(20.0));
        assert_eq!(story(&mut analysis), [(at(11.5), 1, Edit)]);
    }

    #[test]
    fn a_new_bullet_is_a_new_slide_until_builds_are_known() {
        let mut analysis = starting_with(&wide(3, 7));
        push(&mut analysis, &wide(4, 7), 10.0);
        analysis.tick(at(20.0));
        assert_eq!(story(&mut analysis), [(at(11.5), 2, New)]);
    }

    #[test]
    fn a_drifting_cursor_decides_nothing() {
        let canvas = wide(5, 7);
        let mut analysis = starting_with(&canvas);
        let mut x = 200;
        for step in 0..40u32 {
            // 6 to 10 pixels of the analysis picture a frame.
            x += [12, 16, 20][step as usize % 3];
            let seconds = 10.0 + 0.25 * f64::from(step);
            push(&mut analysis, &with_cursor(&canvas, x), seconds);
        }
        analysis.tick(at(40.0));
        assert!(story(&mut analysis).is_empty());
    }

    #[test]
    fn a_slide_change_under_a_moving_cursor_settles_on_time() {
        let (a, b) = (wide(5, 1), wide(3, 2));
        let mut analysis = starting_with(&a);
        for step in 0..20u32 {
            let canvas = if step < 8 { &a } else { &b };
            let seconds = 10.0 + 0.25 * f64::from(step);
            push(
                &mut analysis,
                &with_cursor(canvas, 200 + step * 16),
                seconds,
            );
        }
        analysis.tick(at(30.0));
        assert_eq!(story(&mut analysis), [(at(13.5), 2, New)]);
    }

    #[test]
    fn a_cursor_resting_next_to_where_it_was_is_at_most_an_edit() {
        let canvas = wide(5, 7);
        let mut analysis = starting_with(&with_cursor(&canvas, 400));
        push(&mut analysis, &with_cursor(&canvas, 432), 10.0);
        analysis.tick(at(20.0));
        assert!(
            story(&mut analysis)
                .iter()
                .all(|&(_, number, kind)| number == 1 && kind == Edit)
        );
    }

    #[test]
    fn a_tooltip_that_closes_again_is_undone_quietly() {
        let canvas = wide(5, 7);
        let mut tooltip = canvas.clone();
        // 4x2 blocks of the analysis picture.
        tooltip.fill(320, 480, 128, 40, DARK);
        let mut analysis = starting_with(&canvas);
        push(&mut analysis, &tooltip, 10.0);
        push(&mut analysis, &canvas, 20.0);
        push(&mut analysis, &wide(3, 2), 30.0);
        analysis.tick(at(40.0));
        assert_eq!(
            story(&mut analysis),
            [(at(11.5), 1, Edit), (at(31.5), 2, New)]
        );
    }

    #[test]
    fn a_menu_that_opens_and_closes_is_two_new_slides_for_now() {
        // Going back to an earlier slide isn't recognized yet.
        let canvas = wide(5, 7);
        let mut menu = canvas.clone();
        menu.fill(640, 160, 320, 240, DARK);
        let mut analysis = starting_with(&canvas);
        push(&mut analysis, &menu, 10.0);
        push(&mut analysis, &canvas, 20.0);
        analysis.tick(at(30.0));
        assert_eq!(
            story(&mut analysis),
            [(at(11.5), 2, New), (at(21.5), 3, New)]
        );
    }

    #[test]
    fn resizing_the_window_gives_one_extra_slide() {
        let mut analysis = starting_with(&wide(5, 7));
        for step in 0..8u32 {
            let canvas = slide(1280 - 40 * step, 720 - 22 * step, WHITE, INK, 5, 7);
            push(&mut analysis, &canvas, 10.0 + 0.25 * f64::from(step));
        }
        analysis.tick(at(20.0));
        let events = analysis.take_events();
        let story: Vec<_> = events
            .iter()
            .map(|event| {
                (
                    event.at,
                    event.number,
                    event.kind,
                    event.after_geometry_change,
                )
            })
            .collect();
        assert_eq!(story, [(at(13.25), 2, New, true)]);
    }

    #[test]
    fn a_small_crop_needs_eight_blocks_for_a_new_slide() {
        // 800x450 makes a 400x225 picture of 375 blocks, where 1.5% would be just 6.
        let canvas = slide(800, 450, WHITE, INK, 3, 7);
        let mut edited = canvas.clone();
        // Exactly 3x2 blocks of the analysis picture.
        edited.fill(64, 300, 96, 40, INK);
        let mut analysis = starting_with(&canvas);
        push(&mut analysis, &edited, 10.0);
        analysis.tick(at(20.0));
        let events = analysis.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].kind, events[0].blocks), (Edit, 6));
    }

    #[test]
    fn closing_the_window_right_after_a_change_keeps_the_slide() {
        let mut analysis = starting_with(&wide(3, 1));
        push(&mut analysis, &wide(5, 2), 10.0);
        analysis.finish(at(11.0));
        assert_eq!(story(&mut analysis), [(at(11.0), 2, New)]);
    }

    #[test]
    fn a_video_still_playing_at_close_is_not_a_slide() {
        let mut rng = Rng::new(4);
        let mut analysis = starting_with(&wide(3, 1));
        let mut canvas = Canvas::new(1280, 720, [0, 0, 0]);
        for step in 0..20 {
            canvas.texture(0, 0, 1280, 720, &mut rng);
            push(&mut analysis, &canvas, 10.0 + 0.25 * f64::from(step));
        }
        analysis.finish(at(14.85));
        assert!(story(&mut analysis).is_empty());
    }

    #[test]
    fn a_window_that_keeps_drawing_while_covered_gives_every_slide() {
        // A covered window that still sends frames keeps running.
        let mut analysis = starting_with(&wide(3, 1));
        push(&mut analysis, &wide(4, 2), 10.0);
        push(&mut analysis, &wide(5, 3), 20.0);
        push(&mut analysis, &wide(6, 4), 30.0);
        analysis.tick(at(40.0));
        assert_eq!(
            story(&mut analysis),
            [(at(11.5), 2, New), (at(21.5), 3, New), (at(31.5), 4, New)]
        );
    }

    #[test]
    fn a_window_that_stopped_drawing_mid_change_and_closed_gives_nothing() {
        let (a, b) = (wide(3, 1), wide(5, 2));
        let mut analysis = starting_with(&a);
        push(&mut analysis, &blend(&a, &b, 0.5), 10.0);
        analysis.set_running(at(10.3), false);
        analysis.finish(at(15.0));
        assert!(story(&mut analysis).is_empty());
    }
}
