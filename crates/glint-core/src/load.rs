use std::collections::VecDeque;
use std::time::Duration;

/// How far back the time per frame is taken from.
const RECENT: Duration = Duration::from_secs(60);

/// What the analysis costs: the time it spends working, and the frames it never got to
/// see because a newer one replaced them first. Like [`Analysis`](crate::Analysis), it
/// gets the time from the caller.
#[derive(Debug, Default)]
pub struct Load {
    busy: Duration,
    last_id: Option<u64>,
    skipped: u64,
    /// When recent frames were analyzed and how long each one took.
    recent: VecDeque<(Duration, Duration)>,
}

impl Load {
    pub fn new() -> Self {
        Self::default()
    }

    /// Notes that frame `id` reached the analysis. Capture numbers frames one after
    /// another, so a gap means frames that got replaced before the analysis saw them.
    pub fn frame(&mut self, id: u64) {
        if let Some(last) = self.last_id {
            self.skipped += id.saturating_sub(last).saturating_sub(1);
        }
        self.last_id = Some(id);
    }

    /// Adds `took` of work that ended at `now`. `with_frame` says whether a frame was
    /// analyzed in it, as opposed to just letting time pass.
    pub fn worked(&mut self, now: Duration, took: Duration, with_frame: bool) {
        self.busy += took;
        if with_frame {
            self.recent.push_back((now, took));
        }
        while self
            .recent
            .front()
            .is_some_and(|&(at, _)| now.saturating_sub(at) > RECENT)
        {
            self.recent.pop_front();
        }
    }

    /// The share of `elapsed` spent working, from 0 to 1. It's time on the clock, so low
    /// clocks and EcoQoS stretch it: it tells how busy the thread is, not how much of a
    /// fast core it takes.
    pub fn busy_share(&self, elapsed: Duration) -> f64 {
        if elapsed.is_zero() {
            return 0.0;
        }
        self.busy.as_secs_f64() / elapsed.as_secs_f64()
    }

    /// The median time a frame took during the minute before `now`.
    pub fn per_frame(&self, now: Duration) -> Option<Duration> {
        let mut times: Vec<Duration> = self
            .recent
            .iter()
            .filter(|&&(at, _)| now.saturating_sub(at) <= RECENT)
            .map(|&(_, took)| took)
            .collect();
        times.sort_unstable();
        times.get(times.len() / 2).copied()
    }

    pub fn skipped(&self) -> u64 {
        self.skipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn gaps_in_frame_numbers_are_skipped_frames() {
        let mut load = Load::new();
        for id in [5, 6, 9] {
            load.frame(id);
        }
        assert_eq!(load.skipped(), 2);
    }

    #[test]
    fn the_first_frame_is_never_a_gap() {
        // Frame numbers keep counting across captures, so a session can start anywhere.
        let mut load = Load::new();
        load.frame(1_000_000);
        load.frame(1_000_001);
        assert_eq!(load.skipped(), 0);
    }

    #[test]
    fn busy_share_is_work_over_time() {
        let mut load = Load::new();
        load.worked(at(0.5), ms(10), true);
        assert!((load.busy_share(at(1.0)) - 0.01).abs() < 1e-9);
        assert!(load.busy_share(Duration::ZERO).abs() < 1e-9);
    }

    #[test]
    fn time_per_frame_is_the_median_of_the_last_minute() {
        let mut load = Load::new();
        // Over a minute before the end, so it's left out.
        load.worked(at(0.0), ms(50), true);
        load.worked(at(70.0), ms(1), true);
        load.worked(at(70.25), ms(3), true);
        load.worked(at(70.5), ms(2), true);
        // Time passing without a frame doesn't count as a frame.
        load.worked(at(70.6), ms(9), false);
        assert_eq!(load.per_frame(at(71.0)), Some(ms(2)));
    }

    #[test]
    fn no_recent_frames_means_no_time_per_frame() {
        let mut load = Load::new();
        assert_eq!(load.per_frame(at(1.0)), None);
        load.worked(at(1.0), ms(4), true);
        assert_eq!(load.per_frame(at(2.0)), Some(ms(4)));
        assert_eq!(load.per_frame(at(100.0)), None);
    }
}
