use std::time::Duration;

use crate::analysis::SETTLE_TIME;
use crate::dump_format::{flag, number, parse_numbered};
use crate::{SlideEvent, SlideKind};

/// Labels get placed by hand, from pictures, so one may sit up to this long after the
/// moment it marks.
pub const LATE_LABEL: Duration = Duration::from_millis(500);
/// How long after a label its decision may come: a slide gets decided a settle time after
/// it shows up, and the rest covers the capture's 250 ms tick with room to spare.
pub const DECISION_WAIT: Duration = SETTLE_TIME.saturating_add(Duration::from_secs(1));
/// The same at the very edge of the area. Player controls and captions show up there, so
/// changes at the edge are going to count only once they have stayed for 15 s.
pub const EDGE_WAIT: Duration = Duration::from_secs(16);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelKind {
    /// A different slide.
    Slide,
    /// Something added to the slide that was already there: a bullet, a drawing.
    Build,
    /// Back to a slide that was shown before.
    Revisit,
    /// From here to the next `IgnoreEnd` decisions count neither way: a video, another
    /// app, the screen share starting.
    IgnoreStart,
    IgnoreEnd,
}

/// One line of `labels.csv`: what showed up on screen and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Label {
    /// Since the recording started.
    pub time: Duration,
    pub kind: LabelKind,
    /// The content showed up at the very edge of the area.
    pub edge: bool,
}

impl Label {
    pub const HEADER: &str = "time_s,kind,edge,note";

    fn parse(line: &str) -> Result<Self, String> {
        // The note is free text and may have commas of its own.
        let mut fields = line.splitn(4, ',');
        let (Some(time), Some(kind), Some(edge)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err("expected time_s, kind and edge".to_string());
        };
        let time = Duration::try_from_secs_f64(number(time)?)
            .map_err(|_| format!("{time:?} isn't a time in seconds"))?;
        let kind = match kind.trim() {
            "slide" => LabelKind::Slide,
            "build" => LabelKind::Build,
            "revisit" => LabelKind::Revisit,
            "ignore_start" => LabelKind::IgnoreStart,
            "ignore_end" => LabelKind::IgnoreEnd,
            other => {
                return Err(format!(
                    "unknown kind {other:?}, expected slide, build, revisit, ignore_start \
                     or ignore_end"
                ));
            }
        };
        Ok(Self {
            time,
            kind,
            edge: flag(edge)?,
        })
    }
}

/// Reads `labels.csv`, the slide changes of a recording marked by hand:
///
/// ```text
/// time_s,kind,edge,note
/// 12.40,slide,0,
/// 15.10,build,0,third bullet
/// ```
///
/// `time_s` is when the content showed up, in seconds since the recording started. `kind`
/// is `slide`, `build` (something added to the same slide), `revisit` (back to a slide
/// shown before), or `ignore_start` and `ignore_end` around a part that shouldn't count,
/// like a video. `edge` is 1 when the content showed up at the very edge of the area. The
/// note is free text.
///
/// Lines don't have to be in order, so slides found later can go at the end. The labels
/// come back sorted by time. An ignored part left open runs to the end of the recording.
/// Errors say which line is wrong.
pub fn parse_labels(text: &str) -> Result<Vec<Label>, String> {
    // Excel and some editors start the file with a byte order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut labels = parse_numbered(text, Label::HEADER, Label::parse)?;
    labels.sort_by_key(|(_, label)| label.time);
    let mut ignoring = false;
    for (line, label) in &labels {
        match (label.kind, ignoring) {
            (LabelKind::IgnoreStart, true) => {
                return Err(format!(
                    "line {line}: ignore_start inside a part that is already ignored"
                ));
            }
            (LabelKind::IgnoreEnd, false) => {
                return Err(format!(
                    "line {line}: ignore_end without an ignore_start before it"
                ));
            }
            (LabelKind::IgnoreStart, false) => ignoring = true,
            (LabelKind::IgnoreEnd, true) => ignoring = false,
            _ => {}
        }
    }
    Ok(labels.into_iter().map(|(_, label)| label).collect())
}

