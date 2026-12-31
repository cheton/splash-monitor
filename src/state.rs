//! In-session history and rate derivation. Rules are a direct port of the
//! previous dashboard: a rate appears only when a real delta exists, a
//! decreasing counter yields `--` instead of a negative or invented value, and
//! a disconnected frame clears the inference baselines.

use std::collections::VecDeque;

use crate::status::SplashView;
use crate::system::SystemSample;

pub const HISTORY_CAP: usize = 120;
pub const SWAP_HISTORY_CAP: usize = 80;

const MIB: f64 = 1048576.0;

const CPU_PERCENT: u8 = 70;
pub(crate) const WARM_C: u8 = 70;
pub(crate) const HOT_C: u8 = 80;

#[derive(Default)]
struct Threshold {
    since: Option<i64>,
    latched: bool,
    fired: bool,
}

impl Threshold {
    fn update(&mut self, value: Option<f64>, limit: u8, margin: u8, now: i64) {
        self.fired = false;
        if value.is_some_and(|v| v > f64::from(limit)) {
            self.since.get_or_insert(now);
            self.fired = !self.latched;
            self.latched = true;
        } else {
            self.since = None;
            // Missing data ends the streak but is not evidence of cooling.
            if value.is_some_and(|v| v <= f64::from(limit - margin)) {
                self.latched = false;
            }
        }
    }

    fn active(&self, limit: u8, now: i64) -> Option<Alert> {
        Some(Alert {
            limit,
            seconds: now.saturating_sub(self.since?).max(0),
            fired: self.fired,
        })
    }
}

#[derive(serde::Serialize)]
pub struct Notification {
    pub level: &'static str,
    pub metric: &'static str,
    pub value: f64,
    pub threshold: f64,
    pub over_for_seconds: i64,
    #[serde(skip)]
    pub message: &'static str,
}

pub(crate) struct Alert {
    pub limit: u8,
    pub seconds: i64,
    pub fired: bool,
}

#[derive(Default)]
pub struct DashboardState {
    sampled_at: i64,
    warm: Threshold,
    hot: Threshold,
    busy: Threshold,
    /// Rendered in-session history. Values are observed samples only.
    pub gpu_history: VecDeque<f64>,
    pub cpu_history: VecDeque<f64>,
    /// Observed (epoch seconds, °C) pairs; gaps are inferred from sample times.
    pub cpu_package_history: VecDeque<(i64, f64)>,
    pub swap_history: VecDeque<f64>,
    pub compressed_history: VecDeque<f64>,
    pub cache_read_history: VecDeque<f64>,
    pub cache_write_history: VecDeque<f64>,
    /// Device-wide transfer rates, in MiB/s, for the current volume.
    pub volume_read_history: VecDeque<f64>,
    pub volume_write_history: VecDeque<f64>,
    /// Observed bytes transferred during this session on the current device.
    pub volume_session_read_bytes: Option<u64>,
    pub volume_session_write_bytes: Option<u64>,
    pub output_history: VecDeque<f64>,
    /// One history per logical core, drawn inside that core's table cell.
    pub core_history: Vec<VecDeque<f64>>,
    /// One history per CPU temperature sensor. A core cell draws the history of
    /// the sensor its proportional mapping selects.
    pub sensor_history: Vec<VecDeque<f64>>,

    prev_swap_in: Option<u64>,
    prev_swap_out: Option<u64>,
    prev_swap_at: Option<i64>,

    prev_cache_read: Option<u64>,
    prev_cache_write: Option<u64>,
    prev_cache_at: Option<i64>,

    prev_volume_device: Option<String>,
    prev_volume_read: Option<u64>,
    prev_volume_write: Option<u64>,
    prev_volume_at: Option<i64>,

    prev_metric_at: Option<i64>,
    prev_request_id: Option<String>,
    prev_generated: Option<u64>,
    prev_decode_total: Option<u64>,
}

#[derive(Debug, Default)]
pub struct FrameRates {
    pub swap_in_mib: Option<f64>,
    pub swap_out_mib: Option<f64>,
    pub cache_read_mib: Option<f64>,
    pub cache_write_mib: Option<f64>,
    pub volume_read_mib: Option<f64>,
    pub volume_write_mib: Option<f64>,
    pub output_tok: Option<f64>,
}

