//! `eot` evidence CLI.
//!
//! Commands never download a model or contact a service. `validate-corpus`
//! checks a bundle, `replay` writes raw scripted predictions, and `report`
//! renders the coverage/missing-evidence result. Real Smart Turn inference is
//! exercised only through the opt-in library feature and an explicit model.

use std::path::PathBuf;
use std::process::ExitCode;

use seneschal_eot::corpus::{CoverageMatrix, load_corpus, validate_corpus};
use seneschal_eot::golden::{
    EvidenceStatus, GoldenManifest, QualityBudgets, build_golden_report, check_quality_budgets,
    load_optional_eot_corpus, render_golden_report, validate_golden,
};
use seneschal_eot::metrics::recorded_production_summary;
use seneschal_eot::replay::{
    DetectorDescriptor, ReplayConfig, ScriptStep, ScriptedDetector, replay,
};
use seneschal_eot::types::SCHEMA_VERSION;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("eot: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let command = args.next().ok_or_else(usage)?;
    let rest: Vec<String> = args.collect();
    match command.as_str() {
        "validate-corpus" => validate(&rest),
        "replay" => run_replay(&rest),
        "report" => report(&rest),
        "validate-golden" => validate_golden_cmd(&rest),
        "golden-report" => golden_report(&rest),
        "--help" | "-h" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("unknown command '{other}'\n{}", usage())),
    }
}

fn usage() -> String {
    "usage:\n  eot validate-corpus --corpus DIR [--require-complete]\n  eot replay --corpus DIR [--out FILE] [--probability P] [--inference-ms MS]\n  eot report --corpus DIR [--out FILE]\n  eot validate-golden --golden DIR [--require-complete]\n  eot golden-report --golden DIR [--budgets FILE] [--require-real] [--out FILE] [--json-out FILE]".to_string()
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn corpus_arg(args: &[String]) -> Result<PathBuf, String> {
    flag(args, "--corpus")
        .map(PathBuf::from)
        .ok_or_else(|| "--corpus DIR is required".to_string())
}

fn validate(args: &[String]) -> Result<(), String> {
    let dir = corpus_arg(args)?;
    let require_complete = has_flag(args, "--require-complete");
    let corpus = load_corpus(&dir).map_err(|error| error.to_string())?;
    validate_corpus(&corpus.manifest, &corpus.sessions, require_complete)
        .map_err(|error| error.to_string())?;
    println!(
        "OK: {} session(s), corpus version {}",
        corpus.sessions.len(),
        corpus.manifest.corpus_version
    );
    Ok(())
}

fn run_replay(args: &[String]) -> Result<(), String> {
    let dir = corpus_arg(args)?;
    let corpus = load_corpus(&dir).map_err(|error| error.to_string())?;
    let probability = flag(args, "--probability")
        .map(|value| value.parse::<f32>())
        .transpose()
        .map_err(|error| format!("invalid --probability: {error}"))?
        .unwrap_or(0.0);
    let inference_ms = flag(args, "--inference-ms")
        .map(|value| value.parse::<u64>())
        .transpose()
        .map_err(|error| format!("invalid --inference-ms: {error}"))?
        .unwrap_or(0);
    let detector = ScriptedDetector::new(
        DetectorDescriptor::new("scripted_cli", "none"),
        [ScriptStep::Score {
            probability,
            inference_samples: inference_ms * 16,
        }],
    );
    let mut report_json = Vec::new();
    for bundle in &corpus.sessions {
        let mut detector = detector.clone();
        let report = replay(bundle, &ReplayConfig::default(), &mut detector);
        report_json.push(serde_json::to_value(report).map_err(|error| error.to_string())?);
    }
    let value = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "corpus_version": corpus.manifest.corpus_version,
        "sessions": report_json,
    });
    let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    match flag(args, "--out") {
        Some(path) => std::fs::write(&path, text)
            .map_err(|error| format!("could not write {path}: {error}"))?,
        None => println!("{text}"),
    }
    Ok(())
}

fn golden_arg(args: &[String]) -> Result<PathBuf, String> {
    flag(args, "--golden")
        .or_else(|| flag(args, "--corpus"))
        .map(PathBuf::from)
        .ok_or_else(|| "--golden DIR is required".to_string())
}

fn validate_golden_cmd(args: &[String]) -> Result<(), String> {
    let dir = golden_arg(args)?;
    let manifest = GoldenManifest::from_path(&dir).map_err(|error| error.to_string())?;
    validate_golden(&manifest, Some(&dir), has_flag(args, "--require-complete"))
        .map_err(|error| error.to_string())?;
    println!(
        "OK: {} recording(s), golden corpus version {}, synthetic={}",
        manifest.recordings.len(),
        manifest.corpus_version,
        manifest.synthetic
    );
    Ok(())
}