/// How the decisions of a replayed recording compare with its labels.
#[derive(Debug, Clone, Default)]
pub struct Score {
    pub slides: usize,
    pub revisits: usize,
    pub builds: usize,
    /// How long the ignored parts lasted.
    pub ignored: Duration,
    /// How long the recording is without them.
    pub counted: Duration,
    /// Slide and revisit labels with the new slide decided for them.
    pub pairs: Vec<Pair>,
    /// Slide and revisit labels that got no decision.
    pub missed: Vec<Duration>,
    /// New slides decided where no label was.
    pub extras: Vec<Extra>,
    /// New slides decided on pictures from an ignored part. They count neither way.
    pub ignored_decisions: usize,
    /// Slide labels whose slide made it into the result in its last state.
    pub covered: usize,
    /// Of those, the slides where every build also got a picture before the next one.
    pub covered_strictly: usize,
}

/// A label and the new slide decided for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pair {
    pub label: Duration,
    pub decided: Duration,
    pub edge: bool,
}

impl Pair {
    /// Seconds from the label to the decision. Below zero for a label placed a bit late.
    pub fn delay(&self) -> f64 {
        self.decided.as_secs_f64() - self.label.as_secs_f64()
    }
}

/// A new slide decided where no label was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extra {
    pub decided: Duration,
    /// Its picture showed a slide that already got its decision, so it's a second copy.
    /// Otherwise it's a false one.
    pub duplicate: bool,
    /// It came right after a build.
    pub at_build: bool,
    /// The window size or the crop had just changed.
    pub after_resize: bool,
}

impl Score {
    /// How many labels should get a decision.
    pub fn labels(&self) -> usize {
        self.slides + self.revisits
    }

    /// The share of new slides decided that were right.
    pub fn precision(&self) -> Option<f64> {
        ratio(self.pairs.len(), self.pairs.len() + self.extras.len())
    }

    /// The share of labels that got their decision.
    pub fn recall(&self) -> Option<f64> {
        ratio(self.pairs.len(), self.labels())
    }

    /// Precision and recall in one number. Written this way it's also there when nothing
    /// got decided at all.
    pub fn f1(&self) -> Option<f64> {
        let pairs = 2 * self.pairs.len();
        ratio(pairs, pairs + self.extras.len() + self.missed.len())
    }

    /// Extras per hour of the recording, with the ignored parts left out.
    pub fn extras_per_hour(&self) -> Option<f64> {
        let hours = self.counted.as_secs_f64() / 3600.0;
        (hours > 0.0).then(|| self.extras.len() as f64 / hours)
    }

    /// The delay in seconds that `fraction` of the pairs stay at or under, out of the pairs
    /// with labels at the edge of the area or the others.
    pub fn delay(&self, fraction: f64, edge: bool) -> Option<f64> {
        let mut delays: Vec<f64> = self
            .pairs
            .iter()
            .filter(|pair| pair.edge == edge)
            .map(Pair::delay)
            .collect();
        delays.sort_by(f64::total_cmp);
        let index = ((delays.len() as f64 * fraction).ceil() as usize).checked_sub(1)?;
        delays.get(index.min(delays.len() - 1)).copied()
    }

    /// Adds the score of another recording, to sum several up: the counts add up and the
    /// delays go into one list, so no percentages get averaged.
    pub fn add(&mut self, other: &Score) {
        self.slides += other.slides;
        self.revisits += other.revisits;
        self.builds += other.builds;
        self.ignored += other.ignored;
        self.counted += other.counted;
        self.pairs.extend_from_slice(&other.pairs);
        self.missed.extend_from_slice(&other.missed);
        self.extras.extend_from_slice(&other.extras);
        self.ignored_decisions += other.ignored_decisions;
        self.covered += other.covered;
        self.covered_strictly += other.covered_strictly;
    }
}

