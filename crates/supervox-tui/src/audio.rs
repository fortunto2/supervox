use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use supervox_agent::types::{Config, SttBackend};
use tokio::sync::mpsc;
use voxkit::mic::MicCapture;
use voxkit::realtime_stt::{OpenAiStreamingStt, StreamingSttConfig, resample_to_24k};
use voxkit::stt::{StreamingSttBackend, SttInput, TranscriptEvent};
use voxkit::system_audio::SystemAudioCapture;

/// Audio source identifier.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioSource {
    Mic,
    System,
}

impl AudioSource {
    pub fn label(&self) -> &str {
        match self {
            AudioSource::Mic => "You",
            AudioSource::System if voxkit::system_audio::uses_network_source() => "Glasses",
            AudioSource::System => "Them",
        }
    }
}

/// Display label: the speaker's name or `S<n>` when diarization tagged a mic segment,
/// else the source label.
pub fn speaker_label(
    source: &AudioSource,
    speaker: Option<&voxkit::stt::SpeakerId>,
    agent_name: &str,
) -> String {
    match (source, speaker) {
        (AudioSource::Mic, Some(id)) => id.label(agent_name),
        _ => source.label().to_string(),
    }
}

/// `~/.supervox/models/wespeaker_en_voxceleb_CAM++.onnx`
#[cfg(feature = "parakeet")]
pub fn speaker_model_path() -> PathBuf {
    voxkit::paths::models_dir().join(voxkit::speaker::DEFAULT_MODEL_FILE)
}

/// Events from audio capture + STT pipeline.
#[derive(Debug)]
pub enum AudioEvent {
    /// Audio level update (0.0..1.0) for VU meter, per source.
    Level { source: AudioSource, level: f32 },
    /// Transcript segment from STT (delta or final).
    Transcript {
        /// Seconds into the recording `(start, end)` the speech sat at, when the backend cuts its own segments.
        span: Option<(f32, f32)>,
        source: AudioSource,
        text: String,
        is_final: bool,
        /// Who spoke, from diarization (mic, local STT only).
        speaker: Option<voxkit::stt::SpeakerId>,
        /// The segment's raw speaker embedding (local diarization).
        embedding: Option<Vec<f32>>,
    },
    /// Translation of a final transcript segment.
    #[allow(dead_code)]
    Translation { source_id: String, text: String },
    /// Rolling summary update.
    #[allow(dead_code)]
    Summary(String),
    /// Ducking state changed (true = mic suppressed due to system audio).
    Ducking(bool),
    /// Error from audio pipeline.
    Error(String),
    /// Recording stopped — full transcript + duration + optional audio path.
    Stopped {
        transcript: String,
        duration_secs: f64,
        audio_path: Option<String>,
    },
}

/// Handle to a running audio capture + STT pipeline.
#[derive(Default)]
pub struct AudioPipeline {
    mic_capture: Option<MicCapture>,
    system_capture: Option<SystemAudioCapture>,
    stop_tx: Option<mpsc::Sender<()>>,
    /// Set to stop writing the audio file (low disk); STT and the transcript go on.
    audio_off: Arc<AtomicBool>,
}

impl AudioPipeline {
    /// Start recording with mic + optional system audio, wired to STT backend.
    pub fn start(
        &mut self,
        event_tx: mpsc::UnboundedSender<AudioEvent>,
        config: &Config,
        calls_dir: PathBuf,
        save_audio_off: bool,
    ) -> Result<(), String> {
        if self.mic_capture.is_some() {
            return Err("Already recording".into());
        }

        let stt_backend = create_stt_backend(config)?;
        self.audio_off = Arc::new(AtomicBool::new(save_audio_off));

        // Start mic capture (raw — no VAD, STT handles voice detection)
        let (mic_rx, mic_capture) = MicCapture::start_raw_on(config.mic_device.as_deref())
            .map_err(|e| {
                format!(
                    "Mic error ({}): {e}",
                    config.mic_device.as_deref().unwrap_or("default")
                )
            })?;
        self.mic_capture = Some(mic_capture);

        // Optionally start system audio capture
        let system_rx =
            if config.capture.includes_system() || voxkit::system_audio::uses_network_source() {
                match SystemAudioCapture::start_raw() {
                    Ok((rx, capture)) => {
                        self.system_capture = Some(capture);
                        Some(rx)
                    }
                    Err(e) => {
                        tracing::warn!("System audio unavailable, mic-only: {e}");
                        let _ = event_tx
                            .send(AudioEvent::Error(format!("System audio unavailable: {e}")));
                        None
                    }
                }
            } else {
                None
            };

        let (stop_tx, stop_rx) = mpsc::channel::<()>(1);
        self.stop_tx = Some(stop_tx);

        // Create system audio STT backend (same type as mic backend)
        let system_stt_backend = if system_rx.is_some() {
            Some(create_stt_backend(config)?)
        } else {
            None
        };

        let ducking_threshold = config.ducking_threshold;
        let agent_name = config.agent_name.clone();
        let audio_off = self.audio_off.clone();
        tokio::spawn(async move {
            if let Err(e) = run_pipeline(
                stt_backend,
                system_stt_backend,
                mic_rx,
                system_rx,
                stop_rx,
                event_tx,
                calls_dir,
                ducking_threshold,
                agent_name,
                audio_off,
            )
            .await
            {
                tracing::error!("Audio pipeline error: {e}");
            }
        });

        Ok(())
    }