impl DashboardState {
    /// Newly crossed levels for this frame, including both levels on a jump above 80°C.
    pub fn notifications(&self, sample: &SystemSample) -> impl Iterator<Item = Notification> {
        let temp = "cpu_package_celsius";
        [
            (
                self.warm.fired,
                "warning",
                temp,
                sample.cpu_package,
                f64::from(WARM_C),
                "Warning: CPU temperature over 70°C",
            ),
            (
                self.hot.fired,
                "critical",
                temp,
                sample.cpu_package,
                f64::from(HOT_C),
                "Critical: CPU temperature over 80°C",
            ),
            (
                self.busy.fired,
                "warning",
                "cpu_active_ratio",
                sample.cpu_active_ratio,
                f64::from(CPU_PERCENT) / 100.0,
                "Warning: CPU usage over 70%",
            ),
        ]
        .into_iter()
        .filter_map(|(fired, level, metric, value, threshold, message)| {
            fired.then_some(Notification {
                level,
                metric,
                value: value?,
                threshold,
                message,
                // A crossing always starts a new streak.
                over_for_seconds: 0,
            })
        })
    }

    pub(crate) fn temperature_alert(&self) -> Option<Alert> {
        self.hot
            .active(HOT_C, self.sampled_at)
            .or_else(|| self.warm.active(WARM_C, self.sampled_at))
    }

    pub(crate) fn cpu_alert(&self) -> Option<Alert> {
        self.busy.active(CPU_PERCENT, self.sampled_at)
    }

    /// Swap page counters are lifetime totals; rates need two samples and a
    /// positive elapsed time.
    pub fn update_swap(&mut self, sample: &SystemSample, now: i64) -> (Option<f64>, Option<f64>) {
        let elapsed = self.prev_swap_at.map(|before| now - before).unwrap_or(0);
        let page_size = sample.page_size as f64;
        let rates = match (
            self.prev_swap_in,
            self.prev_swap_out,
            sample.swap_in_pages,
            sample.swap_out_pages,
        ) {
            (Some(prev_in), Some(prev_out), Some(current_in), Some(current_out))
                if elapsed > 0 && current_in >= prev_in && current_out >= prev_out =>
            {
                let seconds = elapsed as f64;
                (
                    Some((current_in - prev_in) as f64 * page_size / MIB / seconds),
                    Some((current_out - prev_out) as f64 * page_size / MIB / seconds),
                )
            }
            _ => (None, None),
        };
        self.prev_swap_in = sample.swap_in_pages;
        self.prev_swap_out = sample.swap_out_pages;
        self.prev_swap_at = Some(now);
        rates
    }

    /// Splash cache transfer rates straight from the `/status` disk counters.
    pub fn update_cache_io(&mut self, view: &SplashView, now: i64) -> (Option<f64>, Option<f64>) {
        if !view.online
            || !view.disk_present
            || view.disk_read_total.is_none()
            || view.disk_written_total.is_none()
        {
            self.prev_cache_read = None;
            self.prev_cache_write = None;
            self.prev_cache_at = None;
            return (None, None);
        }
        let read = view.disk_read_total.expect("checked");
        let written = view.disk_written_total.expect("checked");
        let elapsed = self.prev_cache_at.map(|before| now - before).unwrap_or(0);
        let rates = match (self.prev_cache_read, self.prev_cache_write) {
            (Some(prev_read), Some(prev_write))
                if elapsed > 0 && read >= prev_read && written >= prev_write =>
            {
                (
                    Some((read - prev_read) as f64 / MIB / elapsed as f64),
                    Some((written - prev_write) as f64 / MIB / elapsed as f64),
                )
            }
            _ => (None, None),
        };
        self.prev_cache_read = Some(read);
        self.prev_cache_write = Some(written);
        self.prev_cache_at = Some(now);
        rates
    }

    /// Device-wide counters for the volume behind `--cache-dir`.
    pub fn update_volume_io(
        &mut self,
        sample: &SystemSample,
        now: i64,
    ) -> (Option<f64>, Option<f64>) {
        let volume = match &sample.volume {
            Some(volume) => volume,
            None => {
                self.prev_volume_read = None;
                self.prev_volume_write = None;
                self.prev_volume_at = None;
                return (None, None);
            }
        };
        if self.prev_volume_device.as_deref() != Some(volume.device.as_str()) {
            self.prev_volume_device = Some(volume.device.clone());
            self.prev_volume_read = None;
            self.prev_volume_write = None;
            self.prev_volume_at = None;
            self.volume_read_history.clear();
            self.volume_write_history.clear();
            self.volume_session_read_bytes = None;
            self.volume_session_write_bytes = None;
        }
        let (read, written) = match (volume.read_bytes, volume.write_bytes) {
            (Some(read), Some(written)) => (read, written),
            _ => {
                self.prev_volume_read = None;
                self.prev_volume_write = None;
                self.prev_volume_at = None;
                return (None, None);
            }
        };
        // A valid pair starts the session, even if its counters are zero.
        self.volume_session_read_bytes.get_or_insert(0);
        self.volume_session_write_bytes.get_or_insert(0);
        let elapsed = self.prev_volume_at.map(|before| now - before).unwrap_or(0);
        let rates = match (self.prev_volume_read, self.prev_volume_write) {
            (Some(prev_read), Some(prev_write)) if read >= prev_read && written >= prev_write => {
                // Totals need consecutive monotonic counters, but not a
                // positive elapsed time; the latter is only needed for rates.
                let read_delta = read - prev_read;
                let write_delta = written - prev_write;
                self.volume_session_read_bytes = Some(
                    self.volume_session_read_bytes
                        .unwrap_or(0)
                        .saturating_add(read_delta),
                );
                self.volume_session_write_bytes = Some(
                    self.volume_session_write_bytes
                        .unwrap_or(0)
                        .saturating_add(write_delta),
                );
                if elapsed > 0 {
                    (
                        Some(read_delta as f64 / MIB / elapsed as f64),
                        Some(write_delta as f64 / MIB / elapsed as f64),
                    )
                } else {
                    (None, None)
                }
            }
            _ => (None, None),
        };
        self.prev_volume_read = Some(read);
        self.prev_volume_write = Some(written);
        self.prev_volume_at = Some(now);
        rates
    }

