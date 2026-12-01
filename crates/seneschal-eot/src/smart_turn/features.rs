//! Whisper-compatible log-mel preprocessing for Smart Turn v3.
//!
//! Upstream matches the current turn only: keep the last 8 seconds and
//! left-pad silence to exactly 128,000 samples. The features are the canonical
//! `[1, 80, 800]` f32 input of the pinned ONNX artifact.

use std::f64::consts::PI;
use std::sync::Arc;

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

/// Canonical sample rate.
pub const SAMPLE_RATE: usize = 16_000;
/// Smart Turn's current-turn context.
pub const MAX_SAMPLES: usize = 8 * SAMPLE_RATE;
/// FFT size used by Whisper's mel frontend.
pub const N_FFT: usize = 400;
/// Hop size used by Whisper's mel frontend.
pub const HOP_LENGTH: usize = 160;
/// Mel bins.
pub const N_MELS: usize = 80;
/// Number of time frames after dropping the final STFT frame.
pub const N_FRAMES: usize = MAX_SAMPLES / HOP_LENGTH;

/// Keep the last 8 seconds or left-pad with zeros to exactly 8 seconds.
pub fn prepare_audio(audio: &[f32]) -> Vec<f32> {
    if audio.len() >= MAX_SAMPLES {
        return audio[audio.len() - MAX_SAMPLES..].to_vec();
    }
    let mut padded = vec![0.0; MAX_SAMPLES - audio.len()];
    padded.extend_from_slice(audio);
    padded
}

/// Periodic Hann window, as `torch.hann_window(400)`.
pub fn hann_window() -> Vec<f32> {
    (0..N_FFT)
        .map(|n| {
            let phase = 2.0 * PI * n as f64 / N_FFT as f64;
            (0.5 * (1.0 - phase.cos())) as f32
        })
        .collect()
}

fn hz_to_mel(hz: f64) -> f64 {
    const F_MIN: f64 = 0.0;
    const F_SP: f64 = 200.0 / 3.0;
    const MIN_LOG_HZ: f64 = 1_000.0;
    let min_log_mel = (MIN_LOG_HZ - F_MIN) / F_SP;
    let logstep = 6.4_f64.ln() / 27.0;
    if hz >= MIN_LOG_HZ {
        min_log_mel + (hz / MIN_LOG_HZ).ln() / logstep
    } else {
        (hz - F_MIN) / F_SP
    }
}

fn mel_to_hz(mel: f64) -> f64 {
    const F_MIN: f64 = 0.0;
    const F_SP: f64 = 200.0 / 3.0;
    const MIN_LOG_HZ: f64 = 1_000.0;
    let min_log_mel = (MIN_LOG_HZ - F_MIN) / F_SP;
    let logstep = 6.4_f64.ln() / 27.0;
    if mel >= min_log_mel {
        MIN_LOG_HZ * (logstep * (mel - min_log_mel)).exp()
    } else {
        F_MIN + F_SP * mel
    }
}

/// Slaney-normalized mel filterbank `[80][201]`, matching `librosa.filters.mel`
/// with `htk=False` and `norm="slaney"`.
pub fn mel_filterbank() -> Vec<Vec<f32>> {
    let mel_max = hz_to_mel(SAMPLE_RATE as f64 / 2.0);
    let mut mel_freqs = Vec::with_capacity(N_MELS + 2);
    for index in 0..=N_MELS + 1 {
        let mel = mel_max * index as f64 / (N_MELS + 1) as f64;
        mel_freqs.push(mel_to_hz(mel));
    }
    let fft_freqs: Vec<f64> = (0..=N_FFT / 2)
        .map(|bin| bin as f64 * SAMPLE_RATE as f64 / N_FFT as f64)
        .collect();
    let mut filters = Vec::with_capacity(N_MELS);
    for mel_index in 0..N_MELS {
        let lower_hz = mel_freqs[mel_index];
        let center_hz = mel_freqs[mel_index + 1];
        let upper_hz = mel_freqs[mel_index + 2];
        let enorm = 2.0 / (upper_hz - lower_hz);
        let mut row = Vec::with_capacity(fft_freqs.len());
        for &frequency in &fft_freqs {
            let lower = (frequency - lower_hz) / (center_hz - lower_hz);
            let upper = (upper_hz - frequency) / (upper_hz - center_hz);
            let weight = lower.min(upper).max(0.0);
            row.push((weight * enorm) as f32);
        }
        filters.push(row);
    }
    filters
}

