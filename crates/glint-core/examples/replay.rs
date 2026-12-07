use std::env;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use glint_core::dump_format::{self, Event, FrameRow};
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
/// It also writes into `_out` in the recording, in place of what an earlier run wrote:
/// - `report.csv`: the same numbers;
/// - `candidates.csv`: every decision in the format of `labels.csv`, as a start for labeling;
/// - `slides\`: the picture of every decision;
/// - `strip\`: the picture at every 5 s mark when it changed, named with when it showed up,
///   to look for slides the analysis missed;
/// - with `--debug`, `debug\`: every frame that changed, with the changed blocks tinted.
fn main() -> ExitCode {
    let mut recording = None;
    let mut debug = false;
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--debug" => debug = true,
            _ => recording = Some(PathBuf::from(arg)),
        }
    }
    let Some(recording) = recording else {
        eprintln!("usage: replay <recording folder> [--debug]");
        return ExitCode::FAILURE;
    };
    match run(&recording, debug) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("replay failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(recording: &Path, debug: bool) -> Result<(), String> {
    let frames = dump_format::parse_frames(&read(&recording.join("frames.csv"))?)
        .map_err(|err| format!("frames.csv, {err}"))?;
    let events = dump_format::parse_events(&read(&recording.join("events.csv"))?)
        .map_err(|err| format!("events.csv, {err}"))?;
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
    fs::write(out.join("candidates.csv"), &decided.candidates)
        .map_err(|err| format!("candidates.csv: {err}"))?;
    print_report(&report, dropped);
    write_report(&out.join("report.csv"), &report, dropped)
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
            candidates: "time_s,kind,edge,note\n".to_string(),
        }
    }

    fn save(&mut self, decisions: &[Decision]) -> Result<(), String> {
        for decision in decisions {
            let event = decision.event;
            self.count += 1;
            let (name, label) = match event.kind {
                SlideKind::New => ("new", "slide"),
                SlideKind::Edit => ("edit", "build"),
            };
            let seconds = event.changed_at.as_secs_f64();
            let file = format!("{:04}-{name}-{seconds:.1}s.png", self.count);
            save_png(&self.dir.join(file), &decision.picture)?;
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
    for event in &report.events {
        let kind = match event.kind {
            SlideKind::New => "new",
            SlideKind::Edit => "edit",
        };
        println!(
            "  {:8.1} s  slide {:3}  {kind}, decided at {:.1} s",
            seconds(event.changed_at),
            event.number,
            seconds(event.at),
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

fn write_report(path: &Path, report: &ReplayReport, dropped: usize) -> Result<(), String> {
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

    let lines: String = rows
        .iter()
        .map(|(name, value)| format!("{name},{value}\n"))
        .collect();
    fs::write(path, format!("metric,value\n{lines}"))
        .map_err(|err| format!("{}: {err}", path.display()))
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))
}