/// Compares the decisions of a replayed recording with its labels. `end` is when the
/// recording ended.
///
/// Slide and revisit labels pair up with new slides one to one, in order: a label gets
/// the first new slide after the last pair that was decided between [`LATE_LABEL`] before
/// it and [`DECISION_WAIT`] after it, or [`EDGE_WAIT`] at the edge. Which slide a picture
/// shows goes by when it showed up instead, against labels moved back by `LATE_LABEL`.
///
/// A slide is covered when the final picture of some slide in the result showed up on it
/// after its last build. Each new slide starts a picture and each edit replaces the latest
/// one, so an edit that came with the next slide takes this slide's picture away. Strictly
/// covered also needs a picture after every build, before the next one.
///
/// Sharper frames are left out. They show the same slide as the decision before them, and
/// one that came in the last moments before the next slide would count for that one.
pub fn score(labels: &[Label], events: &[SlideEvent], end: Duration) -> Score {
    let mut labels = labels.to_vec();
    labels.sort_by_key(|label| label.time);
    let mut events: Vec<SlideEvent> = events
        .iter()
        .filter(|event| event.kind != SlideKind::Sharper)
        .copied()
        .collect();
    events.sort_by_key(|event| event.at);

    let ignored = ignored_parts(&labels);
    let stretches = stretches(&labels);
    let ignored_time = ignored
        .iter()
        .map(|&(start, stop)| stop.unwrap_or(end).saturating_sub(start))
        .sum();
    let count = |kind| labels.iter().filter(|label| label.kind == kind).count();
    let mut score = Score {
        slides: count(LabelKind::Slide),
        revisits: count(LabelKind::Revisit),
        builds: count(LabelKind::Build),
        ignored: ignored_time,
        counted: end.saturating_sub(ignored_time),
        ..Score::default()
    };

    let decided: Vec<&SlideEvent> = events
        .iter()
        .filter(|event| event.kind == SlideKind::New)
        .collect();
    let mut taken = vec![false; decided.len()];
    let mut paired = vec![false; labels.len()];
    let mut next = 0;
    for (index, label) in labels.iter().enumerate() {
        if !shows_a_slide(label.kind) {
            continue;
        }
        let (from, to) = window(label);
        // Decisions before the window stay unpaired: the labels after this one are later.
        let first = next + decided[next..].partition_point(|event| event.at < from);
        match decided.get(first) {
            Some(event) if event.at <= to => {
                taken[first] = true;
                paired[index] = true;
                next = first + 1;
                score.pairs.push(Pair {
                    label: label.time,
                    decided: event.at,
                    edge: label.edge,
                });
            }
            _ => score.missed.push(label.time),
        }
    }

    for (event, _) in decided.iter().zip(&taken).filter(|(_, taken)| !**taken) {
        let shown = event.changed_at;
        if ignored
            .iter()
            .any(|&(start, stop)| shows(start, stop, shown))
        {
            score.ignored_decisions += 1;
            continue;
        }
        let duplicate = stretches
            .iter()
            .any(|stretch| paired[stretch.label] && shows(stretch.start, stretch.stop, shown));
        let at_build = labels.iter().any(|label| {
            let (from, to) = window(label);
            label.kind == LabelKind::Build && (from..=to).contains(&event.at)
        });
        score.extras.push(Extra {
            decided: event.at,
            duplicate,
            at_build,
            after_resize: event.after_geometry_change,
        });
    }

    let mut finals = Vec::new();
    for event in &events {
        match (event.kind, finals.last_mut()) {
            (SlideKind::Edit, Some(last)) => *last = event.changed_at,
            _ => finals.push(event.changed_at),
        }
    }
    for stretch in &stretches {
        if labels[stretch.label].kind != LabelKind::Slide {
            continue;
        }
        let builds: Vec<Duration> = labels
            .iter()
            .filter(|label| {
                label.kind == LabelKind::Build
                    && label.time >= stretch.start
                    && stretch.stop.is_none_or(|stop| label.time < stop)
            })
            .map(|label| label.time)
            .collect();
        let last_state = builds.last().copied().unwrap_or(stretch.start);
        if !finals
            .iter()
            .any(|&shown| shows(last_state, stretch.stop, shown))
        {
            continue;
        }
        score.covered += 1;
        let every_build_seen = builds.iter().enumerate().all(|(index, &build)| {
            let stop = builds.get(index + 1).copied().or(stretch.stop);
            events
                .iter()
                .any(|event| shows(build, stop, event.changed_at))
        });
        if every_build_seen {
            score.covered_strictly += 1;
        }
    }
    score
}

/// What's on screen from a slide or revisit label to the next label that changes it.
struct Stretch {
    /// Where the slide or revisit label is in the sorted labels.
    label: usize,
    start: Duration,
    /// `None` runs to the end of the recording.
    stop: Option<Duration>,
}

