use std::mem;
use std::time::Duration;

use crate::analysis::analysis_image;
use crate::blocks::{BLOCK_SIZE, block_columns, channel_change};
use crate::snapshot::LateSharper;
use crate::{Analysis, AnalysisState, BgraFrame, CropArea, RgbaImage, SlideEvent, SlideKind};

/// One thing that happened in a recorded capture.
#[derive(Debug, Clone, Copy)]
pub enum Step<'a> {
    Frame {
        frame: &'a BgraFrame,
        area: CropArea,
    },
    Pause,
    Resume,
}

/// A decision the analysis made or a sharper frame it took, with the slide's picture right
/// after that.
#[derive(Debug, Clone)]
pub struct Decision {
    pub event: SlideEvent,
    /// The slide area at full size, up to 2560 px on the long side.
    pub picture: RgbaImage,
}

/// Runs a recorded capture through [`Analysis`] the way the analysis thread does, and
/// keeps numbers about it: when the state changed, what got decided, the gaps between
/// frames, how much the picture shimmers while the analysis sees no change, and sharper
/// frames that came too late to be taken.
#[derive(Debug)]
pub struct Replay {
    analysis: Analysis,
    changes: Vec<(Duration, AnalysisState)>,
    events: Vec<SlideEvent>,
    late_sharper: LateSharper,
    late_delays: Vec<Duration>,
    frames: usize,
    last_frame: Option<Duration>,
    gaps: Vec<Duration>,
    /// How many pixel pairs of still frames had each biggest channel difference.
    noise: [u64; 256],
    /// The replay's own copy of the last frame's analysis image, and what it was made from,
    /// for the noise numbers. Unlike the analysis, it also takes frames during a pause.
    image: RgbaImage,
    geometry: Option<(u32, u32, CropArea)>,
    scratch: RgbaImage,
}

impl Default for Replay {
    fn default() -> Self {
        let analysis = Analysis::new();
        Self {
            changes: vec![(analysis.since(), analysis.state())],
            analysis,
            events: Vec::new(),
            late_sharper: LateSharper::default(),
            late_delays: Vec::new(),
            frames: 0,
            last_frame: None,
            gaps: Vec::new(),
            noise: [0; 256],
            image: RgbaImage::default(),
            geometry: None,
            scratch: RgbaImage::default(),
        }
    }
}

impl Replay {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds what happened at `now` and returns what got decided. Steps have to come in
    /// time order.
    pub fn step(&mut self, now: Duration, step: Step<'_>) -> Vec<Decision> {
        self.analysis.tick(now);
        self.note_change();
        // Decisions happen as time passes, before the next frame is looked at, so the
        // latest picture is still the one they were about.
        let mut decisions = self.decisions();
        match step {
            Step::Frame { frame, area } => self.frame(now, frame, area),
            Step::Pause => self.analysis.set_running(now, false),
            Step::Resume => self.analysis.set_running(now, true),
        }
        self.note_change();
        decisions.extend(self.decisions());
        decisions
    }

    /// The analysis image of the last frame the analysis took.
    pub fn latest_picture(&self) -> &RgbaImage {
        self.analysis.latest_picture()
    }

    /// When the latest picture last changed, which for a still one is when it showed up.
    pub fn changed_at(&self) -> Duration {
        self.analysis.changed_at()
    }

    /// The latest picture with the blocks that changed in it tinted: red where they
    /// counted, blue where they were left out as small spots. `None` if nothing changed.
    /// `replay --debug` saves these.
    pub fn debug_image(&self) -> Option<RgbaImage> {
        let (kept, dropped) = self.analysis.last_blocks();
        if !kept.contains(&true) && !dropped.contains(&true) {
            return None;
        }
        let mut image = self.analysis.latest_picture().clone();
        tint(&mut image, kept, 0);
        tint(&mut image, dropped, 2);
        Some(image)
    }

    /// Ends the capture at `end`, which may make a last decision, and sums everything up.
    pub fn finish(mut self, end: Duration) -> (ReplayReport, Vec<Decision>) {
        self.analysis.finish(end);
        self.note_change();
        let decisions = self.decisions();
        let report = ReplayReport {
            frames: self.frames,
            end,
            changes: self.changes,
            events: self.events,
            late_delays: self.late_delays,
            gaps: self.gaps,
            noise: self.noise,
        };
        (report, decisions)
    }

