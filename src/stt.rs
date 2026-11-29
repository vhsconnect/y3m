use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use anyhow::{Context as _, Result, anyhow};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

pub const SAMPLE_RATE: u32 = 16_000;

// whisper.cpp rejects input shorter than one second.
const MIN_SAMPLES: usize = SAMPLE_RATE as usize + SAMPLE_RATE as usize / 10;
const MAX_THREADS: usize = 8;
/// Encoder frames per second of audio; the model's full 30 s window is `MAX_AUDIO_CTX` frames.
const AUDIO_CTX_PER_SECOND: usize = 50;
const AUDIO_CTX_MARGIN: usize = 128;
/// Below roughly 300 frames whisper starts repeating the phrase or stalls for seconds.
const MIN_AUDIO_CTX: usize = 384;
const MAX_AUDIO_CTX: usize = 1500;
/// A muted microphone delivers digital silence, which whisper transcribes as "you".
const SILENCE_RMS: f32 = 5e-4;

#[derive(Debug)]
pub enum SttEvent {
    Ready,
    Unavailable(String),
    Transcript(String),
    Failed(String),
}

pub trait Transcriber {
    /// `samples` are mono f32 at [`SAMPLE_RATE`].
    fn transcribe(&mut self, samples: &[f32]) -> Result<String>;
}

pub struct WhisperTranscriber {
    state: WhisperState,
    threads: i32,
}

impl WhisperTranscriber {
    pub fn load(model: &Path) -> Result<Self> {
        let model = model
            .to_str()
            .ok_or_else(|| anyhow!("model path is not valid UTF-8"))?;
        let context = WhisperContext::new_with_params(model, WhisperContextParameters::default())
            .with_context(|| format!("load whisper model {model}"))?;
        let threads = thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .min(MAX_THREADS);
        Ok(Self {
            state: context.create_state().context("create whisper state")?,
            threads: threads as i32,
        })
    }
}

impl Transcriber for WhisperTranscriber {
    fn transcribe(&mut self, samples: &[f32]) -> Result<String> {
        if is_silent(samples) {
            return Ok(String::new());
        }
        let mut padded;
        let samples = if samples.len() < MIN_SAMPLES {
            padded = samples.to_vec();
            padded.resize(MIN_SAMPLES, 0.0);
            &padded[..]
        } else {
            samples
        };
        let audio_ctx = audio_ctx(samples.len());
        let text = self.run(samples, audio_ctx)?;
        if audio_ctx < MAX_AUDIO_CTX && has_repeated_phrase(&text) {
            return self.run(samples, MAX_AUDIO_CTX);
        }
        Ok(text)
    }
}

impl WhisperTranscriber {
    fn run(&mut self, samples: &[f32], audio_ctx: usize) -> Result<String> {
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_language(Some("en"));
        params.set_n_threads(self.threads);
        // Encoding only as much context as the recording needs is several times faster than
        // the default 30 s window.
        params.set_audio_ctx(audio_ctx as i32);
        params.set_no_timestamps(true);
        params.set_single_segment(true);
        params.set_no_context(true);
        params.set_suppress_blank(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);

        self.state
            .full(params, samples)
            .context("run whisper inference")?;
        let text = self
            .state
            .as_iter()
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        Ok(clean_transcript(&text))
    }
}

fn audio_ctx(samples: usize) -> usize {
    let frames = samples * AUDIO_CTX_PER_SECOND / SAMPLE_RATE as usize + AUDIO_CTX_MARGIN;
    frames.clamp(MIN_AUDIO_CTX, MAX_AUDIO_CTX)
}

/// True when some run of words is immediately followed by itself, the shape whisper's
/// repetition loops take.
fn has_repeated_phrase(text: &str) -> bool {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|character| character.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        })
        .filter(|word: &String| !word.is_empty())
        .collect();
    (1..=words.len() / 2).any(|length| {
        words
            .windows(length * 2)
            .any(|window| window[..length] == window[length..])
    })
}

fn is_silent(samples: &[f32]) -> bool {
    let energy: f32 = samples.iter().map(|sample| sample * sample).sum();
    samples.is_empty() || (energy / samples.len() as f32).sqrt() < SILENCE_RMS
}

