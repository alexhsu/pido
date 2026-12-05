//! Voice input: local speech-to-text with sherpa-onnx's SenseVoice model.
//!
//! Everything here runs on the background executor or an audio callback:
//! the model download is a plain stream (reusing the updater's helpers),
//! the recognizer is a native call, and neither ever touches the UI thread.
//! The model (~230 MB) is fetched once into the cache dir; until it is
//! there, dictation is unavailable and the UI offers the download instead.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};

use crate::update;

/// The SenseVoice int8 archive: zh/en/ja/ko/yue, punctuation included.
const MODEL_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2";
/// The archive's digest, computed once from the immutable release asset.
const MODEL_SHA256: &str = "7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e";
/// The only two files dictation needs from the archive.
const MODEL_FILE: &str = "model.int8.onnx";
const TOKENS_FILE: &str = "tokens.txt";
/// A dictation stops itself here; the sample buffer lives in memory.
const MAX_RECORD: Duration = Duration::from_secs(300);
/// The level bars the waveform draws, in callback-sized ticks.
const LEVEL_BARS: usize = 48;
/// Dictation runs at 16 kHz mono, what SenseVoice expects.
const TARGET_RATE: u32 = 16_000;

/// Where the model lives: `<cache>/pido/voice-model`. None when the
/// platform has no cache directory.
pub fn voice_model_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("pido").join("voice-model"))
}

/// The two files dictation needs, in download order.
pub fn model_paths() -> Option<(PathBuf, PathBuf)> {
    voice_model_dir().map(|dir| (dir.join(MODEL_FILE), dir.join(TOKENS_FILE)))
}

/// Whether dictation can run right now: both model files are in place.
pub fn model_ready() -> bool {
    model_paths().is_some_and(|(model, tokens)| model.is_file() && tokens.is_file())
}

/// How long a single dictation may run before it stops itself.
pub fn max_record() -> Duration {
    MAX_RECORD
}

/// A download's progress as 0-100; 0 while the total is unknown.
pub fn download_percent(received: u64, total: u64) -> u64 {
    received
        .checked_mul(100)
        .and_then(|scaled| scaled.checked_div(total))
        .unwrap_or(0)
}

/// Fetch the model archive and install the two files into the cache dir.
/// The digest is checked before anything is extracted, so a truncated
/// download never lands; the archive is removed either way. Runs on the
/// background executor.
pub fn download_model(progress: impl FnMut(u64, u64)) -> anyhow::Result<()> {
    let dir = voice_model_dir().ok_or_else(|| anyhow!("no cache directory"))?;
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let archive = dir.join("model.tar.bz2.part");
    let result = install_model(&archive, &dir, progress);
    let _ = std::fs::remove_file(&archive);
    result
}

fn install_model(archive: &Path, dir: &Path, progress: impl FnMut(u64, u64)) -> anyhow::Result<()> {
    update::download(MODEL_URL, archive, progress)?;
    update::verify_sha256(archive, MODEL_SHA256)?;
    extract_model(archive, dir)
}

/// Pull only `MODEL_FILE` and `TOKENS_FILE` out of the archive. Entries are
/// flattened into `dir` by file name, so a crafted path in the tarball
/// cannot escape the model directory.
fn extract_model(archive: &Path, dir: &Path) -> anyhow::Result<()> {
    let bz = bzip2::read::BzDecoder::new(
        std::fs::File::open(archive).with_context(|| format!("cannot read {archive:?}"))?,
    );
    let mut tar = tar::Archive::new(bz);
    let mut extracted = 0;
    for entry in tar.entries()? {
        let mut entry = entry.context("bad archive entry")?;
        let name = entry
            .path()?
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned);
        if name.as_deref() == Some(MODEL_FILE) || name.as_deref() == Some(TOKENS_FILE) {
            let dest = dir.join(name.expect("matched above"));
            let mut out = std::fs::File::create(&dest)
                .with_context(|| format!("cannot write {}", dest.display()))?;
            std::io::copy(&mut entry, &mut out)
                .with_context(|| format!("cannot extract {}", dest.display()))?;
            extracted += 1;
        }
    }
    if extracted < 2 {
        bail!("archive is missing the model or its token list");
    }
    Ok(())
}

/// A running microphone capture, owned by a dedicated thread: `cpal`'s
/// stream is not `Send`, so it is opened, played, and dropped all on its
/// own thread while this handle — plain atomics and a command channel —
/// travels through the voice runtime. `stop` joins the capture: the
/// thread drops the stream and hands back the mono samples.
pub struct RecorderHandle {
    shared: Arc<Capture>,
    started_at: Instant,
    sample_rate: u32,
    commands: std::sync::mpsc::Sender<RecorderCommand>,
}

