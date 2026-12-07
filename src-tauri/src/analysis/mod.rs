use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use glint_core::{Analysis, AnalysisState, CropArea, Load, SlotWait};
use serde::Serialize;

use crate::capture::{CaptureFeed, CaptureState};

#[cfg(all(windows, debug_assertions))]
mod dump;
// Recording frames is a dev tool. It needs the png crate, which the app only pulls in on
// Windows.
#[cfg(not(all(windows, debug_assertions)))]
mod dump {
    use std::time::Duration;

    use glint_core::{BgraFrame, CropArea};

    pub(super) struct Recorder;

    impl Recorder {
        pub(super) fn from_env() -> Self {
            Self
        }

        pub(super) fn frame(
            &mut self,
            _frame: &BgraFrame,
            _crop: Option<CropArea>,
            _now: Duration,
        ) {
        }

        pub(super) fn running(&mut self, _now: Duration, _running: bool) {}

        pub(super) fn end(&mut self, _now: Duration) {}

        pub(super) fn status(&self) -> Option<String> {
            None
        }
    }
}

use dump::Recorder;

/// The longest the thread waits for a frame. Capture state changes don't wake it, so this
/// is how soon it notices that the window got minimized or covered.
const STATE_CHECK: Duration = Duration::from_millis(500);

/// What a capture session's analysis thread shares with the commands.
pub struct Shared {
    /// The part of the window slides are read from. `None` means the whole window.
    crop: Mutex<Option<CropArea>>,
    status: Mutex<Status>,
    /// Set once the thread has made its last decision, so the last preview reply can carry
    /// the final number of slides.
    finished: Mutex<bool>,
    finished_changed: Condvar,
}

struct Status {
    state: AnalysisState,
    since: Instant,
    slides: u64,
    ms_per_frame: Option<f64>,
    busy: f64,
    skipped: u64,
    recording: Option<String>,
}

/// The analysis state the way the UI gets it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisReport {
    state: &'static str,
    /// How long the state has lasted so far.
    seconds: f64,
    slides: u64,
    /// The median time a frame took over the last minute.
    ms_per_frame: Option<f64>,
    /// Percent of the time spent analyzing since the capture started. It's time on the
    /// clock, so EcoQoS and low clocks stretch it.
    busy: f64,
    /// Frames that were replaced by newer ones before the analysis got to them.
    skipped: u64,
    /// What the frame recorder of dev builds is doing, when it's switched on.
    recording: Option<String>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            crop: Mutex::new(None),
            status: Mutex::new(Status {
                state: AnalysisState::Changing,
                since: Instant::now(),
                slides: 0,
                ms_per_frame: None,
                busy: 0.0,
                skipped: 0,
                recording: None,
            }),
            finished: Mutex::new(false),
            finished_changed: Condvar::new(),
        }
    }
}

impl Shared {
    pub fn crop(&self) -> Option<CropArea> {
        *lock(&self.crop)
    }

    pub fn set_crop(&self, crop: Option<CropArea>) {
        *lock(&self.crop) = crop;
    }

    pub fn report(&self) -> AnalysisReport {
        let status = lock(&self.status);
        AnalysisReport {
            state: match status.state {
                AnalysisState::Still => "still",
                AnalysisState::Changing => "changing",
                AnalysisState::Paused => "paused",
            },
            seconds: status.since.elapsed().as_secs_f64(),
            slides: status.slides,
            ms_per_frame: status.ms_per_frame,
            busy: status.busy,
            skipped: status.skipped,
            recording: status.recording.clone(),
        }
    }

    pub fn slide_count(&self) -> u64 {
        lock(&self.status).slides
    }

    /// Waits up to `timeout` for the thread to make its last decision.
    pub fn wait_finished(&self, timeout: Duration) {
        let finished = lock(&self.finished);
        let _ = self
            .finished_changed
            .wait_timeout_while(finished, timeout, |finished| !*finished);
    }

    fn mark_finished(&self) {
        *lock(&self.finished) = true;
        self.finished_changed.notify_all();
    }
}

/// The analysis thread of one capture session. Dropping it waits for the thread, which
/// ends once the session's frame slot is closed.
pub struct AnalysisThread {
    thread: Option<JoinHandle<()>>,
}

