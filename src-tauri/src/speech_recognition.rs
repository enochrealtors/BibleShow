use crate::api_keys;
use cpal::{
    SampleFormat,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use serde::Serialize;
use sherpa_onnx::{
    LinearResampler, OfflineQwen3ASRModelConfig, OfflineRecognizer, OfflineRecognizerConfig,
    OnlineRecognizer, OnlineRecognizerConfig,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager};

const MODEL_DIR: &str = "speech-models";
const CHUNK_SAMPLES: usize = 3_200;
const FINAL_ASR_MAX_UTTERANCE_SECONDS: usize = 45;
const QWEN_ASR_THREADS: i32 = 1;
const BIBLE_QWEN_HOTWORDS: &str = concat!(
    "Genesis,Exodus,Leviticus,Numbers,Deuteronomy,Joshua,Judges,Ruth,",
    "1 Samuel,First Samuel,2 Samuel,Second Samuel,1 Kings,First Kings,",
    "2 Kings,Second Kings,1 Chronicles,First Chronicles,2 Chronicles,",
    "Second Chronicles,Ezra,Nehemiah,Esther,Job,Psalms,Psalm,Proverbs,",
    "Ecclesiastes,Song of Solomon,Song of Songs,Isaiah,Jeremiah,Lamentations,",
    "Ezekiel,Daniel,Hosea,Joel,Amos,Obadiah,Jonah,Micah,Nahum,Habakkuk,",
    "Zephaniah,Haggai,Zechariah,Malachi,Matthew,Mark,Luke,John,Acts,",
    "Acts of the Apostles,Romans,1 Corinthians,First Corinthians,",
    "2 Corinthians,Second Corinthians,Galatians,Ephesians,Philippians,",
    "Colossians,1 Thessalonians,First Thessalonians,2 Thessalonians,",
    "Second Thessalonians,1 Timothy,First Timothy,2 Timothy,Second Timothy,",
    "Titus,Philemon,Hebrews,James,1 Peter,First Peter,2 Peter,Second Peter,",
    "1 John,First John,2 John,Second John,3 John,Third John,Jude,",
    "Revelation,Revelations,chapter,chapters,verse,verses"
);

#[derive(Clone, Serialize)]
pub struct AudioInput {
    index: usize,
    name: String,
    is_default: bool,
}

#[derive(Clone, Serialize)]
struct SpeechEvent {
    text: String,
    final_segment: bool,
    authoritative: bool,
    engine: &'static str,
    alternatives: Vec<String>,
    secondary_asr_status: &'static str,
}

struct FinalAsrJob {
    samples: Vec<f32>,
    sample_rate: i32,
    fallback_text: String,
}

#[derive(Clone, Serialize)]
struct SpeechStatus {
    status: &'static str,
    message: Option<String>,
}

#[derive(Clone, Serialize)]
struct SpeechInputLevel {
    level: f32,
}

#[derive(Default)]
struct AudioCounters {
    frames_received: AtomicU64,
    chunks_enqueued: AtomicU64,
    chunks_dropped: AtomicU64,
    chunks_disconnected: AtomicU64,
    clipped_samples: AtomicU64,
}

#[derive(Default)]
pub struct SpeechRecognitionState {
    stop: Arc<Mutex<Option<mpsc::Sender<()>>>>,
}

fn emit_status(app: &tauri::AppHandle, status: &'static str, message: Option<String>) {
    let _ = app.emit("bible-speech-status", SpeechStatus { status, message });
}

fn log_audio_counters(counters: &AudioCounters, phase: &str) {
    log::info!(
        "Microphone counters ({phase}): frames={}, queued={}, dropped={}, disconnected={}, clipped={}",
        counters.frames_received.load(Ordering::Relaxed),
        counters.chunks_enqueued.load(Ordering::Relaxed),
        counters.chunks_dropped.load(Ordering::Relaxed),
        counters.chunks_disconnected.load(Ordering::Relaxed),
        counters.clipped_samples.load(Ordering::Relaxed),
    );
}

#[tauri::command]
pub fn list_audio_inputs() -> Result<Vec<AudioInput>, String> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|device| device.name().ok());
    host.input_devices()
        .map_err(|error| format!("Could not list microphone inputs: {error}"))?
        .enumerate()
        .map(|(index, device)| {
            let name = device
                .name()
                .map_err(|error| format!("Could not read microphone name: {error}"))?;
            Ok(AudioInput {
                index,
                is_default: default_name.as_deref() == Some(name.as_str()),
                name,
            })
        })
        .collect()
}