enum RecorderCommand {
    /// Stop capturing and reply with the samples.
    Take(std::sync::mpsc::Sender<anyhow::Result<Vec<f32>>>),
    /// Stop capturing and discard the samples.
    Drop,
}

impl RecorderHandle {
    /// When the capture started, for the waveform's timer.
    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    /// The device rate the capture was opened at, to resample with.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// The newest levels for the waveform, oldest first, 0 to 1.
    pub fn bars(&self) -> Vec<f32> {
        self.shared
            .bars
            .lock()
            .expect("capture lock")
            .iter()
            .copied()
            .collect()
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// Stop the capture and take the mono samples. The reply hop is
    /// milliseconds — the thread only drops the stream and copies the
    /// buffer — but this must not run on the UI thread anyway; call it
    /// from the background executor.
    pub fn stop(&self) -> anyhow::Result<Vec<f32>> {
        let (reply, replies) = std::sync::mpsc::channel();
        self.commands
            .send(RecorderCommand::Take(reply))
            .map_err(|_| anyhow!("recorder thread is gone"))?;
        replies
            .recv()
            .map_err(|_| anyhow!("recorder thread is gone"))?
    }

    /// Stop the capture and discard what it heard.
    pub fn cancel(&self) {
        let _ = self.commands.send(RecorderCommand::Drop);
    }
}

/// Open the default input device on a fresh thread and return its handle.
/// The thread lives until the capture is stopped or its handle is lost.
pub fn start_recording() -> anyhow::Result<RecorderHandle> {
    let shared = Arc::new(Capture {
        samples: Mutex::new(Vec::new()),
        level: Mutex::new(0.0),
        bars: Mutex::new(VecDeque::with_capacity(LEVEL_BARS)),
        overflow: AtomicBool::new(false),
    });
    let (commands, incoming) = std::sync::mpsc::channel::<RecorderCommand>();
    let (ready, opened) = std::sync::mpsc::channel::<anyhow::Result<(u32, Instant)>>();
    let capture = shared.clone();
    std::thread::Builder::new()
        .name("pido-voice-record".into())
        .spawn(move || {
            let (sample_rate, started_at, stream) = match open_stream(&capture) {
                Ok(opened) => opened,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let _ = ready.send(Ok((sample_rate, started_at)));
            let mut stream = Some(stream);
            // A capture is stopped exactly once: with samples back, or
            // discarded. Losing the handle stops it too, so the device is
            // never left open.
            match incoming.recv() {
                Ok(RecorderCommand::Take(reply)) => {
                    drop(stream.take());
                    let _ = reply.send(capture.take_samples());
                }
                Ok(RecorderCommand::Drop) => {
                    drop(stream.take());
                }
                Err(_) => {
                    drop(stream.take());
                }
            }
        })
        .context("cannot spawn the recorder thread")?;
    let (sample_rate, started_at) = opened
        .recv()
        .map_err(|_| anyhow!("recorder thread died"))??;
    Ok(RecorderHandle {
        shared,
        started_at,
        sample_rate,
        commands,
    })
}

/// Open and play the input stream on the calling thread, returning the
/// rate, the start stamp, and the stream itself.
fn open_stream(capture: &Arc<Capture>) -> anyhow::Result<(u32, Instant, cpal::Stream)> {
    use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| anyhow!("no microphone device"))?;
    let supported = device
        .default_input_config()
        .context("microphone has no configuration")?;
    let sample_rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let capture = capture.clone();
    let stream = device
        .build_input_stream(
            &supported.clone().into(),
            move |data: &[f32], _| capture.push(data, channels),
            move |error| log::warn!("voice capture error: {error}"),
            None,
        )
        .context("cannot open the microphone")?;
    stream.play().context("cannot start the microphone")?;
    Ok((sample_rate, Instant::now(), stream))
}

/// What the voice pipeline is doing, as the composer's mic reads it.
#[derive(Debug, Clone, PartialEq)]
pub enum VoiceStatus {
    /// The model is present and nothing is recording.
    Idle,
    /// The model has not been fetched yet; the mic offers the download.
    NoModel,
    /// Fetching the model; `total` is 0 until the server sends a length.
    Downloading { received: u64, total: u64 },
    /// The fetch failed (typically offline); retry from the settings page.
    ModelFailed { message: String },
    /// The microphone is open and capturing.
    Recording { since: Instant },
    /// Samples are being decoded into text.
    Transcribing,
}

/// The one voice runtime for the whole window. Dictation is a single
/// global action — the mic lives in whichever composer is on screen, and
/// a second session slot must not open a second capture while the first
/// runs — so the status and the recorder sit here, and session slots only
/// hold where a finished transcript should land.
pub struct VoiceRuntime {
    pub status: VoiceStatus,
    recorder: Option<RecorderHandle>,
}

static RUNTIME: OnceLock<Mutex<VoiceRuntime>> = OnceLock::new();

fn runtime() -> &'static Mutex<VoiceRuntime> {
    RUNTIME.get_or_init(|| {
        Mutex::new(VoiceRuntime {
            status: if model_ready() {
                VoiceStatus::Idle
            } else {
                VoiceStatus::NoModel
            },
            recorder: None,
        })
    })
}