    fn decisions(&mut self) -> Vec<Decision> {
        let events = self.analysis.take_events();
        self.events.extend(&events);
        events
            .into_iter()
            .map(|event| Decision {
                event,
                picture: self.analysis.snapshot().clone(),
            })
            .collect()
    }

    fn frame(&mut self, now: Duration, frame: &BgraFrame, area: CropArea) {
        if let Some(last) = self.last_frame {
            self.gaps.push(now.saturating_sub(last));
        }
        self.last_frame = Some(now);
        self.frames += 1;

        let was_still = self.analysis.state() == AnalysisState::Still;
        self.analysis.push(frame, area, now);
        let still = self.analysis.state() == AnalysisState::Still;
        if let Some(delay) = self
            .analysis
            .late_sharper(&mut self.late_sharper, frame, area, now)
        {
            self.late_delays.push(delay);
        }

        // The analysis keeps its images to itself, so the replay makes its own copy to
        // measure. It costs a second shrink per frame, which only matters offline.
        analysis_image(frame, area, &mut self.scratch);
        let geometry = Some((frame.width(), frame.height(), area));
        if geometry == self.geometry && was_still && still {
            self.count_noise();
        }
        self.geometry = geometry;
        mem::swap(&mut self.image, &mut self.scratch);
    }

    fn count_noise(&mut self) {
        let before = self.image.pixels.as_chunks::<4>().0;
        let after = self.scratch.pixels.as_chunks::<4>().0;
        for (a, b) in before.iter().zip(after) {
            self.noise[usize::from(channel_change(a, b))] += 1;
        }
    }

    fn note_change(&mut self) {
        let state = self.analysis.state();
        if self.changes.last().map(|&(_, last)| last) != Some(state) {
            self.changes.push((self.analysis.since(), state));
        }
    }
}

/// Tints the blocks marked in `blocks` halfway towards full `channel`, so the picture still
/// shows through.
fn tint(image: &mut RgbaImage, blocks: &[bool], channel: usize) {
    let (width, height) = (image.width as usize, image.height as usize);
    let columns = block_columns(image.width);
    for (index, _) in blocks.iter().enumerate().filter(|(_, marked)| **marked) {
        let (left, top) = (index % columns * BLOCK_SIZE, index / columns * BLOCK_SIZE);
        for y in top..(top + BLOCK_SIZE).min(height) {
            for x in left..(left + BLOCK_SIZE).min(width) {
                let pixel = &mut image.pixels[(y * width + x) * 4..][..3];
                for (index, value) in pixel.iter_mut().enumerate() {
                    *value = if index == channel {
                        *value / 2 + 128
                    } else {
                        *value / 2
                    };
                }
            }
        }
    }
}

/// What a replayed capture did.
#[derive(Debug, Clone)]
pub struct ReplayReport {
    pub frames: usize,
    /// When the capture ended, counted from its start.
    pub end: Duration,
    /// Every state the analysis went through, with the time it began.
    pub changes: Vec<(Duration, AnalysisState)>,
    /// Every decision, in order.
    pub events: Vec<SlideEvent>,
    late_delays: Vec<Duration>,
    gaps: Vec<Duration>,
    noise: [u64; 256],
}

impl ReplayReport {
    pub fn count(&self, kind: SlideKind) -> usize {
        self.events
            .iter()
            .filter(|event| event.kind == kind)
            .count()
    }

    /// The most edits in a row without a new slide. A long run can mean that small
    /// changes, each too small for a new slide, added up to one.
    pub fn longest_edit_run(&self) -> usize {
        self.events
            .split(|event| event.kind == SlideKind::New)
            .map(|run| {
                run.iter()
                    .filter(|event| event.kind == SlideKind::Edit)
                    .count()
            })
            .max()
            .unwrap_or(0)
    }

    /// How long after its slide got decided each sharper frame came, in order. An edit
    /// decides the slide again.
    pub fn sharper_delays(&self) -> Vec<Duration> {
        let mut decided = Duration::ZERO;
        let mut delays = Vec::new();
        for event in &self.events {
            match event.kind {
                SlideKind::New | SlideKind::Edit => decided = event.at,
                SlideKind::Sharper => delays.push(event.at.saturating_sub(decided)),
            }
        }
        delays
    }

    /// For every decision whose wait for sharper frames ended before a frame came that
    /// would have replaced its picture, how long after the decision the first such frame
    /// came. If these are common, the wait is too short.
    pub fn late_sharper_delays(&self) -> &[Duration] {
        &self.late_delays
    }

