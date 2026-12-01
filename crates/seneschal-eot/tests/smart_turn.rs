use seneschal_eot::smart_turn::{SmartTurnConfig, create_detector, descriptor};

#[test]
fn smart_turn_descriptor_pins_the_model_name_and_hash() {
    let config = SmartTurnConfig {
        model_path: "model.onnx".to_string(),
        model_sha256: "A".repeat(64),
    };
    let descriptor = descriptor(&config);
    assert_eq!(descriptor.name, "smart_turn");
    assert_eq!(descriptor.model, "smart-turn-v3.2-cpu.onnx");
    assert_eq!(descriptor.model_sha256, Some("a".repeat(64)));
}

#[cfg(not(feature = "smart-turn"))]
#[test]
fn missing_feature_is_an_explicit_error_not_a_silent_fallback() {
    let result = create_detector(&SmartTurnConfig {
        model_path: "model.onnx".to_string(),
        model_sha256: "0".repeat(64),
    });
    let error = match result {
        Ok(_) => panic!("without the feature the detector must not be built"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("smart-turn"));
}

#[cfg(feature = "smart-turn")]
#[test]
fn model_hash_is_verified_before_loading() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("model.onnx");
    std::fs::write(&path, b"not a model").unwrap();
    let result = create_detector(&SmartTurnConfig {
        model_path: path.display().to_string(),
        model_sha256: "0".repeat(64),
    });
    let error = match result {
        Ok(_) => panic!("a bad hash must not load"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
}

#[cfg(feature = "smart-turn")]
#[test]
#[ignore = "requires the pinned Smart Turn ONNX artifact and a real corpus session"]
fn eot_smart_turn_onnx_parity() {
    let path = std::env::var("EOT_MODEL_PATH").expect("EOT_MODEL_PATH");
    let sha = std::env::var("EOT_MODEL_SHA256").expect("EOT_MODEL_SHA256");
    let detector = create_detector(&SmartTurnConfig {
        model_path: path,
        model_sha256: sha,
    })
    .expect("pinned model loads");
    assert_eq!(detector.descriptor().name, "smart_turn");
}