/// Lock the voice runtime. Held only briefly — around status reads and
/// recorder swaps; the blocking work (download, decode) happens without
/// the lock on the background executor.
pub fn lock() -> std::sync::MutexGuard<'static, VoiceRuntime> {
    runtime().lock().expect("voice lock")
}

/// A snapshot of what the pipeline is doing right now.
pub fn status() -> VoiceStatus {
    runtime().lock().expect("voice lock").status.clone()
}

/// The running capture's newest levels, oldest first; empty when idle.
pub fn bars() -> Vec<f32> {
    let runtime = runtime().lock().expect("voice lock");
    runtime
        .recorder
        .as_ref()
        .map(RecorderHandle::bars)
        .unwrap_or_default()
}

struct Capture {
    samples: Mutex<Vec<f32>>,
    /// Latest RMS level, 0 to 1, for the single-level read.
    level: Mutex<f32>,
    /// The newest levels, oldest first, for the waveform bars.
    bars: Mutex<VecDeque<f32>>,
    /// Set when the buffer hit the record cap mid-callback.
    overflow: AtomicBool,
}

impl Capture {
    fn take_samples(&self) -> anyhow::Result<Vec<f32>> {
        let samples = std::mem::take(&mut *self.samples.lock().expect("capture lock"));
        if self.overflow.load(Ordering::Relaxed) {
            bail!("recording exceeded its maximum length");
        }
        Ok(samples)
    }

    fn push(&self, data: &[f32], channels: usize) {
        // Mix down to mono by averaging the channels; for the common
        // single-channel case this is the samples as-is.
        let level = rms(data);
        {
            let mut samples = self.samples.lock().expect("capture lock");
            if samples.len() >= TARGET_RATE as usize * MAX_RECORD.as_secs() as usize {
                self.overflow.store(true, Ordering::Relaxed);
                return;
            }
            if channels <= 1 {
                samples.extend_from_slice(data);
            } else {
                samples.reserve(data.len() / channels);
                for frame in data.chunks_exact(channels) {
                    let sum: f32 = frame.iter().sum();
                    samples.push(sum / channels as f32);
                }
            }
        }
        *self.level.lock().expect("capture lock") = level;
        let mut bars = self.bars.lock().expect("capture lock");
        bars.push_back(level);
        while bars.len() > LEVEL_BARS {
            bars.pop_front();
        }
    }
}

impl VoiceRuntime {
    /// Swap the recorder out; the caller drops or stops what it gets.
    pub fn take_recorder(&mut self) -> Option<RecorderHandle> {
        self.recorder.take()
    }

    pub fn set_recorder(&mut self, recorder: RecorderHandle) {
        self.recorder = Some(recorder);
    }

    /// How long the running capture has recorded; None when idle.
    pub fn recording_elapsed(&self) -> Option<Duration> {
        self.recorder.as_ref().map(RecorderHandle::elapsed)
    }

    /// Drop the capture without transcribing it.
    pub fn drop_recorder(&mut self) {
        if let Some(recorder) = self.recorder.take() {
            recorder.cancel();
        }
    }
}

/// Root mean square of a chunk, scaled so normal speech sits around 0.1
/// to 0.5 — the waveform asserts 0 to 1.
fn rms(data: &[f32]) -> f32 {
    if data.is_empty() {
        return 0.0;
    }
    let sum: f32 = data.iter().map(|sample| sample * sample).sum();
    (sum / data.len() as f32).sqrt().clamp(0.0, 1.0)
}

/// A loaded SenseVoice recognizer, shared by every session slot: the
/// model occupies its memory once, and decoding behind a mutex serializes
/// the rare concurrent request harmlessly.
pub struct Transcriber {
    recognizer: sherpa_onnx::OfflineRecognizer,
}

static TRANSCRIBER: OnceLock<Mutex<Transcriber>> = OnceLock::new();