/// Whisper log-mel spectrogram, flattened row-major `[80][800]`.
///
/// Returns `[1, 80, 800]` when reshaped by the caller.
pub fn log_mel_spectrogram(audio: &[f32]) -> Vec<f32> {
    let prepared = prepare_audio(audio);
    let window = hann_window();
    let filters = mel_filterbank();
    let mut planner = RealFftPlanner::<f32>::new();
    let fft: Arc<dyn realfft::RealToComplex<f32>> = planner.plan_fft_forward(N_FFT);
    let mut spectrum = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();

    // Whisper's STFT uses `center=True, pad_mode="reflect"`: pad N_FFT/2 on
    // both sides before framing.
    let pad = N_FFT / 2;
    let mut padded = Vec::with_capacity(prepared.len() + 2 * pad);
    for index in (1..=pad).rev() {
        padded.push(prepared[index]);
    }
    padded.extend_from_slice(&prepared);
    for index in 0..pad {
        padded.push(prepared[prepared.len() - 2 - index]);
    }

    let frame_count = N_FRAMES; // 801 STFT frames minus the dropped last one.
    let mut mel = vec![0.0f32; N_MELS * frame_count];
    let mut frame = vec![0.0f32; N_FFT];
    for frame_index in 0..frame_count {
        let start = frame_index * HOP_LENGTH;
        if start + N_FFT > padded.len() {
            break;
        }
        for (index, value) in frame.iter_mut().enumerate() {
            *value = padded[start + index] * window[index];
        }
        let mut input = frame.clone();
        fft.process_with_scratch(&mut input, &mut spectrum, &mut scratch)
            .expect("real FFT length matches the planner");
        let power: Vec<f32> = spectrum
            .iter()
            .map(|Complex { re, im }| re * re + im * im)
            .collect();
        for (mel_index, filter) in filters.iter().enumerate() {
            let energy: f32 = filter
                .iter()
                .zip(power.iter())
                .map(|(weight, bin)| weight * bin)
                .sum();
            mel[mel_index * frame_count + frame_index] = energy;
        }
    }

    let mut max = f32::NEG_INFINITY;
    for value in &mut mel {
        let log = value.max(1e-10).log10();
        *value = log;
        max = max.max(log);
    }
    let floor = max - 8.0;
    for value in &mut mel {
        let clamped = value.max(floor);
        *value = (clamped + 4.0) / 4.0;
    }
    mel
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_eight_seconds() {
        let audio: Vec<f32> = (0..MAX_SAMPLES + 100).map(|index| index as f32).collect();
        let prepared = prepare_audio(&audio);
        assert_eq!(prepared.len(), MAX_SAMPLES);
        assert_eq!(prepared[0], 100.0);
        assert_eq!(prepared[MAX_SAMPLES - 1], (MAX_SAMPLES + 99) as f32);
    }

    #[test]
    fn left_pads_short_input_with_silence() {
        let prepared = prepare_audio(&[0.5, 0.25]);
        assert_eq!(prepared.len(), MAX_SAMPLES);
        assert!(
            prepared[..MAX_SAMPLES - 2]
                .iter()
                .all(|&sample| sample == 0.0)
        );
        assert_eq!(&prepared[MAX_SAMPLES - 2..], &[0.5, 0.25]);
    }

    #[test]
    fn silence_has_the_canonical_whisper_floor() {
        let features = log_mel_spectrogram(&[]);
        assert_eq!(features.len(), N_MELS * N_FRAMES);
        assert!(
            features.iter().all(|&value| (value - -1.5).abs() < 1e-6),
            "silence must clamp to log10(1e-10) = -10 and normalize to -1.5"
        );
    }

    #[test]
    fn impulse_features_are_finite_and_shape_is_stable() {
        let mut audio = vec![0.0f32; MAX_SAMPLES];
        audio[0] = 1.0;
        let features = log_mel_spectrogram(&audio);
        assert_eq!(features.len(), N_MELS * N_FRAMES);
        assert!(features.iter().all(|value| value.is_finite()));
        let exact = log_mel_spectrogram(&audio);
        assert_eq!(features, exact, "preprocessing is deterministic");
    }

    #[test]
    fn short_input_and_exact_eight_seconds_have_the_same_shape() {
        let short = log_mel_spectrogram(&[0.1; 1_600]);
        let exact = log_mel_spectrogram(&[0.1; MAX_SAMPLES]);
        assert_eq!(short.len(), N_MELS * N_FRAMES);
        assert_eq!(exact.len(), N_MELS * N_FRAMES);
    }

    #[test]
    fn sine_and_noise_stay_finite_and_differ() {
        let sine: Vec<f32> = (0..MAX_SAMPLES)
            .map(|index| (2.0 * PI * 440.0 * index as f64 / SAMPLE_RATE as f64).sin() as f32 * 0.5)
            .collect();
        // Deterministic pseudo-noise without a random dependency.
        let noise: Vec<f32> = (0..MAX_SAMPLES)
            .map(|index| {
                let value = (index as u64)
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((value >> 33) as f32 / u32::MAX as f32 - 0.5) * 0.2
            })
            .collect();
        let sine_features = log_mel_spectrogram(&sine);
        let noise_features = log_mel_spectrogram(&noise);
        assert!(sine_features.iter().all(|value| value.is_finite()));
        assert!(noise_features.iter().all(|value| value.is_finite()));
        assert_ne!(sine_features, noise_features);
    }

    #[test]
    fn mel_filters_are_non_negative_and_normalized() {
        let filters = mel_filterbank();
        assert_eq!(filters.len(), N_MELS);
        assert_eq!(filters[0].len(), N_FFT / 2 + 1);
        assert!(filters.iter().flatten().all(|weight| *weight >= 0.0));
        // Slaney normalization gives the middle bands meaningful energy.
        assert!(filters[40].iter().copied().fold(0.0f32, f32::max) > 0.0);
    }
}