    /// Instantaneous decode token rate. A cumulative server average is never
    /// presented as a live rate; that value is labelled "Engine avg" instead.
    pub fn update_inference(&mut self, view: &SplashView, now: i64) -> Option<f64> {
        let elapsed = self.prev_metric_at.map(|before| now - before).unwrap_or(0);
        let mut rate = None;
        if view.online && elapsed > 0 {
            if let (Some(total), Some(prev_total)) =
                (view.decode_tokens_total, self.prev_decode_total)
            {
                if total >= prev_total {
                    rate = Some((total - prev_total) as f64 / elapsed as f64);
                }
            } else if view.decode_tokens_total.is_none()
                && view.request_id != "--"
                && self.prev_request_id.as_deref() == Some(view.request_id.as_str())
            {
                if let Some(prev_generated) = self.prev_generated {
                    if view.generated_tokens >= prev_generated {
                        rate =
                            Some((view.generated_tokens - prev_generated) as f64 / elapsed as f64);
                    }
                }
            } else if view.active == 0 {
                rate = Some(0.0);
            }
        }

        if view.online {
            self.prev_metric_at = Some(now);
            self.prev_request_id = Some(view.request_id.clone());
            self.prev_generated = Some(view.generated_tokens);
            self.prev_decode_total = view.decode_tokens_total;
        } else {
            self.prev_metric_at = None;
            self.prev_request_id = None;
            self.prev_generated = None;
            self.prev_decode_total = None;
        }
        rate
    }

    /// One pass over a frame: compute every rate, then append only the values
    /// that were actually observed.
    pub fn update_frame(
        &mut self,
        view: &SplashView,
        sample: &SystemSample,
        now: i64,
    ) -> FrameRates {
        let (swap_in, swap_out) = self.update_swap(sample, now);
        let (cache_read, cache_write) = self.update_cache_io(view, now);
        let (volume_read, volume_write) = self.update_volume_io(sample, now);
        let output = self.update_inference(view, now);

        self.sampled_at = now;
        self.warm.update(sample.cpu_package, WARM_C, 2, now);
        self.hot.update(sample.cpu_package, HOT_C, 2, now);
        self.busy.update(
            sample.cpu_active_ratio.map(|ratio| ratio * 100.0),
            CPU_PERCENT,
            5,
            now,
        );

        if let Some(percent) = sample.gpu_active_ratio {
            push(&mut self.gpu_history, percent * 100.0, HISTORY_CAP);
        }
        if let Some(percent) = sample.cpu_active_ratio {
            push(&mut self.cpu_history, percent * 100.0, HISTORY_CAP);
        }
        if let Some(celsius) = sample.cpu_package {
            push(&mut self.cpu_package_history, (now, celsius), HISTORY_CAP);
        }
        if let Some(bytes) = sample.swap_used_bytes {
            push(
                &mut self.swap_history,
                bytes as f64 / 1073741824.0,
                SWAP_HISTORY_CAP,
            );
        }
        if let Some(bytes) = sample.compressed_bytes {
            push(
                &mut self.compressed_history,
                bytes as f64 / 1073741824.0,
                HISTORY_CAP,
            );
        }
        if let Some(rate) = cache_read {
            push(&mut self.cache_read_history, rate, HISTORY_CAP);
        }
        if let Some(rate) = cache_write {
            push(&mut self.cache_write_history, rate, HISTORY_CAP);
        }
        if let Some(rate) = volume_read {
            push(&mut self.volume_read_history, rate, HISTORY_CAP);
        }
        if let Some(rate) = volume_write {
            push(&mut self.volume_write_history, rate, HISTORY_CAP);
        }
        if let Some(rate) = output {
            push(&mut self.output_history, rate, HISTORY_CAP);
        }
        if self.core_history.len() != sample.cpu_cores.len() {
            self.core_history
                .resize_with(sample.cpu_cores.len(), VecDeque::new);
        }
        for (index, ratio) in sample.cpu_cores.iter().enumerate() {
            if let Some(ratio) = ratio {
                push(&mut self.core_history[index], ratio * 100.0, HISTORY_CAP);
            }
        }
        if self.sensor_history.len() != sample.cpu_sensors.len() {
            self.sensor_history
                .resize_with(sample.cpu_sensors.len(), VecDeque::new);
        }
        for (index, (_, celsius)) in sample.cpu_sensors.iter().enumerate() {
            push(&mut self.sensor_history[index], *celsius, HISTORY_CAP);
        }

        FrameRates {
            swap_in_mib: swap_in,
            swap_out_mib: swap_out,
            cache_read_mib: cache_read,
            cache_write_mib: cache_write,
            volume_read_mib: volume_read,
            volume_write_mib: volume_write,
            output_tok: output,
        }
    }
}

