//! Real-time CoreAudio input capture via `cpal` and lock-free `ringbuf` transfer.
//!
//! The CoreAudio callback never allocates, blocks, or takes locks: it downmixes incoming
//! interleaved frames into a fixed stack scratch buffer and pushes into a lock-free SPSC
//! `ringbuf::HeapRb<f32>`. A dedicated analysis thread drains the ring buffer, drives
//! [`FftAnalyzer`], updates UI-readable telemetry, and pushes [`AudioSignals`] to
//! [`RenderEngineHandle::set_audio`].

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Sample, SampleFormat, SizedSample, Stream, StreamConfig, SupportedBufferSize};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use tracing::{debug, info, warn};

use crate::audio::analyzer::{AudioAnalysisFrame, AudioAnalyzerConfig, FftAnalyzer};
use crate::engine::RenderEngineHandle;
use crate::error::{LightsError, Result};
use crate::types::AudioSignals;

/// Target CoreAudio input buffer size in frames (~2.7 ms at 48 kHz) when supported by the device.
const TARGET_INPUT_BUFFER_FRAMES: u32 = 128;

/// Ring buffer capacity in mono `f32` samples (~85 ms at 48 kHz) to bound worst-case backlog latency.
const DEFAULT_RINGBUF_CAPACITY_SAMPLES: usize = 4096;

/// Maximum queued samples kept before dropping old audio to stay real-time (~42 ms at 48 kHz).
const MAX_RINGBUF_BACKLOG_SAMPLES: usize = 2048;

/// Stack scratch size used inside the real-time audio callback for mono downmixing.
const CALLBACK_DOWNMIX_SCRATCH: usize = 256;

/// Analysis thread drain chunk size in mono `f32` samples.
const DRAIN_CHUNK_SAMPLES: usize = 1024;

/// Metadata describing an available CoreAudio input device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInputDeviceInfo {
    /// Device display name reported by CoreAudio / `cpal`.
    pub name: String,
    /// Whether this device is currently the OS default input device.
    pub is_default: bool,
    /// Native default sample rate in Hz.
    pub default_sample_rate_hz: u32,
    /// Native default input channel count.
    pub channels: u16,
}

/// Live stream status for the audio capture service.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AudioCaptureStatus {
    /// No audio input stream is active.
    #[default]
    Idle,
    /// Actively capturing audio from a CoreAudio input device.
    Capturing {
        device_name: String,
        sample_rate_hz: u32,
        channels: u16,
        buffer_frames: Option<u32>,
    },
    /// Stream creation or runtime audio error occurred.
    Error(String),
}

/// Live diagnostics and latest DSP frame exposed to the UI.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AudioTelemetry {
    /// Total FFT hops evaluated while capturing.
    pub frames_analyzed: u64,
    /// Total spectral-flux onsets detected.
    pub onsets_detected: u64,
    /// Samples dropped because the lock-free ring buffer was full or trimmed for latency.
    pub dropped_samples: u64,
    /// Non-fatal stream error callbacks reported by CoreAudio.
    pub callback_errors: u64,
    /// Actual frame count per callback delivered by CoreAudio (`data.len() / channels`).
    pub actual_callback_frames: u32,
    /// Smoothed wall-clock interval between CoreAudio callbacks in milliseconds.
    pub callback_interval_ms: f32,
    /// Samples waiting in the ring buffer right before the latest drain.
    pub ringbuf_queued_samples: usize,
    /// Microseconds spent evaluating FFT + pushing `ShowState::audio` on the last drain.
    pub eval_time_us: u64,
    /// Latest complete analysis frame for UI band meters and diagnostics.
    pub last_analysis: Option<AudioAnalysisFrame>,
}

/// Thread-safe snapshot of audio device enumeration, stream status, config, and meters.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioServiceState {
    pub status: AudioCaptureStatus,
    pub devices: Vec<AudioInputDeviceInfo>,
    pub selected_device: Option<String>,
    pub config: AudioAnalyzerConfig,
    pub telemetry: AudioTelemetry,
}

impl Default for AudioServiceState {
    fn default() -> Self {
        Self {
            status: AudioCaptureStatus::Idle,
            devices: Vec::new(),
            selected_device: None,
            config: AudioAnalyzerConfig::default(),
            telemetry: AudioTelemetry::default(),
        }
    }
}