impl Drop for AnalysisThread {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn start(feed: Arc<CaptureFeed>, shared: Arc<Shared>) -> Result<AnalysisThread, String> {
    let thread = thread::Builder::new()
        .name("glint-analysis".to_string())
        .spawn(move || run(&feed, &shared))
        .map_err(|err| format!("failed to start the analysis thread: {err}"))?;
    Ok(AnalysisThread {
        thread: Some(thread),
    })
}

fn run(feed: &CaptureFeed, shared: &Shared) {
    // Without EcoQoS the thread just runs like any other.
    #[cfg(windows)]
    let _ = prefer_efficiency();

    let started = Instant::now();
    let mut analysis = Analysis::new();
    let mut pause = PauseRule::default();
    let mut recorder = Recorder::from_env();
    let mut load = Load::new();
    let mut running = true;
    let mut last_id = 0;

    loop {
        let wait = match analysis.next_deadline() {
            Some(deadline) => deadline.saturating_sub(started.elapsed()).min(STATE_CHECK),
            None => STATE_CHECK,
        };
        let frame = match feed.frames.wait_newer(last_id, wait) {
            SlotWait::Frame { id, frame } => {
                last_id = id;
                load.frame(id);
                Some(frame)
            }
            SlotWait::TimedOut => None,
            SlotWait::Closed => break,
        };

        // Frames are timed when they get here. On Windows that can be up to one capture
        // tick (250 ms) after they were drawn, which is fine next to 1.5 s of stillness.
        let now = started.elapsed();
        let state = feed.state();
        // A closed window or a failed capture is the end, not a pause: what's left gets
        // decided below. On macOS the capture can take seconds to stop after that, and a
        // pause meanwhile would lose the last slide.
        if state.is_final() {
            break;
        }
        let should_run = pause.should_run(&state, frame.is_some());
        if should_run != running {
            analysis.set_running(now, should_run);
            recorder.running(now, should_run);
            running = should_run;
        }
        let crop = shared.crop();
        if let Some(frame) = &frame {
            recorder.frame(frame, crop, now);
        }

        // Timed without the recorder above: that's a dev tool, not part of the analysis.
        let working = Instant::now();
        let with_frame = frame.is_some();
        // The full frame is let go of right after it's shrunk, so capture can reuse it.
        if let Some(frame) = frame {
            analysis.push(&frame, crop.unwrap_or(CropArea::WHOLE), now);
        }
        analysis.tick(now);
        load.worked(now, working.elapsed(), with_frame);
        // Only the number of slides is shown so far, so the events aren't kept.
        let _ = analysis.take_events();
        publish(shared, &analysis, &load, &recorder, started, now);
    }

    let now = started.elapsed();
    analysis.finish(now);
    let _ = analysis.take_events();
    recorder.end(now);
    publish(shared, &analysis, &load, &recorder, started, now);
    shared.mark_finished();
}

fn publish(
    shared: &Shared,
    analysis: &Analysis,
    load: &Load,
    recorder: &Recorder,
    started: Instant,
    now: Duration,
) {
    *lock(&shared.status) = Status {
        state: analysis.state(),
        since: started + analysis.since(),
        slides: analysis.slide_count(),
        ms_per_frame: load.per_frame(now).map(|time| time.as_secs_f64() * 1000.0),
        busy: load.busy_share(now) * 100.0,
        skipped: load.skipped(),
        recording: recorder.status(),
    };
}

/// Decides whether analysis runs. A covered or hidden window keeps running as long as it
/// sends frames: Windows captures covered windows too, and only some apps stop drawing
/// them. A still slide sends no frames either, so a missing frame alone means nothing,
/// but one that came after the window stopped being fully captured does.
#[derive(Debug, Default)]
struct PauseRule {
    frame_since_capturing: bool,
}

impl PauseRule {
    fn should_run(&mut self, state: &CaptureState, got_frame: bool) -> bool {
        match state {
            CaptureState::Capturing => {
                self.frame_since_capturing = false;
                true
            }
            CaptureState::Covered | CaptureState::Hidden => {
                self.frame_since_capturing |= got_frame;
                self.frame_since_capturing
            }
            CaptureState::Minimized | CaptureState::WindowClosed | CaptureState::Failed { .. } => {
                self.frame_since_capturing = false;
                false
            }
        }
    }
}

/// Asks Windows to run the calling thread efficiently (EcoQoS): it may move to efficiency
/// cores and lower clocks, leaving the fast cores to games and other programs.
///
/// The priority stays normal. A lower one saves nothing at about 1% of a core, and under
/// a game that keeps every core busy it could keep the thread off the CPU for seconds.
#[cfg(windows)]
fn prefer_efficiency() -> windows::core::Result<()> {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadInformation, THREAD_POWER_THROTTLING_CURRENT_VERSION,
        THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
        ThreadPowerThrottling,
    };

    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    };
    // SAFETY: the pointer and size describe `state`, which outlives the call, and the
    // pseudo handle from GetCurrentThread stands for this thread and needs no closing.
    unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&raw const state).cast(),
            size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        )
    }
}