    /// Stop saving audio from now on (the recording so far is kept, the transcript continues).
    pub fn stop_saving_audio(&self) {
        self.audio_off.store(true, Ordering::Relaxed);
    }

    /// Stop recording.
    pub fn stop(&mut self) {
        if let Some(capture) = self.mic_capture.take() {
            capture.stop();
        }
        if let Some(capture) = self.system_capture.take() {
            capture.stop();
        }
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.try_send(());
        }
    }

    #[allow(dead_code)]
    pub fn is_recording(&self) -> bool {
        self.mic_capture.is_some()
    }
}

/// Effective STT backend (env override or config value).
pub fn effective_stt_backend(config: &Config) -> SttBackend {
    match std::env::var("SUPERVOX_STT_BACKEND").ok().as_deref() {
        Some("whisper") => SttBackend::Whisper,
        Some("realtime") => SttBackend::Realtime,
        Some("parakeet") => SttBackend::Parakeet,
        _ => config.stt_backend.clone(),
    }
}

/// `~/.supervox/models/parakeet-tdt-v3` — multilingual Parakeet (istupakov/parakeet-tdt-0.6b-v3-onnx).
pub fn multilingual_parakeet_dir() -> PathBuf {
    voxkit::parakeet_stt::default_model_dir().with_file_name("parakeet-tdt-v3")
}

/// True when local Parakeet can transcribe `lang` (v2 = English; v3 present = multilingual).
pub fn parakeet_speaks(lang: &str) -> bool {
    lang.starts_with("en") || voxkit::parakeet_stt::model_exists(&multilingual_parakeet_dir())
}

/// Create an STT backend based on config.
pub fn create_stt_backend(config: &Config) -> Result<Box<dyn StreamingSttBackend>, String> {
    match effective_stt_backend(config) {
        SttBackend::Realtime => {
            let api_key = std::env::var("OPENAI_API_KEY")
                .map_err(|_| "OPENAI_API_KEY not set — required for realtime STT".to_string())?;
            let stt_config = StreamingSttConfig::new(&api_key);
            Ok(Box::new(OpenAiStreamingStt::new(stt_config)))
        }
        #[cfg(feature = "whisper")]
        SttBackend::Whisper => {
            let models_dir = supervox_agent::storage::data_dir().join("models");
            let model_path = models_dir.join(format!("ggml-{}.bin", config.whisper_model));
            if !model_path.exists() {
                return Err(format!(
                    "Whisper model not found: {}. Run `supervox` once with internet to auto-download.",
                    model_path.display()
                ));
            }
            let mut stt = voxkit::whisper_stt::WhisperStt::new(model_path, &config.my_language)
                .with_pause_ms(config.vad_pause_ms);
            if config.turn_detect == supervox_agent::types::TurnDetect::Smart {
                let m = voxkit::smart_turn::default_model_path();
                if m.exists() {
                    stt = stt.with_smart_turn(m, config.turn_early_ms);
                } else {
                    tracing::warn!(
                        "turn_detect = smart but model missing at {} — fixed pause",
                        m.display()
                    );
                }
            }
            Ok(Box::new(stt))
        }
        #[cfg(not(feature = "whisper"))]
        SttBackend::Whisper => {
            Err("Whisper support not compiled in. Build with --features whisper".into())
        }
        #[cfg(feature = "parakeet")]
        SttBackend::Parakeet => {
            // v2 is English-only; v3 (25 languages, Russian among them) lives next to it and is
            // the default whenever it is installed: a room mixes languages whatever my_language says.
            let v3 = multilingual_parakeet_dir();
            let model_dir = if voxkit::parakeet_stt::model_exists(&v3) {
                v3
            } else {
                voxkit::parakeet_stt::default_model_dir()
            };
            let dir = if voxkit::parakeet_stt::model_exists(&model_dir) {
                model_dir
            } else {
                // Fallback: check life2film models dir
                let alt_dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
                    .join("startups/active/life2film/video-analyzer/models/parakeet-tdt");
                if !voxkit::parakeet_stt::model_exists(&alt_dir) {
                    return Err(format!(
                        "Parakeet model not found: {}. Download from HuggingFace: istupakov/parakeet-tdt-0.6b-v2-onnx",
                        model_dir.display()
                    ));
                }
                alt_dir
            };
            let mut stt = voxkit::parakeet_stt::ParakeetStt::new(dir, &config.my_language)
                .with_pause_ms(config.vad_pause_ms)
                .with_languages(config.languages.clone());
            if config.turn_detect == supervox_agent::types::TurnDetect::Smart {
                let m = voxkit::smart_turn::default_model_path();
                if m.exists() {
                    stt = stt.with_smart_turn(m, config.turn_early_ms);
                } else {
                    tracing::warn!(
                        "turn_detect = smart but model missing at {} — fixed pause",
                        m.display()
                    );
                }
            }
            if config.diarize {
                let sp = speaker_model_path();
                if sp.exists() {
                    stt = stt.with_diarization(sp, config.max_speakers);
                    stt =
                        stt.with_voiceprints(voxkit::paths::voices_dir(), config.voiceprint_match);
                } else {
                    tracing::warn!(
                        "diarize = true but speaker model missing at {} — labels stay You/Them",
                        sp.display()
                    );
                }
            }
            Ok(Box::new(stt))
        }
        #[cfg(not(feature = "parakeet"))]
        SttBackend::Parakeet => {
            Err("Parakeet support not compiled in. Build with --features parakeet".into())
        }
    }
}

