use core_proto::{AudioCodec, AudioConfig, AudioFrame};

use crate::error::HostError;

/// Clean trait boundary for host audio loopback capture (`AUDIO_CONFIG` / `AUDIO_FRAME`),
/// ready for WASAPI loopback integration without C-library build risks.
pub trait AudioCapturer: Send {
    fn config(&self) -> AudioConfig;
    fn start(&mut self) -> Result<(), HostError>;
    fn poll_frame(&mut self) -> Result<Option<AudioFrame>, HostError>;
    fn stop(&mut self);
}

pub struct NullAudioCapturer {
    config: AudioConfig,
}

impl Default for NullAudioCapturer {
    fn default() -> Self {
        Self {
            config: AudioConfig {
                codec: AudioCodec::Opus,
                sample_rate: 48_000,
                channels: 2,
            },
        }
    }
}

impl AudioCapturer for NullAudioCapturer {
    fn config(&self) -> AudioConfig {
        self.config.clone()
    }

    fn start(&mut self) -> Result<(), HostError> {
        Ok(())
    }

    fn poll_frame(&mut self) -> Result<Option<AudioFrame>, HostError> {
        Ok(None)
    }

    fn stop(&mut self) {}
}
