//! Offline Whisper voice transcription (`whisper-rs` + `ffmpeg` 16 kHz mono f32le decode).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

// Nudges Whisper to write Hindi words in Latin script.
pub const PROMPT_PREFIX: &str =
    "Bread aur do anda, ek doodh, teen kela, dhania aur aloo. Grocery items: ";

const MAX_VOCAB_ITEMS: usize = 80;
const SAMPLE_RATE_HZ: f32 = 16_000.0;
const SAMPLES_PER_CENTISEC: f32 = SAMPLE_RATE_HZ / 100.0;
const FRAME_SAMPLES: usize = 480; // 30 ms at 16 kHz
const SILENCE_RMS_THRESHOLD: f32 = 0.005;
const SILENCE_PAD_FRAMES: usize = 10; // 300 ms padding around detected speech

#[derive(Debug, thiserror::Error)]
pub enum SpeechError {
    #[error("whisper support not compiled in (build with --features whisper)")]
    NotCompiled,
    #[error("audio decode failed: {0}")]
    Decode(String),
    #[error("whisper load failed: {0}")]
    Load(String),
    #[error("whisper transcribe failed: {0}")]
    Transcribe(String),
}

pub trait Transcribe: Send + Sync {
    fn load(&self) -> Result<(), SpeechError>;
    fn transcribe(&self, audio: &Path, vocabulary: &[String]) -> Result<String, SpeechError>;
}

/// Loaded speech model instance invoked after single-flight lazy loading.
pub trait SpeechModel: Send + Sync {
    fn transcribe_segments(&self, audio: &Path, prompt: &str) -> Result<Vec<String>, SpeechError>;
}

/// Factory creating a `SpeechModel` from a model path (injectable for tests).
pub type ModelLoader =
    Arc<dyn Fn(&Path) -> Result<Arc<dyn SpeechModel>, SpeechError> + Send + Sync>;

pub fn build_prompt(vocabulary: &[String]) -> String {
    let items = vocabulary
        .iter()
        .take(MAX_VOCAB_ITEMS)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    format!("{PROMPT_PREFIX}{items}.")
}

/// Decodes raw little-endian 32-bit float PCM bytes into normalized samples.
pub fn decode_f32le(bytes: &[u8]) -> Result<Vec<f32>, SpeechError> {
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err(SpeechError::Decode(format!(
            "ffmpeg output length {} is not a multiple of 4 bytes",
            bytes.len()
        )));
    }
    let samples = chunks.iter().copied().map(f32::from_le_bytes).collect();
    Ok(samples)
}

pub fn decode_audio_ffmpeg(audio: &Path) -> Result<Vec<f32>, SpeechError> {
    let output = Command::new("ffmpeg")
        .arg("-nostdin")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(audio)
        .arg("-ar")
        .arg("16000")
        .arg("-ac")
        .arg("1")
        .arg("-f")
        .arg("f32le")
        .arg("pipe:1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| SpeechError::Decode(format!("failed to run ffmpeg: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(SpeechError::Decode(format!(
            "ffmpeg exited with {}: {}",
            output.status, stderr
        )));
    }

    decode_f32le(&output.stdout)
}

/// Trims leading and trailing low-energy silence from 16 kHz mono PCM samples.
/// Returns an empty slice when the audio contains no speech-level energy.
pub fn trim_silence(samples: &[f32]) -> &[f32] {
    if samples.is_empty() {
        return &[];
    }
    let frame_count = samples.len().div_ceil(FRAME_SAMPLES);
    let mut first_active: Option<usize> = None;
    let mut last_active: usize = 0;

    for frame_idx in 0..frame_count {
        let start = frame_idx * FRAME_SAMPLES;
        let end = (start + FRAME_SAMPLES).min(samples.len());
        let slice = &samples[start..end];
        let sum_sq: f32 = slice.iter().map(|s| s * s).sum();
        let rms = (sum_sq / slice.len() as f32).sqrt();
        if rms >= SILENCE_RMS_THRESHOLD {
            if first_active.is_none() {
                first_active = Some(frame_idx);
            }
            last_active = frame_idx;
        }
    }

    let Some(first) = first_active else {
        return &[];
    };
    let start_frame = first.saturating_sub(SILENCE_PAD_FRAMES);
    let end_frame = (last_active + SILENCE_PAD_FRAMES + 1).min(frame_count);
    let start_sample = start_frame * FRAME_SAMPLES;
    let end_sample = (end_frame * FRAME_SAMPLES).min(samples.len());
    &samples[start_sample..end_sample]
}