pub fn default_model_path() -> PathBuf {
    if let Some(path) = std::env::var_os("Y3M_MODEL") {
        return PathBuf::from(path);
    }
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(std::env::temp_dir);
    data_home.join("y3m").join("ggml-small.en.bin")
}

/// Loads the model on a worker thread and transcribes every recording sent to the returned
/// channel, reporting through `events`.
pub fn spawn(model: PathBuf, events: async_channel::Sender<SttEvent>) -> mpsc::Sender<Vec<f32>> {
    let (jobs, queue) = mpsc::channel::<Vec<f32>>();
    let spawned = thread::Builder::new().name("y3m-stt".into()).spawn({
        let events = events.clone();
        move || {
            whisper_rs::install_logging_hooks();
            if !model.exists() {
                let _ = events.send_blocking(SttEvent::Unavailable(format!(
                    "model not found at {}; run `y3m fetch-model`",
                    model.display()
                )));
                return;
            }
            let mut transcriber = match WhisperTranscriber::load(&model) {
                Ok(transcriber) => transcriber,
                Err(error) => {
                    let _ = events.send_blocking(SttEvent::Unavailable(format!("{error:#}")));
                    return;
                }
            };
            let _ = events.send_blocking(SttEvent::Ready);
            for samples in queue {
                let event = match transcriber.transcribe(&samples) {
                    Ok(text) => SttEvent::Transcript(text),
                    Err(error) => SttEvent::Failed(format!("{error:#}")),
                };
                if events.send_blocking(event).is_err() {
                    return;
                }
            }
        }
    });
    if let Err(error) = spawned {
        let _ = events.send_blocking(SttEvent::Unavailable(format!("spawn stt thread: {error}")));
    }
    jobs
}

/// Drops whisper's non-speech annotations such as `[BLANK_AUDIO]` or `(wind blowing)` and
/// collapses whitespace.
fn clean_transcript(raw: &str) -> String {
    let mut speech = String::with_capacity(raw.len());
    let mut closers = Vec::new();
    for character in raw.chars() {
        match character {
            '[' => closers.push(']'),
            '(' => closers.push(')'),
            _ if closers.last() == Some(&character) => {
                closers.pop();
            }
            _ if closers.is_empty() => speech.push(character),
            _ => {}
        }
    }
    speech.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_ctx_grows_with_the_recording_up_to_the_model_window() {
        assert_eq!(audio_ctx(0), 384);
        assert_eq!(audio_ctx(4 * SAMPLE_RATE as usize), 384);
        assert_eq!(audio_ctx(10 * SAMPLE_RATE as usize), 628);
        assert_eq!(audio_ctx(60 * SAMPLE_RATE as usize), 1500);
    }

    #[test]
    fn detects_a_phrase_followed_by_itself() {
        assert!(has_repeated_phrase("Hello. Hello."));
        assert!(has_repeated_phrase(
            "And so my fellow And so my fellow And so my fellow"
        ));
        assert!(has_repeated_phrase("Okay, run the tests, run the tests."));
    }

    #[test]
    fn ordinary_sentences_have_no_repeated_phrase() {
        assert!(!has_repeated_phrase(""));
        assert!(!has_repeated_phrase("Run the tests again."));
        assert!(!has_repeated_phrase(
            "Ask not what your country can do for you, ask what you can do for your country."
        ));
    }

    #[test]
    fn digital_silence_is_silent() {
        assert!(is_silent(&[]));
        assert!(is_silent(&[0.0; 1600]));
    }

    #[test]
    fn quiet_speech_levels_are_not_silent() {
        let samples: Vec<f32> = (0..1600)
            .map(|i| if i % 2 == 0 { 0.005 } else { -0.005 })
            .collect();

        assert!(!is_silent(&samples));
    }

    #[test]
    fn keeps_plain_speech() {
        assert_eq!(
            clean_transcript(" Run the tests again."),
            "Run the tests again."
        );
    }

    #[test]
    fn collapses_whitespace_between_segments() {
        assert_eq!(
            clean_transcript(" First part,  \n second part. "),
            "First part, second part."
        );
    }

    #[test]
    fn drops_non_speech_annotations() {
        assert_eq!(clean_transcript("[BLANK_AUDIO]"), "");
        assert_eq!(
            clean_transcript("(keyboard clicking) Fix the bug [MUSIC] please."),
            "Fix the bug please."
        );
    }
}