#[tauri::command]
pub fn start_bible_microphone(
    app: tauri::AppHandle,
    state: tauri::State<'_, SpeechRecognitionState>,
    device_index: Option<usize>,
    engine: String,
    api_key: Option<String>,
    groq_api_key: Option<String>,
) -> Result<(), String> {
    if !matches!(
        engine.as_str(),
        "streaming" | "combined" | "deepgram" | "groq"
    ) {
        return Err("Choose a supported speech recognition mode.".into());
    }
    let api_key = if engine == "deepgram" {
        Some(match api_key.filter(|key| !key.trim().is_empty()) {
            Some(key) => key,
            None => api_keys::load_api_key("deepgram")?.ok_or_else(|| {
                "Enter a Deepgram key for this session or save one with Manage API keys."
                    .to_string()
            })?,
        })
    } else {
        None
    };
    let groq_api_key = if engine == "groq" {
        Some(match groq_api_key.filter(|key| !key.trim().is_empty()) {
            Some(key) => key,
            None => api_keys::load_api_key("groq")?.ok_or_else(|| {
                "Enter a Groq key for this session or save one with Manage API keys.".to_string()
            })?,
        })
    } else {
        None
    };
    let (stop_tx, stop_rx) = mpsc::channel();
    {
        let mut active = state
            .stop
            .lock()
            .map_err(|_| "Microphone state is unavailable.".to_string())?;
        if active.is_some() {
            return Err("Bible detection is already listening to a microphone.".into());
        }
        *active = Some(stop_tx);
    }

    let state_ref = Arc::clone(&state.stop);
    let app_ref = app.clone();
    let spawned = thread::Builder::new()
        .name("bibleshow-bible-microphone".into())
        .spawn(move || {
            let result = recognize_from_microphone(
                app_ref.clone(),
                device_index,
                engine,
                api_key,
                groq_api_key,
                stop_rx,
            );
            if let Ok(mut active) = state_ref.lock() {
                *active = None;
            }
            match result {
                Ok(()) => emit_status(&app_ref, "stopped", Some("Microphone is stopped.".into())),
                Err(error) => emit_status(&app_ref, "error", Some(error)),
            }
        });

    if let Err(error) = spawned {
        if let Ok(mut active) = state.stop.lock() {
            *active = None;
        }
        return Err(format!("Could not start Bible detection: {error}"));
    }
    Ok(())
}

#[tauri::command]
pub fn stop_bible_microphone(
    state: tauri::State<'_, SpeechRecognitionState>,
) -> Result<(), String> {
    let stop = state
        .stop
        .lock()
        .map_err(|_| "Microphone state is unavailable.".to_string())?
        .take();
    if let Some(stop) = stop {
        let _ = stop.send(());
    }
    Ok(())
}

fn model_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let candidates = [
        app.path()
            .resource_dir()
            .ok()
            .map(|path| path.join(MODEL_DIR)),
        Some(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("resources")
                .join(MODEL_DIR),
        ),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|directory| model_files_exist(directory))
        .ok_or_else(|| "The offline speech model is not installed in this build.".into())
}

fn model_files_exist(directory: &Path) -> bool {
    [
        "encoder-epoch-99-avg-1.int8.onnx",
        "decoder-epoch-99-avg-1.onnx",
        "joiner-epoch-99-avg-1.int8.onnx",
        "tokens.txt",
    ]
    .iter()
    .all(|file| directory.join(file).is_file())
}

