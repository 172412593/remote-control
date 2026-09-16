use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const RECENT_BUCKET_MS: u64 = 250;
const RECENT_BUCKETS: usize = 16;

#[derive(Debug)]
struct Counter {
    frames: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    measured_samples: AtomicU64,
    first_elapsed_ms: AtomicU64,
    last_elapsed_ms: AtomicU64,
    latency_buckets: [AtomicU64; 32],
    // Packed as (250 ms epoch << 32) | count.  A small lock-free rolling
    // window makes the API useful while a peer is actively connected instead
    // of letting old sessions dominate the lifetime average.
    recent_buckets: [AtomicU64; RECENT_BUCKETS],
}

impl Counter {
    const fn new() -> Self {
        Self {
            frames: AtomicU64::new(0),
            total_ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
            measured_samples: AtomicU64::new(0),
            first_elapsed_ms: AtomicU64::new(u64::MAX),
            last_elapsed_ms: AtomicU64::new(0),
            latency_buckets: [const { AtomicU64::new(0) }; 32],
            recent_buckets: [const { AtomicU64::new(0) }; RECENT_BUCKETS],
        }
    }

    fn record(&self, started: Instant, duration: Option<Duration>) {
        let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let _ = self.first_elapsed_ms.compare_exchange(
            u64::MAX,
            elapsed_ms,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.last_elapsed_ms.store(elapsed_ms, Ordering::Relaxed);
        self.record_recent(elapsed_ms);
        if let Some(duration) = duration {
            let ns = duration.as_nanos().min(u64::MAX as u128) as u64;
            self.total_ns.fetch_add(ns, Ordering::Relaxed);
            self.max_ns.fetch_max(ns, Ordering::Relaxed);
            self.measured_samples.fetch_add(1, Ordering::Relaxed);
            let millis = duration.as_millis().min(u32::MAX as u128) as u32;
            let bucket = if millis == 0 {
                0
            } else {
                (u32::BITS - millis.leading_zeros()) as usize
            }
            .min(31);
            self.latency_buckets[bucket].fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_recent(&self, elapsed_ms: u64) {
        let epoch = (elapsed_ms / RECENT_BUCKET_MS) as u32;
        let slot = epoch as usize % RECENT_BUCKETS;
        let bucket = &self.recent_buckets[slot];
        loop {
            let previous = bucket.load(Ordering::Relaxed);
            let previous_epoch = (previous >> 32) as u32;
            let previous_count = previous as u32;
            let next = if previous_epoch == epoch {
                ((epoch as u64) << 32) | previous_count.saturating_add(1) as u64
            } else {
                ((epoch as u64) << 32) | 1
            };
            if bucket
                .compare_exchange_weak(previous, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
    }

    fn snapshot(&self, now_elapsed_ms: u64) -> CounterSnapshot {
        let frames = self.frames.load(Ordering::Relaxed);
        let total_ns = self.total_ns.load(Ordering::Relaxed);
        let max_ns = self.max_ns.load(Ordering::Relaxed);
        let measured_samples = self.measured_samples.load(Ordering::Relaxed);
        let first_elapsed_ms = self.first_elapsed_ms.load(Ordering::Relaxed);
        let last_elapsed_ms = self.last_elapsed_ms.load(Ordering::Relaxed);
        let active_span_ms = if first_elapsed_ms == u64::MAX {
            0
        } else {
            last_elapsed_ms.saturating_sub(first_elapsed_ms)
        };
        let p95_rank = measured_samples.saturating_mul(95).div_ceil(100).max(1);
        let mut seen = 0u64;
        let mut p95_bucket = 0usize;
        if measured_samples > 0 {
            for (index, bucket) in self.latency_buckets.iter().enumerate() {
                seen = seen.saturating_add(bucket.load(Ordering::Relaxed));
                if seen >= p95_rank {
                    p95_bucket = index;
                    break;
                }
            }
        }
        let current_epoch = (now_elapsed_ms / RECENT_BUCKET_MS) as u32;
        let mut recent_frames = 0u64;
        let mut oldest_epoch = None;
        let mut newest_epoch = None;
        for bucket in &self.recent_buckets {
            let packed = bucket.load(Ordering::Relaxed);
            let epoch = (packed >> 32) as u32;
            let count = (packed as u32) as u64;
            if count == 0 || current_epoch < epoch || current_epoch - epoch >= RECENT_BUCKETS as u32
            {
                continue;
            }
            recent_frames = recent_frames.saturating_add(count);
            oldest_epoch = Some(oldest_epoch.map_or(epoch, |oldest: u32| oldest.min(epoch)));
            newest_epoch = Some(newest_epoch.map_or(epoch, |newest: u32| newest.max(epoch)));
        }
        let recent_window_ms = match (oldest_epoch, newest_epoch) {
            (Some(oldest), Some(newest)) => {
                (newest.saturating_sub(oldest) as u64 + 1) * RECENT_BUCKET_MS
            }
            _ => 0,
        };
        CounterSnapshot {
            frames,
            average_ms: if frames == 0 {
                0.0
            } else {
                total_ns as f64 / frames as f64 / 1_000_000.0
            },
            max_ms: max_ns as f64 / 1_000_000.0,
            p95_ms: if measured_samples == 0 {
                0.0
            } else if p95_bucket == 0 {
                0.5
            } else {
                (1u64 << p95_bucket.min(31)) as f64
            },
            average_fps: if frames < 2 || active_span_ms == 0 {
                0.0
            } else {
                frames.saturating_sub(1) as f64 * 1_000.0 / active_span_ms as f64
            },
            age_ms: if frames == 0 {
                None
            } else {
                Some(now_elapsed_ms.saturating_sub(last_elapsed_ms))
            },
            recent_frames,
            recent_fps: if recent_window_ms == 0 {
                0.0
            } else {
                recent_frames as f64 * 1_000.0 / recent_window_ms as f64
            },
            recent_window_ms,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CounterSnapshot {
    pub frames: u64,
    pub average_ms: f64,
    pub max_ms: f64,
    pub p95_ms: f64,
    pub average_fps: f64,
    pub age_ms: Option<u64>,
    pub recent_frames: u64,
    pub recent_fps: f64,
    pub recent_window_ms: u64,
}

#[derive(Debug)]
pub struct Metrics {
    started: Instant,
    capture: Counter,
    video_encode: Counter,
    video_send: Counter,
    audio_capture: Counter,
    audio_encode: Counter,
    audio_send: Counter,
    video_encode_drops: AtomicU64,
    audio_lagged_frames: AtomicU64,
    video_capture_skipped: AtomicU64,
    video_frame_age_ms: AtomicU64,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            capture: Counter::new(),
            video_encode: Counter::new(),
            video_send: Counter::new(),
            audio_capture: Counter::new(),
            audio_encode: Counter::new(),
            audio_send: Counter::new(),
            video_encode_drops: AtomicU64::new(0),
            audio_lagged_frames: AtomicU64::new(0),
            video_capture_skipped: AtomicU64::new(0),
            video_frame_age_ms: AtomicU64::new(u64::MAX),
        }
    }

    pub fn record_capture(&self, duration: Duration) {
        self.capture.record(self.started, Some(duration));
    }
    pub fn record_video_encode(&self, duration: Duration) {
        self.video_encode.record(self.started, Some(duration));
    }
    pub fn record_video_encode_drop(&self) {
        self.video_encode_drops.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_video_capture_skipped(&self, frames: u64) {
        self.video_capture_skipped
            .fetch_add(frames, Ordering::Relaxed);
    }
    pub fn record_video_send(&self, duration: Duration) {
        self.video_send.record(self.started, Some(duration));
    }
    pub fn record_video_frame_age(&self, age: Duration) {
        self.video_frame_age_ms.store(
            age.as_millis().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }
    pub fn record_audio_capture(&self) {
        self.audio_capture.record(self.started, None);
    }
    pub fn record_audio_encode(&self, duration: Duration) {
        self.audio_encode.record(self.started, Some(duration));
    }
    pub fn record_audio_send(&self, duration: Duration) {
        self.audio_send.record(self.started, Some(duration));
    }
    pub fn record_audio_lagged(&self, frames: u64) {
        self.audio_lagged_frames
            .fetch_add(frames, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let uptime_ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        MetricsSnapshot {
            capture: self.capture.snapshot(uptime_ms),
            video_encode: self.video_encode.snapshot(uptime_ms),
            video_send: self.video_send.snapshot(uptime_ms),
            audio_capture: self.audio_capture.snapshot(uptime_ms),
            audio_encode: self.audio_encode.snapshot(uptime_ms),
            audio_send: self.audio_send.snapshot(uptime_ms),
            uptime_ms,
            video_encode_drops: self.video_encode_drops.load(Ordering::Relaxed),
            video_capture_skipped: self.video_capture_skipped.load(Ordering::Relaxed),
            audio_lagged_frames: self.audio_lagged_frames.load(Ordering::Relaxed),
            video_frame_age_ms: match self.video_frame_age_ms.load(Ordering::Relaxed) {
                u64::MAX => None,
                age => Some(age),
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MetricsSnapshot {
    pub uptime_ms: u64,
    pub capture: CounterSnapshot,
    pub video_encode: CounterSnapshot,
    pub video_send: CounterSnapshot,
    pub audio_capture: CounterSnapshot,
    pub audio_encode: CounterSnapshot,
    pub audio_send: CounterSnapshot,
    pub video_encode_drops: u64,
    pub video_capture_skipped: u64,
    pub audio_lagged_frames: u64,
    pub video_frame_age_ms: Option<u64>,
}