/// Extracts and concatenates 16 kHz PCM speech segments from centisecond `(start, end)` ranges.
pub fn splice_segments(samples: &[f32], ranges: &[(f32, f32)]) -> Vec<f32> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    for &(start_cs, end_cs) in ranges {
        if !start_cs.is_finite() || !end_cs.is_finite() || end_cs <= start_cs {
            continue;
        }
        let start = ((start_cs.max(0.0) * SAMPLES_PER_CENTISEC).round() as usize)
            .min(samples.len())
            .max(cursor);
        let end = ((end_cs.max(0.0) * SAMPLES_PER_CENTISEC).round() as usize).min(samples.len());
        if start < end {
            out.extend_from_slice(&samples[start..end]);
            cursor = end;
        }
    }
    out
}

#[cfg(feature = "whisper")]
mod whisper_backend {
    use std::borrow::Cow;
    use std::path::Path;
    use std::sync::{Arc, Mutex, Once};

    use whisper_rs::{
        FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperVadContext,
        WhisperVadContextParams, WhisperVadParams,
    };

    use super::{
        ModelLoader, SpeechError, SpeechModel, decode_audio_ffmpeg, splice_segments, trim_silence,
    };

    const NO_SPEECH_THOLD: f32 = 0.6;
    const VAD_CANDIDATES: &[&str] = &[
        "ggml-silero-v6.2.0.bin",
        "ggml-silero-v5.1.2.bin",
        "ggml-silero-vad.bin",
    ];

    static LOGGING_INIT: Once = Once::new();

    struct WhisperModel {
        ctx: WhisperContext,
        // Run Silero VAD explicitly: whisper.cpp's `whisper_full_with_state` ignores `params.vad`.
        vad: Option<Mutex<WhisperVadContext>>,
    }