fn recognize_from_microphone(
    app: tauri::AppHandle,
    device_index: Option<usize>,
    engine: String,
    api_key: Option<String>,
    groq_api_key: Option<String>,
    stop_rx: mpsc::Receiver<()>,
) -> Result<(), String> {
    let model_dir = model_root(&app)?;
    let host = cpal::default_host();
    let mut devices = host
        .input_devices()
        .map_err(|error| format!("Could not list microphones: {error}"))?;
    let device = match device_index {
        Some(index) => devices.nth(index).ok_or_else(|| {
            "The selected microphone is no longer available. Refresh the microphone list."
                .to_string()
        })?,
        None => host
            .default_input_device()
            .ok_or_else(|| "No microphone input is available.".to_string())?,
    };
    let config = device
        .default_input_config()
        .map_err(|error| format!("Could not open microphone input: {error}"))?;
    let channels = config.channels() as usize;
    let sample_rate = config.sample_rate().0 as i32;
    if channels == 0 || sample_rate <= 0 {
        return Err("The selected microphone reported an invalid audio format.".into());
    }
    let microphone_name = device.name().unwrap_or_else(|_| "microphone".into());
    log::info!(
        "BibleShow microphone: {microphone_name}, {sample_rate} Hz, {channels} channel(s), {:?}",
        config.sample_format()
    );

    let mut recognizer_config = OnlineRecognizerConfig::default();
    recognizer_config.model_config.transducer.encoder = Some(
        model_dir
            .join("encoder-epoch-99-avg-1.int8.onnx")
            .to_string_lossy()
            .into_owned(),
    );
    recognizer_config.model_config.transducer.decoder = Some(
        model_dir
            .join("decoder-epoch-99-avg-1.onnx")
            .to_string_lossy()
            .into_owned(),
    );
    recognizer_config.model_config.transducer.joiner = Some(
        model_dir
            .join("joiner-epoch-99-avg-1.int8.onnx")
            .to_string_lossy()
            .into_owned(),
    );
    recognizer_config.model_config.tokens =
        Some(model_dir.join("tokens.txt").to_string_lossy().into_owned());
    recognizer_config.model_config.provider = Some("cpu".into());
    recognizer_config.model_config.num_threads = if engine == "streaming" { 2 } else { 1 };
    recognizer_config.decoding_method = Some("greedy_search".into());
    recognizer_config.enable_endpoint = true;
    let recognizer = OnlineRecognizer::create(&recognizer_config)
        .ok_or_else(|| "The offline speech model could not be initialized.".to_string())?;
    let final_asr_tx = match engine.as_str() {
        "combined" => Some(start_qwen_asr_worker(app.clone(), model_dir.clone())?),
        "deepgram" => Some(start_deepgram_worker(
            app.clone(),
            api_key.expect("Deepgram key checked before starting"),
        )?),
        "groq" => Some(start_groq_worker(
            app.clone(),
            groq_api_key.expect("Groq key checked before starting"),
        )?),
        _ => None,
    };
    let stream = recognizer.create_stream();
    let (audio_tx, audio_rx) = mpsc::sync_channel::<Vec<f32>>(64);
    let (audio_error_tx, audio_error_rx) = mpsc::channel();
    let audio_counters = Arc::new(AudioCounters::default());
    let audio_stream = build_audio_stream(
        &device,
        &config,
        channels,
        audio_tx,
        audio_error_tx,
        audio_counters.clone(),
    )?;
    audio_stream
        .play()
        .map_err(|error| format!("Could not start microphone capture: {error}"))?;
    emit_status(
        &app,
        "listening",
        Some(format!(
            "Listening on {} · {}",
            microphone_name,
            if engine == "combined" {
                "streaming + Qwen3 English"
            } else if engine == "deepgram" {
                "streaming + Deepgram Nova-3"
            } else if engine == "groq" {
                "streaming + Groq Whisper Large v3"
            } else {
                "streaming sherpa-onnx"
            }
        )),
    );

    let mut samples = Vec::with_capacity(CHUNK_SAMPLES * 2);
    let mut utterance_samples = Vec::new();
    let mut final_audio_truncated = false;
    let mut last_hypothesis = String::new();
    let mut last_audio_at = Instant::now();
    let mut last_level_emit = Instant::now();
    let mut last_metrics_log = Instant::now();
    let mut input_level = 0.0_f32;
    loop {
        if last_metrics_log.elapsed() >= Duration::from_secs(5) {
            log_audio_counters(&audio_counters, "periodic");
            last_metrics_log = Instant::now();
        }
        if stop_rx.try_recv().is_ok() {
            drop(audio_stream);
            log_audio_counters(&audio_counters, "stopped");
            for chunk in audio_rx.try_iter() {
                append_utterance_audio(
                    &mut utterance_samples,
                    &mut final_audio_truncated,
                    &chunk,
                    sample_rate,
                );
                samples.extend(chunk);
            }
            if !samples.is_empty() {
                stream.accept_waveform(sample_rate, &samples);
            }
            stream.input_finished();
            while recognizer.is_ready(&stream) {
                recognizer.decode(&stream);
            }
            let text = recognizer
                .get_result(&stream)
                .map(|result| result.text.trim().to_string())
                .unwrap_or_default();
            if !text.is_empty() {
                let _ = app.emit(
                    "bible-speech-transcript",
                    SpeechEvent {
                        text: text.clone(),
                        final_segment: true,
                        authoritative: engine == "streaming",
                        engine: "sherpa-onnx",
                        alternatives: Vec::new(),
                        secondary_asr_status: if engine != "streaming" {
                            "pending"
                        } else {
                            "not_used"
                        },
                    },
                );
            }
            if engine != "streaming" {
                let final_asr_job = FinalAsrJob {
                    samples: std::mem::take(&mut utterance_samples),
                    sample_rate,
                    fallback_text: text.clone(),
                };
                if final_audio_truncated || !submit_final_asr_job(&final_asr_tx, final_asr_job) {
                    if !text.is_empty() {
                        let _ = app.emit(
                            "bible-speech-transcript",
                            SpeechEvent {
                                text,
                                final_segment: true,
                                authoritative: true,
                                engine: "sherpa-onnx",
                                alternatives: Vec::new(),
                                secondary_asr_status: "unavailable",
                            },
                        );
                    }
                }
            }
            break;
        }
        if let Ok(error) = audio_error_rx.try_recv() {
            return Err(format!("Microphone capture failed: {error}"));
        }
        match audio_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => {
                last_audio_at = Instant::now();
                if !chunk.is_empty() {
                    let rms = (chunk.iter().map(|sample| *sample * *sample).sum::<f32>()
                        / chunk.len() as f32)
                        .sqrt();
                    input_level = input_level * 0.65 + rms * 0.35;
                    if last_level_emit.elapsed() >= Duration::from_millis(150) {
                        let _ = app.emit(
                            "bible-speech-input-level",
                            SpeechInputLevel { level: input_level },
                        );
                        last_level_emit = Instant::now();
                    }
                }
                if engine != "streaming" {
                    append_utterance_audio(
                        &mut utterance_samples,
                        &mut final_audio_truncated,
                        &chunk,
                        sample_rate,
                    );
                }
                samples.extend(chunk);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last_audio_at.elapsed() >= Duration::from_secs(3) {
                    log_audio_counters(&audio_counters, "no audio");
                    return Err("The microphone opened, but no audio is reaching BibleShow. Check the selected input, its mute switch, and Windows microphone access.".into());
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("Microphone audio stream ended unexpectedly.".into());
            }
        }
        while samples.len() >= CHUNK_SAMPLES {
            let chunk: Vec<f32> = samples.drain(..CHUNK_SAMPLES).collect();
            stream.accept_waveform(sample_rate, &chunk);
            while recognizer.is_ready(&stream) {
                recognizer.decode(&stream);
                let text = recognizer
                    .get_result(&stream)
                    .map(|result| result.text.trim().to_string())
                    .unwrap_or_default();
                if !text.is_empty() && text != last_hypothesis {
                    let _ = app.emit(
                        "bible-speech-transcript",
                        SpeechEvent {
                            text: text.clone(),
                            final_segment: false,
                            authoritative: false,
                            engine: "sherpa-onnx",
                            alternatives: Vec::new(),
                            secondary_asr_status: if engine != "streaming" {
                                "pending"
                            } else {
                                "not_used"
                            },
                        },
                    );
                    last_hypothesis = text.clone();
                }
                if recognizer.is_endpoint(&stream) {
                    if !text.is_empty() {
                        let _ = app.emit(
                            "bible-speech-transcript",
                            SpeechEvent {
                                text: text.clone(),
                                final_segment: true,
                                authoritative: engine == "streaming",
                                engine: "sherpa-onnx",
                                alternatives: Vec::new(),
                                secondary_asr_status: if engine != "streaming" {
                                    "pending"
                                } else {
                                    "not_used"
                                },
                            },
                        );
                    }
                    if engine != "streaming" {
                        let final_asr_job = FinalAsrJob {
                            samples: std::mem::take(&mut utterance_samples),
                            sample_rate,
                            fallback_text: text.clone(),
                        };
                        if final_audio_truncated
                            || !submit_final_asr_job(&final_asr_tx, final_asr_job)
                        {
                            if !text.is_empty() {
                                let _ = app.emit(
                                    "bible-speech-transcript",
                                    SpeechEvent {
                                        text,
                                        final_segment: true,
                                        authoritative: true,
                                        engine: "sherpa-onnx",
                                        alternatives: Vec::new(),
                                        secondary_asr_status: "unavailable",
                                    },
                                );
                            }
                        }
                        final_audio_truncated = false;
                    }
                    recognizer.reset(&stream);
                    last_hypothesis.clear();
                }
            }
        }
    }
    Ok(())
}

