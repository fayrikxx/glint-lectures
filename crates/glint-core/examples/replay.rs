use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use glint_core::dump_format::{self, Event, FrameRow};
use glint_core::eval::{self, Label, Score};
use glint_core::replay::{Decision, Replay, ReplayReport, Step};
use glint_core::{AnalysisState, BgraFrame, RgbaImage, SlideKind};

/// The strip gets a picture every this many milliseconds of the recording.
const STRIP_EVERY_MS: u64 = 5000;

/// Runs a capture recorded with `GLINT_DUMP_DIR` through the same analysis the app uses
/// and prints numbers about it, nothing that was on screen. Every frame gets shrunk
/// twice, so run it in release:
///
/// `cargo run -p glint-core --example replay --release -- <recording> [--debug]`
///
/// With a `labels.csv` next to the recording, the decisions also get scored against it:
/// missed slides, extra ones, delay and coverage. Its format is described on
/// `glint_core::eval::parse_labels`.
///
/// Given a folder of recordings, it replays them one by one and prints a table with a row
/// for each, then sums for every app with two or more labeled recordings and for all of
/// them. The app is the letters a folder name starts with: `zoom-1` and `zoom-2` are both
/// `zoom`.
///
/// It also writes into `_out` in the recording, in place of what an earlier run wrote:
/// - `report.csv`: the same numbers;
/// - `score.txt`: the score, when there are labels;
/// - `candidates.csv`: every decision in the format of `labels.csv`, as a start for labeling;
/// - `slides\`: the slide at full size after every decision, and after every sharper frame
///   that replaced it;
/// - `strip\`: the picture at every 5 s mark when it changed, named with when it showed up,
///   to look for slides the analysis missed;
/// - with `--debug`, `debug\`: every frame that changed, with the changed blocks tinted.
fn main() -> ExitCode {
    let mut path = None;
    let mut debug = false;
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--debug" => debug = true,
            _ => path = Some(PathBuf::from(arg)),
        }
    }
    let Some(path) = path else {
        eprintln!("usage: replay <recording or folder of recordings> [--debug]");
        return ExitCode::FAILURE;
    };
    if !path.join("frames.csv").is_file() {
        return replay_all(&path, debug);
    }
    match run(&path, debug) {
        Ok(replayed) => {
            print_report(&replayed.report, replayed.dropped);
            if let Some(score) = &replayed.score {
                print!("\n{}", score_text(score));
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("replay failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Replays the recordings in `folder` in the order of their names and sums them up.
/// One that fails is skipped, and the others still run.
fn replay_all(folder: &Path, debug: bool) -> ExitCode {
    let recordings = match recordings_in(folder) {
        Ok(recordings) => recordings,
        Err(err) => {
            eprintln!("replay failed: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut done = Vec::new();
    for (name, recording) in &recordings {
        match run(recording, debug) {
            Ok(replayed) => {
                println!(
                    "{name}: {} frames, {}, {}",
                    replayed.report.frames,
                    plural(replayed.report.count(SlideKind::New), "slide"),
                    plural(replayed.report.count(SlideKind::Edit), "edit"),
                );
                done.push((name.clone(), replayed));
            }
            Err(err) => eprintln!("{name}: replay failed: {err}"),
        }
    }
    if !done.is_empty() {
        println!();
        print_summary(&done);
    }
    let failed = recordings.len() - done.len();
    if failed > 0 {
        eprintln!("{failed} of {} recordings failed", recordings.len());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// The folders in `folder` that hold a recording, with their names, sorted by name.
fn recordings_in(folder: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let fail = |err: io::Error| format!("{}: {err}", folder.display());
    let mut recordings = Vec::new();
    for entry in fs::read_dir(folder).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        let path = entry.path();
        if path.join("frames.csv").is_file() {
            recordings.push((entry.file_name().to_string_lossy().into_owned(), path));
        }
    }
    if recordings.is_empty() {
        return Err(format!(
            "{} has no frames.csv, and none of the folders in it has one",
            folder.display()
        ));
    }
    recordings.sort();
    Ok(recordings)
}

/// What replaying one recording gave.
struct Replayed {
    report: ReplayReport,
    dropped: usize,
    /// `None` without `labels.csv`.
    score: Option<Score>,
}

fn run(recording: &Path, debug: bool) -> Result<Replayed, String> {
    let frames = dump_format::parse_frames(&read(&recording.join("frames.csv"))?)
        .map_err(|err| format!("frames.csv, {err}"))?;
    let events = dump_format::parse_events(&read(&recording.join("events.csv"))?)
        .map_err(|err| format!("events.csv, {err}"))?;
    // Read before the replay, which takes a while, so a typo in them stops it right away.
    let labels = read_labels(recording)?;
    let out = recording.join("_out");
    for dir in ["slides", "strip", "debug"] {
        // Pictures left from an earlier run would mix with this one's.
        let dir = out.join(dir);
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
        }
    }
    for dir in ["slides", "strip"]
        .into_iter()
        .chain(debug.then_some("debug"))
    {
        let dir = out.join(dir);
        fs::create_dir_all(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    }
    // Recordings made before the end row existed end with their last frame or event.
    let last_ms = frames
        .iter()
        .map(|row| row.ms)
        .chain(events.iter().map(|event| event.ms));
    let end_ms = events
        .iter()
        .find(|event| event.event == Event::End)
        .map(|event| event.ms)
        .unwrap_or_else(|| last_ms.max().unwrap_or(0));

    let mut replay = Replay::new();
    let mut decided = Decided::new(out.join("slides"));
    let mut strip = Strip::new(out.join("strip"));
    let mut events = events.into_iter().peekable();
    let mut dropped = 0;
    let mut now_ms = 0;
    for row in &frames {
        // The analysis thread pauses or resumes before it looks at a frame that came at
        // the same time, so events go first.
        while let Some(event) = events.next_if(|event| event.ms <= row.ms) {
            if let Some(step) = step_for(event.event) {
                decided.save(&replay.step(Duration::from_millis(event.ms), step))?;
            }
        }
        strip.catch_up(row.ms, replay.latest_picture(), replay.changed_at())?;
        now_ms = row.ms;
        if !row.saved {
            dropped += 1;
            continue;
        }
        let frame = load(recording, row)?;
        let area = row.area;
        let step = Step::Frame {
            frame: &frame,
            area,
        };
        decided.save(&replay.step(Duration::from_millis(row.ms), step))?;
        if debug && let Some(image) = replay.debug_image() {
            save_png(&out.join("debug").join(row.image_name()), &image)?;
        }
    }
    for event in events {
        now_ms = now_ms.max(event.ms);
        if let Some(step) = step_for(event.event) {
            decided.save(&replay.step(Duration::from_millis(event.ms), step))?;
        }
    }

    let (report, last) = replay.finish(Duration::from_millis(end_ms.max(now_ms)));
    decided.save(&last)?;
    write(&out.join("candidates.csv"), &decided.candidates)?;

    let score = labels.map(|labels| {
        if let Some(late) = labels.iter().rev().find(|label| label.time > report.end) {
            eprintln!(
                "{}: labels.csv has a label at {:.1} s, after the recording ended at {:.1} s",
                recording.display(),
                late.time.as_secs_f64(),
                report.end.as_secs_f64(),
            );
        }
        eval::score(&labels, &report.events, report.end)
    });
    let score_file = out.join("score.txt");
    match &score {
        Some(score) => write(&score_file, &score_text(score))?,
        // A score from before the labels were taken away would look current.
        None if score_file.exists() => fs::remove_file(&score_file)
            .map_err(|err| format!("{}: {err}", score_file.display()))?,
        None => {}
    }
    write_report(&out.join("report.csv"), &report, dropped, score.as_ref())?;
    Ok(Replayed {
        report,
        dropped,
        score,
    })
}

/// The labels next to the recording, if it has any.
fn read_labels(recording: &Path) -> Result<Option<Vec<Label>>, String> {
    let path = recording.join("labels.csv");
    if !path.is_file() {
        return Ok(None);
    }
    eval::parse_labels(&read(&path)?)
        .map(Some)
        .map_err(|err| format!("labels.csv, {err}"))
}

fn step_for(event: Event) -> Option<Step<'static>> {
    match event {
        Event::Pause => Some(Step::Pause),
        Event::Resume => Some(Step::Resume),
        Event::End => None,
    }
}

/// Saves the picture of every decision and collects them as `candidates.csv`: the same
/// format as `labels.csv`, timed when the slide showed up, which is what labels mark.
struct Decided {
    dir: PathBuf,
    count: usize,
    candidates: String,
}

impl Decided {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            count: 0,
            candidates: format!("{}\n", Label::HEADER),
        }
    }

    fn save(&mut self, decisions: &[Decision]) -> Result<(), String> {
        for decision in decisions {
            let event = decision.event;
            self.count += 1;
            let (name, label) = match event.kind {
                SlideKind::New => ("new", Some("slide")),
                SlideKind::Edit => ("edit", Some("build")),
                // Still the same slide, so there's nothing new to label.
                SlideKind::Sharper => ("sharper", None),
            };
            let seconds = event.changed_at.as_secs_f64();
            let file = format!("{:04}-{name}-{seconds:.1}s.png", self.count);
            save_png(&self.dir.join(file), &decision.picture)?;
            let Some(label) = label else {
                continue;
            };
            let resize = if event.after_geometry_change {
                " after resize"
            } else {
                ""
            };
            self.candidates.push_str(&format!(
                "{seconds:.2},{label},0,{} blocks{resize}\n",
                event.blocks
            ));
        }
        Ok(())
    }
}

/// Saves the latest picture at every mark of the recording's time, but only when it
/// changed, so slides the analysis missed can be found by looking through them. The file
/// name says when the picture showed up, which is the time to label it with.
struct Strip {
    dir: PathBuf,
    next_ms: u64,
    /// When the picture saved last showed up. Codec noise alone doesn't move it.
    last: Option<Duration>,
}

impl Strip {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            next_ms: STRIP_EVERY_MS,
            last: None,
        }
    }

    /// Saves the marks up to `now_ms`. `picture` is the last frame before now, which is
    /// also the last one at or before each of those marks, and it showed up at `shown`.
    fn catch_up(
        &mut self,
        now_ms: u64,
        picture: &RgbaImage,
        shown: Duration,
    ) -> Result<(), String> {
        while self.next_ms <= now_ms {
            if picture.width > 0 && self.last != Some(shown) {
                let file = format!(
                    "{:05}s-appeared-{:.1}s.png",
                    self.next_ms / 1000,
                    shown.as_secs_f64()
                );
                save_png(&self.dir.join(file), picture)?;
                self.last = Some(shown);
            }
            self.next_ms += STRIP_EVERY_MS;
        }
        Ok(())
    }
}

/// Reads a frame's PNG. A recording that only kept the crop area gets the area put back
/// into a window-sized frame, so the analysis sees what it saw live.
fn load(recording: &Path, row: &FrameRow) -> Result<BgraFrame, String> {
    let name = row.image_name();
    let file = File::open(recording.join(&name)).map_err(|err| format!("{name}: {err}"))?;
    let mut reader = png::Decoder::new(BufReader::new(file))
        .read_info()
        .map_err(|err| format!("{name}: {err}"))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| format!("{name} is too big"))?;
    let mut rgb = vec![0; size];
    let info = reader
        .next_frame(&mut rgb)
        .map_err(|err| format!("{name}: {err}"))?;
    if (info.color_type, info.bit_depth) != (png::ColorType::Rgb, png::BitDepth::Eight) {
        return Err(format!("{name} isn't an 8-bit RGB image"));
    }
    rgb.truncate(info.buffer_size());

    let image = dump_format::from_rgb(info.width, info.height, &rgb)
        .ok_or_else(|| format!("{name} has fewer pixels than its size says"))?;
    if (image.width(), image.height()) == (row.width, row.height) {
        return Ok(image);
    }
    dump_format::place_in_window(&image, row.width, row.height, row.area)
        .ok_or_else(|| format!("{name} doesn't match the area in frames.csv"))
}

fn save_png(path: &Path, image: &RgbaImage) -> Result<(), String> {
    let fail = |err: png::EncodingError| format!("{}: {err}", path.display());
    let file = File::create(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(fail)?;
    writer.write_image_data(&image.pixels).map_err(fail)?;
    writer.finish().map_err(fail)
}

fn print_report(report: &ReplayReport, dropped: usize) {
    let seconds = |time: Duration| time.as_secs_f64();
    println!(
        "frames: {} ({dropped} dropped while recording)",
        report.frames
    );
    println!("length: {:.1} s", seconds(report.end));
    if let (Some(median), Some(p95), Some(longest)) = (
        report.gap_percentile(0.5),
        report.gap_percentile(0.95),
        report.gap_percentile(1.0),
    ) {
        println!(
            "gaps between frames: median {:.2} s, p95 {:.2} s, longest {:.2} s",
            seconds(median),
            seconds(p95),
            seconds(longest),
        );
    }
    println!(
        "changing: {} times, {:.1} s in total",
        report.times_in(AnalysisState::Changing),
        seconds(report.time_in(AnalysisState::Changing)),
    );
    println!(
        "still: {:.1} s, paused: {:.1} s",
        seconds(report.time_in(AnalysisState::Still)),
        seconds(report.time_in(AnalysisState::Paused)),
    );
    println!(
        "slides: {}, edits: {}, most edits in a row: {}",
        report.count(SlideKind::New),
        report.count(SlideKind::Edit),
        report.longest_edit_run(),
    );
    let sharper = report.sharper_delays();
    match sharper.iter().max() {
        Some(&latest) => println!(
            "sharper frames: {}, the latest {:.1} s after its slide was decided",
            sharper.len(),
            seconds(latest),
        ),
        None => println!("sharper frames: none"),
    }
    let late = report.late_sharper_delays();
    match late.iter().max() {
        Some(&latest) => println!(
            "sharper after the window: {}, up to {:.1} s after the decision",
            plural(late.len(), "slide"),
            seconds(latest),
        ),
        None => println!("sharper after the window: none"),
    }
    for event in &report.events {
        let decided = seconds(event.at);
        let what = match event.kind {
            SlideKind::New => format!("new, decided at {decided:.1} s"),
            SlideKind::Edit => format!("edit, decided at {decided:.1} s"),
            SlideKind::Sharper => "sharper frame".to_string(),
        };
        println!(
            "  {:8.1} s  slide {:3}  {what}",
            seconds(event.changed_at),
            event.number,
        );
    }
    match (
        report.noise_percentile(0.5),
        report.noise_percentile(0.99),
        report.noise_percentile(0.999),
    ) {
        (Some(p50), Some(p99), Some(p999)) => println!(
            "codec noise on still frames, biggest channel difference out of 255: \
             p50 {p50}, p99 {p99}, p99.9 {p999} ({} pixels)",
            report.noise_samples(),
        ),
        _ => println!("codec noise: no still frames to measure it on"),
    }
}

/// The score as text, for the console and `score.txt`. Only times and counts.
fn score_text(score: &Score) -> String {
    let seconds = |time: Duration| format!("{:.1} s", time.as_secs_f64());
    let mut labels = vec![plural(score.slides, "slide")];
    if score.revisits > 0 {
        labels.push(plural(score.revisits, "revisit"));
    }
    if score.builds > 0 {
        labels.push(plural(score.builds, "build"));
    }
    if score.ignored > Duration::ZERO {
        labels.push(format!("{} ignored", seconds(score.ignored)));
    }
    let mut lines = vec![
        format!("labels: {}", labels.join(", ")),
        format!(
            "paired: {} of {}, window -{:.1}..+{:.1} s (+{:.0} s at the edge)",
            score.pairs.len(),
            score.labels(),
            eval::LATE_LABEL.as_secs_f64(),
            eval::DECISION_WAIT.as_secs_f64(),
            eval::EDGE_WAIT.as_secs_f64(),
        ),
        format!("missed: {}", score.missed.len()),
    ];
    lines.extend(
        score
            .missed
            .iter()
            .map(|&time| format!("  {}", seconds(time))),
    );

    if score.extras.is_empty() {
        lines.push("extra: 0".to_string());
    } else {
        let count = |pick: fn(&eval::Extra) -> bool| {
            score.extras.iter().filter(|extra| pick(extra)).count()
        };
        let duplicates = count(|extra| extra.duplicate);
        let per_hour = score
            .extras_per_hour()
            .map_or(String::new(), |rate| format!(", {rate:.1} per hour"));
        lines.push(format!(
            "extra: {}{per_hour} ({}, {} false; {} at builds, {} after a resize)",
            score.extras.len(),
            plural(duplicates, "duplicate"),
            score.extras.len() - duplicates,
            count(|extra| extra.at_build),
            count(|extra| extra.after_resize),
        ));
        for extra in &score.extras {
            let mut what = vec![if extra.duplicate {
                "duplicate"
            } else {
                "false"
            }];
            if extra.at_build {
                what.push("at a build");
            }
            if extra.after_resize {
                what.push("after a resize");
            }
            lines.push(format!("  {}  {}", seconds(extra.decided), what.join(", ")));
        }
    }
    if score.ignored > Duration::ZERO || score.ignored_decisions > 0 {
        lines.push(format!(
            "decided inside ignored parts: {}",
            score.ignored_decisions
        ));
    }
    lines.push(format!(
        "precision {}, recall {}, F1 {}",
        share(score.precision()),
        share(score.recall()),
        share(score.f1()),
    ));
    if let (Some(median), Some(p95), Some(longest)) = (
        score.delay(0.5, false),
        score.delay(0.95, false),
        score.delay(1.0, false),
    ) {
        lines.push(format!(
            "delay: median {median:.1} s, p95 {p95:.1} s, longest {longest:.1} s"
        ));
    }
    if let (Some(median), Some(longest)) = (score.delay(0.5, true), score.delay(1.0, true)) {
        let pairs = score.pairs.iter().filter(|pair| pair.edge).count();
        lines.push(format!(
            "delay at the edge: median {median:.1} s, longest {longest:.1} s ({})",
            plural(pairs, "pair"),
        ));
    }
    if score.slides > 0 {
        lines.push(format!(
            "coverage: soft {} of {} ({}), strict {} of {} ({})",
            score.covered,
            score.slides,
            percent(score.covered, score.slides),
            score.covered_strictly,
            score.slides,
            percent(score.covered_strictly, score.slides),
        ));
    }
    lines.join("\n") + "\n"
}

/// Prints a row per recording, then sums for every app with two or more labeled
/// recordings and for all labeled ones, with how many recordings went into each.
fn print_summary(done: &[(String, Replayed)]) {
    let header = [
        "recording",
        "length",
        "labels",
        "paired",
        "missed",
        "extra/h",
        "soft",
        "strict",
        "F1",
        "delay p50",
        "p95",
    ];
    let mut rows = vec![header.map(String::from).to_vec()];
    let mut apps: BTreeMap<String, Vec<(Duration, &Score)>> = BTreeMap::new();
    let mut labeled = Vec::new();
    for (name, replayed) in done {
        let length = replayed.report.end;
        let Some(score) = &replayed.score else {
            rows.push(vec![name.clone(), minutes(length), "no labels".to_string()]);
            continue;
        };
        rows.push(score_row(name.clone(), length, score));
        labeled.push((length, score));
        if let Some(app) = app_name(name) {
            apps.entry(app).or_default().push((length, score));
        }
    }
    for (name, group) in apps.into_iter().chain([("all".to_string(), labeled)]) {
        if group.len() < 2 {
            continue;
        }
        let mut sum = Score::default();
        for (_, score) in &group {
            sum.add(score);
        }
        let length = group.iter().map(|(length, _)| *length).sum();
        rows.push(score_row(format!("{name} ({})", group.len()), length, &sum));
    }
    print_table(&rows);
}

fn score_row(name: String, length: Duration, score: &Score) -> Vec<String> {
    let seconds =
        |value: Option<f64>| value.map_or("-".to_string(), |value| format!("{value:.1} s"));
    vec![
        name,
        minutes(length),
        score.labels().to_string(),
        score.pairs.len().to_string(),
        score.missed.len().to_string(),
        score
            .extras_per_hour()
            .map_or("-".to_string(), |rate| format!("{rate:.1}")),
        percent(score.covered, score.slides),
        percent(score.covered_strictly, score.slides),
        share(score.f1()),
        seconds(score.delay(0.5, false)),
        seconds(score.delay(0.95, false)),
    ]
}

/// Prints rows in columns, the first one aligned left and the rest right. A row shorter
/// than the header ends in a note that runs on past the columns.
fn print_table(rows: &[Vec<String>]) {
    let columns = rows[0].len();
    let mut widths = vec![0; columns];
    for row in rows {
        let measured = if row.len() < columns {
            row.len() - 1
        } else {
            columns
        };
        for (width, cell) in widths.iter_mut().zip(&row[..measured]) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(column, (cell, &width))| {
                if column == 0 {
                    format!("{cell:<width$}")
                } else if row.len() < columns && column == row.len() - 1 {
                    cell.clone()
                } else {
                    format!("{cell:>width$}")
                }
            })
            .collect();
        println!("{}", cells.join("  "));
    }
}

/// The app a recording came from, going by the letters its folder name starts with.
/// Folders still named by the time they started belong to none.
fn app_name(recording: &str) -> Option<String> {
    let letters: String = recording
        .chars()
        .take_while(|c| c.is_alphabetic())
        .collect();
    (!letters.is_empty()).then(|| letters.to_lowercase())
}

fn minutes(time: Duration) -> String {
    format!("{:.1} min", time.as_secs_f64() / 60.0)
}

fn plural(count: usize, what: &str) -> String {
    if count == 1 {
        format!("1 {what}")
    } else {
        format!("{count} {what}s")
    }
}

fn share(value: Option<f64>) -> String {
    value.map_or("-".to_string(), |value| format!("{value:.2}"))
}

fn percent(part: usize, whole: usize) -> String {
    if whole == 0 {
        "-".to_string()
    } else {
        format!("{:.0}%", part as f64 * 100.0 / whole as f64)
    }
}

fn write_report(
    path: &Path,
    report: &ReplayReport,
    dropped: usize,
    score: Option<&Score>,
) -> Result<(), String> {
    let seconds = |time: Duration| format!("{:.3}", time.as_secs_f64());
    let mut rows = vec![
        ("frames", report.frames.to_string()),
        ("dropped_frames", dropped.to_string()),
        ("length_s", seconds(report.end)),
        (
            "changing_times",
            report.times_in(AnalysisState::Changing).to_string(),
        ),
        (
            "changing_s",
            seconds(report.time_in(AnalysisState::Changing)),
        ),
        ("still_s", seconds(report.time_in(AnalysisState::Still))),
        ("paused_s", seconds(report.time_in(AnalysisState::Paused))),
        ("slides", report.count(SlideKind::New).to_string()),
        ("edits", report.count(SlideKind::Edit).to_string()),
        ("most_edits_in_a_row", report.longest_edit_run().to_string()),
    ];
    let sharper = report.sharper_delays();
    rows.push(("sharper", sharper.len().to_string()));
    if let Some(&latest) = sharper.iter().max() {
        rows.push(("sharper_last_s", seconds(latest)));
    }
    let late = report.late_sharper_delays();
    rows.push(("late_sharper", late.len().to_string()));
    if let Some(&latest) = late.iter().max() {
        rows.push(("late_sharper_max_s", seconds(latest)));
    }
    for (name, fraction) in [("gap_p50_s", 0.5), ("gap_p95_s", 0.95), ("gap_max_s", 1.0)] {
        if let Some(gap) = report.gap_percentile(fraction) {
            rows.push((name, seconds(gap)));
        }
    }
    for (name, fraction) in [
        ("noise_p50", 0.5),
        ("noise_p99", 0.99),
        ("noise_p999", 0.999),
    ] {
        if let Some(noise) = report.noise_percentile(fraction) {
            rows.push((name, noise.to_string()));
        }
    }
    rows.push(("noise_pixels", report.noise_samples().to_string()));

    if let Some(score) = score {
        let duplicates = score.extras.iter().filter(|extra| extra.duplicate).count();
        rows.extend([
            ("labels", score.labels().to_string()),
            ("paired", score.pairs.len().to_string()),
            ("missed", score.missed.len().to_string()),
            ("extra", score.extras.len().to_string()),
            ("extra_duplicates", duplicates.to_string()),
            (
                "decided_inside_ignored",
                score.ignored_decisions.to_string(),
            ),
            ("covered", score.covered.to_string()),
            ("covered_strictly", score.covered_strictly.to_string()),
        ]);
        for (name, value) in [
            ("extra_per_hour", score.extras_per_hour()),
            ("precision", score.precision()),
            ("recall", score.recall()),
            ("f1", score.f1()),
            ("delay_p50_s", score.delay(0.5, false)),
            ("delay_p95_s", score.delay(0.95, false)),
            ("delay_max_s", score.delay(1.0, false)),
        ] {
            if let Some(value) = value {
                rows.push((name, format!("{value:.3}")));
            }
        }
    }

    let lines: String = rows
        .iter()
        .map(|(name, value)| format!("{name},{value}\n"))
        .collect();
    write(path, &format!("metric,value\n{lines}"))
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|err| format!("{}: {err}", path.display()))
}