impl Transcriber {
    /// The process-wide recognizer, loading the model on first use (~1-2 s
    /// on a desktop CPU). Fails when the model was never downloaded; a
    /// later call retries, so downloading the model recovers dictation
    /// without a restart.
    pub fn shared() -> anyhow::Result<&'static Mutex<Transcriber>> {
        if let Some(shared) = TRANSCRIBER.get() {
            return Ok(shared);
        }
        let transcriber = Mutex::new(Self::load()?);
        // Another thread may have won the race; its copy is equivalent.
        Ok(TRANSCRIBER.get_or_init(|| transcriber))
    }

    fn load() -> anyhow::Result<Transcriber> {
        let (model, tokens) = model_paths().ok_or_else(|| anyhow!("voice model not downloaded"))?;
        let mut config = sherpa_onnx::OfflineRecognizerConfig::default();
        config.model_config.sense_voice = sherpa_onnx::OfflineSenseVoiceModelConfig {
            model: Some(model.to_string_lossy().into_owned()),
            language: Some("auto".into()),
            use_itn: true,
        };
        config.model_config.tokens = Some(tokens.to_string_lossy().into_owned());
        config.model_config.debug = false;
        let recognizer = sherpa_onnx::OfflineRecognizer::create(&config)
            .ok_or_else(|| anyhow!("cannot load the voice model"))?;
        Ok(Transcriber { recognizer })
    }

    /// Dictate `samples` (mono, `sample_rate`) into text. Empty speech —
    /// shorter than a quarter second — yields an empty string rather than
    /// the model hallucinating punctuation.
    pub fn transcribe(&self, sample_rate: u32, samples: &[f32]) -> anyhow::Result<String> {
        if samples.len() < TARGET_RATE as usize / 4 {
            return Ok(String::new());
        }
        let resampled = resample_to_16k(samples, sample_rate);
        let stream = self.recognizer.create_stream();
        stream.accept_waveform(TARGET_RATE as i32, &resampled);
        self.recognizer.decode(&stream);
        Ok(stream
            .get_result()
            .map(|result| result.text)
            .unwrap_or_default())
    }
}

/// Linear-interpolation resample from `from_rate` to 16 kHz. Speech does
/// not need a better filter, and this keeps the dependency list clean.
pub fn resample_to_16k(samples: &[f32], from_rate: u32) -> Vec<f32> {
    if from_rate == TARGET_RATE || samples.len() < 2 {
        return samples.to_vec();
    }
    let step = f64::from(from_rate) / f64::from(TARGET_RATE);
    let out_len = ((samples.len() as f64 - 1.0) / step).round() as usize;
    let mut out = Vec::with_capacity(out_len);
    let mut position = 0.0f64;
    for _ in 0..out_len {
        let index = (position as usize).min(samples.len() - 2);
        let frac = position - index as f64;
        let blend = samples[index] + (samples[index + 1] - samples[index]) * frac as f32;
        out.push(blend);
        position += step;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixteen_kilohertz_passes_through() {
        let samples: Vec<f32> = (0..1600).map(|i| (i as f32 * 0.01).sin()).collect();
        let resampled = resample_to_16k(&samples, 16_000);
        assert_eq!(resampled.len(), samples.len());
        assert!(
            resampled
                .iter()
                .zip(&samples)
                .all(|(a, b)| (a - b).abs() < 1e-6)
        );
    }

    #[test]
    fn forty_eight_kilohertz_downsamples_to_the_target_rate() {
        let samples: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.01).sin()).collect();
        let resampled = resample_to_16k(&samples, 48_000);
        // 4800 samples at 48 kHz is 0.1 s, which is 1600 samples at 16 kHz.
        assert_eq!(resampled.len(), 1600);
        assert!(resampled.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn tiny_inputs_pass_through_unharmed() {
        assert!(resample_to_16k(&[], 48_000).is_empty());
        assert_eq!(resample_to_16k(&[0.5], 48_000), vec![0.5]);
    }

    #[test]
    fn rms_scales_silence_and_loud_tone_sensibly() {
        assert_eq!(rms(&[]), 0.0);
        assert_eq!(rms(&[0.0; 100]), 0.0);
        let loud = rms(&[1.0; 100]);
        assert!(
            (0.99..=1.0).contains(&loud),
            "full-scale tone saturates: {loud}"
        );
        let quiet = rms(&[0.01; 100]);
        assert!(
            (0.005..=0.015).contains(&quiet),
            "quiet tone stays low: {quiet}"
        );
    }

    /// Against the real release asset: `PIDO_VOICE_ARCHIVE=<path to the
    /// tar.bz2> cargo test -p pido extract_model -- --ignored`. Verifies
    /// the digest and that exactly the two files dictation needs land in
    /// the target dir.
    #[test]
    #[ignore]
    fn extract_model_handles_the_release_archive() {
        let archive = std::path::PathBuf::from(
            std::env::var("PIDO_VOICE_ARCHIVE").expect("set PIDO_VOICE_ARCHIVE"),
        );
        update::verify_sha256(&archive, MODEL_SHA256).expect("digest matches");
        let dir = std::env::temp_dir()
            .join("pido-voice-extract-test")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        extract_model(&archive, &dir).expect("extraction works");
        assert!(dir.join(MODEL_FILE).is_file(), "model.int8.onnx extracted");
        assert!(dir.join(TOKENS_FILE).is_file(), "tokens.txt extracted");
        assert!(
            !dir.join("README.md").exists(),
            "only the two files dictation needs land"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