fn start_qwen_asr_worker(
    app: tauri::AppHandle,
    model_dir: PathBuf,
) -> Result<mpsc::SyncSender<FinalAsrJob>, String> {
    let qwen_name = "sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25";
    let dev_qwen_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("speech-model-candidates")
        .join(qwen_name)
        .join(qwen_name);
    let directory = [model_dir.join("qwen3"), dev_qwen_dir]
        .into_iter()
        .find(|directory| qwen_model_files_exist(directory))
        .ok_or_else(|| {
            "Qwen3 ASR model files are missing. Run the speech-model preparation step.".to_string()
        })?;
    let mut config = OfflineRecognizerConfig::default();
    config.model_config.qwen3_asr = OfflineQwen3ASRModelConfig {
        conv_frontend: Some(
            directory
                .join("conv_frontend.onnx")
                .to_string_lossy()
                .into_owned(),
        ),
        encoder: Some(
            directory
                .join("encoder.int8.onnx")
                .to_string_lossy()
                .into_owned(),
        ),
        decoder: Some(
            directory
                .join("decoder.int8.onnx")
                .to_string_lossy()
                .into_owned(),
        ),
        tokenizer: Some(directory.join("tokenizer").to_string_lossy().into_owned()),
        hotwords: Some(BIBLE_QWEN_HOTWORDS.into()),
        ..Default::default()
    };
    config.model_config.tokens = Some(String::new());
    config.model_config.provider = Some("cpu".into());
    config.model_config.num_threads = QWEN_ASR_THREADS;
    let (tx, rx) = mpsc::sync_channel::<FinalAsrJob>(2);
    thread::Builder::new()
        .name("bibleshow-final-asr-worker".into())
        .spawn(move || {
            let model_init_started = Instant::now();
            let Some(recognizer) = OfflineRecognizer::create(&config) else {
                log::warn!(
                    "Could not initialize Qwen3 ASR after {:.2}s; keeping streaming ASR as fallback.",
                    model_init_started.elapsed().as_secs_f64()
                );
                for job in rx.try_iter() {
                    if !job.fallback_text.trim().is_empty() {
                        let _ = app.emit(
                            "bible-speech-transcript",
                            SpeechEvent {
                                text: job.fallback_text,
                                final_segment: true,
                                authoritative: true,
                                engine: "sherpa-onnx",
                                alternatives: Vec::new(),
                                secondary_asr_status: "unavailable",
                            },
                        );
                    }
                }
                return;
            };
            log::info!(
                "Qwen3 ASR initialized in {:.2}s using {} CPU thread(s).",
                model_init_started.elapsed().as_secs_f64(),
                QWEN_ASR_THREADS
            );
            while let Ok(job) = rx.recv() {
                let audio_seconds = if job.sample_rate > 0 {
                    job.samples.len() as f64 / job.sample_rate as f64
                } else {
                    0.0
                };
                let resample_started = Instant::now();
                let normalized = resample_mono(&job.samples, job.sample_rate, 16_000);
                let resample_seconds = resample_started.elapsed().as_secs_f64();
                let recognized = match normalized {
                    Ok(normalized) if !normalized.is_empty() => {
                        let decode_started = Instant::now();
                        let text = transcribe_qwen_segments(&recognizer, &normalized);
                        let decode_seconds = decode_started.elapsed().as_secs_f64();
                        let normalized_seconds = normalized.len() as f64 / 16_000.0;
                        let real_time_factor = if normalized_seconds > 0.0 {
                            decode_seconds / normalized_seconds
                        } else {
                            0.0
                        };
                        log::info!(
                            "Qwen3 segment: audio={audio_seconds:.2}s, resample={resample_seconds:.3}s, decode={decode_seconds:.2}s, RTF={real_time_factor:.2}"
                        );
                        text
                    }
                    Ok(_) => {
                        log::warn!("Qwen3 received an empty resampled audio segment.");
                        String::new()
                    }
                    Err(error) => {
                        log::error!("Qwen3 audio resampling failed: {error}");
                        String::new()
                    }
                };
                let fallback_text = job.fallback_text;
                let secondary_asr_status = if !recognized.is_empty()
                    && !fallback_text.trim().is_empty()
                {
                    "both_results"
                } else {
                    "unavailable"
                };
                let alternatives = if !recognized.is_empty()
                    && !fallback_text.trim().is_empty()
                    && !recognized.eq_ignore_ascii_case(fallback_text.trim())
                {
                    vec![fallback_text.clone()]
                } else {
                    Vec::new()
                };
                let (text, engine) = if recognized.is_empty() {
                    (fallback_text, "sherpa-onnx")
                } else {
                    (recognized, "qwen3-asr")
                };
                if !text.is_empty() {
                    let _ = app.emit(
                        "bible-speech-transcript",
                        SpeechEvent {
                            text,
                            final_segment: true,
                            authoritative: true,
                            engine,
                            alternatives,
                            secondary_asr_status,
                        },
                    );
                }
            }
        })
        .map_err(|error| {
            format!("Could not start the offline final transcription worker: {error}")
        })?;
    Ok(tx)
}