// Every change made under these locks is a single assignment, so a panic elsewhere can't
// leave them half-updated and a poisoned lock is still fine to use.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use glint_core::BgraFrame;

    #[test]
    fn pause_follows_the_window() {
        let mut rule = PauseRule::default();
        assert!(rule.should_run(&CaptureState::Capturing, false));
        assert!(!rule.should_run(&CaptureState::Covered, false));
        assert!(rule.should_run(&CaptureState::Covered, true));
        // It sent a frame while covered, so a still slide there still counts.
        assert!(rule.should_run(&CaptureState::Covered, false));
        assert!(!rule.should_run(&CaptureState::Minimized, false));
        assert!(rule.should_run(&CaptureState::Capturing, false));
    }

    #[test]
    fn a_hidden_window_is_treated_like_a_covered_one() {
        let mut rule = PauseRule::default();
        assert!(!rule.should_run(&CaptureState::Hidden, false));
        assert!(rule.should_run(&CaptureState::Hidden, true));
    }

    #[test]
    fn frames_from_an_earlier_cover_dont_count_later() {
        let mut rule = PauseRule::default();
        rule.should_run(&CaptureState::Covered, true);
        rule.should_run(&CaptureState::Capturing, false);
        assert!(!rule.should_run(&CaptureState::Covered, false));
    }

    #[test]
    fn closed_and_failed_captures_pause() {
        let mut rule = PauseRule::default();
        assert!(!rule.should_run(&CaptureState::WindowClosed, true));
        let failed = CaptureState::Failed {
            message: "lost".to_string(),
        };
        assert!(!rule.should_run(&failed, true));
    }

    #[test]
    fn the_thread_stops_when_the_frame_slot_closes() {
        let feed = Arc::new(CaptureFeed::new());
        let shared = Arc::new(Shared::default());
        let thread = start(Arc::clone(&feed), Arc::clone(&shared)).unwrap();
        feed.frames
            .publish(1, BgraFrame::new(64, 36, vec![200; 64 * 36 * 4]).unwrap());

        let closed_at = Instant::now();
        feed.frames.close();
        drop(thread);
        assert!(closed_at.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_window_closed_right_after_a_change_keeps_its_slide() {
        use crate::capture::next_frame_id;

        let feed = Arc::new(CaptureFeed::new());
        let shared = Arc::new(Shared::default());
        let thread = start(Arc::clone(&feed), Arc::clone(&shared)).unwrap();
        let frame = |value| BgraFrame::new(320, 180, vec![value; 320 * 180 * 4]).unwrap();
        feed.frames.publish(next_frame_id(), frame(40));
        thread::sleep(Duration::from_millis(100));
        feed.frames.publish(next_frame_id(), frame(200));
        // Still for more than half a second when the window closes. The thread notices
        // that at its next state check, while the frame slot is still open.
        thread::sleep(Duration::from_millis(700));
        feed.set_state(CaptureState::WindowClosed);

        shared.wait_finished(Duration::from_secs(2));
        assert_eq!(shared.slide_count(), 1);
        feed.frames.close();
        drop(thread);
    }

    #[cfg(windows)]
    #[test]
    fn the_thread_gets_ecoqos() {
        use windows::Win32::System::Threading::{
            GetCurrentThread, GetThreadInformation, THREAD_POWER_THROTTLING_CURRENT_VERSION,
            THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
            ThreadPowerThrottling,
        };

        // On a thread of its own, so the test runner's thread keeps its settings.
        let (set, read) = thread::spawn(|| {
            let set = prefer_efficiency();
            let mut state = THREAD_POWER_THROTTLING_STATE {
                Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
                ..Default::default()
            };
            // SAFETY: the pointer and size describe `state`, which outlives the call.
            let read = unsafe {
                GetThreadInformation(
                    GetCurrentThread(),
                    ThreadPowerThrottling,
                    (&raw mut state).cast(),
                    size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
                )
            };
            (set, read.map(|()| state))
        })
        .join()
        .unwrap();

        assert!(set.is_ok(), "{set:?}");
        // Not every Windows version reads the setting back. Where it can't, the call
        // succeeding above is all there is to check.
        if let Ok(state) = read {
            assert_eq!(
                state.StateMask & THREAD_POWER_THROTTLING_EXECUTION_SPEED,
                THREAD_POWER_THROTTLING_EXECUTION_SPEED
            );
        }
    }

    #[test]
    #[ignore = "keeps every core busy for 5 s; run cargo test -p glint --release -- --ignored busy --nocapture"]
    fn keeps_up_while_every_core_is_busy() {
        use crate::capture::next_frame_id;
        use std::num::NonZeroUsize;
        use std::sync::atomic::{AtomicBool, Ordering};

        let stop = Arc::new(AtomicBool::new(false));
        let cores = thread::available_parallelism().map_or(4, NonZeroUsize::get);
        let spinners: Vec<_> = (0..cores)
            .map(|_| {
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();

        let feed = Arc::new(CaptureFeed::new());
        let shared = Arc::new(Shared::default());
        let analysis = start(Arc::clone(&feed), Arc::clone(&shared)).unwrap();
        let frames = [40, 200]
            .map(|value| BgraFrame::new(1920, 1080, vec![value; 1920 * 1080 * 4]).unwrap());
        for step in 0..20 {
            feed.frames
                .publish(next_frame_id(), frames[step % 2].clone());
            thread::sleep(Duration::from_millis(250));
        }
        let report = shared.report();

        stop.store(true, Ordering::Relaxed);
        for spinner in spinners {
            let _ = spinner.join();
        }
        feed.frames.close();
        drop(analysis);
        // Printed, not checked: how much CPU a loaded CI runner leaves is anyone's guess.
        println!("{cores} busy threads: {report:?}");
    }
}