fn stretches(labels: &[Label]) -> Vec<Stretch> {
    labels
        .iter()
        .enumerate()
        .filter(|(_, label)| shows_a_slide(label.kind))
        .map(|(index, label)| Stretch {
            label: index,
            start: label.time,
            stop: labels[index + 1..]
                .iter()
                .find(|next| shows_a_slide(next.kind) || next.kind == LabelKind::IgnoreStart)
                .map(|next| next.time),
        })
        .collect()
}

/// The ignored parts as start and stop. A stop of `None` runs to the end of the recording.
fn ignored_parts(labels: &[Label]) -> Vec<(Duration, Option<Duration>)> {
    let mut parts = Vec::new();
    let mut open = None;
    for label in labels {
        match label.kind {
            LabelKind::IgnoreStart => {
                open.get_or_insert(label.time);
            }
            LabelKind::IgnoreEnd => {
                if let Some(start) = open.take() {
                    parts.push((start, Some(label.time)));
                }
            }
            _ => {}
        }
    }
    parts.extend(open.map(|start| (start, None)));
    parts
}

fn shows_a_slide(kind: LabelKind) -> bool {
    matches!(kind, LabelKind::Slide | LabelKind::Revisit)
}

/// When a decision for this label can come.
fn window(label: &Label) -> (Duration, Duration) {
    let wait = if label.edge { EDGE_WAIT } else { DECISION_WAIT };
    (
        label.time.saturating_sub(LATE_LABEL),
        label.time.saturating_add(wait),
    )
}

/// Whether a picture that showed up at `shown` was on screen between labels at `start` and
/// `stop`.
fn shows(start: Duration, stop: Option<Duration>, shown: Duration) -> bool {
    shown >= start.saturating_sub(LATE_LABEL)
        && stop.is_none_or(|stop| shown < stop.saturating_sub(LATE_LABEL))
}

fn ratio(part: usize, whole: usize) -> Option<f64> {
    (whole > 0).then(|| part as f64 / whole as f64)
}

#[cfg(test)]
mod tests {
    use super::LabelKind::{Build, IgnoreEnd, IgnoreStart, Slide};
    use super::*;
    use crate::CropArea;
    use crate::SlideKind::{Edit, New, Sharper};
    use crate::replay::{Replay, Step};
    use crate::synth::{self, Rng};