fn start_deepgram_worker(
    app: tauri::AppHandle,
    api_key: String,
) -> Result<mpsc::SyncSender<FinalAsrJob>, String> {
    start_online_asr_worker(
        app,
        "bibleshow-deepgram-asr-worker",
        "Deepgram",
        "deepgram-nova-3",
        "deepgram_result",
        move |agent, job| transcribe_with_deepgram(agent, &api_key, job),
    )
}

fn start_groq_worker(
    app: tauri::AppHandle,
    api_key: String,
) -> Result<mpsc::SyncSender<FinalAsrJob>, String> {
    start_online_asr_worker(
        app,
        "bibleshow-groq-asr-worker",
        "Groq",
        "groq-whisper-large-v3",
        "groq_result",
        move |agent, job| transcribe_with_groq(agent, &api_key, job),
    )
}

fn start_online_asr_worker<F>(
    app: tauri::AppHandle,
    worker_name: &'static str,
    provider_name: &'static str,
    engine_name: &'static str,
    provider_result: &'static str,
    transcribe: F,
) -> Result<mpsc::SyncSender<FinalAsrJob>, String>
where
    F: Fn(&ureq::Agent, &FinalAsrJob) -> Result<String, String> + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel::<FinalAsrJob>(2);
    thread::Builder::new()
        .name(worker_name.into())
        .spawn(move || {
            let agent = ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(30))
                .build();
            while let Ok(job) = rx.recv() {
                let recognized = transcribe(&agent, &job).unwrap_or_else(|error| {
                        log::warn!("{provider_name} transcription failed: {error}");
                        emit_status(
                            &app,
                            "listening",
                            Some(format!(
                                "{provider_name} could not transcribe this phrase ({error}); the local result remains available for review."
                            )),
                        );
                        String::new()
                    });
                let fallback_text = job.fallback_text;
                let secondary_asr_status = if !recognized.is_empty() {
                    if fallback_text.trim().is_empty() {
                        provider_result
                    } else {
                        "both_results"
                    }
                } else {
                    "unavailable"
                };
                let alternatives = if !recognized.is_empty()
                    && !fallback_text.trim().is_empty()
                    && !recognized.eq_ignore_ascii_case(fallback_text.trim())
                {
                    vec![fallback_text.clone()]
                } else {
                    Vec::new()
                };
                let (text, engine) = if recognized.is_empty() {
                    (fallback_text, "sherpa-onnx")
                } else {
                    (recognized, engine_name)
                };
                if !text.is_empty() {
                    let _ = app.emit(
                        "bible-speech-transcript",
                        SpeechEvent {
                            text,
                            final_segment: true,
                            authoritative: true,
                            engine,
                            alternatives,
                            secondary_asr_status,
                        },
                    );
                }
            }
        })
        .map_err(|error| format!("Could not start the {provider_name} transcription worker: {error}"))?;
    Ok(tx)
}

