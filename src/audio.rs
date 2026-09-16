use log::{info, warn};
use std::collections::VecDeque;
use std::sync::Arc;
use std::thread;
use tokio::sync::broadcast;
use wasapi::{AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

use crate::metrics::Metrics;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const FRAME_SAMPLES: usize = 480; // 10 ms at 48 kHz

const AUDIO_QUEUE_FRAMES: usize = 16; // Keep the queue bounded at 160 ms.
const BYTES_PER_SAMPLE: usize = std::mem::size_of::<f32>();

#[derive(Debug)]
pub struct AudioHub {
    frames: broadcast::Sender<Arc<Vec<f32>>>,
}

impl AudioHub {
    pub fn start(metrics: Arc<Metrics>) -> Arc<Self> {
        // Audio must keep its time order. A watch channel can overwrite a frame
        // between two sender ticks, which made the old pump synthesize silence
        // whenever capture and network pacing were not perfectly aligned.
        // A small broadcast queue gives every peer its own bounded cursor.
        let (tx, _) = broadcast::channel(AUDIO_QUEUE_FRAMES);
        let capture_tx = tx.clone();
        thread::Builder::new()
            .name("lanflow-wasapi-loopback".to_owned())
            .spawn(move || capture_loop(capture_tx, metrics))
            .expect("failed to create audio capture thread");
        Arc::new(Self { frames: tx })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Vec<f32>>> {
        self.frames.subscribe()
    }
}

fn capture_loop(tx: broadcast::Sender<Arc<Vec<f32>>>, metrics: Arc<Metrics>) {
    if let Err(error) = capture_loop_inner(&tx, &metrics) {
        warn!("WASAPI loopback stopped: {error}");
    }
}

fn capture_loop_inner(
    tx: &broadcast::Sender<Arc<Vec<f32>>>,
    metrics: &Metrics,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    wasapi::initialize_mta().ok()?;
    let enumerator = DeviceEnumerator::new()?;
    // Open the render endpoint, then initialize it as a shared capture stream;
    // WASAPI uses that direction pair to enable speaker loopback.
    let device = enumerator.get_default_device(&Direction::Render)?;
    let mut client: AudioClient = device.get_iaudioclient()?;
    let format = WaveFormat::new(
        32,
        32,
        &SampleType::Float,
        SAMPLE_RATE as usize,
        CHANNELS,
        None,
    );
    let (_default_period, min_period) = client.get_device_period()?;
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: min_period,
    };
    client.initialize_client(&format, &Direction::Capture, &mode)?;
    let event = client.set_get_eventhandle()?;
    let capture = client.get_audiocaptureclient()?;
    let frame_bytes = FRAME_SAMPLES * CHANNELS * BYTES_PER_SAMPLE;
    let mut queue = VecDeque::<u8>::with_capacity(frame_bytes * 4);
    client.start_stream()?;
    info!("WASAPI loopback started: 48 kHz stereo float");

    loop {
        capture.read_from_device_to_deque(&mut queue)?;
        while queue.len() >= frame_bytes {
            // Drain the whole frame in one operation. Popping one byte at a
            // time was needlessly expensive on the WASAPI capture thread.
            let bytes = queue.drain(..frame_bytes).collect::<Vec<_>>();
            let samples = bytes
                .chunks_exact(BYTES_PER_SAMPLE)
                .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
                .collect::<Vec<_>>();
            let _ = tx.send(Arc::new(samples));
            metrics.record_audio_capture();
        }
        if event.wait_for_event(100_000).is_err() {
            // A timeout is harmless; read again immediately so a delayed
            // event does not add another artificial 5 ms gap to the stream.
            continue;
        }
    }
}
