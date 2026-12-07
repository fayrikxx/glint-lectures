use std::time::Duration;

use crate::dump_format::{flag, number, parse_numbered};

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