    fn find_vad_model(model_path: &Path) -> Option<String> {
        if let Ok(explicit) = std::env::var("WHISPER_VAD_MODEL") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() && !trimmed.contains('\0') && Path::new(trimmed).is_file() {
                return Some(trimmed.to_string());
            }
        }
        let dir = model_path.parent()?;
        for name in VAD_CANDIDATES {
            let candidate = dir.join(name);
            if candidate.is_file()
                && let Some(path_str) = candidate.to_str()
                && !path_str.contains('\0')
            {
                return Some(path_str.to_string());
            }
        }
        None
    }

    impl SpeechModel for WhisperModel {
        fn transcribe_segments(
            &self,
            audio: &Path,
            prompt: &str,
        ) -> Result<Vec<String>, SpeechError> {
            let samples = decode_audio_ffmpeg(audio)?;
            let audio_slice: Cow<'_, [f32]> = if let Some(ref vad_lock) = self.vad {
                let mut vad = vad_lock.lock().unwrap_or_else(|e| e.into_inner());
                let segments = vad
                    .segments_from_samples(WhisperVadParams::default(), &samples)
                    .map_err(|e| SpeechError::Transcribe(e.to_string()))?;
                let ranges: Vec<(f32, f32)> = segments.map(|s| (s.start, s.end)).collect();
                Cow::Owned(splice_segments(&samples, &ranges))
            } else {
                Cow::Borrowed(trim_silence(&samples))
            };
            if audio_slice.is_empty() {
                return Ok(Vec::new());
            }

            let mut params = FullParams::new(SamplingStrategy::BeamSearch {
                beam_size: 5,
                patience: -1.0,
            });
            params.set_language(Some("en"));
            let clean_prompt = prompt.replace('\0', "");
            params.set_initial_prompt(&clean_prompt);
            params.set_print_special(false);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_timestamps(false);
            params.set_no_speech_thold(NO_SPEECH_THOLD);

            let mut state = self
                .ctx
                .create_state()
                .map_err(|e| SpeechError::Transcribe(e.to_string()))?;
            state
                .full(params, &audio_slice)
                .map_err(|e| SpeechError::Transcribe(e.to_string()))?;

            let mut segments = Vec::new();
            for segment in state.as_iter() {
                if segment.no_speech_probability() > NO_SPEECH_THOLD {
                    continue;
                }
                let text = segment
                    .to_str_lossy()
                    .map_err(|e| SpeechError::Transcribe(e.to_string()))?;
                segments.push(text.into_owned());
            }
            Ok(segments)
        }
    }

    pub fn default_loader() -> ModelLoader {
        Arc::new(|model_path: &Path| {
            // Redirect whisper.cpp/ggml logs away from stdout so Loki JSON logs stay clean.
            LOGGING_INIT.call_once(|| {
                whisper_rs::install_logging_hooks();
            });
            let mut ctx_params = WhisperContextParameters::default();
            ctx_params.use_gpu(false);
            let ctx = WhisperContext::new_with_params(model_path, ctx_params)
                .map_err(|e| SpeechError::Load(e.to_string()))?;
            let vad = match find_vad_model(model_path) {
                Some(vad_path) => {
                    let vad_ctx =
                        WhisperVadContext::new(&vad_path, WhisperVadContextParams::default())
                            .map_err(|e| SpeechError::Load(e.to_string()))?;
                    Some(Mutex::new(vad_ctx))
                }
                None => None,
            };
            Ok(Arc::new(WhisperModel { ctx, vad }) as Arc<dyn SpeechModel>)
        })
    }
}

#[cfg(not(feature = "whisper"))]
mod whisper_backend {
    use std::path::Path;
    use std::sync::Arc;

    use super::{ModelLoader, SpeechError};

    pub fn default_loader() -> ModelLoader {
        Arc::new(|_model_path: &Path| Err(SpeechError::NotCompiled))
    }
}

pub struct WhisperTranscriber {
    model_path: PathBuf,
    model: Mutex<Option<Arc<dyn SpeechModel>>>,
    loader: ModelLoader,
}

impl WhisperTranscriber {
    pub fn new(model_name: impl Into<String>, whisper_dir: impl Into<PathBuf>) -> Self {
        let model = model_name.into();
        let dir = whisper_dir.into();
        let path = if Path::new(&model).is_absolute() || model.ends_with(".bin") {
            PathBuf::from(model)
        } else {
            dir.join(format!("ggml-{model}-q8_0.bin"))
        };
        Self::with_loader(path, whisper_backend::default_loader())
    }

    pub fn with_loader(model_path: impl Into<PathBuf>, loader: ModelLoader) -> Self {
        Self {
            model_path: model_path.into(),
            model: Mutex::new(None),
            loader,
        }
    }

    pub fn model_path(&self) -> &Path {
        &self.model_path
    }

    fn ensure_loaded(&self) -> Result<Arc<dyn SpeechModel>, SpeechError> {
        let mut guard = self.model.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref loaded) = *guard {
            return Ok(Arc::clone(loaded));
        }
        let loaded = (self.loader)(&self.model_path)?;
        *guard = Some(Arc::clone(&loaded));
        Ok(loaded)
    }
}

impl Transcribe for WhisperTranscriber {
    fn load(&self) -> Result<(), SpeechError> {
        let _ = self.ensure_loaded()?;
        Ok(())
    }

    fn transcribe(&self, audio: &Path, vocabulary: &[String]) -> Result<String, SpeechError> {
        let model = self.ensure_loaded()?;
        let prompt = build_prompt(vocabulary);
        let segments = model.transcribe_segments(audio, &prompt)?;
        let joined = segments
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        Ok(joined)
    }
}