    /// How many times the analysis entered `state`.
    pub fn times_in(&self, state: AnalysisState) -> usize {
        self.changes.iter().filter(|(_, s)| *s == state).count()
    }

    /// How long the analysis spent in `state` in total.
    pub fn time_in(&self, state: AnalysisState) -> Duration {
        let ends = self
            .changes
            .iter()
            .skip(1)
            .map(|&(at, _)| at)
            .chain([self.end]);
        self.changes
            .iter()
            .zip(ends)
            .filter(|((_, s), _)| *s == state)
            .map(|(&(start, _), end)| end.saturating_sub(start))
            .sum()
    }

    /// The gap between frames that `fraction` of all gaps are shorter than or equal to.
    pub fn gap_percentile(&self, fraction: f64) -> Option<Duration> {
        let mut gaps = self.gaps.clone();
        gaps.sort();
        let index = ((gaps.len() as f64 * fraction).ceil() as usize).checked_sub(1)?;
        gaps.get(index.min(gaps.len() - 1)).copied()
    }

    /// The biggest channel difference, out of 255, that `fraction` of the pixels of still
    /// frames stay at or under. This is the codec noise the change threshold has to clear.
    pub fn noise_percentile(&self, fraction: f64) -> Option<u8> {
        let total: u64 = self.noise.iter().sum();
        let wanted = (total as f64 * fraction).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (value, &count) in self.noise.iter().enumerate() {
            seen += count;
            if seen >= wanted {
                return Some(value as u8);
            }
        }
        None
    }

