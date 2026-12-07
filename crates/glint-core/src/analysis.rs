use std::mem;
use std::time::Duration;

use crate::blocks::{block_columns, block_count, changed_blocks};
use crate::components::{Blocks, drop_small};
use crate::slides::{SlideEvent, Slides};
use crate::snapshot::{LateSharper, Snapshot};
use crate::{BgraFrame, CropArea, RgbaImage};

/// How long the picture has to stay the same before it counts as still.
pub(crate) const SETTLE_TIME: Duration = Duration::from_millis(1500);
/// The analysis image's long side stays at or under this, for areas twice as long and more.
const MAX_SIDE: usize = 768;
/// When the capture ends, a picture that hasn't changed for this long gets decided on.
const LAST_SETTLE_TIME: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalysisState {
    Still,
    Changing,
    /// Nobody can see the window right now (minimized, or covered and no longer drawn),
    /// so nothing it shows can settle.
    Paused,
}

/// Watches the slide area, tells whether it is still or changing, and decides when a
/// picture that stopped changing is a new slide.
///
/// Time comes from the caller, as the time since the capture started, so tests don't have
/// to sleep. A window that doesn't change sends no frames at all, so the caller also calls
/// [`tick`](Self::tick) once [`next_deadline`](Self::next_deadline) has passed.
#[derive(Debug)]
pub struct Analysis {
    state: AnalysisState,
    since: Duration,
    last_change: Duration,
    /// When the picture last changed. Unlike `last_change`, a pause ending doesn't move it.
    changed_at: Duration,
    /// The state a pause interrupted.
    resume_to: AnalysisState,
    /// The analysis image of the last frame and the size and area it was made from.
    previous: RgbaImage,
    geometry: Option<Geometry>,
    /// The picture at the last change, or the last time things settled. A fade whose steps
    /// are too small to see from one frame to the next still adds up against it.
    anchor: RgbaImage,
    /// What changed in the last frame, with small spots split off.
    blocks: Blocks,
    slides: Slides,
    snapshot: Snapshot,
    scratch: RgbaImage,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Geometry {
    width: u32,
    height: u32,
    area: CropArea,
}

impl Default for Analysis {
    fn default() -> Self {
        // Nothing is known at the start, so the first picture has to settle like any other.
        Self {
            state: AnalysisState::Changing,
            since: Duration::ZERO,
            last_change: Duration::ZERO,
            changed_at: Duration::ZERO,
            resume_to: AnalysisState::Changing,
            previous: RgbaImage::default(),
            geometry: None,
            anchor: RgbaImage::default(),
            blocks: Blocks::default(),
            slides: Slides::default(),
            snapshot: Snapshot::default(),
            scratch: RgbaImage::default(),
        }
    }
}

impl Analysis {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> AnalysisState {
        self.state
    }

    /// When the current state began.
    pub fn since(&self) -> Duration {
        self.since
    }

    /// When the picture will count as still if nothing changes before then. `None` while
    /// it is still or paused: then nothing happens until a frame comes or the pause ends.
    pub fn next_deadline(&self) -> Option<Duration> {
        (self.state == AnalysisState::Changing).then(|| self.last_change + SETTLE_TIME)
    }

    /// How many slides there have been so far.
    pub fn slide_count(&self) -> u64 {
        self.slides.count()
    }

    /// The decisions made since the last call, and the sharper frames that came.
    pub fn take_events(&mut self) -> Vec<SlideEvent> {
        self.slides.take_events()
    }

    /// The analysis image of the last frame. A decision is always about this picture.
    pub fn latest_picture(&self) -> &RgbaImage {
        &self.previous
    }

    /// The current slide at full size: its area at up to 2560 px on the long side, RGBA.
    /// Empty until the first slide.
    pub fn snapshot(&self) -> &RgbaImage {
        self.snapshot.image()
    }

    /// When the picture last changed. For a still picture that is when it showed up.
    pub fn changed_at(&self) -> Duration {
        self.changed_at
    }