fn golden_report(args: &[String]) -> Result<(), String> {
    let dir = golden_arg(args)?;
    let manifest = GoldenManifest::from_path(&dir).map_err(|error| error.to_string())?;
    validate_golden(&manifest, Some(&dir), false).map_err(|error| error.to_string())?;
    let eot_corpus = load_optional_eot_corpus(&dir).map_err(|error| error.to_string())?;
    let report = build_golden_report(&manifest, eot_corpus.as_deref());
    if has_flag(args, "--require-real") && report.evidence != EvidenceStatus::Evaluated {
        return Err(format!(
            "golden report evidence is {:?}; real consented corpus and complete coverage are required",
            report.evidence
        ));
    }
    if let Some(path) = flag(args, "--budgets") {
        let budgets =
            QualityBudgets::from_path(&PathBuf::from(&path)).map_err(|error| error.to_string())?;
        let failures = check_quality_budgets(&report, &budgets);
        if !failures.is_empty() {
            for failure in &failures {
                eprintln!("BUDGET FAILURE: {failure}");
            }
            return Err(format!(
                "{} regression budget failure(s) against {path}",
                failures.len()
            ));
        }
    }
    if let Some(path) = flag(args, "--json-out") {
        let json = serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?;
        std::fs::write(&path, json).map_err(|error| format!("could not write {path}: {error}"))?;
    }
    let text = render_golden_report(&report);
    match flag(args, "--out") {
        Some(path) => std::fs::write(&path, text)
            .map_err(|error| format!("could not write {path}: {error}"))?,
        None => print!("{text}"),
    }
    Ok(())
}

fn report(args: &[String]) -> Result<(), String> {
    let dir = corpus_arg(args)?;
    let corpus = load_corpus(&dir).map_err(|error| error.to_string())?;
    let coverage = CoverageMatrix::from_sessions(&corpus.sessions);
    let missing = seneschal_eot::corpus::required_coverage_missing(&corpus.sessions);
    let production = recorded_production_summary(&corpus.sessions);
    let latency = production.asr_final_latency;
    let p50 = latency
        .p50_ms
        .map(|value| format!("{value} ms"))
        .unwrap_or_else(|| "n/a".to_string());
    let p95 = latency
        .p95_ms
        .map(|value| format!("{value} ms"))
        .unwrap_or_else(|| "n/a".to_string());
    let mut lines = vec![
        "# EOT #42 evidence report".to_string(),
        String::new(),
        format!(
            "Corpus version: `{}` (schema v{SCHEMA_VERSION}, {} sessions)",
            corpus.manifest.corpus_version,
            corpus.sessions.len()
        ),
        String::new(),
        "## Coverage".to_string(),
        String::new(),
        format!("- EOT pauses: {}", coverage.eot),
        format!("- Hold pauses: {}", coverage.hold),
        format!(
            "- Sessions by language/profile/microphone: {:?}",
            coverage.sessions
        ),
        format!("- Pause kinds: {:?}", coverage.pause_kinds),
        String::new(),
    ];
    if missing.is_empty() {
        lines.push("Coverage matrix complete by kind/language/profile/microphone.".to_string());
    } else {
        lines.push("Coverage gaps (evidence failure, not zero error):".to_string());
        for gap in &missing {
            lines.push(format!("- {gap}"));
        }
    }
    lines.extend([
        String::new(),
        "## Recorded production baseline".to_string(),
        String::new(),
        format!("- Hold pauses: {}", production.hold_pauses),
        format!(
            "- False cuts (usable final during a hold): {}",
            production.false_cuts
        ),
        format!(
            "- Filtered finals (stale/inactive/empty): {}",
            production.filtered_finals
        ),
        format!("- No final: {}", production.no_final),
        format!(
            "- ASR-final latency (last spoken sample → .completed): p50 {p50}, p95 {p95} (n={}, missing={})",
            latency.count, latency.missing
        ),
    ]);
    lines.extend([
        String::new(),
        "## Result".to_string(),
        String::new(),
        "**NO-GO / INSUFFICIENT EVIDENCE.** Synthetic fixtures validate the format and the"
            .to_string(),
        "replay/metrics plumbing; they are not detector-selection evidence. A go result needs"
            .to_string(),
        "consented real ES/EN recordings, human-adjudicated labels, the pinned Smart Turn"
            .to_string(),
        "artifact, held-out sessions, and human-approved latency/resource criteria.".to_string(),
    ]);
    let text = lines.join("\n") + "\n";
    match flag(args, "--out") {
        Some(path) => std::fs::write(&path, text)
            .map_err(|error| format!("could not write {path}: {error}"))?,
        None => print!("{text}"),
    }
    Ok(())
}
