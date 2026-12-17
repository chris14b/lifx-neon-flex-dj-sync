//! Real-time CoreAudio capture and FFT frequency-band / onset analysis.

pub mod analyzer;
pub mod capture;

pub use analyzer::{
    AgcConfig, AgcMode, AudioAnalysisFrame, AudioAnalyzerConfig, DEFAULT_FFT_SIZE,
    DEFAULT_HOP_SIZE, DEFAULT_SAMPLE_RATE_HZ, FftAnalyzer, FrequencyBand, OnsetConfig,
    SmoothingConfig, default_frequency_bands,
};
pub use capture::{
    AudioCaptureService, AudioCaptureStatus, AudioHandle, AudioInputDeviceInfo, AudioServiceState,
    AudioTelemetry, list_input_devices,
};