fn push<T>(history: &mut VecDeque<T>, value: T, cap: usize) {
    history.push_back(value);
    while history.len() > cap {
        history.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_history_skips_missing_samples_and_evicts_the_oldest() {
        let mut state = DashboardState::default();
        let view = crate::status::parse_status(None);
        let mut sample = SystemSample::default();
        for i in 0..=HISTORY_CAP {
            sample.cpu_package = Some(60.0 + i as f64 / 10.0);
            state.update_frame(&view, &sample, i as i64);
        }
        sample.cpu_package = None;
        state.update_frame(&view, &sample, HISTORY_CAP as i64 + 1);
        assert!(state
            .cpu_package_history
            .iter()
            .copied()
            .eq((1..=HISTORY_CAP).map(|i| (i as i64, 60.0 + i as f64 / 10.0))));
    }

    #[test]
    fn simultaneous_crossings_notify_once_per_level() {
        let mut state = DashboardState::default();
        let view = crate::status::parse_status(None);
        let sample = SystemSample {
            cpu_package: Some(82.3),
            cpu_active_ratio: Some(0.85),
            ..Default::default()
        };
        state.update_frame(&view, &sample, 1);
        let events: Vec<_> = state.notifications(&sample).collect();
        assert_eq!(events.len(), 3);
        assert_eq!(
            serde_json::to_value(&events[1]).unwrap(),
            serde_json::json!({
                "metric": "cpu_package_celsius", "level": "critical",
                "threshold": 80.0, "value": 82.3, "over_for_seconds": 0
            })
        );
        assert_eq!(events[2].threshold, 0.7);
        assert_eq!(events[2].value, 0.85);
        state.update_frame(&view, &sample, 2);
        assert_eq!(state.notifications(&sample).count(), 0);
    }

    #[test]
    fn temperature_levels_keep_independent_streaks() {
        let mut state = DashboardState::default();
        let view = crate::status::parse_status(None);
        for (now, cpu_package, expected) in [
            (0, Some(70.0), None),
            (1, Some(70.1), Some((70, 0, true))),
            (5, Some(80.0), Some((70, 4, false))),
            (6, Some(80.1), Some((80, 0, true))),
            (9, Some(82.3), Some((80, 3, false))),
            (10, Some(80.0), Some((70, 9, false))),
            (11, Some(81.0), Some((80, 0, false))),
            (12, None, None),
            (13, Some(81.0), Some((80, 0, false))),
            (14, Some(78.0), Some((70, 1, false))),
            (15, Some(81.0), Some((80, 0, true))),
            (16, Some(70.0), None),
            (17, Some(71.0), Some((70, 0, false))),
            (18, Some(68.0), None),
            (19, Some(71.0), Some((70, 0, true))),
        ] {
            let sample = SystemSample {
                cpu_package,
                ..Default::default()
            };
            state.update_frame(&view, &sample, now);
            assert_eq!(
                state
                    .temperature_alert()
                    .map(|a| (a.limit, a.seconds, a.fired)),
                expected,
                "at {now}"
            );
        }
    }

    #[test]
    fn cpu_streak_resets_before_notification_rearms() {
        let mut state = DashboardState::default();
        let view = crate::status::parse_status(None);
        for (now, cpu_active_ratio, expected) in [
            (0, Some(0.70), None),
            (1, Some(0.71), Some((0, true))),
            (5, Some(0.90), Some((4, false))),
            (6, Some(0.70), None),
            (7, Some(0.71), Some((0, false))),
            (8, None, None),
            (9, Some(0.71), Some((0, false))),
            (10, Some(0.66), None),
            (11, Some(0.72), Some((0, false))),
            (12, Some(0.65), None),
            (13, Some(0.72), Some((0, true))),
        ] {
            let sample = SystemSample {
                cpu_active_ratio,
                ..Default::default()
            };
            state.update_frame(&view, &sample, now);
            assert_eq!(state.cpu_alert().map(|a| (a.seconds, a.fired)), expected);
        }
    }
}
