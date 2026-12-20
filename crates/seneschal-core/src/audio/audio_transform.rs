use anyhow::{Context, Result};
use rubato::{FftFixedIn, Resampler};
use tracing::{debug, info, warn};

use crate::audio::audio_capture::AudioChunk;
use seneschal_common::config::Config;

/// Transformed audio ready to be sent to services
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TransformedAudio {
    /// PCM audio data as bytes (format depends on config)
    pub data: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
    pub bit_depth: u16,
}

#[allow(dead_code)]
pub struct AudioTransformer {
    target_sample_rate: u32,
    target_channels: u16,
    target_bit_depth: u16,
    resampler: Option<FftFixedIn<f32>>,
    source_sample_rate: u32,
    source_channels: u16,
    chunk_size: usize,
}

#[allow(dead_code)]
impl AudioTransformer {
    pub fn new(config: &Config, source_sample_rate: u32, source_channels: u16) -> Result<Self> {
        let chunk_size = config.samples_per_chunk();

        let resampler = if source_sample_rate != config.sample_rate {
            info!(
                "Creating resampler: {} Hz -> {} Hz",
                source_sample_rate, config.sample_rate
            );
            Some(
                FftFixedIn::<f32>::new(
                    source_sample_rate as usize,
                    config.sample_rate as usize,
                    chunk_size,
                    2, // Sub-chunks for better quality
                    config.channels as usize,
                )
                .context("Failed to create resampler")?,
            )
        } else {
            None
        };

        Ok(Self {
            target_sample_rate: config.sample_rate,
            target_channels: config.channels,
            target_bit_depth: 16,
            resampler,
            source_sample_rate,
            source_channels,
            chunk_size,
        })
    }

    /// Transform audio chunk to target format
    pub fn transform(&mut self, chunk: AudioChunk) -> Result<TransformedAudio> {
        // Step 1: Convert to mono if needed
        let mono_samples = if chunk.channels > 1 && self.target_channels == 1 {
            self.to_mono(&chunk.samples, chunk.channels)
        } else if chunk.channels == 1 && self.target_channels > 1 {
            // Duplicate mono to stereo
            self.to_stereo(&chunk.samples)
        } else {
            chunk.samples
        };

        // Step 2: Resample if needed
        let resampled = if let Some(ref mut resampler) = self.resampler {
            Self::resample(resampler, &mono_samples, self.target_channels)?
        } else {
            mono_samples
        };

        // Step 3: Convert to target bit depth and format
        let data = self.to_pcm_bytes(&resampled);

        debug!(
            "Transformed {} samples to {} bytes",
            resampled.len(),
            data.len()
        );

        Ok(TransformedAudio {
            data,
            sample_rate: self.target_sample_rate,
            channels: self.target_channels,
            bit_depth: self.target_bit_depth,
        })
    }

    /// Convert multi-channel audio to mono by averaging channels
    fn to_mono(&self, samples: &[f32], channels: u16) -> Vec<f32> {
        samples
            .chunks(channels as usize)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect()
    }

    /// Convert mono to stereo by duplicating samples
    fn to_stereo(&self, samples: &[f32]) -> Vec<f32> {
        samples.iter().flat_map(|&s| [s, s]).collect()
    }

    /// Resample audio to target sample rate
    fn resample(
        resampler: &mut FftFixedIn<f32>,
        samples: &[f32],
        target_channels: u16,
    ) -> Result<Vec<f32>> {
        // rubato expects Vec<Vec<f32>> where outer vec is channels
        let channels_data = if target_channels == 1 {
            vec![samples.to_vec()]
        } else {
            // Split interleaved samples into channels
            let mut channels: Vec<Vec<f32>> = vec![Vec::new(); target_channels as usize];
            for (i, &sample) in samples.iter().enumerate() {
                channels[i % target_channels as usize].push(sample);
            }
            channels
        };

        // Pad or truncate to expected chunk size
        let chunk_size = resampler.input_frames_max();
        let channels_data: Vec<Vec<f32>> = channels_data
            .into_iter()
            .map(|mut ch| {
                ch.resize(chunk_size, 0.0);
                ch
            })
            .collect();

        let resampled = resampler
            .process(&channels_data, None)
            .context("Resampling failed")?;

        // Interleave channels back
        if resampled.len() == 1 {
            Ok(resampled.into_iter().next().unwrap())
        } else {
            let len = resampled[0].len();
            let mut interleaved = Vec::with_capacity(len * resampled.len());
            for i in 0..len {
                for ch in &resampled {
                    interleaved.push(ch[i]);
                }
            }
            Ok(interleaved)
        }
    }

    /// Convert f32 samples to PCM bytes based on target bit depth
    fn to_pcm_bytes(&self, samples: &[f32]) -> Vec<u8> {
        match self.target_bit_depth {
            16 => {
                // Convert to 16-bit signed little-endian PCM
                samples
                    .iter()
                    .flat_map(|&s| {
                        let clamped = s.clamp(-1.0, 1.0);
                        let scaled = (clamped * i16::MAX as f32) as i16;
                        scaled.to_le_bytes()
                    })
                    .collect()
            }
            24 => {
                // Convert to 24-bit signed little-endian PCM
                samples
                    .iter()
                    .flat_map(|&s| {
                        let clamped = s.clamp(-1.0, 1.0);
                        let scaled = (clamped * 8388607.0) as i32; // 2^23 - 1
                        let bytes = scaled.to_le_bytes();
                        [bytes[0], bytes[1], bytes[2]] // Take only 3 bytes
                    })
                    .collect()
            }
            32 => {
                // Convert to 32-bit float little-endian
                samples.iter().flat_map(|&s| s.to_le_bytes()).collect()
            }
            _ => {
                // Default to 16-bit
                samples
                    .iter()
                    .flat_map(|&s| {
                        let clamped = s.clamp(-1.0, 1.0);
                        let scaled = (clamped * i16::MAX as f32) as i16;
                        scaled.to_le_bytes()
                    })
                    .collect()
            }
        }
    }
}