    /// The 16x16 blocks of the latest picture that changed since the frame before: the
    /// ones that counted, and the small spots that were left out. Row by row.
    pub fn last_blocks(&self) -> (&[bool], &[bool]) {
        (&self.blocks.kept, &self.blocks.dropped)
    }

    /// Takes a frame that arrived at `now`, with `area` as the part of it slides are read
    /// from.
    ///
    /// A frame counts as a change when, small spots aside, it differs from the frame
    /// before, or when enough of it differs from the anchor. Frames that come in while
    /// paused are ignored, so the first one after the pause is compared with the pictures
    /// from before it.
    ///
    /// For a few seconds after a decision, a sharper frame of the same slide takes the
    /// place of the [`snapshot`](Self::snapshot) and gives a
    /// [`SlideKind::Sharper`](crate::SlideKind::Sharper) event.
    pub fn push(&mut self, frame: &BgraFrame, area: CropArea, now: Duration) {
        self.tick(now);
        if self.state == AnalysisState::Paused {
            return;
        }

        analysis_image(frame, area, &mut self.scratch);
        let geometry = Some(Geometry {
            width: frame.width(),
            height: frame.height(),
            area,
        });
        let changed = if geometry == self.geometry {
            let columns = block_columns(self.scratch.width);
            self.blocks = drop_small(&changed_blocks(&self.previous, &self.scratch), columns);
            self.blocks.kept.contains(&true) || {
                // A cursor that moved since the anchor shows up twice against it, but
                // still covers only a few blocks.
                let against_anchor =
                    drop_small(&changed_blocks(&self.anchor, &self.scratch), columns);
                against_anchor.kept_count() >= slow_change_floor(&self.scratch)
            }
        } else {
            // A resized window or a new crop can't be compared pixel by pixel with what came
            // before, so whatever it shows has to settle again.
            self.geometry = geometry;
            self.blocks = Blocks::default();
            self.slides.forget();
            self.snapshot.end_refresh();
            true
        };
        if changed {
            self.changed(now);
            self.anchor.clone_from(&self.scratch);
        }
        mem::swap(&mut self.previous, &mut self.scratch);
        let measuring = self.snapshot.worth_measuring(&self.previous, now);
        if self.state == AnalysisState::Changing || measuring {
            self.snapshot.keep(frame, area);
        }
        if measuring && self.snapshot.take_if_sharper(&self.previous, now) {
            self.slides.sharper(now);
        }
    }

    /// For `replay`: if the frame just pushed came after the wait for sharper frames ended
    /// and would have replaced the snapshot, how long after the decision it came. `late`
    /// counts one such frame for each decision.
    pub(crate) fn late_sharper(
        &self,
        late: &mut LateSharper,
        frame: &BgraFrame,
        area: CropArea,
        now: Duration,
    ) -> Option<Duration> {
        // The analysis ignores frames during a pause, so its picture is still from before.
        if self.state == AnalysisState::Paused {
            return None;
        }
        late.find(&self.snapshot, frame, area, &self.previous, now)
    }

    /// Lets time pass: a changing picture becomes still once its deadline is reached, and
    /// then gets decided on.
    pub fn tick(&mut self, now: Duration) {
        if let Some(deadline) = self.next_deadline()
            && now >= deadline
        {
            self.settle(deadline);
        }
    }

    /// The capture ended at `now`. A picture that was still changing gets decided on if it
    /// hasn't changed for half a second, or the last slide would be lost when the window
    /// closes right after it. A video still playing, or a paused window, gives nothing.
    pub fn finish(&mut self, now: Duration) {
        self.tick(now);
        if self.state == AnalysisState::Changing
            && now.saturating_sub(self.last_change) >= LAST_SETTLE_TIME
        {
            self.settle(now);
        }
    }