/// Enumerates currently available audio input devices via `cpal`.
pub fn list_input_devices() -> Result<Vec<AudioInputDeviceInfo>> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|dev| dev.name().ok());

    let devices = host
        .input_devices()
        .map_err(|err| LightsError::Io(std::io::Error::other(format!("cpal input_devices: {err}"))))?;

    let mut out = Vec::new();
    for dev in devices {
        let Ok(name) = dev.name() else {
            continue;
        };
        let (default_sample_rate_hz, channels) = match dev.default_input_config() {
            Ok(cfg) => (cfg.sample_rate().0, cfg.channels()),
            Err(_) => (48_000, 2),
        };
        let is_default = default_name.as_deref() == Some(name.as_str());
        out.push(AudioInputDeviceInfo {
            name,
            is_default,
            default_sample_rate_hz,
            channels,
        });
    }
    Ok(out)
}

#[derive(Debug)]
enum AudioCommand {
    RefreshDevices,
    SelectDevice(Option<String>),
    SelectDefaultDevice,
    UpdateConfig(AudioAnalyzerConfig),
    Shutdown,
}

/// Cloneable non-blocking handle for controlling CoreAudio capture and reading live meters.
#[derive(Debug, Clone)]
pub struct AudioHandle {
    cmd_tx: mpsc::Sender<AudioCommand>,
    state: Arc<Mutex<AudioServiceState>>,
}

impl AudioHandle {
    /// Returns a snapshot of device list, capture status, analyzer config, and live band meters.
    #[must_use]
    pub fn snapshot(&self) -> AudioServiceState {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Triggers asynchronous re-enumeration of CoreAudio input devices.
    pub fn refresh_devices(&self) {
        let _ = self.cmd_tx.send(AudioCommand::RefreshDevices);
    }

    /// Selects and starts capturing from `device_name`, or stops capture when `None`.
    pub fn select_device(&self, device_name: Option<String>) {
        let _ = self.cmd_tx.send(AudioCommand::SelectDevice(device_name));
    }

    /// Selects and starts capturing from the OS default input device.
    pub fn select_default_device(&self) {
        let _ = self.cmd_tx.send(AudioCommand::SelectDefaultDevice);
    }

    /// Stops any active audio capture stream and resets [`AudioSignals`] to zero.
    pub fn stop(&self) {
        let _ = self.cmd_tx.send(AudioCommand::SelectDevice(None));
    }

    /// Updates analyzer smoothing, AGC, onset, and band definitions on the analysis thread.
    pub fn update_config(&self, config: AudioAnalyzerConfig) {
        let _ = self.cmd_tx.send(AudioCommand::UpdateConfig(config));
    }
}

/// Background CoreAudio capture and FFT analysis service.
#[derive(Debug)]
pub struct AudioCaptureService {
    handle: AudioHandle,
    thread: Option<JoinHandle<()>>,
}

impl AudioCaptureService {
    /// Spawns the audio capture & FFT analysis thread wired to [`RenderEngineHandle::set_audio`].
    pub fn spawn(config: AudioAnalyzerConfig, engine: RenderEngineHandle) -> Result<Self> {
        config.validate()?;
        let analyzer = FftAnalyzer::new(config.clone())?;
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(AudioServiceState {
            config,
            ..AudioServiceState::default()
        }));

        let thread_state = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("audio-analyzer".to_owned())
            .spawn(move || {
                run_audio_thread(analyzer, engine, cmd_rx, thread_state);
            })
            .map_err(LightsError::Io)?;

        Ok(Self {
            handle: AudioHandle { cmd_tx, state },
            thread: Some(thread),
        })
    }

    /// Returns a cloneable [`AudioHandle`] for the UI and controllers.
    #[must_use]
    pub fn handle(&self) -> AudioHandle {
        self.handle.clone()
    }

    /// Stops capture and joins the analysis thread cleanly.
    pub fn shutdown(mut self) -> Result<()> {
        let _ = self.handle.cmd_tx.send(AudioCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            handle.join().map_err(|_| {
                LightsError::Io(std::io::Error::other(
                    "audio analysis thread panicked during shutdown",
                ))
            })?;
        }
        Ok(())
    }
}

