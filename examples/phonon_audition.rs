//! Audition Phonon checkpoints and voices without starting the voice pipeline.
//!
//! Examples:
//! ```sh
//! cargo run --release --features phonon --example phonon_audition -- \
//!   --model-dir models/phonon-40m-es \
//!   --voice-catalog models/phonon-voices-es/voices.jsonl \
//!   --all --text "Hola, señor. Esta es una prueba de voz."
//!
//! cargo run --release --features phonon --example phonon_audition -- \
//!   --model-dir models/phonon-40m-multilingual \
//!   --voice-catalog models/phonon-voices-es/voices.jsonl \
//!   --voice Iker --out-dir /tmp/phonon-multilingual
//! ```

use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use seneschal_core::tts::PhononTts;

fn main() -> Result<()> {
    let mut model_dir = "models/phonon-40m-es".to_string();
    let mut voice_catalog: Option<String> = None;
    let mut language = "es".to_string();
    let mut voice: Option<String> = None;
    let mut all = false;
    let mut text = "Hola, señor. Esta es una prueba de voz de Phonon.".to_string();
    let mut out_dir = PathBuf::from("/tmp/phonon-audition");

    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--model-dir" => model_dir = args.next().context("--model-dir needs a path")?,
            "--voice-catalog" => {
                voice_catalog = Some(args.next().context("--voice-catalog needs a path")?)
            }
            "--lang" => language = args.next().context("--lang needs a code")?,
            "--voice" => voice = Some(args.next().context("--voice needs a name")?),
            "--all" => all = true,
            "--text" => text = args.next().context("--text needs a value")?,
            "--out-dir" => out_dir = PathBuf::from(args.next().context("--out-dir needs a path")?),
            "-h" | "--help" => {
                println!(
                    "usage: phonon_audition [--model-dir DIR] [--voice-catalog FILE] \
                     [--lang es] [--voice NAME|--all] [--text TEXT] [--out-dir DIR]"
                );
                return Ok(());
            }
            other => bail!("unknown argument: {other}"),
        }
    }

    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("failed to create {}", out_dir.display()))?;

    let tts = PhononTts::new(
        &model_dir,
        voice_catalog.as_deref(),
        &language,
        voice.as_deref(),
    )?;
    println!(
        "Loaded {} ({} Hz, {} voices)",
        model_dir,
        tts.sample_rate(),
        tts.voiced().len()
    );

    let voices: Vec<String> = if all {
        tts.voiced()
            .iter()
            .map(|voice| voice.name.clone())
            .collect()
    } else {
        vec![
            voice
                .clone()
                .or_else(|| tts.voiced().first().map(|voice| voice.name.clone()))
                .unwrap_or_else(|| "default".to_string()),
        ]
    };
    if voices.is_empty() {
        bail!("the checkpoint has no voices");
    }

    let mut tts = tts;
    for name in voices {
        tts.set_voice(&name)?;
        let started = Instant::now();
        let samples = tts.synthesize(&text)?;
        let elapsed = started.elapsed();
        if samples.is_empty() {
            bail!("voice '{name}' produced no audio");
        }
        if !samples.iter().all(|sample| sample.is_finite()) {
            bail!("voice '{name}' produced non-finite samples");
        }
        let seconds = samples.len() as f32 / tts.sample_rate() as f32;
        let file_name = format!("{}-{}.wav", sanitize(&model_dir), sanitize(&name));
        let path = out_dir.join(file_name);
        write_wav(&path, &samples, tts.sample_rate())?;
        println!(
            "{name:<16} {:>7.2}s audio  {:>7.2}s wall  RTF {:.3}  {}",
            seconds,
            elapsed.as_secs_f32(),
            elapsed.as_secs_f32() / seconds.max(0.001),
            path.display()
        );
    }
    Ok(())
}

fn sanitize(value: &str) -> String {
    let leaf = value.rsplit('/').next().unwrap_or(value);
    leaf.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn write_wav(path: &std::path::Path, samples: &[f32], sample_rate: u32) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .with_context(|| format!("failed to create {}", path.display()))?;
    for sample in samples {
        let pcm = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
        writer.write_sample(pcm)?;
    }
    writer.finalize()?;
    Ok(())
}