/// Ensure whisper model is downloaded (called at startup if whisper backend selected).
#[cfg(feature = "whisper")]
pub async fn ensure_whisper_model(config: &Config) -> Result<std::path::PathBuf, String> {
    let models_dir = supervox_agent::storage::data_dir().join("models");
    voxkit::whisper_stt::ensure_model(&config.whisper_model, &models_dir)
        .await
        .map_err(|e| format!("Model download failed: {e}"))
}

/// Receive from an optional channel, or pend forever if None.
async fn recv_opt<T>(rx: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Run the audio pipeline: capture → resample → STT → events, with WAV recording.
#[allow(clippy::too_many_arguments)]
async fn run_pipeline(
    stt_backend: Box<dyn StreamingSttBackend>,
    system_stt_backend: Option<Box<dyn StreamingSttBackend>>,
    mut mic_rx: mpsc::Receiver<voxkit::AudioChunk>,
    mut system_rx: Option<mpsc::Receiver<voxkit::AudioChunk>>,
    mut stop_rx: mpsc::Receiver<()>,
    event_tx: mpsc::UnboundedSender<AudioEvent>,
    calls_dir: PathBuf,
    ducking_threshold: f32,
    agent_name: String,
    audio_off: Arc<AtomicBool>,
) -> Result<(), String> {
    // Connect mic STT
    let (stt_tx, mut stt_rx) = stt_backend
        .connect()
        .await
        .map_err(|e| format!("STT connect error: {e}"))?;

    // System audio gets its own STT connection (separate speaker)
    let (system_stt_tx, mut system_stt_rx) = if let Some(backend) = system_stt_backend {
        let (tx, rx) = backend
            .connect()
            .await
            .map_err(|e| format!("System STT connect error: {e}"))?;
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let mut total_samples = 0u64;
    let mut sample_rate = 48000u32;
    let mut full_transcript = String::new();

    // Recording file — opened lazily on the first mic chunk (to get the actual sample rate)
    let mut rec: Option<Recorder> = None;
    let mut rec_failed = false;

    // Ducking state — suppress mic STT when system audio is loud
    let mut is_ducked = false;
    let mut saved_audio: Option<String> = None;

    loop {
        tokio::select! {
            // Mic audio chunks
            chunk = mic_rx.recv() => {
                match chunk {
                    Some(chunk) => {
                        sample_rate = chunk.sample_rate;
                        total_samples += chunk.len() as u64;

                        let level = chunk.rms().min(1.0);
                        tracing::trace!("mic rms={level:.4} samples={}", chunk.len());
                        let _ = event_tx.send(AudioEvent::Level { source: AudioSource::Mic, level });

                        // The archive: compressed, and off for good once the disk is low
                        if audio_off.load(Ordering::Relaxed) {
                            if let Some(r) = rec.take() {
                                saved_audio = r.finish();
                            }
                        } else if rec.is_none() && !rec_failed {
                            match Recorder::create(&calls_dir, chunk.sample_rate) {
                                Ok(r) => rec = Some(r),
                                Err(e) => {
                                    rec_failed = true;
                                    tracing::warn!("recording unavailable: {e}");
                                    let _ = event_tx.send(AudioEvent::Error(
                                        format!("Audio recording failed: {e}"),
                                    ));
                                }
                            }
                        }
                        if let Some(r) = rec.as_mut()
                            && let Err(e) = r.write(&chunk.samples)
                        {
                            tracing::warn!("recording write error, stopping the file: {e}");
                            saved_audio = rec.take().and_then(|r| r.finish());
                            rec_failed = true;
                        }

                        // Resample to 24kHz i16 and send to STT (skip when ducked)
                        if !is_ducked {
                            let resampled = resample_to_24k(&chunk.samples, chunk.sample_rate);
                            let _ = stt_tx.send(SttInput::Audio(resampled)).await;
                        }
                    }
                    None => break,
                }
            }

            // System audio chunks (pends forever if not enabled)
            chunk = recv_opt(&mut system_rx) => {
                if let Some(chunk) = chunk {
                    let level = chunk.rms().min(1.0);
                    let _ = event_tx.send(AudioEvent::Level { source: AudioSource::System, level });

                    // Update ducking state
                    let should_duck = level > ducking_threshold;
                    if should_duck != is_ducked {
                        is_ducked = should_duck;
                        let _ = event_tx.send(AudioEvent::Ducking(is_ducked));
                    }

                    let resampled = resample_to_24k(&chunk.samples, chunk.sample_rate);
                    if let Some(ref tx) = system_stt_tx {
                        let _ = tx.send(SttInput::Audio(resampled)).await;
                    }
                }
            }

            // Mic STT transcript events
            event = stt_rx.recv() => {
                match event {
                    Some(TranscriptEvent::Delta { text, .. }) => {
                        let _ = event_tx.send(AudioEvent::Transcript {
                            span: None,
                            source: AudioSource::Mic,
                            text,
                            is_final: false,
                            speaker: None,
                            embedding: None,
                        });
                    }
                    Some(TranscriptEvent::Final { text, speaker, span, embedding, .. }) => {
                        if !text.is_empty() {
                            let label = speaker_label(&AudioSource::Mic, speaker.as_ref(), &agent_name);
                            full_transcript.push_str(&format!("{label}: {text}\n"));
                        }
                        let _ = event_tx.send(AudioEvent::Transcript {
                            span,
                            source: AudioSource::Mic,
                            text,
                            is_final: true,
                            speaker,
                            embedding,
                        });
                    }
                    Some(TranscriptEvent::Error(e)) => {
                        let _ = event_tx.send(AudioEvent::Error(format!("STT: {e}")));
                    }
                    None => break,
                }
            }

            // System STT transcript events (pends forever if not enabled)
            event = recv_opt(&mut system_stt_rx) => {
                match event {
                    Some(TranscriptEvent::Delta { text, .. }) => {
                        let _ = event_tx.send(AudioEvent::Transcript {
                            span: None,
                            source: AudioSource::System,
                            text,
                            is_final: false,
                            speaker: None,
                            embedding: None,
                        });
                    }
                    Some(TranscriptEvent::Final { text, .. }) => {
                        if !text.is_empty() {
                            full_transcript.push_str(&format!("Them: {}\n", text));
                        }
                        let _ = event_tx.send(AudioEvent::Transcript {
                            span: None,
                            source: AudioSource::System,
                            text,
                            is_final: true,
                            speaker: None,
                            embedding: None,
                        });
                    }
                    Some(TranscriptEvent::Error(e)) => {
                        let _ = event_tx.send(AudioEvent::Error(format!("System STT: {e}")));
                    }
                    None => {} // system STT disconnected, continue with mic
                }
            }

            // Stop signal
            _ = stop_rx.recv() => {
                let _ = stt_tx.send(SttInput::Close).await;
                if let Some(ref tx) = system_stt_tx {
                    let _ = tx.send(SttInput::Close).await;
                }
                break;
            }
        }
    }

    // Finalize the recording file
    let audio_path = match rec.take() {
        Some(r) => r.finish(),
        None => saved_audio,
    };

    let duration_secs = total_samples as f64 / sample_rate as f64;
    let _ = event_tx.send(AudioEvent::Stopped {
        transcript: full_transcript,
        duration_secs,
        audio_path,
    });

    Ok(())
}

/// The call's audio file as it is being written: Opus in Ogg through ffmpeg (about 11 MB
/// an hour), or raw WAV when ffmpeg has no Opus encoder. Named `recording-<UTC stamp>.<ext>`
/// until `save_recorded_call` renames it to the call's own name.
enum Recorder {
    Opus(voxkit::audio_file::OpusWriter),
    Wav(hound::WavWriter<BufWriter<std::fs::File>>, PathBuf),
}

impl Recorder {
    fn create(calls_dir: &Path, sample_rate: u32) -> Result<Self, String> {
        std::fs::create_dir_all(calls_dir).map_err(|e| format!("Create dir: {e}"))?;
        let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
        if voxkit::audio_file::opus_available() {
            let path = calls_dir.join(format!(
                "recording-{timestamp}.{}",
                voxkit::audio_file::RECORDING_EXT
            ));
            return voxkit::audio_file::OpusWriter::create(&path, sample_rate)
                .map(Recorder::Opus)
                .map_err(|e| format!("Opus encoder: {e}"));
        }
        tracing::warn!("ffmpeg with libopus not found: recording raw WAV");
        let path = calls_dir.join(format!("recording-{timestamp}.wav"));
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let file = std::fs::File::create(&path).map_err(|e| format!("Create WAV: {e}"))?;
        let writer = hound::WavWriter::new(BufWriter::new(file), spec)
            .map_err(|e| format!("WAV init: {e}"))?;
        Ok(Recorder::Wav(writer, path))
    }

    fn write(&mut self, samples: &[f32]) -> Result<(), String> {
        match self {
            Recorder::Opus(w) => w.write(samples).map_err(|e| e.to_string()),
            Recorder::Wav(w, _) => {
                for &s in samples {
                    w.write_sample((s * 32767.0).clamp(-32768.0, 32767.0) as i16)
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }
        }
    }

    /// Close the file; the path when it is usable.
    fn finish(self) -> Option<String> {
        let path = match self {
            Recorder::Opus(w) => w.finish(),
            Recorder::Wav(w, p) => w.finalize().map(|()| p).map_err(std::io::Error::other),
        };
        match path {
            Ok(p) => Some(p.to_string_lossy().into_owned()),
            Err(e) => {
                tracing::warn!("recording finalize error: {e}");
                None
            }
        }
    }
}

/// Save the recorded call to storage. If `temp_audio_path` is provided,
/// renames the temp WAV to match the call's canonical name.
pub fn save_recorded_call(
    transcript: &str,
    duration_secs: f64,
    calls_dir: &Path,
    temp_audio_path: Option<&str>,
    bookmarks: &[supervox_agent::types::Bookmark],
) -> Result<String, String> {
    use chrono::Utc;
    use supervox_agent::types::Call;

    if transcript.is_empty() {
        // Clean up temp WAV if no transcript
        if let Some(p) = temp_audio_path {
            let _ = std::fs::remove_file(p);
        }
        return Ok(String::new());
    }

    let id = uuid::Uuid::now_v7().to_string();
    let now = Utc::now();

    // Rename temp WAV to canonical path
    let final_audio_path = if let Some(temp_path) = temp_audio_path {
        let temp = std::path::PathBuf::from(temp_path);
        if temp.exists() {
            let date = now.format("%Y%m%d");
            let ext = temp.extension().and_then(|e| e.to_str()).unwrap_or("wav");
            let canonical = calls_dir.join(format!("{date}-{id}.{ext}"));
            match std::fs::rename(&temp, &canonical) {
                Ok(()) => Some(canonical.to_string_lossy().into_owned()),
                Err(e) => {
                    tracing::warn!("Failed to rename WAV: {e}");
                    // Keep temp path as fallback
                    Some(temp_path.to_string())
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let call = Call {
        id: id.clone(),
        created_at: now,
        duration_secs,
        participants: vec![],
        language: None,
        transcript: transcript.to_string(),
        translation: None,
        tags: vec![],
        audio_path: final_audio_path,
        bookmarks: bookmarks.to_vec(),
    };

    supervox_agent::storage::save_call(calls_dir, &call).map_err(|e| format!("Save error: {e}"))?;
    Ok(id)
}

/// Get the path to the most recently saved call file.
pub fn last_saved_call_path(calls_dir: &Path) -> Option<std::path::PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(calls_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    entries.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
    entries.first().map(|e| e.path())
}
