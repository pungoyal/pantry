//! Offline Whisper voice transcription (`whisper-rs` + `ffmpeg` 16 kHz mono f32le decode).

use std::path::{Path, PathBuf};

pub const PROMPT_PREFIX: &str =
    "Bread aur do anda, ek doodh, teen kela, dhania aur aloo. Grocery items: ";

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

pub fn build_prompt(_vocabulary: &[String]) -> String {
    todo!("implemented by telegram-speech worker")
}

pub fn decode_audio_ffmpeg(_audio: &Path) -> Result<Vec<f32>, SpeechError> {
    todo!("implemented by telegram-speech worker")
}

pub struct WhisperTranscriber {
    _model_path: PathBuf,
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
        Self { _model_path: path }
    }
}

impl Transcribe for WhisperTranscriber {
    fn load(&self) -> Result<(), SpeechError> {
        todo!("implemented by telegram-speech worker")
    }

    fn transcribe(&self, _audio: &Path, _vocabulary: &[String]) -> Result<String, SpeechError> {
        todo!("implemented by telegram-speech worker")
    }
}