    fn at(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    fn label(seconds: f64, kind: LabelKind) -> Label {
        Label {
            time: at(seconds),
            kind,
            edge: false,
        }
    }

    fn labels(list: &[(f64, LabelKind)]) -> Vec<Label> {
        list.iter()
            .map(|&(seconds, kind)| label(seconds, kind))
            .collect()
    }

    fn event(kind: SlideKind, shown: f64, decided: f64) -> SlideEvent {
        SlideEvent {
            at: at(decided),
            changed_at: at(shown),
            number: 0,
            kind,
            after_geometry_change: false,
            blocks: 20,
        }
    }

    /// A new slide that showed up at `shown` and got decided a settle time later.
    fn new(shown: f64) -> SlideEvent {
        event(New, shown, shown + 1.5)
    }

    fn edit(shown: f64) -> SlideEvent {
        event(Edit, shown, shown + 1.5)
    }

    fn file(lines: &[&str]) -> String {
        let mut text = format!("{}\n", Label::HEADER);
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        text
    }

    #[test]
    fn labels_of_every_kind_are_read() {
        let text = format!(
            "\u{feff}{}",
            file(&[
                "0.00,slide,0,12 blocks",
                "",
                "3.5,build,0,",
                "10,revisit,1,back to the first one, with the title",
                "20,ignore_start,0,video",
                "50,ignore_end,0",
            ])
        );
        let mut revisit = label(10.0, LabelKind::Revisit);
        revisit.edge = true;
        assert_eq!(
            parse_labels(&text).unwrap(),
            [
                label(0.0, LabelKind::Slide),
                label(3.5, LabelKind::Build),
                revisit,
                label(20.0, LabelKind::IgnoreStart),
                label(50.0, LabelKind::IgnoreEnd),
            ]
        );
    }

    #[test]
    fn labels_added_at_the_end_get_sorted() {
        let text = file(&["0,slide,0,", "20,slide,0,", "10,slide,0,found in the strip"]);
        let times: Vec<Duration> = parse_labels(&text)
            .unwrap()
            .iter()
            .map(|label| label.time)
            .collect();
        assert_eq!(times, [at(0.0), at(10.0), at(20.0)]);
    }

    #[test]
    fn a_broken_label_names_its_line() {
        let err = parse_labels("0,slide,0,\n").unwrap_err();
        assert!(err.starts_with("line 1:"), "{err}");

        for (broken, what) in [
            ("5,slid,0,", "slid"),
            ("-1,slide,0,", "-1"),
            ("five,slide,0,", "five"),
            ("5,slide,2,", "2"),
            ("5,slide", "edge"),
        ] {
            let err = parse_labels(&file(&["0,slide,0,", broken])).unwrap_err();
            assert!(err.starts_with("line 3:"), "{err}");
            assert!(err.contains(what), "{err}");
        }
    }

    #[test]
    fn ignored_parts_have_to_pair_up() {
        let err = parse_labels(&file(&["0,slide,0,", "10,ignore_end,0,"])).unwrap_err();
        assert!(err.starts_with("line 3:"), "{err}");

        let twice = file(&["10,ignore_start,0,", "20,ignore_start,0,"]);
        let err = parse_labels(&twice).unwrap_err();
        assert!(err.starts_with("line 3:"), "{err}");

        // The end written first is fine: it pairs up once the lines are sorted.
        let reversed = file(&["30,ignore_end,0,", "10,ignore_start,0,"]);
        assert_eq!(parse_labels(&reversed).unwrap().len(), 2);

        let open = file(&["10,ignore_start,0,"]);
        assert_eq!(parse_labels(&open).unwrap().len(), 1);
    }

    #[test]
    fn decisions_right_after_their_labels_all_pair_up() {
        let labels = labels(&[(0.0, Slide), (10.0, Slide), (20.0, Slide)]);
        let score = score(&labels, &[new(0.0), new(10.0), new(20.0)], at(30.0));
        assert_eq!(score.pairs.len(), 3);
        assert!(score.missed.is_empty() && score.extras.is_empty());
        assert_eq!(score.delay(0.5, false), Some(1.5));
        assert_eq!(score.delay(1.0, false), Some(1.5));
        assert_eq!((score.precision(), score.recall()), (Some(1.0), Some(1.0)));
        assert_eq!(score.f1(), Some(1.0));
    }

    #[test]
    fn the_window_runs_from_half_a_second_before_to_a_second_past_settling() {
        let labels = labels(&[(10.0, Slide), (30.0, Slide)]);
        let inside = score(
            &labels,
            &[event(New, 8.0, 9.5), event(New, 31.0, 32.5)],
            at(40.0),
        );
        assert_eq!(inside.pairs.len(), 2);

        let outside = score(
            &labels,
            &[event(New, 7.9, 9.4), event(New, 31.1, 32.6)],
            at(40.0),
        );
        assert!(outside.pairs.is_empty());
        assert_eq!(outside.missed, [at(10.0), at(30.0)]);
        assert_eq!(outside.extras.len(), 2);
        assert!(outside.extras.iter().all(|extra| !extra.duplicate));
        assert_eq!(outside.f1(), Some(0.0));
    }

    #[test]
    fn pairs_keep_their_order() {
        let labels = labels(&[(10.0, Slide), (11.0, Slide)]);
        let score = score(
            &labels,
            &[event(New, 10.0, 11.4), event(New, 11.1, 12.6)],
            at(20.0),
        );
        let pairs: Vec<(Duration, Duration)> = score
            .pairs
            .iter()
            .map(|pair| (pair.label, pair.decided))
            .collect();
        assert_eq!(pairs, [(at(10.0), at(11.4)), (at(11.0), at(12.6))]);
    }

    #[test]
    fn builds_that_made_new_slides_are_duplicates() {
        let labels = labels(&[(0.0, Slide), (3.0, Build), (6.0, Build), (9.0, Slide)]);
        let score = score(&labels, &[new(0.0), new(3.0), new(6.0), new(9.0)], at(20.0));
        assert_eq!((score.slides, score.builds), (2, 2));
        assert_eq!(score.pairs.len(), 2);
        assert_eq!(score.extras.len(), 2);
        assert!(
            score
                .extras
                .iter()
                .all(|extra| extra.duplicate && extra.at_build)
        );
    }

    #[test]
    fn labels_at_the_edge_wait_longer() {
        let mut edge = label(10.0, Slide);
        edge.edge = true;
        let late = [event(New, 23.5, 25.0)];
        let waited = score(&[edge], &late, at(40.0));
        assert_eq!(waited.delay(0.5, true), Some(15.0));
        assert_eq!(waited.delay(0.5, false), None);

        let missed = score(&[label(10.0, Slide)], &late, at(40.0));
        assert_eq!(missed.missed, [at(10.0)]);
        assert_eq!(missed.extras.len(), 1);
        assert!(!missed.extras[0].duplicate);
    }

    #[test]
    fn an_extra_is_a_duplicate_only_where_its_slide_got_a_pair() {
        let labels = labels(&[(5.0, Slide), (20.0, Slide)]);
        let events = [
            // Before the first label.
            event(New, 1.5, 3.0),
            new(5.0),
            // The same slide once more.
            new(10.0),
            // Too late for the label at 20 s.
            event(New, 28.5, 30.0),
        ];
        let score = score(&labels, &events, at(40.0));
        assert_eq!(score.missed, [at(20.0)]);
        let extras: Vec<(Duration, bool)> = score
            .extras
            .iter()
            .map(|extra| (extra.decided, extra.duplicate))
            .collect();
        assert_eq!(
            extras,
            [(at(3.0), false), (at(11.5), true), (at(30.0), false)]
        );
    }

    #[test]
    fn an_extra_right_after_a_resize_is_marked() {
        let mut resized = new(10.0);
        resized.after_geometry_change = true;
        let score = score(&labels(&[(0.0, Slide)]), &[new(0.0), resized], at(20.0));
        assert_eq!(score.extras.len(), 1);
        assert!(score.extras[0].after_resize && score.extras[0].duplicate);
        assert!(!score.extras[0].at_build);
    }

    #[test]
    fn decisions_inside_ignored_parts_count_neither_way() {
        let labels = labels(&[
            (0.0, Slide),
            (30.0, IgnoreStart),
            (60.0, IgnoreEnd),
            (60.0, Slide),
        ]);
        let score = score(&labels, &[new(0.0), new(40.0), new(60.0)], at(120.0));
        assert_eq!(score.pairs.len(), 2);
        assert!(score.extras.is_empty());
        assert_eq!(score.ignored_decisions, 1);
        assert_eq!((score.ignored, score.counted), (at(30.0), at(90.0)));
    }

    #[test]
    fn an_ignored_part_left_open_runs_to_the_end() {
        let labels = labels(&[(0.0, Slide), (1800.0, IgnoreStart)]);
        let score = score(&labels, &[new(0.0), new(100.0), new(2000.0)], at(3600.0));
        assert_eq!(score.ignored_decisions, 1);
        assert_eq!(score.counted, at(1800.0));
        // One extra in the half hour that counts.
        assert_eq!(score.extras.len(), 1);
        assert_eq!(score.extras_per_hour(), Some(2.0));
    }

    #[test]
    fn scores_add_up() {
        let first = score(&labels(&[(0.0, Slide)]), &[new(0.0), new(10.0)], at(60.0));
        let second = score(
            &labels(&[(0.0, Slide), (10.0, Slide), (20.0, Slide)]),
            &[event(New, 0.0, 2.0), event(New, 10.0, 12.0)],
            at(60.0),
        );
        let mut total = Score::default();
        total.add(&first);
        total.add(&second);
        assert_eq!(total.slides, 4);
        assert_eq!(
            (total.pairs.len(), total.missed.len(), total.extras.len()),
            (3, 1, 1)
        );
        assert_eq!(total.counted, at(120.0));
        // The delays went into one list: 1.5, 2 and 2 s.
        assert_eq!(total.delay(0.5, false), Some(2.0));
        assert_eq!(total.f1(), Some(0.75));
    }

    /// A slide at 0 s with builds at 3 and 6 s, then the next slide at 9 s.
    fn slide_with_builds() -> Vec<Label> {
        labels(&[(0.0, Slide), (3.0, Build), (6.0, Build), (9.0, Slide)])
    }

    #[test]
    fn a_slide_with_an_edit_after_every_build_is_covered_both_ways() {
        let events = [new(0.0), edit(3.0), edit(6.0), new(9.0)];
        let score = score(&slide_with_builds(), &events, at(20.0));
        assert_eq!((score.covered, score.covered_strictly), (2, 2));
        assert!(score.extras.is_empty());
    }

    #[test]
    fn missing_the_last_build_leaves_the_slide_uncovered() {
        let events = [new(0.0), edit(3.0), new(9.0)];
        let score = score(&slide_with_builds(), &events, at(20.0));
        assert_eq!((score.covered, score.covered_strictly), (1, 1));
    }

    #[test]
    fn missing_a_build_in_the_middle_only_fails_the_strict_count() {
        let events = [new(0.0), edit(6.0), new(9.0)];
        let score = score(&slide_with_builds(), &events, at(20.0));
        assert_eq!((score.covered, score.covered_strictly), (2, 1));
    }

    #[test]
    fn sharper_frames_count_for_nothing() {
        // Neither the build at 6 s nor the second slide got a decision. Taken for pictures,
        // the sharper frames would cover both.
        let sharper = |seconds| event(Sharper, seconds, seconds);
        let events = [new(0.0), edit(3.0), sharper(6.5), sharper(8.7)];
        let score = score(&slide_with_builds(), &events, at(20.0));
        assert_eq!(score.missed, [at(9.0)]);
        assert!(score.extras.is_empty());
        assert_eq!((score.covered, score.covered_strictly), (0, 0));
    }

    #[test]
    fn a_slide_change_taken_for_an_edit_takes_the_slide_before_away() {
        let labels = labels(&[(0.0, Slide), (10.0, Slide)]);
        let score = score(&labels, &[new(0.0), edit(10.0)], at(20.0));
        assert_eq!(score.missed, [at(10.0)]);
        // There is one picture in the result, and it shows the second slide.
        assert_eq!(score.covered, 1);
    }

    #[test]
    fn a_picture_from_an_ignored_part_matters_only_if_it_replaced_one() {
        let labels = labels(&[
            (0.0, Slide),
            (10.0, IgnoreStart),
            (40.0, IgnoreEnd),
            (40.0, Slide),
        ]);
        let separate = score(&labels, &[new(0.0), new(20.0), new(40.0)], at(60.0));
        assert_eq!((separate.covered, separate.ignored_decisions), (2, 1));
        // An edit during the video swapped the first slide's picture for a frame of it.
        let replaced = score(&labels, &[new(0.0), edit(20.0), new(40.0)], at(60.0));
        assert_eq!(replaced.covered, 1);
    }

    #[test]
    fn a_label_placed_a_bit_late_changes_nothing() {
        let labels = labels(&[(0.0, Slide), (5.3, Build), (10.3, Slide)]);
        let score = score(&labels, &[new(0.0), edit(5.0), new(10.0)], at(20.0));
        assert_eq!(score.pairs.len(), 2);
        assert_eq!((score.covered, score.covered_strictly), (2, 2));
    }

    #[test]
    fn a_synthetic_lecture_scores_perfectly_against_its_own_labels() {
        let (white, ink) = ([250, 250, 250], [30, 30, 60]);
        let first = synth::slide(1280, 720, white, ink, 4, 7);
        let second = synth::slide(1280, 720, white, ink, 4, 9);
        let mut edited = second.clone();
        edited.text_line(900, 500, 120, 26, ink, &mut Rng::new(3));

        let mut replay = Replay::new();
        for (seconds, canvas) in [(0.0, &first), (10.0, &second), (20.0, &edited)] {
            let frame = canvas.frame();
            let step = Step::Frame {
                frame: &frame,
                area: CropArea::WHOLE,
            };
            replay.step(at(seconds), step);
        }
        let (report, _) = replay.finish(at(30.0));
        let text = file(&["0,slide,0,", "10,slide,0,", "20,build,0,a word"]);

        let score = score(&parse_labels(&text).unwrap(), &report.events, report.end);
        assert_eq!(score.pairs.len(), 2);
        assert!(score.missed.is_empty() && score.extras.is_empty());
        assert_eq!((score.covered, score.covered_strictly), (2, 2));
        assert_eq!(score.delay(1.0, false), Some(1.5));
    }
}