    /// How many pixel pairs the noise numbers come from.
    pub fn noise_samples(&self) -> u64 {
        self.noise.iter().sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::{Rng, blend, slide};

    const WHITE: [u8; 3] = [250, 250, 250];
    const INK: [u8; 3] = [30, 30, 60];

    fn at(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    fn page(lines: u32) -> BgraFrame {
        slide(640, 360, WHITE, INK, lines, 7).frame()
    }

    /// The frame the way a snapshot keeps it when it needs no shrinking.
    fn full_size(frame: &BgraFrame) -> RgbaImage {
        let mut picture = RgbaImage::default();
        frame.shrink_into(CropArea::WHOLE, 1, &mut picture);
        picture
    }

    /// A lecture in miniature: two slide changes, a pause in between, and a slide that
    /// shimmers like a video stream for a while.
    fn lecture() -> Vec<(Duration, Option<BgraFrame>, Option<Step<'static>>)> {
        let shimmering = slide(640, 360, WHITE, INK, 4, 7);
        let mut rng = Rng::new(21);
        let mut steps = vec![
            (at(0.0), Some(page(3)), None),
            (at(5.0), Some(page(4)), None),
            (at(8.0), None, Some(Step::Pause)),
            (at(20.0), None, Some(Step::Resume)),
        ];
        for step in 0..20 {
            let frame = shimmering.noisy_frame(3.0, 0.0, &mut rng);
            steps.push((at(20.25 + f64::from(step) * 0.25), Some(frame), None));
        }
        steps.push((at(30.0), Some(page(5)), None));
        steps
    }

    fn replay(steps: &[(Duration, Option<BgraFrame>, Option<Step<'static>>)]) -> ReplayReport {
        let mut replay = Replay::new();
        for (now, frame, step) in steps {
            let step = match (frame, step) {
                (Some(frame), _) => frame_step(frame),
                (None, Some(step)) => *step,
                (None, None) => continue,
            };
            replay.step(*now, step);
        }
        replay.finish(at(40.0)).0
    }

    #[test]
    fn replaying_twice_gives_the_same_story() {
        let steps = lecture();
        assert_eq!(replay(&steps).changes, replay(&steps).changes);
    }

    #[test]
    fn replay_matches_calling_the_analysis_directly() {
        let steps = lecture();
        let mut analysis = Analysis::new();
        let mut changes = vec![(analysis.since(), analysis.state())];
        let mut events = Vec::new();
        let mut note = |analysis: &mut Analysis| {
            if changes.last().map(|&(_, state)| state) != Some(analysis.state()) {
                changes.push((analysis.since(), analysis.state()));
            }
            events.extend(analysis.take_events());
        };
        for (now, frame, step) in &steps {
            analysis.tick(*now);
            note(&mut analysis);
            match (frame, step) {
                (Some(frame), _) => analysis.push(frame, CropArea::WHOLE, *now),
                (None, Some(Step::Pause)) => analysis.set_running(*now, false),
                (None, Some(Step::Resume)) => analysis.set_running(*now, true),
                _ => {}
            }
            note(&mut analysis);
        }
        analysis.finish(at(40.0));
        note(&mut analysis);

        let report = replay(&steps);
        assert_eq!(report.changes, changes);
        assert_eq!(report.events, events);
        assert_eq!(report.count(SlideKind::New), 3);
    }

    #[test]
    fn a_pause_stops_the_clock() {
        let report = replay(&lecture());
        let still = AnalysisState::Still;
        let changing = AnalysisState::Changing;
        let paused = AnalysisState::Paused;
        assert_eq!(
            report.changes,
            [
                (at(0.0), changing),
                (at(1.5), still),
                (at(5.0), changing),
                (at(6.5), still),
                (at(8.0), paused),
                // Still before the pause and nothing new after it.
                (at(20.0), still),
                (at(30.0), changing),
                (at(31.5), still),
            ]
        );
        assert_eq!(report.time_in(paused), at(12.0));
        assert_eq!(report.times_in(changing), 3);
    }

    #[test]
    fn codec_noise_is_measured_on_still_frames() {
        let report = replay(&lecture());
        // Noise of 3 levels per channel averages down to about 1.5 in the shrunk image.
        // The biggest of three channel differences then sits around 2-3 in the middle and
        // around 6 at the 99th percentile.
        let p50 = report.noise_percentile(0.5).unwrap();
        let p99 = report.noise_percentile(0.99).unwrap();
        assert!((1..=4).contains(&p50), "p50 {p50}");
        assert!((4..=9).contains(&p99), "p99 {p99}");
        assert!(report.noise_samples() > 0);
    }

    #[test]
    fn gaps_between_frames_are_counted() {
        let report = replay(&lecture());
        assert_eq!(report.frames, 23);
        assert_eq!(report.gap_percentile(0.5), Some(at(0.25)));
        assert_eq!(report.gap_percentile(1.0), Some(at(15.25)));
    }

    fn frame_step(frame: &BgraFrame) -> Step<'_> {
        Step::Frame {
            frame,
            area: CropArea::WHOLE,
        }
    }

    #[test]
    fn the_debug_image_shows_changed_blocks() {
        let mut replay = Replay::new();
        replay.step(at(0.0), frame_step(&page(3)));
        assert!(replay.debug_image().is_none());
        replay.step(at(5.0), frame_step(&page(4)));
        let image = replay.debug_image().unwrap();
        assert!(
            image
                .pixels
                .chunks(4)
                .any(|pixel| pixel[0] >= 128 && pixel[1] < 128)
        );
    }

    #[test]
    fn a_decision_comes_with_the_slide_at_full_size() {
        let (first, second) = (page(3), page(4));
        let mut replay = Replay::new();
        assert!(replay.step(at(0.0), frame_step(&first)).is_empty());
        // Slide 1 got decided at 1.5 s, before the second page came in.
        let decisions = replay.step(at(5.0), frame_step(&second));
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].event.number, 1);
        assert_eq!(decisions[0].picture, full_size(&first));

        let (report, decisions) = replay.finish(at(40.0));
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].picture, full_size(&second));
        assert_eq!(report.events.len(), 2);
    }

    #[test]
    fn a_sharper_frame_comes_with_the_new_picture() {
        let sharp = slide(640, 360, WHITE, INK, 4, 7);
        let mut replay = Replay::new();
        replay.step(at(0.0), frame_step(&sharp.blurred().frame()));
        // Slide 1 gets decided at 1.5 s, and the sharp frame comes 2 s later.
        let decisions = replay.step(at(3.5), frame_step(&sharp.frame()));
        let kinds: Vec<SlideKind> = decisions
            .iter()
            .map(|decision| decision.event.kind)
            .collect();
        assert_eq!(kinds, [SlideKind::New, SlideKind::Sharper]);
        assert_eq!(decisions[1].picture, full_size(&sharp.frame()));

        let (report, _) = replay.finish(at(10.0));
        assert_eq!(report.sharper_delays(), [at(2.0)]);
        assert!(report.late_sharper_delays().is_empty());
    }

    #[test]
    fn a_sharper_frame_after_the_window_counts_once_for_each_decision() {
        let first = slide(640, 360, WHITE, INK, 4, 7);
        let second = slide(640, 360, WHITE, INK, 5, 8);
        let mut replay = Replay::new();
        replay.step(at(0.0), frame_step(&first.blurred().frame()));
        // Slide 1 gets decided at 1.5 s, and sharper frames can take its place until 5.5 s.
        replay.step(at(8.0), frame_step(&first.frame()));
        replay.step(at(9.0), frame_step(&first.frame()));
        replay.step(at(12.0), frame_step(&second.blurred().frame()));
        // Slide 2 gets decided at 13.5 s.
        replay.step(at(22.0), frame_step(&second.frame()));

        let (report, _) = replay.finish(at(30.0));
        assert_eq!(report.count(SlideKind::Sharper), 0);
        assert_eq!(report.late_sharper_delays(), [at(6.5), at(8.5)]);
    }

    #[test]
    fn late_frames_are_measured_after_the_window_at_the_same_pace() {
        let sharp = slide(640, 360, WHITE, INK, 4, 7);
        let blurry = sharp.blurred();
        let halfway = blend(&blurry, &sharp, 0.5);
        let mut replay = Replay::new();
        replay.step(at(0.0), frame_step(&blurry.frame()));
        // Slide 1 gets decided at 1.5 s. This frame comes too soon after that to be
        // measured, and the next one like it gets taken, so it isn't late.
        replay.step(at(1.7), frame_step(&halfway.frame()));
        replay.step(at(2.0), frame_step(&halfway.frame()));
        // Sharper frames could come until 6.0 s. After that, frames still get measured at
        // most twice a second.
        replay.step(at(8.0), frame_step(&blurry.frame()));
        replay.step(at(8.25), frame_step(&sharp.frame()));
        replay.step(at(8.5), frame_step(&sharp.frame()));

        let (report, _) = replay.finish(at(10.0));
        assert_eq!(report.sharper_delays(), [at(0.5)]);
        assert_eq!(report.late_sharper_delays(), [at(7.0)]);
    }

    #[test]
    fn a_change_after_the_window_is_not_a_late_sharper_frame() {
        let before = slide(640, 360, WHITE, INK, 4, 7);
        // The same slide with one more line, and sharp this time.
        let after = slide(640, 360, WHITE, INK, 5, 7);
        let mut replay = Replay::new();
        replay.step(at(0.0), frame_step(&before.blurred().frame()));
        replay.step(at(8.0), frame_step(&after.frame()));

        let (report, _) = replay.finish(at(20.0));
        assert_eq!(report.events.len(), 2);
        assert!(report.late_sharper_delays().is_empty());
    }

    #[test]
    fn frames_during_a_pause_are_never_late() {
        let sharp = slide(640, 360, WHITE, INK, 4, 7);
        let blurry = sharp.blurred();
        let mut replay = Replay::new();
        replay.step(at(0.0), frame_step(&blend(&blurry, &sharp, 0.5).frame()));
        // Slide 1 gets decided at 1.5 s, and the last frame before the pause is blurrier.
        replay.step(at(8.0), frame_step(&blurry.frame()));
        replay.step(at(9.0), Step::Pause);
        replay.step(at(10.0), frame_step(&sharp.frame()));
        replay.step(at(12.0), Step::Resume);
        replay.step(at(13.0), frame_step(&sharp.frame()));

        let (report, _) = replay.finish(at(20.0));
        assert_eq!(report.late_sharper_delays(), [at(11.5)]);
    }

    #[test]
    fn the_end_of_a_recording_can_keep_the_last_slide() {
        let mut replay = Replay::new();
        replay.step(at(0.0), frame_step(&page(3)));
        replay.step(at(5.0), frame_step(&page(4)));
        let (report, decisions) = replay.finish(at(5.6));
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].event.at, at(5.6));
        assert_eq!(report.count(SlideKind::New), 2);
    }

    #[test]
    fn edit_runs_are_counted() {
        let event = |kind| SlideEvent {
            at: Duration::ZERO,
            changed_at: Duration::ZERO,
            number: 1,
            kind,
            after_geometry_change: false,
            blocks: 3,
        };
        let (new, edit) = (event(SlideKind::New), event(SlideKind::Edit));
        let sharper = event(SlideKind::Sharper);
        let report = ReplayReport {
            frames: 0,
            end: Duration::ZERO,
            changes: Vec::new(),
            events: vec![
                new, edit, sharper, sharper, edit, new, edit, edit, edit, new, sharper,
            ],
            late_delays: Vec::new(),
            gaps: Vec::new(),
            noise: [0; 256],
        };
        assert_eq!(report.count(SlideKind::Edit), 5);
        // Sharper frames between edits don't make the run longer.
        assert_eq!(report.longest_edit_run(), 3);
    }
}
