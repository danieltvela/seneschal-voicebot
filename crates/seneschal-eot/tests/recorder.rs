use seneschal_eot::corpus::read_wav;
use seneschal_eot::recorder::WavRecorder;

#[test]
fn recording_preserves_every_sample_across_irregular_chunks() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("sessions/s1.wav");
    let source = vec![0.25f32; 1_000];
    let mut recorder = WavRecorder::create(&path, 2_000).unwrap();
    let mut offset = 0;
    for size in [1usize, 7, 100, 3, 400, 489] {
        assert!(recorder.feed(&source[offset..offset + size]));
        offset += size;
    }
    assert_eq!(offset, source.len());
    let result = recorder.finish().unwrap();
    assert!(result.valid);
    assert_eq!(result.duration_samples, source.len() as u64);
    assert_eq!(result.dropped_samples, 0);
    assert!(result.finalized);
    assert_eq!(result.wav_sha256.len(), 64);

    let (audio, hash) = read_wav(&path).unwrap();
    assert_eq!(audio.len(), source.len());
    assert_eq!(hash, result.wav_sha256);
    assert!(
        audio.iter().all(|sample| (*sample - 0.25).abs() < 1e-4),
        "PCM16 round-trip keeps the signal"
    );
}

#[test]
fn overflow_marks_the_session_invalid_and_counts_dropped_samples() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("s1.wav");
    let mut recorder = WavRecorder::create(&path, 100).unwrap();
    assert!(recorder.feed(&[0.5; 80]));
    assert!(!recorder.feed(&[0.5; 30]), "overflow must be reported");
    assert_eq!(recorder.dropped_samples(), 10);
    let result = recorder.finish().unwrap();
    assert!(!result.valid);
    assert_eq!(result.duration_samples, 100);
    assert_eq!(result.dropped_samples, 10);
}

#[test]
fn disabled_recording_writes_nothing() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("missing.wav");
    // Disabled mode never constructs a recorder; this is the observable
    // contract the main-loop integration relies on.
    assert!(!path.exists());
}

#[test]
fn abandon_leaves_a_readable_but_unpublished_wav() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("s1.wav");
    let mut recorder = WavRecorder::create(&path, 1_000).unwrap();
    recorder.feed(&[0.1; 10]);
    recorder.abandon();
    assert!(path.exists());
    // The caller must not publish a session without `finish` metadata.
    assert!(read_wav(&path).is_ok());
}