impl Drop for AudioCaptureService {
    fn drop(&mut self) {
        let _ = self.handle.cmd_tx.send(AudioCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct ActiveStream {
    _stream: Stream,
    device_name: String,
    sample_rate_hz: u32,
    channels: u16,
    buffer_frames: Option<u32>,
    consumer: HeapCons<f32>,
    dropped_samples: Arc<AtomicU64>,
    callback_errors: Arc<AtomicU64>,
    actual_callback_frames: Arc<AtomicU32>,
    callback_interval_us: Arc<AtomicU64>,
    last_stream_error: Arc<Mutex<Option<String>>>,
}

/// Preferred default audio input device name (auto-selected on startup if present).
pub const DEFAULT_AUDIO_INPUT_DEVICE_NAME: &str = "BlackHole 2ch";

fn find_preferred_default_device(shared_state: &Arc<Mutex<AudioServiceState>>) -> Option<String> {
    let guard = shared_state.lock().unwrap_or_else(PoisonError::into_inner);
    guard
        .devices
        .iter()
        .find(|d| d.name.eq_ignore_ascii_case(DEFAULT_AUDIO_INPUT_DEVICE_NAME))
        .map(|d| d.name.clone())
}

fn run_audio_thread(
    mut analyzer: FftAnalyzer,
    engine: RenderEngineHandle,
    cmd_rx: mpsc::Receiver<AudioCommand>,
    shared_state: Arc<Mutex<AudioServiceState>>,
) {
    refresh_devices_into(&shared_state);

    let mut active: Option<ActiveStream> = None;
    let mut drain_buf = [0.0f32; DRAIN_CHUNK_SAMPLES];

    if let Some(preferred_name) = find_preferred_default_device(&shared_state) {
        match open_input_stream_by_name(Some(&preferred_name)) {
            Ok(stream) => {
                activate_stream(stream, &mut analyzer, &shared_state, &mut active);
            }
            Err(err) => {
                warn!(device = %preferred_name, error = %err, "Failed to auto-open preferred default audio input device");
            }
        }
    }

    loop {
        let wait = if active.is_some() {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(50)
        };

        let first_cmd = match cmd_rx.recv_timeout(wait) {
            Ok(cmd) => Some(cmd),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let mut shutdown = false;
        for cmd in first_cmd.into_iter().chain(cmd_rx.try_iter()) {
            match cmd {
                AudioCommand::RefreshDevices => {
                    refresh_devices_into(&shared_state);
                }
                AudioCommand::SelectDevice(None) => {
                    active = None;
                    analyzer.reset();
                    engine.set_audio(AudioSignals::default());
                    let mut guard = shared_state.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.status = AudioCaptureStatus::Idle;
                    guard.selected_device = None;
                    guard.telemetry.last_analysis = None;
                }
                AudioCommand::SelectDevice(Some(name)) => {
                    active = None;
                    analyzer.reset();
                    match open_input_stream_by_name(Some(&name)) {
                        Ok(stream) => {
                            activate_stream(stream, &mut analyzer, &shared_state, &mut active);
                        }
                        Err(err) => {
                            warn!(device = %name, error = %err, "Failed to open audio input device");
                            engine.set_audio(AudioSignals::default());
                            let mut guard =
                                shared_state.lock().unwrap_or_else(PoisonError::into_inner);
                            guard.status = AudioCaptureStatus::Error(err.to_string());
                            guard.selected_device = Some(name);
                            guard.telemetry.last_analysis = None;
                        }
                    }
                }
                AudioCommand::SelectDefaultDevice => {
                    active = None;
                    analyzer.reset();
                    refresh_devices_into(&shared_state);
                    let target = find_preferred_default_device(&shared_state);
                    match open_input_stream_by_name(target.as_deref()) {
                        Ok(stream) => {
                            activate_stream(stream, &mut analyzer, &shared_state, &mut active);
                        }
                        Err(err) => {
                            warn!(error = %err, "Failed to open default audio input device");
                            engine.set_audio(AudioSignals::default());
                            let mut guard =
                                shared_state.lock().unwrap_or_else(PoisonError::into_inner);
                            guard.status = AudioCaptureStatus::Error(err.to_string());
                            guard.telemetry.last_analysis = None;
                        }
                    }
                }
                AudioCommand::UpdateConfig(mut new_cfg) => {
                    if let Some(stream) = &active {
                        new_cfg.sample_rate_hz = stream.sample_rate_hz as f32;
                    }
                    match analyzer.set_config(new_cfg.clone()) {
                        Ok(()) => {
                            let mut guard =
                                shared_state.lock().unwrap_or_else(PoisonError::into_inner);
                            guard.config = new_cfg;
                        }
                        Err(err) => {
                            warn!(error = %err, "Rejected invalid audio analyzer config update");
                        }
                    }
                }
                AudioCommand::Shutdown => {
                    shutdown = true;
                    break;
                }
            }
        }

        if shutdown {
            break;
        }

        if let Some(stream) = active.as_mut() {
            let queued_before = stream.consumer.occupied_len();
            if queued_before > MAX_RINGBUF_BACKLOG_SAMPLES {
                let to_skip = queued_before - (MAX_RINGBUF_BACKLOG_SAMPLES / 2);
                let skipped = stream.consumer.skip(to_skip);
                stream
                    .dropped_samples
                    .fetch_add(skipped as u64, Ordering::Relaxed);
            }

            let eval_start = Instant::now();
            let mut latest_frame: Option<AudioAnalysisFrame> = None;
            let mut batch_onset = false;
            let mut batch_frames: u64 = 0;
            let mut batch_onsets: u64 = 0;

            loop {
                let n = stream.consumer.pop_slice(&mut drain_buf);
                if n == 0 {
                    break;
                }
                analyzer.push_samples(&drain_buf[..n], |frame| {
                    batch_frames += 1;
                    if frame.signals.onset {
                        batch_onset = true;
                        batch_onsets += 1;
                    }
                    latest_frame = Some(frame.clone());
                });
            }

            let dropped = stream.dropped_samples.load(Ordering::Relaxed);
            let cb_errors = stream.callback_errors.load(Ordering::Relaxed);
            let actual_cb_frames = stream.actual_callback_frames.load(Ordering::Relaxed);
            let cb_interval_ms =
                stream.callback_interval_us.load(Ordering::Relaxed) as f32 / 1000.0;
            let stream_err = stream
                .last_stream_error
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();

            if let Some(mut frame) = latest_frame {
                frame.signals.onset = batch_onset;
                engine.set_audio(frame.signals.clone());
                let eval_us = eval_start.elapsed().as_micros() as u64;

                let mut guard = shared_state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.telemetry.frames_analyzed =
                    guard.telemetry.frames_analyzed.saturating_add(batch_frames);
                guard.telemetry.onsets_detected =
                    guard.telemetry.onsets_detected.saturating_add(batch_onsets);
                guard.telemetry.dropped_samples = dropped;
                guard.telemetry.callback_errors = cb_errors;
                guard.telemetry.actual_callback_frames = actual_cb_frames;
                guard.telemetry.callback_interval_ms = cb_interval_ms;
                guard.telemetry.ringbuf_queued_samples = queued_before;
                guard.telemetry.eval_time_us = eval_us;
                guard.telemetry.last_analysis = Some(frame);
                if let Some(err) = stream_err {
                    guard.status = AudioCaptureStatus::Error(err);
                }
            } else {
                let mut guard = shared_state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.telemetry.dropped_samples = dropped;
                guard.telemetry.callback_errors = cb_errors;
                guard.telemetry.actual_callback_frames = actual_cb_frames;
                guard.telemetry.callback_interval_ms = cb_interval_ms;
                guard.telemetry.ringbuf_queued_samples = queued_before;
                if let Some(err) = stream_err {
                    guard.status = AudioCaptureStatus::Error(err);
                }
            }
        }
    }

    drop(active);
    engine.set_audio(AudioSignals::default());
    debug!("Audio analysis thread exited");
}

fn activate_stream(
    stream: ActiveStream,
    analyzer: &mut FftAnalyzer,
    shared_state: &Arc<Mutex<AudioServiceState>>,
    slot: &mut Option<ActiveStream>,
) {
    let mut cfg = analyzer.config().clone();
    cfg.sample_rate_hz = stream.sample_rate_hz as f32;
    if let Err(err) = analyzer.set_config(cfg.clone()) {
        warn!(error = %err, "Failed to update analyzer sample rate");
    }

    info!(
        device = %stream.device_name,
        sample_rate_hz = stream.sample_rate_hz,
        channels = stream.channels,
        buffer_frames = ?stream.buffer_frames,
        "Started CoreAudio input capture"
    );

    let mut guard = shared_state.lock().unwrap_or_else(PoisonError::into_inner);
    guard.status = AudioCaptureStatus::Capturing {
        device_name: stream.device_name.clone(),
        sample_rate_hz: stream.sample_rate_hz,
        channels: stream.channels,
        buffer_frames: stream.buffer_frames,
    };
    guard.selected_device = Some(stream.device_name.clone());
    guard.config = cfg;
    guard.telemetry.dropped_samples = 0;
    guard.telemetry.callback_errors = 0;
    guard.telemetry.last_analysis = None;
    *slot = Some(stream);
}

fn refresh_devices_into(shared_state: &Arc<Mutex<AudioServiceState>>) {
    match list_input_devices() {
        Ok(devices) => {
            let mut guard = shared_state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.devices = devices;
        }
        Err(err) => {
            warn!(error = %err, "Failed to enumerate CoreAudio input devices");
        }
    }
}

fn open_input_stream_by_name(requested_name: Option<&str>) -> Result<ActiveStream> {
    let host = cpal::default_host();
    let device = match requested_name {
        Some(target_name) => {
            let mut matched = None;
            let devices = host.input_devices().map_err(|err| {
                LightsError::Io(std::io::Error::other(format!("cpal input_devices: {err}")))
            })?;
            for dev in devices {
                if let Ok(name) = dev.name()
                    && name.eq_ignore_ascii_case(target_name)
                {
                    matched = Some(dev);
                    break;
                }
            }
            matched.ok_or_else(|| {
                LightsError::InvalidInput(format!("audio input device `{target_name}` not found"))
            })?
        }
        None => host.default_input_device().ok_or_else(|| {
            LightsError::InvalidInput("no default audio input device available".to_owned())
        })?,
    };

    let device_name = device.name().unwrap_or_else(|_| "Unknown Input".to_owned());
    let supported = device.default_input_config().map_err(|err| {
        LightsError::Io(std::io::Error::other(format!(
            "default_input_config for `{device_name}`: {err}"
        )))
    })?;

    let sample_format = supported.sample_format();
    let requested_buf_frames = match *supported.buffer_size() {
        SupportedBufferSize::Range { min, max } => {
            Some(TARGET_INPUT_BUFFER_FRAMES.clamp(min, max))
        }
        SupportedBufferSize::Unknown => None,
    };
    let mut stream_cfg: StreamConfig = supported.into();
    if let Some(frames) = requested_buf_frames {
        stream_cfg.buffer_size = BufferSize::Fixed(frames);
    }
    let sample_rate_hz = stream_cfg.sample_rate.0;
    let channels = stream_cfg.channels;

    let rb = HeapRb::<f32>::new(DEFAULT_RINGBUF_CAPACITY_SAMPLES);
    let (prod, cons) = rb.split();
    let dropped_samples = Arc::new(AtomicU64::new(0));
    let callback_errors = Arc::new(AtomicU64::new(0));
    let actual_callback_frames = Arc::new(AtomicU32::new(0));
    let callback_interval_us = Arc::new(AtomicU64::new(0));
    let last_stream_error = Arc::new(Mutex::new(None));

    let (stream, actual_buf_frames) = match build_typed_input_stream(
        &device,
        &stream_cfg,
        sample_format,
        prod,
        Arc::clone(&dropped_samples),
        Arc::clone(&callback_errors),
        Arc::clone(&actual_callback_frames),
        Arc::clone(&callback_interval_us),
        Arc::clone(&last_stream_error),
    ) {
        Ok(stream) => (stream, requested_buf_frames),
        Err(first_err) if requested_buf_frames.is_some() => {
            warn!(
                device = %device_name,
                error = %first_err,
                "Fixed low-latency buffer size rejected; falling back to device default"
            );
            stream_cfg.buffer_size = BufferSize::Default;
            let rb_fb = HeapRb::<f32>::new(DEFAULT_RINGBUF_CAPACITY_SAMPLES);
            let (prod_fb, cons_fb) = rb_fb.split();
            let stream = build_typed_input_stream(
                &device,
                &stream_cfg,
                sample_format,
                prod_fb,
                Arc::clone(&dropped_samples),
                Arc::clone(&callback_errors),
                Arc::clone(&actual_callback_frames),
                Arc::clone(&callback_interval_us),
                Arc::clone(&last_stream_error),
            )?;
            return finish_stream_start(
                stream,
                device_name,
                sample_rate_hz,
                channels,
                None,
                cons_fb,
                dropped_samples,
                callback_errors,
                actual_callback_frames,
                callback_interval_us,
                last_stream_error,
            );
        }
        Err(err) => return Err(err),
    };

    finish_stream_start(
        stream,
        device_name,
        sample_rate_hz,
        channels,
        actual_buf_frames,
        cons,
        dropped_samples,
        callback_errors,
        actual_callback_frames,
        callback_interval_us,
        last_stream_error,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_stream_start(
    stream: Stream,
    device_name: String,
    sample_rate_hz: u32,
    channels: u16,
    buffer_frames: Option<u32>,
    consumer: HeapCons<f32>,
    dropped_samples: Arc<AtomicU64>,
    callback_errors: Arc<AtomicU64>,
    actual_callback_frames: Arc<AtomicU32>,
    callback_interval_us: Arc<AtomicU64>,
    last_stream_error: Arc<Mutex<Option<String>>>,
) -> Result<ActiveStream> {
    stream.play().map_err(|err| {
        LightsError::Io(std::io::Error::other(format!(
            "failed to start stream for `{device_name}`: {err}"
        )))
    })?;

    Ok(ActiveStream {
        _stream: stream,
        device_name,
        sample_rate_hz,
        channels,
        buffer_frames,
        consumer,
        dropped_samples,
        callback_errors,
        actual_callback_frames,
        callback_interval_us,
        last_stream_error,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_typed_input_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_format: SampleFormat,
    prod: HeapProd<f32>,
    dropped_samples: Arc<AtomicU64>,
    callback_errors: Arc<AtomicU64>,
    actual_callback_frames: Arc<AtomicU32>,
    callback_interval_us: Arc<AtomicU64>,
    last_stream_error: Arc<Mutex<Option<String>>>,
) -> Result<Stream> {
    match sample_format {
        SampleFormat::F32 => build_stream_for_sample::<f32>(
            device,
            config,
            prod,
            dropped_samples,
            callback_errors,
            actual_callback_frames,
            callback_interval_us,
            last_stream_error,
        ),
        SampleFormat::I16 => build_stream_for_sample::<i16>(
            device,
            config,
            prod,
            dropped_samples,
            callback_errors,
            actual_callback_frames,
            callback_interval_us,
            last_stream_error,
        ),
        SampleFormat::I32 => build_stream_for_sample::<i32>(
            device,
            config,
            prod,
            dropped_samples,
            callback_errors,
            actual_callback_frames,
            callback_interval_us,
            last_stream_error,
        ),
        SampleFormat::U16 => build_stream_for_sample::<u16>(
            device,
            config,
            prod,
            dropped_samples,
            callback_errors,
            actual_callback_frames,
            callback_interval_us,
            last_stream_error,
        ),
        SampleFormat::U32 => build_stream_for_sample::<u32>(
            device,
            config,
            prod,
            dropped_samples,
            callback_errors,
            actual_callback_frames,
            callback_interval_us,
            last_stream_error,
        ),
        SampleFormat::I8 => build_stream_for_sample::<i8>(
            device,
            config,
            prod,
            dropped_samples,
            callback_errors,
            actual_callback_frames,
            callback_interval_us,
            last_stream_error,
        ),
        SampleFormat::U8 => build_stream_for_sample::<u8>(
            device,
            config,
            prod,
            dropped_samples,
            callback_errors,
            actual_callback_frames,
            callback_interval_us,
            last_stream_error,
        ),
        SampleFormat::F64 => build_stream_for_sample::<f64>(
            device,
            config,
            prod,
            dropped_samples,
            callback_errors,
            actual_callback_frames,
            callback_interval_us,
            last_stream_error,
        ),
        other => Err(LightsError::InvalidInput(format!(
            "unsupported audio sample format `{other:?}`"
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_stream_for_sample<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut prod: HeapProd<f32>,
    dropped_samples: Arc<AtomicU64>,
    callback_errors: Arc<AtomicU64>,
    actual_callback_frames: Arc<AtomicU32>,
    callback_interval_us: Arc<AtomicU64>,
    last_stream_error: Arc<Mutex<Option<String>>>,
) -> Result<Stream>
where
    T: SizedSample,
    f32: cpal::FromSample<T>,
{
    let channels = usize::from(config.channels.max(1));
    let mut prev_cb_at: Option<Instant> = None;
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _info| {
                let now = Instant::now();
                if let Some(prev) = prev_cb_at {
                    let dt_us = now.saturating_duration_since(prev).as_micros() as u64;
                    callback_interval_us.store(dt_us, Ordering::Relaxed);
                }
                prev_cb_at = Some(now);
                let frames = (data.len() / channels) as u32;
                actual_callback_frames.store(frames, Ordering::Relaxed);
                push_downmixed_samples(data, channels, &mut prod, &dropped_samples);
            },
            move |err| {
                callback_errors.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut guard) = last_stream_error.try_lock() {
                    *guard = Some(err.to_string());
                }
            },
            None,
        )
        .map_err(|err| {
            LightsError::Io(std::io::Error::other(format!(
                "build_input_stream failed: {err}"
            )))
        })
}

/// Real-time-safe (zero-allocation, lock-free) downmix of interleaved samples to mono `ringbuf`.
fn push_downmixed_samples<T>(
    data: &[T],
    channels: usize,
    prod: &mut HeapProd<f32>,
    dropped: &AtomicU64,
) where
    T: Sample,
    f32: cpal::FromSample<T>,
{
    if channels == 0 || data.is_empty() {
        return;
    }

    let mut scratch = [0.0f32; CALLBACK_DOWNMIX_SCRATCH];
    let inv_channels = 1.0 / (channels as f32);
    let mut idx = 0usize;

    for frame in data.chunks_exact(channels) {
        let mut sum = 0.0f32;
        for sample in frame {
            sum += sample.to_sample::<f32>();
        }
        scratch[idx] = sum * inv_channels;
        idx += 1;

        if idx == scratch.len() {
            let pushed = prod.push_slice(&scratch);
            if pushed < scratch.len() {
                dropped.fetch_add((scratch.len() - pushed) as u64, Ordering::Relaxed);
            }
            idx = 0;
        }
    }

    if idx > 0 {
        let pushed = prod.push_slice(&scratch[..idx]);
        if pushed < idx {
            dropped.fetch_add((idx - pushed) as u64, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_pushes_mono_samples_and_tracks_overflow_without_blocking() {
        let rb = HeapRb::<f32>::new(4);
        let (mut prod, mut cons) = rb.split();
        let dropped = AtomicU64::new(0);

        // 3 stereo frames -> 3 mono samples: (1 + -1)/2 = 0.0, (0.5 + 0.5)/2 = 0.5, (0.2 + 0.6)/2 = 0.4
        let stereo = [1.0f32, -1.0, 0.5, 0.5, 0.2, 0.6];
        push_downmixed_samples(&stereo, 2, &mut prod, &dropped);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);

        let mut out = [0.0f32; 4];
        let n = cons.pop_slice(&mut out);
        assert_eq!(n, 3);
        assert!((out[0] - 0.0).abs() < 1e-6);
        assert!((out[1] - 0.5).abs() < 1e-6);
        assert!((out[2] - 0.4).abs() < 1e-6);

        // Overflow test: capacity 4, push 6 mono frames.
        let mono = [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6];
        push_downmixed_samples(&mono, 1, &mut prod, &dropped);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn list_input_devices_enumerates_without_panicking() {
        // CoreAudio device enumeration may return empty or local devices in sandbox,
        // but must complete cleanly without panicking.
        let _ = list_input_devices();
    }
}