fn transcribe_with_deepgram(
    agent: &ureq::Agent,
    api_key: &str,
    job: &FinalAsrJob,
) -> Result<String, String> {
    let samples = resample_mono(&job.samples, job.sample_rate, 16_000)?;
    let audio = encode_wav_mono_16(&samples, 16_000)?;
    let mut url = url::Url::parse("https://api.deepgram.com/v1/listen")
        .map_err(|error| format!("Invalid Deepgram endpoint: {error}"))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("model", "nova-3");
        query.append_pair("language", "en");
        query.append_pair("smart_format", "true");
        query.append_pair("punctuate", "true");
        for keyterm in BIBLE_QWEN_HOTWORDS.split(',') {
            query.append_pair("keyterm", keyterm);
        }
    }
    let response = agent
        .post(url.as_str())
        .set("Authorization", &format!("Token {}", api_key.trim()))
        .set("Content-Type", "audio/wav")
        .send_bytes(&audio)
        .map_err(|error| format!("request error: {error}"))?;
    let body = response
        .into_string()
        .map_err(|error| format!("response read error: {error}"))?;
    let result: serde_json::Value =
        serde_json::from_str(&body).map_err(|error| format!("invalid response: {error}"))?;
    Ok(
        result["results"]["channels"][0]["alternatives"][0]["transcript"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string(),
    )
}

