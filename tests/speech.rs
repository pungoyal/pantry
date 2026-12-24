use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use pantry::speech::{
    PROMPT_PREFIX, SpeechError, SpeechModel, Transcribe, WhisperTranscriber, build_prompt,
    decode_f32le, splice_segments, trim_silence,
};

struct FakeModel {
    seen_prompts: Arc<Mutex<Vec<String>>>,
}

impl SpeechModel for FakeModel {
    fn transcribe_segments(&self, _audio: &Path, prompt: &str) -> Result<Vec<String>, SpeechError> {
        self.seen_prompts.lock().unwrap().push(prompt.to_string());
        Ok(vec![" do anda ".to_string()])
    }
}

// --- Ported from tests/test_speech.py ---

#[test]
fn voice_note_during_startup_load_waits_for_it_instead_of_loading_again() {
    let (loading_tx, loading_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let made = Arc::new(AtomicUsize::new(0));
    let seen_prompts = Arc::new(Mutex::new(Vec::new()));

    let made_clone = Arc::clone(&made);
    let prompts_clone = Arc::clone(&seen_prompts);
    let loader = Arc::new(move |_path: &Path| {
        made_clone.fetch_add(1, Ordering::SeqCst);
        let _ = loading_tx.send(());
        release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for release");
        Ok(Arc::new(FakeModel {
            seen_prompts: Arc::clone(&prompts_clone),
        }) as Arc<dyn SpeechModel>)
    });

    let transcriber = Arc::new(WhisperTranscriber::with_loader("small", loader));

    let t_startup = Arc::clone(&transcriber);
    let startup = thread::spawn(move || t_startup.load().unwrap());

    loading_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("timed out waiting for loader to start");

    let t_note = Arc::clone(&transcriber);
    let note = thread::spawn(move || {
        t_note
            .transcribe(Path::new("note.ogg"), &["anda".to_string()])
            .unwrap()
    });

    release_tx.send(()).unwrap();
    startup.join().unwrap();
    let heard = note.join().unwrap();

    assert_eq!(heard, "do anda");
    assert_eq!(made.load(Ordering::SeqCst), 1);
    assert_eq!(
        *seen_prompts.lock().unwrap(),
        vec![build_prompt(&["anda".to_string()])]
    );
}

// --- Additional unit tests ---

#[test]
fn build_prompt_uses_prefix_and_caps_at_80_items() {
    assert_eq!(build_prompt(&[]), format!("{PROMPT_PREFIX}."));
    assert_eq!(
        build_prompt(&["anda".to_string(), "doodh".to_string()]),
        format!("{PROMPT_PREFIX}anda, doodh.")
    );

    let vocab: Vec<String> = (1..=100).map(|i| format!("item{i}")).collect();
    let prompt = build_prompt(&vocab);
    assert!(prompt.starts_with(PROMPT_PREFIX));
    assert!(prompt.ends_with("item80."));
    assert!(!prompt.contains("item81"));
}

#[test]
fn decode_f32le_parses_samples_and_rejects_truncated_stream() {
    let samples = [0.0_f32, -0.5_f32, 0.25_f32, 1.0_f32];
    let mut bytes = Vec::new();
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    assert_eq!(decode_f32le(&bytes).unwrap(), samples);
    assert!(decode_f32le(&[]).unwrap().is_empty());

    let err = decode_f32le(&[0u8, 1, 2]).unwrap_err();
    assert!(matches!(err, SpeechError::Decode(_)));
}

#[test]
fn trim_silence_drops_leading_and_trailing_silence_and_handles_all_silence() {
    assert!(trim_silence(&[]).is_empty());
    assert!(trim_silence(&vec![0.0_f32; 16_000]).is_empty());

    // 2 seconds silence + 0.3 seconds speech + 2 seconds silence at 16 kHz.
    let mut samples = vec![0.0_f32; 32_000];
    samples.extend(vec![0.2_f32; 4_800]);
    samples.extend(vec![0.0_f32; 32_000]);

    let trimmed = trim_silence(&samples);
    assert!(!trimmed.is_empty());
    assert!(trimmed.len() < samples.len());
    // Active region plus 300ms padding on each side should be retained.
    assert!(trimmed.iter().any(|&s| (s - 0.2).abs() < f32::EPSILON));
}

#[test]
fn splice_segments_extracts_and_deduplicates_overlapping_centisecond_ranges() {
    let samples: Vec<f32> = (0..1600).map(|i| i as f32).collect(); // 100 ms (10 cs) at 16 kHz
    assert!(splice_segments(&samples, &[]).is_empty());
    // 1..3 cs = [160..480), overlapping 2..5 cs = [480..800), plus 8..20 cs clamped to [1280..1600).
    let spliced = splice_segments(&samples, &[(1.0, 3.0), (2.0, 5.0), (8.0, 20.0), (4.0, 4.0)]);
    assert_eq!(spliced.len(), (800 - 160) + (1600 - 1280));
    assert_eq!(spliced[0], 160.0);
    assert_eq!(spliced[639], 799.0);
    assert_eq!(spliced[640], 1280.0);
    assert_eq!(*spliced.last().unwrap(), 1599.0);
}

#[test]
fn model_path_resolves_short_name_and_explicit_paths() {
    let short = WhisperTranscriber::new("small", "/opt/whisper");
    assert_eq!(
        short.model_path(),
        Path::new("/opt/whisper/ggml-small-q8_0.bin")
    );

    let bin = WhisperTranscriber::new("custom.bin", "/opt/whisper");
    assert_eq!(bin.model_path(), Path::new("custom.bin"));

    let abs = WhisperTranscriber::new("/models/my-model", "/opt/whisper");
    assert_eq!(abs.model_path(), PathBuf::from("/models/my-model"));
}

#[cfg(not(feature = "whisper"))]
#[test]
fn default_loader_returns_not_compiled_without_whisper_feature() {
    let t = WhisperTranscriber::new("small", "/opt/whisper");
    assert!(matches!(t.load(), Err(SpeechError::NotCompiled)));
    assert!(matches!(
        t.transcribe(Path::new("note.ogg"), &[]),
        Err(SpeechError::NotCompiled)
    ));
}