/// Lightweight nearest-neighbour resampling to 16 kHz for STT/VAD input.
///
/// Kept for offline/test fixtures. The live capture path uses
/// [`StreamingResampler`] when a device cannot be opened at 16 kHz mono, so
/// real-time audio is not aliased by point-sampling.
pub fn resample_nearest(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate {
        return samples.to_vec();
    }
    let ratio = from_rate as f64 / to_rate as f64;
    let out_len = (samples.len() as f64 / ratio) as usize;
    (0..out_len)
        .map(|i| {
            let src = (i as f64 * ratio) as usize;
            samples[src.min(samples.len().saturating_sub(1))]
        })
        .collect()
}

const STREAM_RESAMPLE_CHUNK: usize = 1024;

/// Stateful mono resampler for the live capture loop.
///
/// The preferred capture path asks the device for 16 kHz mono directly; this
/// streaming fallback is for devices that only expose another rate (e.g.
/// 44.1/48 kHz stereo). `FftFixedIn` keeps filter state across arbitrary input
/// chunks, avoiding the aliasing and boundary clicks of nearest-neighbour
/// per-chunk resampling.
pub struct StreamingResampler {
    from_rate: u32,
    to_rate: u32,
    resampler: Option<FftFixedIn<f32>>,
    buffer: Vec<f32>,
}

impl StreamingResampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        let resampler = if from_rate == to_rate {
            None
        } else {
            match FftFixedIn::<f32>::new(
                from_rate as usize,
                to_rate as usize,
                STREAM_RESAMPLE_CHUNK,
                2,
                1,
            ) {
                Ok(resampler) => Some(resampler),
                Err(error) => {
                    warn!(
                        target: "audio",
                        "Failed to create resampler {} Hz -> {} Hz ({error}); falling back to nearest-neighbour",
                        from_rate,
                        to_rate
                    );
                    None
                }
            }
        };
        Self {
            from_rate,
            to_rate,
            resampler,
            buffer: Vec::new(),
        }
    }

    /// Resample a mono chunk, reconfiguring the stream if the capture rate
    /// changes (device reconnect).
    pub fn process(&mut self, samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
        if from_rate != self.from_rate || to_rate != self.to_rate {
            *self = Self::new(from_rate, to_rate);
        }
        if self.from_rate == self.to_rate {
            return samples.to_vec();
        }
        if self.resampler.is_none() {
            return resample_nearest(samples, from_rate, to_rate);
        }
        self.buffer.extend_from_slice(samples);
        self.pump()
    }

    fn pump(&mut self) -> Vec<f32> {
        let mut out = Vec::new();
        if let Some(resampler) = self.resampler.as_mut() {
            while self.buffer.len() >= STREAM_RESAMPLE_CHUNK {
                let block: Vec<f32> = self.buffer.drain(..STREAM_RESAMPLE_CHUNK).collect();
                if let Ok(resampled) = resampler.process(&[block], None) {
                    out.extend_from_slice(&resampled[0]);
                }
            }
        }
        out
    }

    /// Flush the residual buffered tail at end of stream (zero-padded).
    pub fn flush(&mut self) -> Vec<f32> {
        let mut out = Vec::new();
        if self.resampler.is_none() || self.buffer.is_empty() {
            return out;
        }
        let mut tail = std::mem::take(&mut self.buffer);
        tail.resize(STREAM_RESAMPLE_CHUNK, 0.0);
        if let Some(resampler) = self.resampler.as_mut()
            && let Ok(resampled) = resampler.process(&[tail], None)
        {
            out.extend_from_slice(&resampled[0]);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, rate: u32, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 0.5)
            .collect()
    }

    #[test]
    fn streaming_resampler_is_passthrough_when_rates_match() {
        let input = sine(440.0, 16_000, 1_600);
        let mut resampler = StreamingResampler::new(16_000, 16_000);
        let output = resampler.process(&input, 16_000, 16_000);
        assert_eq!(output, input);
        assert!(resampler.flush().is_empty());
    }

    #[test]
    fn streaming_resampler_resamples_44k_to_16k_across_chunks() {
        let input = sine(440.0, 44_100, 44_100);
        let mut resampler = StreamingResampler::new(44_100, 16_000);
        let mut output = Vec::new();
        for chunk in input.chunks(1_600) {
            output.extend(resampler.process(chunk, 44_100, 16_000));
        }
        let without_flush = output.len();
        output.extend(resampler.flush());

        assert!(without_flush > 15_000, "too short: {without_flush}");
        assert!(without_flush < 16_300, "too long: {without_flush}");
        assert!(output.len() > without_flush);
        let middle = &output[output.len() / 4..output.len() * 3 / 4];
        let rms = (middle.iter().map(|v| v * v).sum::<f32>() / middle.len() as f32).sqrt();
        assert!((rms - 0.35).abs() < 0.06, "rms={rms}");
    }

    #[test]
    fn streaming_resampler_reconfigures_on_rate_change() {
        let input = sine(440.0, 16_000, 1_600);
        let mut resampler = StreamingResampler::new(44_100, 16_000);
        let output = resampler.process(&input, 16_000, 16_000);
        assert_eq!(output, input);
    }
}