fn transcribe_with_groq(
    agent: &ureq::Agent,
    api_key: &str,
    job: &FinalAsrJob,
) -> Result<String, String> {
    let samples = resample_mono(&job.samples, job.sample_rate, 16_000)?;
    let audio = encode_wav_mono_16(&samples, 16_000)?;
    let boundary = "----BibleShowSpeechBoundary7MA4YWxkTrZu0gW";
    let mut body = Vec::with_capacity(audio.len() + 1024);
    for (name, value) in [
        ("model", "whisper-large-v3"),
        ("language", "en"),
        ("response_format", "json"),
        ("temperature", "0"),
        ("prompt", GROQ_BIBLE_PROMPT),
    ] {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
    ).as_bytes());
    body.extend_from_slice(&audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let response = agent
        .post("https://api.groq.com/openai/v1/audio/transcriptions")
        .set("Authorization", &format!("Bearer {}", api_key.trim()))
        .set(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        )
        .send_bytes(&body)
        .map_err(|error| format!("request error: {error}"))?;
    let body = response
        .into_string()
        .map_err(|error| format!("response read error: {error}"))?;
    let result: serde_json::Value =
        serde_json::from_str(&body).map_err(|error| format!("invalid response: {error}"))?;
    Ok(result["text"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string())
}

const GROQ_BIBLE_PROMPT: &str = concat!(
    "Bible sermon and scripture references. Possible book names: Genesis, Exodus, Leviticus, Numbers, ",
    "Deuteronomy, Joshua, Judges, Ruth, 1 Samuel, 2 Samuel, 1 Kings, 2 Kings, 1 Chronicles, 2 Chronicles, ",
    "Ezra, Nehemiah, Esther, Job, Psalms, Proverbs, Ecclesiastes, Song of Solomon, Isaiah, Jeremiah, ",
    "Lamentations, Ezekiel, Daniel, Hosea, Joel, Amos, Obadiah, Jonah, Micah, Nahum, Habakkuk, ",
    "Zephaniah, Haggai, Zechariah, Malachi, Matthew, Mark, Luke, John, Acts, Romans, 1 Corinthians, ",
    "2 Corinthians, Galatians, Ephesians, Philippians, Colossians, 1 Thessalonians, 2 Thessalonians, ",
    "1 Timothy, 2 Timothy, Titus, Philemon, Hebrews, James, 1 Peter, 2 Peter, 1 John, 2 John, ",
    "3 John, Jude, Revelation. References may be spoken as chapter and verse."
);

fn encode_wav_mono_16(samples: &[f32], sample_rate: u32) -> Result<Vec<u8>, String> {
    let data_len = samples
        .len()
        .checked_mul(2)
        .and_then(|length| u32::try_from(length).ok())
        .ok_or_else(|| "Audio segment is too large to send to Deepgram.".to_string())?;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        let pcm = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        wav.extend_from_slice(&pcm.to_le_bytes());
    }
    Ok(wav)
}

fn qwen_model_files_exist(directory: &Path) -> bool {
    [
        "conv_frontend.onnx",
        "encoder.int8.onnx",
        "decoder.int8.onnx",
        "tokenizer/vocab.json",
        "tokenizer/merges.txt",
        "tokenizer/tokenizer_config.json",
    ]
    .iter()
    .all(|file| directory.join(file).is_file())
}

fn transcribe_once(recognizer: &OfflineRecognizer, samples: &[f32]) -> String {
    let stream = recognizer.create_stream();
    stream.accept_waveform(16_000, samples);
    recognizer.decode(&stream);
    stream
        .get_result()
        .map(|result| result.text.trim().to_string())
        .unwrap_or_default()
}

fn transcribe_qwen_segments(recognizer: &OfflineRecognizer, samples: &[f32]) -> String {
    const WINDOW: usize = 12 * 16_000;
    const STEP: usize = 10 * 16_000;
    let mut transcript = String::new();
    let mut start = 0;
    while start < samples.len() {
        let end = (start + WINDOW).min(samples.len());
        append_transcript_segment(
            &mut transcript,
            &transcribe_once(recognizer, &samples[start..end]),
        );
        if end == samples.len() {
            break;
        }
        start += STEP;
    }
    transcript
}

fn append_transcript_segment(transcript: &mut String, segment: &str) {
    let previous: Vec<_> = transcript.split_whitespace().collect();
    let next: Vec<_> = segment.split_whitespace().collect();
    let maximum = previous.len().min(next.len()).min(12);
    let overlap = (1..=maximum)
        .rev()
        .find(|count| {
            previous[previous.len() - *count..]
                .iter()
                .zip(&next[..*count])
                .all(|(left, right)| {
                    normalize_transcript_word(left) == normalize_transcript_word(right)
                })
        })
        .unwrap_or(0);
    let remainder = next
        .iter()
        .skip(overlap)
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    if !remainder.is_empty() {
        if !transcript.is_empty() {
            transcript.push(' ');
        }
        transcript.push_str(&remainder);
    }
}