    fn settle(&mut self, at: Duration) {
        self.state = AnalysisState::Still;
        self.since = at;
        // Whatever is left over from a slow change shouldn't add up with later ones.
        self.anchor.clone_from(&self.previous);
        if self.geometry.is_some() && self.slides.decide(&self.previous, at, self.changed_at) {
            self.snapshot.accept(&self.previous, at);
        }
    }

    /// Pauses or resumes. After a pause a changing picture needs the full settle time
    /// again, since nobody saw what the window did meanwhile.
    pub fn set_running(&mut self, now: Duration, running: bool) {
        let paused = self.state == AnalysisState::Paused;
        if running != paused {
            return;
        }
        if running {
            self.state = self.resume_to;
            self.last_change = now;
        } else {
            self.tick(now);
            self.resume_to = self.state;
            self.state = AnalysisState::Paused;
        }
        self.since = now;
    }

    fn changed(&mut self, now: Duration) {
        if self.state != AnalysisState::Changing {
            self.state = AnalysisState::Changing;
            self.since = now;
        }
        self.last_change = now;
        self.changed_at = now;
    }
}

/// Shrinks `area` of `frame` into `out`: the picture the analysis compares.
pub(crate) fn analysis_image(frame: &BgraFrame, area: CropArea, out: &mut RgbaImage) {
    let (columns, rows) = area.pixels(frame.width(), frame.height());
    frame.shrink_into(area, shrink_factor(columns.len(), rows.len()), out);
}

/// How many blocks have to differ from the anchor for a slow change to count: 1% of the
/// picture, and never fewer than 8.
fn slow_change_floor(picture: &RgbaImage) -> usize {
    block_count(picture.width, picture.height)
        .div_ceil(100)
        .max(8)
}

/// The shrink factor for an area of `width` x `height` pixels. It is at least 2, so
/// neighboring pixels always get averaged, which smooths out some compression noise.
fn shrink_factor(width: usize, height: usize) -> u32 {
    width.max(height).div_ceil(MAX_SIDE).max(2) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::{Canvas, Rng, blend, slide};
    use std::time::Instant;

    const WHITE: [u8; 3] = [250, 250, 250];
    const INK: [u8; 3] = [30, 30, 60];

    fn at(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    fn page(lines: u32) -> BgraFrame {
        slide(640, 360, WHITE, INK, lines, 7).frame()
    }

    /// An analysis that has seen `frame` at 0 s and settled.
    fn settled_on(frame: &BgraFrame) -> Analysis {
        let mut analysis = Analysis::new();
        analysis.push(frame, CropArea::WHOLE, at(0.0));
        analysis.tick(at(2.0));
        assert_eq!(analysis.state(), AnalysisState::Still);
        analysis
    }

    #[test]
    fn shrink_factor_keeps_the_long_side_in_range() {
        assert_eq!(shrink_factor(1, 1), 2);
        assert_eq!(shrink_factor(800, 450), 2);
        assert_eq!(shrink_factor(1300, 700), 2);
        assert_eq!(shrink_factor(1920, 1080), 3);
        assert_eq!(shrink_factor(2560, 1440), 4);
        assert_eq!(shrink_factor(3840, 2160), 5);
        assert_eq!(shrink_factor(1080, 1920), 3);
    }

    #[test]
    fn settles_after_a_change_without_any_more_frames() {
        let mut analysis = settled_on(&page(3));
        analysis.push(&page(4), CropArea::WHOLE, at(10.0));
        assert_eq!(analysis.state(), AnalysisState::Changing);
        assert_eq!(analysis.next_deadline(), Some(at(11.5)));

        analysis.tick(at(11.4));
        assert_eq!(analysis.state(), AnalysisState::Changing);
        analysis.tick(at(11.5));
        assert_eq!(analysis.state(), AnalysisState::Still);
        assert_eq!(analysis.since(), at(11.5));
    }

    #[test]
    fn remembers_when_the_picture_last_changed() {
        let mut analysis = settled_on(&page(3));
        assert_eq!(analysis.changed_at(), at(0.0));
        analysis.push(&page(4), CropArea::WHOLE, at(10.0));
        analysis.tick(at(12.0));
        assert_eq!(analysis.changed_at(), at(10.0));
        // After a pause the picture has to settle again, but it didn't change.
        analysis.set_running(at(13.0), false);
        analysis.set_running(at(20.0), true);
        assert_eq!(analysis.changed_at(), at(10.0));
    }

    #[test]
    fn a_late_frame_still_counts_the_stillness_before_it() {
        // The frame at 5 s changes the picture, but the picture had already been still
        // since 1.5 s. Missing that would lose a slide whenever ticks run late.
        let mut analysis = Analysis::new();
        analysis.push(&page(3), CropArea::WHOLE, at(0.0));
        analysis.push(&page(4), CropArea::WHOLE, at(5.0));
        assert_eq!(analysis.state(), AnalysisState::Changing);
        assert_eq!(analysis.since(), at(5.0));
    }

    #[test]
    fn nothing_is_scheduled_while_still() {
        let mut analysis = settled_on(&page(3));
        assert_eq!(analysis.next_deadline(), None);
        analysis.tick(at(600.0));
        assert_eq!(analysis.state(), AnalysisState::Still);
        assert_eq!(analysis.since(), at(1.5));
    }

    #[test]
    fn codec_noise_on_a_static_slide_stays_still() {
        let canvas = slide(640, 360, WHITE, INK, 6, 3);
        let mut rng = Rng::new(11);
        let mut analysis = Analysis::new();
        for step in 0..80 {
            let now = at(f64::from(step) * 0.25);
            // Every 2 s a keyframe shifts the whole picture by a few levels.
            let offset = if step % 8 == 0 { 3.0 } else { 0.0 };
            analysis.push(
                &canvas.noisy_frame(3.0, offset, &mut rng),
                CropArea::WHOLE,
                now,
            );
            analysis.tick(now);
            if now >= SETTLE_TIME {
                assert_eq!(analysis.state(), AnalysisState::Still, "at {now:?}");
            }
        }
    }

    #[test]
    fn a_new_line_on_a_dark_slide_is_a_change() {
        let dark = |lines| slide(640, 360, [25, 25, 25], [85, 85, 85], lines, 9).frame();
        let mut analysis = settled_on(&dark(2));
        analysis.push(&dark(3), CropArea::WHOLE, at(5.0));
        assert_eq!(analysis.state(), AnalysisState::Changing);
    }

    #[test]
    fn video_keeps_changing() {
        let mut rng = Rng::new(4);
        let mut canvas = Canvas::new(640, 360, [0, 0, 0]);
        let mut analysis = Analysis::new();
        for step in 0..40 {
            let now = at(f64::from(step) * 0.25);
            canvas.texture(0, 0, 640, 360, &mut rng);
            analysis.push(&canvas.frame(), CropArea::WHOLE, now);
            analysis.tick(now);
            assert_eq!(analysis.state(), AnalysisState::Changing, "at {now:?}");
        }
    }

    #[test]
    fn a_pause_stops_the_clock() {
        let mut analysis = settled_on(&page(3));
        analysis.push(&page(4), CropArea::WHOLE, at(10.0));
        analysis.set_running(at(10.5), false);
        assert_eq!(analysis.state(), AnalysisState::Paused);
        assert_eq!(analysis.next_deadline(), None);

        analysis.tick(at(60.0));
        assert_eq!(analysis.state(), AnalysisState::Paused);

        analysis.set_running(at(70.0), true);
        assert_eq!(analysis.state(), AnalysisState::Changing);
        assert_eq!(analysis.next_deadline(), Some(at(71.5)));
        analysis.tick(at(71.4));
        assert_eq!(analysis.state(), AnalysisState::Changing);
        analysis.tick(at(71.5));
        assert_eq!(analysis.state(), AnalysisState::Still);
    }

    #[test]
    fn a_still_picture_stays_still_after_a_pause() {
        let mut analysis = settled_on(&page(3));
        analysis.set_running(at(5.0), false);
        analysis.set_running(at(9.0), true);
        assert_eq!(analysis.state(), AnalysisState::Still);
        assert_eq!(analysis.since(), at(9.0));
        // The window looks the same as before the pause, so its first frame isn't a change.
        analysis.push(&page(3), CropArea::WHOLE, at(9.2));
        assert_eq!(analysis.state(), AnalysisState::Still);
    }

    #[test]
    fn a_pause_that_starts_after_the_deadline_settles_first() {
        let mut analysis = Analysis::new();
        analysis.push(&page(3), CropArea::WHOLE, at(0.0));
        analysis.set_running(at(4.0), false);
        analysis.set_running(at(8.0), true);
        assert_eq!(analysis.state(), AnalysisState::Still);
    }

    #[test]
    fn a_covered_window_that_keeps_drawing_settles_after_every_change() {
        // Covered windows that still send frames keep running, so each change settles.
        let mut analysis = settled_on(&page(2));
        let mut settled = 0;
        let mut last_state = analysis.state();
        for step in 20..80u32 {
            let now = at(f64::from(step) * 0.25);
            if step % 20 == 0 {
                analysis.push(&page(2 + step / 20), CropArea::WHOLE, now);
            }
            analysis.tick(now);
            if last_state == AnalysisState::Changing && analysis.state() == AnalysisState::Still {
                settled += 1;
            }
            last_state = analysis.state();
        }
        assert_eq!(settled, 3);
    }

    #[test]
    fn a_window_that_stops_drawing_mid_change_doesnt_settle_until_seen_again() {
        let mut analysis = settled_on(&page(3));
        analysis.push(&page(4), CropArea::WHOLE, at(10.0));
        // Covered at 10.3 s and the app stopped drawing it: no frames come, and the
        // half-finished picture must not count as still.
        analysis.set_running(at(10.3), false);
        analysis.tick(at(40.0));
        assert_eq!(analysis.state(), AnalysisState::Paused);

        analysis.set_running(at(50.0), true);
        analysis.push(&page(5), CropArea::WHOLE, at(50.25));
        assert_eq!(analysis.state(), AnalysisState::Changing);
        analysis.tick(at(51.7));
        assert_eq!(analysis.state(), AnalysisState::Changing);
        analysis.tick(at(51.75));
        assert_eq!(analysis.state(), AnalysisState::Still);
    }

    #[test]
    fn frames_during_a_pause_are_ignored() {
        let mut analysis = settled_on(&page(3));
        analysis.set_running(at(5.0), false);
        analysis.push(&page(6), CropArea::WHOLE, at(6.0));
        assert_eq!(analysis.state(), AnalysisState::Paused);
        analysis.set_running(at(7.0), true);
        // Compared with the frame from before the pause, not the ignored one.
        analysis.push(&page(6), CropArea::WHOLE, at(7.2));
        assert_eq!(analysis.state(), AnalysisState::Changing);
    }

    #[test]
    fn a_new_crop_or_window_size_has_to_settle_again() {
        // Pictures of different sizes can't be compared, so the new one counts as a change.
        let mut analysis = settled_on(&page(3));
        let top_half = CropArea::new(0.0, 0.0, 1.0, 0.5).unwrap();
        analysis.push(&page(3), top_half, at(5.0));
        assert_eq!(analysis.state(), AnalysisState::Changing);
        assert_eq!(analysis.next_deadline(), Some(at(6.5)));

        let bigger = slide(800, 450, WHITE, INK, 3, 7).frame();
        analysis.push(&bigger, top_half, at(6.0));
        assert_eq!(analysis.next_deadline(), Some(at(7.5)));
        analysis.tick(at(7.5));
        assert_eq!(analysis.state(), AnalysisState::Still);

        // Later frames are compared with the new size.
        analysis.push(&bigger, top_half, at(8.0));
        assert_eq!(analysis.state(), AnalysisState::Still);
    }

    #[test]
    fn a_fade_too_slow_to_see_between_frames_still_counts() {
        // 8 levels a frame stays under the noise threshold from one frame to the next, but
        // adds up against the anchor.
        let before = slide(1280, 720, [60, 60, 60], [100, 100, 100], 4, 3);
        let after = slide(1280, 720, [140, 140, 140], [100, 100, 100], 4, 3);
        let mut frames = vec![before.frame()];
        frames.extend((1..=10).map(|step| blend(&before, &after, f64::from(step) / 10.0).frame()));

        let pictures: Vec<RgbaImage> = frames
            .iter()
            .map(|frame| {
                let mut picture = RgbaImage::default();
                analysis_image(frame, CropArea::WHOLE, &mut picture);
                picture
            })
            .collect();
        for pair in pictures.windows(2) {
            assert!(!changed_blocks(&pair[0], &pair[1]).contains(&true));
        }

        let mut analysis = settled_on(&frames[0]);
        for (step, frame) in frames.iter().enumerate().skip(1) {
            analysis.push(frame, CropArea::WHOLE, at(10.0 + 0.25 * step as f64));
        }
        // Every second step adds up to more than the threshold, the last one at 12.5 s.
        assert_eq!(analysis.state(), AnalysisState::Changing);
        assert_eq!(analysis.next_deadline(), Some(at(14.0)));
    }

    #[test]
    fn a_cursor_drifting_over_a_still_slide_changes_nothing() {
        let canvas = slide(1280, 720, WHITE, INK, 5, 7);
        let mut analysis = settled_on(&canvas.frame());
        for step in 0..40u32 {
            // 16x24 here is 8x12 in the analysis picture, moving 8 of its pixels a frame.
            let mut frame = canvas.clone();
            frame.fill(200 + step * 16, 300, 16, 24, [20, 20, 20]);
            analysis.push(
                &frame.frame(),
                CropArea::WHOLE,
                at(10.0 + f64::from(step) * 0.25),
            );
            assert_eq!(analysis.state(), AnalysisState::Still, "step {step}");
        }
    }

    #[test]
    fn tiny_frames_and_areas_dont_panic() {
        let mut analysis = Analysis::new();
        let one_pixel = BgraFrame::new(1, 1, vec![10, 20, 30, 255]).unwrap();
        analysis.push(&one_pixel, CropArea::WHOLE, at(0.0));
        analysis.push(
            &one_pixel,
            CropArea::new(0.4, 0.4, 0.41, 0.41).unwrap(),
            at(0.25),
        );
        analysis.push(
            &BgraFrame::new(0, 0, Vec::new()).unwrap(),
            CropArea::WHOLE,
            at(0.5),
        );
        analysis.push(
            &page(3),
            CropArea::new(0.5, 0.5, 0.5001, 0.5001).unwrap(),
            at(0.75),
        );
        analysis.tick(at(5.0));
        assert_eq!(analysis.state(), AnalysisState::Still);
    }

    #[test]
    #[ignore = "measures speed; run cargo test -p glint-core --release -- --ignored timing --nocapture"]
    fn timing_per_frame() {
        for (width, height) in [(1920, 1080), (2560, 1440), (3840, 2160)] {
            let frames = [
                slide(width, height, WHITE, INK, 6, 1).frame(),
                slide(width, height, WHITE, INK, 7, 1).frame(),
            ];
            let mut analysis = Analysis::new();
            let mut times = Vec::new();
            for step in 0..40u32 {
                let started = Instant::now();
                analysis.push(
                    &frames[step as usize % 2],
                    CropArea::WHOLE,
                    at(f64::from(step) * 0.25),
                );
                times.push(started.elapsed());
            }
            times.sort();
            let ms = |time: Duration| time.as_secs_f64() * 1000.0;
            println!(
                "{width}x{height}: median {:.2} ms, slowest {:.2} ms per frame",
                ms(times[times.len() / 2]),
                ms(times[times.len() - 1]),
            );
        }
    }
}