fn normalize_transcript_word(word: &str) -> String {
    word.chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn submit_final_asr_job(sender: &Option<mpsc::SyncSender<FinalAsrJob>>, job: FinalAsrJob) -> bool {
    let Some(sender) = sender else {
        log::warn!("Final ASR job was not submitted: worker is not enabled.");
        return false;
    };
    match sender.try_send(job) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(_)) => {
            log::warn!("Final ASR job was not submitted: worker queue is full.");
            false
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            log::warn!("Final ASR job was not submitted: worker is unavailable.");
            false
        }
    }
}

fn append_utterance_audio(
    samples: &mut Vec<f32>,
    truncated: &mut bool,
    chunk: &[f32],
    sample_rate: i32,
) {
    if *truncated {
        return;
    }
    let limit = sample_rate.max(1) as usize * FINAL_ASR_MAX_UTTERANCE_SECONDS;
    if samples.len().saturating_add(chunk.len()) > limit {
        samples.clear();
        *truncated = true;
    } else {
        samples.extend_from_slice(chunk);
    }
}

fn resample_mono(samples: &[f32], source_rate: i32, target_rate: i32) -> Result<Vec<f32>, String> {
    if samples.is_empty() {
        return Err("Cannot resample empty audio.".into());
    }
    if source_rate <= 0 || target_rate <= 0 {
        return Err(format!(
            "Invalid resampling rates: {source_rate} Hz to {target_rate} Hz."
        ));
    }
    if source_rate == target_rate {
        return Ok(samples.to_vec());
    }
    let resampler = LinearResampler::create(source_rate, target_rate).ok_or_else(|| {
        format!("Could not create resampler: {source_rate} Hz to {target_rate} Hz.")
    })?;
    let output = resampler.resample(samples, true);
    if output.is_empty() {
        return Err("Audio resampling produced no samples.".into());
    }
    Ok(output)
}

fn build_audio_stream(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    channels: usize,
    tx: mpsc::SyncSender<Vec<f32>>,
    error_tx: mpsc::Sender<String>,
    counters: Arc<AudioCounters>,
) -> Result<cpal::Stream, String> {
    let sample_format = config.sample_format();
    let config = config.config();
    let error_callback = move |error: cpal::StreamError| {
        log::warn!("Microphone stream error: {error}");
        let _ = error_tx.send(error.to_string());
    };
    match sample_format {
        SampleFormat::F32 => {
            let counters = counters.clone();
            device.build_input_stream(
                &config,
                move |data: &[f32], _| send_mono(data, channels, |sample| sample, &tx, &counters),
                error_callback,
                Some(Duration::from_secs(1)),
            )
        }
        SampleFormat::I16 => {
            let counters = counters.clone();
            device.build_input_stream(
                &config,
                move |data: &[i16], _| {
                    send_mono(
                        data,
                        channels,
                        |sample| sample as f32 / 32768.0,
                        &tx,
                        &counters,
                    )
                },
                error_callback,
                Some(Duration::from_secs(1)),
            )
        }
        SampleFormat::U16 => {
            let counters = counters.clone();
            device.build_input_stream(
                &config,
                move |data: &[u16], _| {
                    send_mono(
                        data,
                        channels,
                        |sample| (sample as f32 - 32768.0) / 32768.0,
                        &tx,
                        &counters,
                    )
                },
                error_callback,
                Some(Duration::from_secs(1)),
            )
        }
        format => return Err(format!("Unsupported microphone audio format: {format:?}")),
    }
    .map_err(|error| format!("Could not create the microphone stream: {error}"))
}

fn send_mono<T: Copy>(
    data: &[T],
    channels: usize,
    convert: impl Fn(T) -> f32,
    tx: &mpsc::SyncSender<Vec<f32>>,
    counters: &AudioCounters,
) {
    if channels == 0 {
        return;
    }
    let frame_count = data.len() / channels;
    if frame_count == 0 {
        return;
    }
    counters
        .frames_received
        .fetch_add(frame_count as u64, Ordering::Relaxed);
    let mono = data
        .chunks_exact(channels)
        .map(|frame| frame.iter().copied().map(&convert).sum::<f32>() / channels as f32)
        .collect::<Vec<_>>();
    let clipped_samples = mono.iter().filter(|sample| sample.abs() >= 0.999).count();
    if clipped_samples > 0 {
        counters
            .clipped_samples
            .fetch_add(clipped_samples as u64, Ordering::Relaxed);
    }
    match tx.try_send(mono) {
        Ok(()) => {
            counters.chunks_enqueued.fetch_add(1, Ordering::Relaxed);
        }
        Err(mpsc::TrySendError::Full(_)) => {
            counters.chunks_dropped.fetch_add(1, Ordering::Relaxed);
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            counters.chunks_disconnected.fetch_add(1, Ordering::Relaxed);
        }
    }
}
