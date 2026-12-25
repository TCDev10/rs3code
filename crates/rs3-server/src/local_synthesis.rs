//! Native `audio.cpp` local speech synthesis matching `apps/server/src/speech/LocalSpeechSynthesis.ts`
//! and `apps/server/src/speech/localSynthesisWorker.ts`.

use crate::state::AppState;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use unicode_normalization::UnicodeNormalization;

pub const AUDIO_CPP_VERSION: &str = "t3-2026.11.30";
pub const WORD_TIMING_MODEL_ID: &str = "word-timing";
pub const MP3_ENCODER_DELAY_SAMPLES: i32 = 1105;
pub const IDLE_UNLOAD_DURATION: std::time::Duration = std::time::Duration::from_secs(10 * 60);
pub const READ_ALOUD_LEVEL_INTERVAL_MS: f64 = 50.0;
pub const WORKER_ARG: &str = "--__speech-worker";
const ENCODE_SLICE_SAMPLES: usize = 1152 * 20;
const CATALOG_JSON: &str = include_str!("../assets/local-synthesis-catalog.json");

pub const SPEECH_ALIGNER_FILE: SpeechModelFileRef = SpeechModelFileRef {
    id: "yashsingh1/mms-forced-aligner-gguf",
    revision: "27a009eb567352da0f88adc3e4c02184dd8fe9fe",
    filename: "mms-forced-aligner-q4_k.gguf",
    size: 205_171_744,
    sha256: "fe9fddf7040a98e3ed5d8792663556b1d35d58f82790917ed600367a6ec1e9c3",
};

#[derive(Debug, Clone, Copy)]
pub struct SpeechModelFileRef {
    pub id: &'static str,
    pub revision: &'static str,
    pub filename: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

impl SpeechModelFileRef {
    pub fn to_model_file(self) -> ModelFile {
        ModelFile {
            id: self.id.to_string(),
            revision: self.revision.to_string(),
            filename: self.filename.to_string(),
            url: None,
            size: self.size,
            sha256: self.sha256.to_string(),
        }
    }
}

pub fn speech_aligner_file() -> ModelFile {
    SPEECH_ALIGNER_FILE.to_model_file()
}

pub fn word_timing_ready(state: &AppState) -> bool {
    let Ok(runtime) = current_runtime() else {
        return false;
    };
    runtime_ready(state, runtime) && file_ready(state, &speech_aligner_file())
}

pub fn word_timing_install(state: &AppState) -> Option<Value> {
    let runtime = current_runtime().ok()?;
    let file = speech_aligner_file();
    let rt_ready = runtime_ready(state, runtime);
    let ready = rt_ready && file_ready(state, &file);
    if ready {
        Some(json!({ "state": "installed", "size": file.size }))
    } else {
        let missing = if file_ready(state, &file) {
            0
        } else {
            file.size
        };
        let rt_size = if rt_ready { 0 } else { runtime.size };
        Some(json!({ "state": "downloadable", "size": missing + rt_size }))
    }
}

/// UTF-16 offsets of the request text that a part of the audio speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SpeechSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AlignedWord {
    pub word: String,
    #[serde(rename = "startSeconds")]
    pub start_seconds: f64,
    #[serde(rename = "endSeconds")]
    pub end_seconds: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct AudioCppRuntime {
    pub filename: &'static str,
    pub size: u64,
    pub sha256: &'static str,
    pub library: &'static str,
    pub backend: &'static str,
    pub minimum_glibc: Option<&'static str>,
}

const RUNTIME_DARWIN_ARM64: AudioCppRuntime = AudioCppRuntime {
    filename: "audio-t3-2026.11.30-lib-macos-arm64-metal.tar.gz",
    size: 16_899_419,
    sha256: "0951913d94916b74bae1d192bfd1a5abf88cff6bf28eec00fd20116c1e26ae08",
    library: "libs/libaudiocpp.0.1.0.dylib",
    backend: "metal",
    minimum_glibc: None,
};
const RUNTIME_DARWIN_X64: AudioCppRuntime = AudioCppRuntime {
    filename: "audio-t3-2026.11.30-lib-macos-x64-cpu.tar.gz",
    size: 18_015_764,
    sha256: "90a2ce0cbd12fc5beeaf418a020b6a7aa97165f780c4052484b10a139c0f43f3",
    library: "libs/libaudiocpp.0.1.0.dylib",
    backend: "cpu",
    minimum_glibc: None,
};
const RUNTIME_LINUX_X64: AudioCppRuntime = AudioCppRuntime {
    filename: "audio-t3-2026.11.30-lib-linux-x64-vulkan.tar.gz",
    size: 49_079_881,
    sha256: "9d692b5b190dc7da6cb7fbc01bbe9dea1c874e288751a91d392aebb11e3d109a",
    library: "libs/libaudiocpp.so.0.1.0",
    backend: "vulkan",
    minimum_glibc: Some("2.28"),
};
const RUNTIME_LINUX_ARM64: AudioCppRuntime = AudioCppRuntime {
    filename: "audio-t3-2026.11.30-lib-linux-arm64-vulkan.tar.gz",
    size: 42_474_999,
    sha256: "0abd626817ef0bfed1496f27d0544053427e9168dc531d1d6a6813112fafa12c",
    library: "libs/libaudiocpp.so.0.1.0",
    backend: "vulkan",
    minimum_glibc: Some("2.28"),
};
const RUNTIME_WIN32_ARM64: AudioCppRuntime = AudioCppRuntime {
    filename: "audio-t3-2026.11.30-lib-windows-arm64-vulkan.zip",
    size: 36_353_028,
    sha256: "45786c59126358fa3d7539f27857585dde5d6ba1f94339e77e6742abe9a83c1e",
    library: "libs/audiocpp.dll",
    backend: "vulkan",
    minimum_glibc: None,
};
const RUNTIME_WIN32_X64: AudioCppRuntime = AudioCppRuntime {
    filename: "audio-t3-2026.11.30-lib-windows-x64-vulkan.zip",
    size: 36_031_915,
    sha256: "c6f7e023d869d4d353bb7f42b7086ceda778ed5259adb1caccb723aa03a293ff",
    library: "libs/audiocpp.dll",
    backend: "vulkan",
    minimum_glibc: None,
};

#[derive(Debug, Clone, Deserialize)]
pub struct ModelFile {
    pub id: String,
    pub revision: String,
    pub filename: String,
    #[serde(default)]
    pub url: Option<String>,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VoiceClip {
    pub file: ModelFile,
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LocalVoice {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub file: Option<ModelFile>,
    #[serde(default)]
    pub clip: Option<VoiceClip>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalModel {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub recommended: bool,
    pub file: ModelFile,
    pub applies_speed: bool,
    pub voices: Vec<LocalVoice>,
    pub languages: Vec<String>,
    #[serde(default)]
    pub espeak_data: Option<ModelFile>,
    #[serde(default)]
    pub speakable: Option<String>,
    #[serde(default)]
    pub clip_text: Option<String>,
    #[serde(default)]
    pub voice_option: Option<bool>,
    #[serde(default)]
    pub options: HashMap<String, String>,
    #[serde(default)]
    pub takes_language: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct CatalogFile {
    models: Vec<LocalModel>,
}

pub fn catalog_models() -> &'static [LocalModel] {
    static CATALOG: OnceLock<Vec<LocalModel>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str::<CatalogFile>(CATALOG_JSON)
            .expect("embedded local-synthesis-catalog.json must be valid")
            .models
    })
}

pub fn model_by_id(id: &str) -> Option<&'static LocalModel> {
    let models = catalog_models();
    let target = if id.is_empty() {
        models.first().map(|m| m.id.as_str()).unwrap_or("")
    } else {
        id
    };
    models.iter().find(|m| m.id == target)
}

pub fn model_files(model: &LocalModel) -> Vec<&ModelFile> {
    let mut files = Vec::new();
    files.push(&model.file);
    for voice in &model.voices {
        if let Some(file) = &voice.file {
            files.push(file);
        }
        if let Some(clip) = &voice.clip {
            files.push(&clip.file);
        }
    }
    if let Some(espeak) = &model.espeak_data {
        files.push(espeak);
    }
    files
}

/// Node `HostProcess.Platform` string (`win32`, `darwin`, `linux`) used in audio.cpp directory names.
pub fn node_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

pub fn runtime_for_host(
    platform: &str,
    architecture: &str,
    libc: Option<&str>,
    glibc: Option<&str>,
) -> Result<AudioCppRuntime, String> {
    let candidate = if platform != "linux" || libc == Some("gnu") {
        match (platform, architecture) {
            ("darwin", "arm64") => Some(RUNTIME_DARWIN_ARM64),
            ("darwin", "x64") => Some(RUNTIME_DARWIN_X64),
            ("linux", "x64") => Some(RUNTIME_LINUX_X64),
            ("linux", "arm64") => Some(RUNTIME_LINUX_ARM64),
            ("win32", "arm64") => Some(RUNTIME_WIN32_ARM64),
            ("win32", "x64") => Some(RUNTIME_WIN32_X64),
            _ => None,
        }
    } else {
        None
    };
    let Some(runtime) = candidate else {
        return Err(format!(
            "Local speech models are not available on {platform}-{architecture}."
        ));
    };
    if let Some(min_glibc) = runtime.minimum_glibc {
        let ok = glibc.is_some_and(|v| version_at_least(v, min_glibc));
        if !ok {
            return Err(format!(
                "Local speech models need glibc {min_glibc} or newer. This environment has glibc {}.",
                glibc.unwrap_or("unknown")
            ));
        }
    }
    Ok(runtime)
}

fn version_at_least(version: &str, minimum: &str) -> bool {
    let parse = |s: &str| {
        let mut parts = s.split('.');
        let major = parts
            .next()
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(0);
        let minor = parts
            .next()
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(0);
        (major, minor)
    };
    let (maj, min) = parse(version);
    let (wmaj, wmin) = parse(minimum);
    maj > wmaj || (maj == wmaj && min >= wmin)
}

fn current_libc_info() -> (Option<&'static str>, Option<String>) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn gnu_get_libc_version() -> *const c_char;
        }
        let ver = unsafe {
            let ptr = gnu_get_libc_version();
            if ptr.is_null() {
                None
            } else {
                CStr::from_ptr(ptr).to_str().ok().map(str::to_string)
            }
        };
        (Some("gnu"), ver)
    }
    #[cfg(all(target_os = "linux", target_env = "musl"))]
    {
        (Some("musl"), None)
    }
    #[cfg(not(target_os = "linux"))]
    {
        (None, None)
    }
}

pub fn current_runtime() -> Result<AudioCppRuntime, String> {
    let (libc, glibc) = current_libc_info();
    runtime_for_host(
        node_platform(),
        crate::state::platform_arch(),
        libc,
        glibc.as_deref(),
    )
}

pub fn runtime_dir(state: &AppState) -> PathBuf {
    state
        .t3_home
        .join("userdata")
        .join("speech")
        .join("runtime")
        .join(format!(
            "audio-cpp-{AUDIO_CPP_VERSION}-{}-{}",
            node_platform(),
            crate::state::platform_arch()
        ))
}

pub fn library_path(state: &AppState, runtime: AudioCppRuntime) -> PathBuf {
    runtime_dir(state).join(runtime.library)
}

pub fn complete_marker_path(state: &AppState) -> PathBuf {
    runtime_dir(state).join(".t3-complete")
}

pub fn espeak_cache_dir(state: &AppState) -> PathBuf {
    state.t3_home.join("userdata").join("speech").join("cache")
}

pub fn models_dir(state: &AppState) -> PathBuf {
    state.t3_home.join("userdata").join("speech").join("models")
}

pub fn file_path(state: &AppState, file: &ModelFile) -> PathBuf {
    let base = Path::new(&file.filename)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.filename.replace('/', "_"));
    models_dir(state).join(base)
}

pub fn file_ready(state: &AppState, file: &ModelFile) -> bool {
    let path = file_path(state, file);
    std::fs::metadata(&path)
        .map(|m| m.is_file() && m.len() == file.size)
        .unwrap_or(false)
}

pub fn runtime_ready(state: &AppState, runtime: AudioCppRuntime) -> bool {
    complete_marker_path(state).is_file() && library_path(state, runtime).is_file()
}

pub fn catalog_json(state: &AppState) -> Value {
    let runtime_result = current_runtime();
    let (runtime_opt, unavailable_err) = match runtime_result {
        Ok(rt) => (Some(rt), None),
        Err(msg) => (None, Some(msg)),
    };
    let rt_ready = runtime_opt.is_some_and(|rt| runtime_ready(state, rt));
    let rt_size = runtime_opt.map(|rt| rt.size).unwrap_or(0);
    let models: Vec<Value> = catalog_models()
        .iter()
        .map(|model| {
            let files = model_files(model);
            let missing_size: u64 = files
                .iter()
                .filter(|f| !file_ready(state, f))
                .map(|f| f.size)
                .sum();
            let total_size: u64 = files.iter().map(|f| f.size).sum();
            let installed = rt_ready && missing_size == 0;
            let install = if installed {
                json!({ "state": "installed", "size": total_size })
            } else {
                json!({
                    "state": "downloadable",
                    "size": missing_size + if rt_ready { 0 } else { rt_size }
                })
            };
            let voices: Vec<&str> = model.voices.iter().map(|v| v.id.as_str()).collect();
            let voice_names: serde_json::Map<String, Value> = model
                .voices
                .iter()
                .filter_map(|v| v.name.as_ref().map(|n| (v.id.clone(), json!(n))))
                .collect();
            let mut entry = json!({
                "id": model.id,
                "name": model.name,
                "description": model.description,
                "voices": voices,
                "languages": model.languages,
                "install": install
            });
            if !voice_names.is_empty() {
                entry["voiceNames"] = Value::Object(voice_names);
            }
            if model.recommended {
                entry["recommended"] = json!(true);
            }
            if !model.applies_speed {
                entry["speedAppliedByProvider"] = json!(false);
            }
            entry
        })
        .collect();
    let default_model = catalog_models()
        .first()
        .map(|m| m.id.as_str())
        .unwrap_or("kokoro-82m");
    let mut out = json!({
        "defaultModel": default_model,
        "apiKeyProvider": null,
        "supportsModelSelection": catalog_models().len() > 1,
        "supportsVoiceSelection": true,
        "speedAppliedByProvider": true,
        "models": models
    });
    if let Some(word_timing) = word_timing_install(state) {
        out["wordTimingModel"] = word_timing;
    }
    if let Some(err) = unavailable_err {
        out["error"] = json!(err);
    }
    out
}

/// Picks the language a model declares for a setting such as `en-US`; `auto` picks none.
pub fn local_synthesis_language<'a>(setting: &str, languages: &'a [String]) -> Option<&'a str> {
    let wanted = setting.to_lowercase();
    let base = wanted.split('-').next().unwrap_or("");
    languages
        .iter()
        .find(|l| l.to_lowercase() == wanted)
        .or_else(|| languages.iter().find(|l| l.to_lowercase() == base))
        .or_else(|| {
            languages
                .iter()
                .find(|l| l.to_lowercase().split('-').next().unwrap_or("") == base)
        })
        .map(String::as_str)
}

pub fn mp3_kbps(sample_rate: i32) -> i32 {
    if sample_rate > 32000 {
        64
    } else {
        48
    }
}

/// Downmixes interleaved f32 samples to mono i16 PCM, clipping out-of-range and non-finite values.
pub fn pcm16_mono(samples: &[f32], channels: usize) -> Vec<i16> {
    if channels == 0 {
        return Vec::new();
    }
    let frames = samples.len() / channels;
    let mut out = Vec::with_capacity(frames);
    for frame in 0..frames {
        let mut sum = 0.0f32;
        for ch in 0..channels {
            sum += samples[frame * channels + ch];
        }
        let avg = sum / channels as f32;
        let sample = if avg.is_finite() {
            avg.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let quantized = if sample < 0.0 {
            sample * 32768.0
        } else {
            sample * 32767.0
        };
        out.push(quantized as i16);
    }
    out
}

/// Smooth lookahead peak limiter matching `synthesisAudio.ts`.
pub struct PeakLimiter {
    channels: usize,
    ceiling: f32,
    span: usize,
    release: f32,
    held: Vec<f32>,
    recent: Vec<f32>,
    gain: f32,
}

impl PeakLimiter {
    pub fn new(sample_rate: i32, channels: usize, ceiling: f32) -> Self {
        let span = ((sample_rate as f32 * 0.005).round() as usize).max(1);
        let release = 1.0 - (-1.0 / (sample_rate as f32 * 0.15)).exp();
        Self {
            channels: channels.max(1),
            ceiling,
            span,
            release,
            held: vec![0.0; span * channels.max(1)],
            recent: vec![1.0; span],
            gain: 1.0,
        }
    }

    pub fn limit(&mut self, input: &[f32]) -> Vec<f32> {
        self.run(input, false)
    }

    pub fn flush(&mut self) -> Vec<f32> {
        self.run(&[], true)
    }

    fn run(&mut self, input: &[f32], is_final: bool) -> Vec<f32> {
        let mut samples = Vec::with_capacity(self.held.len() + input.len());
        samples.extend_from_slice(&self.held);
        samples.extend_from_slice(input);
        let ch = self.channels;
        let frames = samples.len() / ch;
        let ready = if is_final {
            frames
        } else {
            frames.saturating_sub(self.span)
        };
        let mut needed = Vec::with_capacity(frames);
        for frame in 0..frames {
            let mut peak = 0.0f32;
            for c in 0..ch {
                let s = samples[frame * ch + c];
                if s.is_finite() {
                    peak = peak.max(s.abs());
                }
            }
            needed.push(if peak > self.ceiling {
                self.ceiling / peak
            } else {
                1.0
            });
        }
        let mut ahead = vec![1.0f32; frames];
        let mut window: Vec<usize> = Vec::new();
        for frame in (0..frames).rev() {
            while let Some(&last) = window.last() {
                if needed[last] >= needed[frame] {
                    window.pop();
                } else {
                    break;
                }
            }
            window.push(frame);
            if window[0] >= frame + self.span {
                window.remove(0);
            }
            ahead[frame] = needed[window[0]];
        }
        let mut targets = Vec::with_capacity(self.recent.len() + ready);
        targets.extend_from_slice(&self.recent);
        targets.extend_from_slice(&ahead[..ready]);
        let mut sum: f32 = self.recent.iter().copied().sum();
        let mut out = vec![0.0f32; ready * ch];
        for frame in 0..ready {
            sum += targets[self.span + frame] - targets[frame];
            let ramp = sum / self.span as f32;
            self.gain = if ramp < self.gain {
                ramp
            } else {
                self.gain + (ramp - self.gain) * self.release
            };
            for c in 0..ch {
                out[frame * ch + c] = samples[frame * ch + c] * self.gain;
            }
        }
        self.recent = targets[ready..].to_vec();
        self.held = samples[ready * ch..].to_vec();
        out
    }
}

#[derive(Debug, Clone)]
pub struct AudioCppAudio {
    pub samples: Vec<f32>,
    pub sample_rate: i32,
    pub channels: i32,
}

/// Parses a 16-bit PCM WAV file into interleaved f32 samples.
pub fn wav_audio(bytes: &[u8]) -> Result<AudioCppAudio, String> {
    if bytes.len() < 12 {
        return Err("The voice clip has no audio.".into());
    }
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits = 0u16;
    let mut at = 12usize;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let data_start = at + 8;
        if id == b"fmt " && data_start + 16 <= bytes.len() {
            channels =
                u16::from_le_bytes(bytes[data_start + 2..data_start + 4].try_into().unwrap());
            sample_rate =
                u32::from_le_bytes(bytes[data_start + 4..data_start + 8].try_into().unwrap());
            bits = u16::from_le_bytes(bytes[data_start + 14..data_start + 16].try_into().unwrap());
        } else if id == b"data" {
            if bits != 16 || channels == 0 {
                return Err("Voice clips must be 16-bit PCM WAV.".into());
            }
            let available = size.min(bytes.len().saturating_sub(data_start));
            let count = available / 2;
            let mut samples = Vec::with_capacity(count);
            for i in 0..count {
                let s =
                    i16::from_le_bytes([bytes[data_start + i * 2], bytes[data_start + i * 2 + 1]]);
                samples.push(s as f32 / 32768.0);
            }
            return Ok(AudioCppAudio {
                samples,
                sample_rate: sample_rate as i32,
                channels: channels as i32,
            });
        }
        at = data_start.saturating_add(size).saturating_add(size & 1);
    }
    Err("The voice clip has no audio.".into())
}

/// Halves text that a model refused as too long, matching Kokoro's split order in `synthesisAudio.ts`.
pub fn split_at_punctuation(text: &str) -> Option<(String, String)> {
    let middle = text.len() / 2;
    let patterns = [
        r"[!.?…]\s|[。！？]",
        r"[:;]\s|[：；]",
        r"[,—]\s|[，、]",
        r"\s",
    ];
    for pat in patterns {
        let re = Regex::new(pat).ok()?;
        let breaks: Vec<usize> = re.find_iter(text).map(|m| m.end()).collect();
        let chosen = breaks
            .iter()
            .copied()
            .filter(|&i| i <= middle)
            .last()
            .or_else(|| breaks.first().copied());
        if let Some(at) = chosen {
            if at > 0 && at < text.len() && text.is_char_boundary(at) {
                return Some((text[..at].to_string(), text[at..].to_string()));
            }
        }
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 2 {
        return None;
    }
    let half = chars.len() / 2;
    Some((
        chars[..half].iter().collect(),
        chars[half..].iter().collect(),
    ))
}

fn is_supertonic_emoji(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1F600..=0x1F64F
            | 0x1F300..=0x1F5FF
            | 0x1F680..=0x1F6FF
            | 0x1F700..=0x1F77F
            | 0x1F780..=0x1F7FF
            | 0x1F800..=0x1F8FF
            | 0x1F900..=0x1F9FF
            | 0x1FA00..=0x1FA6F
            | 0x1FA70..=0x1FAFF
            | 0x2600..=0x26FF
            | 0x2700..=0x27BF
            | 0x1F1E6..=0x1F1FF
            | 0xFE0F
            | 0x200D
    )
}

/// Cleans text the way Supertonic's reference implementation does in `synthesisAudio.ts`.
pub fn supertonic_text(text: &str) -> String {
    let mut cleaned: String = text.nfkd().filter(|&ch| !is_supertonic_emoji(ch)).collect();
    let replacements = [
        (r"[–‑—]", "-"),
        (r"_", " "),
        (r"[“”]", "\""),
        (r"[‘’´`]", "'"),
        (r"[\[\]|/#→←]", " "),
        (r"[♥☆♡©\\]", ""),
        (r"@", " at "),
        (r"\be\.g\.,", "for example,"),
        (r"\bi\.e\.,", "that is,"),
    ];
    for (pat, rep) in replacements {
        if let Ok(re) = Regex::new(pat) {
            cleaned = re.replace_all(&cleaned, rep).into_owned();
        }
    }
    let space_before_punct = Regex::new(r"\s+([,.!?;:'])").unwrap();
    let multi_space = Regex::new(r"[ \t]+").unwrap();
    cleaned
        .split('\n')
        .map(|line| {
            let s = space_before_punct.replace_all(line, "$1");
            multi_space.replace_all(&s, " ").trim().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Splits text into non-empty sentence spans across lines using UTF-16 offsets (matching JS).
pub fn speech_sentence_spans(text: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut utf16_offset = 0usize;
    for line in text.split('\n') {
        let mut start = 0usize;
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < line.len() {
            let ch = line[i..].chars().next().unwrap();
            let next = i + ch.len_utf8();
            let ends_sentence = matches!(ch, '。' | '！' | '？')
                || (matches!(ch, '.' | '!' | '?' | '…')
                    && (next >= line.len() || bytes[next].is_ascii_whitespace()));
            if ends_sentence {
                let mut end = next;
                while end < line.len() {
                    let ws = line[end..].chars().next().unwrap();
                    if ws.is_whitespace() {
                        end += ws.len_utf8();
                    } else {
                        break;
                    }
                }
                let seg = &line[start..end];
                let trimmed = seg.trim();
                if !trimmed.is_empty() {
                    let lead = seg.len() - seg.trim_start().len();
                    let u16_start = utf16_offset + line[..start + lead].encode_utf16().count();
                    let u16_len = trimmed.encode_utf16().count();
                    out.push((trimmed.to_string(), u16_start, u16_start + u16_len));
                }
                start = end;
                i = end;
                continue;
            }
            i = next;
        }
        if start < line.len() {
            let seg = &line[start..];
            let trimmed = seg.trim();
            if !trimmed.is_empty() {
                let lead = seg.len() - seg.trim_start().len();
                let u16_start = utf16_offset + line[..start + lead].encode_utf16().count();
                let u16_len = trimmed.encode_utf16().count();
                out.push((trimmed.to_string(), u16_start, u16_start + u16_len));
            }
        }
        utf16_offset += line.encode_utf16().count() + 1;
    }
    out
}

/// Converts a UTF-16 offset span `(start, end)` in `text` to a UTF-8 byte slice.
pub fn slice_utf16(text: &str, start: usize, end: usize) -> &str {
    let mut byte_start = text.len();
    let mut byte_end = text.len();
    let mut u16_pos = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if u16_pos == start && byte_start == text.len() {
            byte_start = byte_idx;
        }
        if u16_pos == end {
            byte_end = byte_idx;
            break;
        }
        u16_pos += ch.len_utf16();
    }
    if u16_pos == start && byte_start == text.len() {
        byte_start = text.len();
    }
    if byte_start > byte_end {
        ""
    } else {
        &text[byte_start..byte_end]
    }
}

/// The whitespace-separated words of `text`, as UTF-16 offsets (matching `wordAlignment.ts`).
pub fn text_words(text: &str) -> Vec<SpeechSpan> {
    let mut out = Vec::new();
    let mut u16_pos = 0usize;
    let mut word_start: Option<usize> = None;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if let Some(start) = word_start.take() {
                out.push(SpeechSpan {
                    start,
                    end: u16_pos,
                });
            }
        } else if word_start.is_none() {
            word_start = Some(u16_pos);
        }
        u16_pos += ch.len_utf16();
    }
    if let Some(start) = word_start {
        out.push(SpeechSpan {
            start,
            end: u16_pos,
        });
    }
    out
}

/// Spreads words over `[start_seconds, end_seconds]` by length with pauses after punctuation.
pub fn estimate_words_for_spans(
    text: &str,
    words: &[SpeechSpan],
    start_seconds: f64,
    end_seconds: f64,
) -> Vec<Value> {
    if words.is_empty() {
        return Vec::new();
    }
    let weights: Vec<f64> = words
        .iter()
        .map(|span| {
            let word = slice_utf16(text, span.start, span.end);
            let pause = match word.chars().last() {
                Some('.' | '!' | '?' | '。' | '！' | '？') => 4.0,
                Some(',' | ';' | ':' | '，' | '、' | '；' | '：') => 2.0,
                _ => 0.0,
            };
            (span.end.saturating_sub(span.start) as f64) + 1.0 + pause
        })
        .collect();
    let total = {
        let s: f64 = weights.iter().sum();
        if s == 0.0 {
            1.0
        } else {
            s
        }
    };
    let span_secs = (end_seconds - start_seconds).max(0.0);
    let mut elapsed = 0.0f64;
    words
        .iter()
        .zip(weights.iter())
        .map(|(w, &weight)| {
            let s = start_seconds + (elapsed / total) * span_secs;
            elapsed += weight;
            let e = start_seconds + (elapsed / total) * span_secs;
            json!({
                "start": w.start,
                "end": w.end,
                "startSeconds": s,
                "endSeconds": e
            })
        })
        .collect()
}

fn is_combining_mark(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
    )
}

/// A word as the MMS-300M aligner spells it: lowercase ASCII letters and apostrophes, or `None`
/// when it has letters outside the Latin script. Matches `SpeechAligner.ts`.
pub fn aligner_spelling(word: &str) -> Option<String> {
    let mut spelled = String::new();
    for ch in word.to_lowercase().nfkd() {
        if ch.is_ascii_lowercase() || ch == '\'' {
            spelled.push(ch);
        } else if let Some(rep) = match ch {
            'ß' => Some("ss"),
            'æ' => Some("ae"),
            'œ' => Some("oe"),
            'ø' => Some("o"),
            'đ' => Some("d"),
            'ð' => Some("d"),
            'þ' => Some("th"),
            'ł' => Some("l"),
            'ı' => Some("i"),
            'ŋ' => Some("ng"),
            'ħ' => Some("h"),
            _ => None,
        } {
            spelled.push_str(rep);
        } else if is_combining_mark(ch) {
            continue;
        } else if ch.is_alphabetic() {
            return None;
        }
    }
    Some(spelled)
}

/// Times the words of `text` in `span` from `aligned`, spreading untimed words between timed
/// neighbors. Matches `timeSpanWords` in `SpeechAligner.ts`.
pub fn time_span_words(
    text: &str,
    span: SpeechSpan,
    spelled: &[bool],
    aligned: &[AlignedWord],
    audio_start: f64,
    audio_end: f64,
) -> Vec<Value> {
    let words: Vec<SpeechSpan> = text_words(text)
        .into_iter()
        .filter(|w| w.start >= span.start && w.end <= span.end)
        .collect();
    let mut out = Vec::new();
    let mut next = 0usize;
    let mut untimed: Vec<SpeechSpan> = Vec::new();
    let mut previous_end = audio_start;
    let flush = |out: &mut Vec<Value>, untimed: &mut Vec<SpeechSpan>, prev: f64, until: f64| {
        if !untimed.is_empty() {
            out.extend(estimate_words_for_spans(text, untimed, prev, until));
            untimed.clear();
        }
    };
    for (idx, word) in words.into_iter().enumerate() {
        let timed = if spelled.get(idx).copied().unwrap_or(false) {
            let item = aligned.get(next);
            next += 1;
            item
        } else {
            None
        };
        let Some(timed) = timed else {
            untimed.push(word);
            continue;
        };
        let start_seconds = audio_start + timed.start_seconds;
        flush(&mut out, &mut untimed, previous_end, start_seconds);
        let end_seconds = audio_start + timed.end_seconds;
        out.push(json!({
            "start": word.start,
            "end": word.end,
            "startSeconds": start_seconds,
            "endSeconds": end_seconds
        }));
        previous_end = end_seconds;
    }
    flush(&mut out, &mut untimed, previous_end, audio_end);
    out
}

/// Computes read-aloud loudness levels from mono i16 PCM matching `synthesisTimings.ts`.
pub fn speech_levels(pcm: &[i16], rate: i32, start_seconds: f64) -> Vec<Value> {
    if pcm.is_empty() || rate <= 0 {
        return Vec::new();
    }
    let window = ((rate as f64 * READ_ALOUD_LEVEL_INTERVAL_MS) / 1000.0)
        .round()
        .max(1.0) as usize;
    let mut levels = Vec::new();
    let mut start = 0usize;
    while start < pcm.len() {
        let end = (start + window).min(pcm.len());
        let mut sum = 0.0f64;
        for &sample in &pcm[start..end] {
            let norm = sample as f64 / 32768.0;
            sum += norm * norm;
        }
        let mean_square = sum / (end - start) as f64;
        let raw_level = (mean_square.sqrt() * 8.0).min(1.0);
        let seconds =
            ((start_seconds + (start + end) as f64 / 2.0 / rate as f64) * 1000.0).round() / 1000.0;
        let level = (raw_level * 100.0).round() / 100.0;
        levels.push(json!({ "seconds": seconds, "level": level }));
        start += window;
    }
    levels
}

const MPEG1_LAYER3_KBPS: [u32; 15] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];
const MPEG2_LAYER3_KBPS: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
const MPEG1_RATES: [u32; 4] = [44100, 48000, 32000, 0];

fn mp3_frame_header(bytes: &[u8], at: usize) -> Option<(usize, f64)> {
    let sync = *bytes.get(at)?;
    let flags = *bytes.get(at + 1)?;
    let info = *bytes.get(at + 2)?;
    if sync != 0xFF || (flags & 0xE0) != 0xE0 {
        return None;
    }
    let version = (flags >> 3) & 3;
    if version == 1 || ((flags >> 1) & 3) != 1 {
        return None;
    }
    let mpeg1 = version == 3;
    let br_idx = (info >> 4) as usize;
    let kbps = if mpeg1 {
        *MPEG1_LAYER3_KBPS.get(br_idx)?
    } else {
        *MPEG2_LAYER3_KBPS.get(br_idx)?
    };
    let base = *MPEG1_RATES.get(((info >> 2) & 3) as usize)?;
    if kbps == 0 || base == 0 {
        return None;
    }
    let rate = if mpeg1 {
        base
    } else if version == 2 {
        base / 2
    } else {
        base / 4
    };
    let samples = if mpeg1 { 1152u32 } else { 576u32 };
    let padding = ((info >> 1) & 1) as usize;
    let length = ((samples / 8) * kbps * 1000 / rate) as usize + padding;
    Some((length, samples as f64 / rate as f64))
}

/// Finds the MP3 frame playing at `seconds`, returning `(byte_offset, frame_start_seconds)`.
pub fn mp3_frame_at(bytes: &[u8], seconds: f64) -> Option<(usize, f64)> {
    let mut at = if bytes.len() >= 10 && bytes[0] == 0x49 && bytes[1] == 0x44 && bytes[2] == 0x33 {
        10 + (((bytes[6] as usize) << 21)
            | ((bytes[7] as usize) << 14)
            | ((bytes[8] as usize) << 7)
            | (bytes[9] as usize))
    } else {
        0
    };
    let mut elapsed = 0.0f64;
    while at + 4 <= bytes.len() {
        let Some((len, secs)) = mp3_frame_header(bytes, at) else {
            at += 1;
            continue;
        };
        if len == 0 || at + len > bytes.len() {
            return None;
        }
        if elapsed + secs > seconds {
            return Some((at, elapsed));
        }
        elapsed += secs;
        at += len;
    }
    None
}

/// Streaming MP3 frame duration counter matching `mp3Duration()` in `synthesisTimings.ts`.
#[derive(Default)]
pub struct Mp3Duration {
    carry: Vec<u8>,
    skip: usize,
    started: bool,
    pub seconds: f64,
}

impl Mp3Duration {
    pub fn push(&mut self, chunk: &[u8]) {
        let mut bytes = Vec::with_capacity(self.carry.len() + chunk.len());
        bytes.extend_from_slice(&self.carry);
        bytes.extend_from_slice(chunk);
        if !self.started {
            if bytes.len() < 10 {
                self.carry = bytes;
                return;
            }
            self.started = true;
            if bytes[0] == 0x49 && bytes[1] == 0x44 && bytes[2] == 0x33 {
                self.skip = 10
                    + (((bytes[6] as usize) << 21)
                        | ((bytes[7] as usize) << 14)
                        | ((bytes[8] as usize) << 7)
                        | (bytes[9] as usize));
            }
        }
        let skipped = self.skip.min(bytes.len());
        self.skip -= skipped;
        let view = &bytes[skipped..];
        let mut at = 0usize;
        while at + 4 <= view.len() {
            let Some((len, secs)) = mp3_frame_header(view, at) else {
                at += 1;
                continue;
            };
            if len == 0 || at + len > view.len() {
                break;
            }
            self.seconds += secs;
            at += len;
        }
        self.carry = view[at..].to_vec();
    }
}

#[repr(C)]
struct BackendConfig {
    backend: *const c_char,
    device: c_int,
    threads: c_int,
}

type FnAbiVersion = unsafe extern "C" fn() -> u32;
type FnLastError = unsafe extern "C" fn() -> *const c_char;
type FnStatusString = unsafe extern "C" fn(c_int) -> *const c_char;
type FnRegistryCreate = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
type FnRegistryFree = unsafe extern "C" fn(*mut c_void);
type FnModelLoad = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *mut c_void,
    *mut c_void,
    *mut *mut c_void,
) -> c_int;
type FnModelFree = unsafe extern "C" fn(*mut c_void);
type FnModelSupports = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnLanguageCount = unsafe extern "C" fn(*mut c_void) -> usize;
type FnLanguage = unsafe extern "C" fn(*mut c_void, usize, *mut *const c_char) -> c_int;
type FnSessionCreate = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    *const BackendConfig,
    *mut c_void,
    *mut *mut c_void,
) -> c_int;
type FnSessionFree = unsafe extern "C" fn(*mut c_void);
type FnSessionRun = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> c_int;
type FnResultFree = unsafe extern "C" fn(*mut c_void);
type FnStreamStart = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnStreamNextEvent = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> c_int;
type FnStreamReset = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnEventFree = unsafe extern "C" fn(*mut c_void);
type FnEventAsResult = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnNamedAudioCount = unsafe extern "C" fn(*mut c_void) -> usize;
type FnResultAudio = unsafe extern "C" fn(
    *mut c_void,
    *mut *const c_void,
    *mut usize,
    *mut c_int,
    *mut c_int,
) -> c_int;
type FnNamedAudio = unsafe extern "C" fn(
    *mut c_void,
    usize,
    *mut *const c_char,
    *mut *const c_void,
    *mut usize,
    *mut c_int,
    *mut c_int,
) -> c_int;
type FnRequestCreate = unsafe extern "C" fn() -> *mut c_void;
type FnRequestFree = unsafe extern "C" fn(*mut c_void);
type FnRequestSetText = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnRequestSetOption = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnRequestSetAudio =
    unsafe extern "C" fn(*mut c_void, *const f32, usize, c_int, c_int) -> c_int;
type FnRequestSetVoiceAudio =
    unsafe extern "C" fn(*mut c_void, *const f32, usize, c_int, c_int) -> c_int;
type FnWordCount = unsafe extern "C" fn(*mut c_void) -> usize;
type FnWord = unsafe extern "C" fn(
    *mut c_void,
    usize,
    *mut *const c_char,
    *mut i64,
    *mut i64,
    *mut f32,
) -> c_int;

struct DynamicLib {
    #[cfg(windows)]
    handle: *mut c_void,
    #[cfg(unix)]
    handle: *mut c_void,
}

impl DynamicLib {
    fn open(path: &Path) -> Result<Self, String> {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
            if handle.is_null() {
                return Err(format!("Failed to load {}.", path.display()));
            }
            Ok(Self { handle })
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let cpath = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| "Invalid library path.".to_string())?;
            let handle = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if handle.is_null() {
                return Err(format!("Failed to load {}.", path.display()));
            }
            Ok(Self { handle })
        }
    }

    fn symbol(&self, name: &str) -> Result<*const c_void, String> {
        let cname = CString::new(name).map_err(|_| "Invalid symbol name.".to_string())?;
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
            let proc = unsafe { GetProcAddress(self.handle, cname.as_ptr().cast()) };
            proc.map(|f| f as *const c_void)
                .ok_or_else(|| format!("Missing audio.cpp symbol {name}."))
        }
        #[cfg(unix)]
        {
            let ptr = unsafe { libc::dlsym(self.handle, cname.as_ptr()) };
            if ptr.is_null() {
                Err(format!("Missing audio.cpp symbol {name}."))
            } else {
                Ok(ptr)
            }
        }
    }
}

impl Drop for DynamicLib {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::Foundation::FreeLibrary(self.handle);
        }
        #[cfg(unix)]
        unsafe {
            libc::dlclose(self.handle);
        }
    }
}

struct AudioCppApi {
    _lib: DynamicLib,
    abi_version: FnAbiVersion,
    last_error: FnLastError,
    status_string: FnStatusString,
    registry_create: FnRegistryCreate,
    registry_free: FnRegistryFree,
    model_load: FnModelLoad,
    model_free: FnModelFree,
    model_supports: FnModelSupports,
    language_count: FnLanguageCount,
    language: FnLanguage,
    session_create: FnSessionCreate,
    session_free: FnSessionFree,
    session_run: FnSessionRun,
    result_free: FnResultFree,
    stream_start: FnStreamStart,
    stream_next_event: FnStreamNextEvent,
    stream_reset: FnStreamReset,
    event_free: FnEventFree,
    event_as_result: FnEventAsResult,
    named_audio_count: FnNamedAudioCount,
    result_audio: FnResultAudio,
    named_audio: FnNamedAudio,
    request_create: FnRequestCreate,
    request_free: FnRequestFree,
    request_set_text: FnRequestSetText,
    request_set_option: FnRequestSetOption,
    request_set_audio: FnRequestSetAudio,
    request_set_voice_audio: FnRequestSetVoiceAudio,
    word_count: FnWordCount,
    word: FnWord,
}

macro_rules! load_sym {
    ($lib:expr, $name:expr, $ty:ty) => {
        unsafe { std::mem::transmute::<*const c_void, $ty>($lib.symbol($name)?) }
    };
}

impl AudioCppApi {
    fn load(path: &Path) -> Result<Self, String> {
        let lib = DynamicLib::open(path)?;
        let api = Self {
            abi_version: load_sym!(lib, "audiocpp_abi_version", FnAbiVersion),
            last_error: load_sym!(lib, "audiocpp_last_error", FnLastError),
            status_string: load_sym!(lib, "audiocpp_status_string", FnStatusString),
            registry_create: load_sym!(lib, "audiocpp_registry_create", FnRegistryCreate),
            registry_free: load_sym!(lib, "audiocpp_registry_free", FnRegistryFree),
            model_load: load_sym!(lib, "audiocpp_model_load", FnModelLoad),
            model_free: load_sym!(lib, "audiocpp_model_free", FnModelFree),
            model_supports: load_sym!(lib, "audiocpp_model_supports", FnModelSupports),
            language_count: load_sym!(lib, "audiocpp_model_language_count", FnLanguageCount),
            language: load_sym!(lib, "audiocpp_model_language", FnLanguage),
            session_create: load_sym!(lib, "audiocpp_session_create", FnSessionCreate),
            session_free: load_sym!(lib, "audiocpp_session_free", FnSessionFree),
            session_run: load_sym!(lib, "audiocpp_session_run", FnSessionRun),
            result_free: load_sym!(lib, "audiocpp_result_free", FnResultFree),
            stream_start: load_sym!(lib, "audiocpp_stream_start", FnStreamStart),
            stream_next_event: load_sym!(lib, "audiocpp_stream_next_event", FnStreamNextEvent),
            stream_reset: load_sym!(lib, "audiocpp_stream_reset", FnStreamReset),
            event_free: load_sym!(lib, "audiocpp_event_free", FnEventFree),
            event_as_result: load_sym!(lib, "audiocpp_event_as_result", FnEventAsResult),
            named_audio_count: load_sym!(
                lib,
                "audiocpp_result_named_audio_count",
                FnNamedAudioCount
            ),
            result_audio: load_sym!(lib, "audiocpp_result_audio", FnResultAudio),
            named_audio: load_sym!(lib, "audiocpp_result_named_audio", FnNamedAudio),
            request_create: load_sym!(lib, "audiocpp_request_create", FnRequestCreate),
            request_free: load_sym!(lib, "audiocpp_request_free", FnRequestFree),
            request_set_text: load_sym!(lib, "audiocpp_request_set_text", FnRequestSetText),
            request_set_option: load_sym!(lib, "audiocpp_request_set_option", FnRequestSetOption),
            request_set_audio: load_sym!(lib, "audiocpp_request_set_audio", FnRequestSetAudio),
            request_set_voice_audio: load_sym!(
                lib,
                "audiocpp_request_set_voice_audio",
                FnRequestSetVoiceAudio
            ),
            word_count: load_sym!(lib, "audiocpp_result_word_count", FnWordCount),
            word: load_sym!(lib, "audiocpp_result_word", FnWord),
            _lib: lib,
        };
        if (unsafe { (api.abi_version)() } >> 16) != 0 {
            return Err("Unsupported audio.cpp ABI version.".into());
        }
        Ok(api)
    }

    fn check(&self, status: c_int, op: &str) -> Result<(), String> {
        if status == 0 {
            return Ok(());
        }
        let status_str = unsafe {
            let p = (self.status_string)(status);
            if p.is_null() {
                "error"
            } else {
                CStr::from_ptr(p).to_str().unwrap_or("error")
            }
        };
        let detail = unsafe {
            let p = (self.last_error)();
            if p.is_null() {
                ""
            } else {
                CStr::from_ptr(p).to_str().unwrap_or("")
            }
        };
        if detail.is_empty() {
            Err(format!("audio.cpp {op} failed ({status_str})"))
        } else {
            Err(format!("audio.cpp {op} failed ({status_str}): {detail}"))
        }
    }

    fn read_audio(&self, result: *mut c_void) -> Result<AudioCppAudio, String> {
        let mut samples_ptr: *const c_void = std::ptr::null();
        let mut frames: usize = 0;
        let mut sample_rate: c_int = 0;
        let mut channels: c_int = 0;
        let named_count = unsafe { (self.named_audio_count)(result) };
        let status = if named_count > 0 {
            let mut name_ptr: *const c_char = std::ptr::null();
            unsafe {
                (self.named_audio)(
                    result,
                    0,
                    &mut name_ptr,
                    &mut samples_ptr,
                    &mut frames,
                    &mut sample_rate,
                    &mut channels,
                )
            }
        } else {
            unsafe {
                (self.result_audio)(
                    result,
                    &mut samples_ptr,
                    &mut frames,
                    &mut sample_rate,
                    &mut channels,
                )
            }
        };
        self.check(status, "audio read")?;
        let length = frames.saturating_mul(channels.max(0) as usize);
        let samples = if length > 0 && !samples_ptr.is_null() {
            unsafe { std::slice::from_raw_parts(samples_ptr.cast::<f32>(), length) }.to_vec()
        } else {
            Vec::new()
        };
        Ok(AudioCppAudio {
            samples,
            sample_rate,
            channels,
        })
    }
}

struct WorkerSlot<T> {
    worker: Option<T>,
    deadline: Option<std::time::Instant>,
}

struct WorkerCache<T: Send + 'static> {
    permit: Mutex<()>,
    slot: Mutex<WorkerSlot<T>>,
    condvar: std::sync::Condvar,
    timer_started: std::sync::atomic::AtomicBool,
}

impl<T: Send + 'static> WorkerCache<T> {
    fn new() -> Self {
        Self {
            permit: Mutex::new(()),
            slot: Mutex::new(WorkerSlot {
                worker: None,
                deadline: None,
            }),
            condvar: std::sync::Condvar::new(),
            timer_started: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn ensure_timer(&'static self) {
        if self
            .timer_started
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            std::thread::spawn(move || {
                loop {
                    let deadline = {
                        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if slot.worker.is_none() {
                                slot.deadline = None;
                                slot = self.condvar.wait(slot).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            let Some(deadline) = slot.deadline else {
                                slot = self.condvar.wait(slot).unwrap_or_else(|e| e.into_inner());
                                continue;
                            };
                            let now = std::time::Instant::now();
                            if now >= deadline {
                                break deadline;
                            }
                            let (guard, _) = self
                                .condvar
                                .wait_timeout(slot, deadline - now)
                                .unwrap_or_else(|e| e.into_inner());
                            slot = guard;
                        }
                    };
                    // Lock ordering is always permit -> slot; try_lock avoids blocking or
                    // deadlocking if a request just started as the deadline expired.
                    let Ok(_permit) = self.permit.try_lock() else {
                        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.deadline == Some(deadline) {
                            slot.deadline = None;
                        }
                        continue;
                    };
                    let evicted = {
                        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
                        if slot
                            .deadline
                            .is_some_and(|d| std::time::Instant::now() >= d)
                        {
                            slot.deadline = None;
                            slot.worker.take()
                        } else {
                            None
                        }
                    };
                    drop(_permit);
                    drop(evicted);
                }
            });
        }
    }

    fn schedule_idle(&'static self) {
        self.ensure_timer();
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.worker.is_some() {
            slot.deadline = Some(std::time::Instant::now() + IDLE_UNLOAD_DURATION);
            self.condvar.notify_one();
        } else {
            slot.deadline = None;
        }
    }
}

struct CachedSynthesisWorker {
    model_id: String,
    worker: WorkerProcess,
}

fn synthesis_cache() -> &'static WorkerCache<CachedSynthesisWorker> {
    static CACHE: OnceLock<WorkerCache<CachedSynthesisWorker>> = OnceLock::new();
    CACHE.get_or_init(WorkerCache::new)
}

fn aligner_cache() -> &'static WorkerCache<WorkerProcess> {
    static CACHE: OnceLock<WorkerCache<WorkerProcess>> = OnceLock::new();
    CACHE.get_or_init(WorkerCache::new)
}

/// Unloads the cached synthesis worker if it currently holds `model_id`.
pub fn unload_synthesis_model(model_id: &str) {
    let cache = synthesis_cache();
    let _permit = cache.permit.lock().unwrap_or_else(|e| e.into_inner());
    let evicted = {
        let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.worker.as_ref().is_some_and(|w| w.model_id == model_id) {
            slot.deadline = None;
            slot.worker.take()
        } else {
            None
        }
    };
    drop(evicted);
}

/// Unloads the cached aligner worker.
pub fn unload_aligner() {
    let cache = aligner_cache();
    let _permit = cache.permit.lock().unwrap_or_else(|e| e.into_inner());
    let evicted = {
        let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.deadline = None;
        slot.worker.take()
    };
    drop(evicted);
}

struct ScopedEnv {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl ScopedEnv {
    fn set(pairs: &[(&'static str, PathBuf)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            saved.push((*key, std::env::var_os(key)));
            std::env::set_var(key, value);
        }
        Self { saved }
    }
}

impl Drop for ScopedEnv {
    fn drop(&mut self) {
        for (key, prev) in self.saved.drain(..) {
            match prev {
                Some(val) => std::env::set_var(key, val),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Output part delivered live by the local synthesis worker.
#[derive(Debug)]
pub enum SynthesisPart {
    Audio(Vec<u8>),
    Pcm {
        pcm: Vec<i16>,
        rate: i32,
        span: SpeechSpan,
    },
}

/// Validates model, voice, eSpeak, and runtime files before spawning an isolated worker.
pub struct ResolvedLocalRequest {
    pub runtime: AudioCppRuntime,
    pub lib_path: PathBuf,
    pub model_path: PathBuf,
    pub espeak_path: Option<PathBuf>,
    pub cache_dir: PathBuf,
    pub model_id: String,
    pub lines: Vec<(String, SpeechSpan)>,
    pub options: HashMap<String, String>,
    pub takes_language: bool,
    pub language_setting: String,
    pub voice_clip: Option<PathBuf>,
}

pub fn resolve_request(state: &AppState, request: &Value) -> Result<ResolvedLocalRequest, String> {
    let runtime = current_runtime().map_err(|_| "unavailable".to_string())?;
    let model_id = request.get("model").and_then(Value::as_str).unwrap_or("");
    let Some(definition) = model_by_id(model_id) else {
        return Err("model-unavailable".into());
    };
    let voice_req = request.get("voice").and_then(Value::as_str).unwrap_or("");
    let voice = definition
        .voices
        .iter()
        .find(|v| v.id == voice_req)
        .or_else(|| definition.voices.first())
        .ok_or_else(|| "missing-model".to_string())?;

    let espeak_path = definition.espeak_data.as_ref().map(|f| file_path(state, f));
    let espeak_ok = definition
        .espeak_data
        .as_ref()
        .is_none_or(|f| file_ready(state, f));
    let voice_file = voice
        .file
        .as_ref()
        .or_else(|| voice.clip.as_ref().map(|c| &c.file));
    let voice_path = voice_file.map(|f| file_path(state, f));
    let voice_ok = voice_file.is_none_or(|f| file_ready(state, f));

    if !runtime_ready(state, runtime)
        || !file_ready(state, &definition.file)
        || !espeak_ok
        || !voice_ok
    {
        return Err("missing-model".into());
    }

    let text = request.get("text").and_then(Value::as_str).unwrap_or("");
    let speed = request.get("speed").and_then(Value::as_f64).unwrap_or(1.0);
    let language_setting = request
        .get("language")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_string();

    let mut options: HashMap<String, String> = definition.options.clone();
    if let Some(clip) = &voice.clip {
        if let Some(key) = &definition.clip_text {
            options.insert(key.clone(), clip.text.clone());
        }
    } else if let Some(vp) = &voice_path {
        if let Some(s) = vp.to_str() {
            options.insert("voice_embedding_file".into(), s.to_string());
        }
    } else if definition.voice_option != Some(false) {
        options.insert("voice_id".into(), voice.id.clone());
    }
    if definition.applies_speed {
        options.insert("speed".into(), speed.to_string());
    }

    let lines = speech_sentence_spans(text)
        .into_iter()
        .map(|(line, start, end)| {
            let cleaned = if definition.speakable.as_deref() == Some("supertonic") {
                supertonic_text(&line)
            } else {
                line
            };
            (cleaned, SpeechSpan { start, end })
        })
        .filter(|(l, _)| !l.trim().is_empty())
        .collect();

    Ok(ResolvedLocalRequest {
        runtime,
        lib_path: library_path(state, runtime),
        model_path: file_path(state, &definition.file),
        espeak_path,
        cache_dir: espeak_cache_dir(state),
        model_id: definition.id.clone(),
        lines,
        options,
        takes_language: definition.takes_language != Some(false),
        language_setting,
        voice_clip: if voice.clip.is_some() {
            voice_path
        } else {
            None
        },
    })
}

fn emit_worker_msg(stdout: &Mutex<std::io::Stdout>, value: &Value) {
    use std::io::Write;
    let Ok(mut out) = stdout.lock() else {
        return;
    };
    let _ = serde_json::to_writer(&mut *out, value);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// In-process LAME MP3 encoder matching `@breezystack/lamejs`: keeps one encoder across all lines
/// so the MP3 is a seamless stream, preserves the input sample rate at CBR 48 kbps (<= 32 kHz) or
/// 64 kbps (> 32 kHz), writes no VBR/ID3 tags, and requires no external `ffmpeg` binary.
struct StreamingMp3Encoder {
    encoder: mp3lame_encoder::Encoder,
    on_chunk: Box<dyn FnMut(&[u8])>,
    buf: Vec<u8>,
}

impl StreamingMp3Encoder {
    fn start(sample_rate: i32, on_chunk: impl FnMut(&[u8]) + 'static) -> Result<Self, String> {
        let rate = u32::try_from(sample_rate).map_err(|_| "unavailable".to_string())?;
        let out_rate = std::num::NonZeroU32::new(rate);
        let brate = if mp3_kbps(sample_rate) >= 64 {
            mp3lame_encoder::Bitrate::Kbps64
        } else {
            mp3lame_encoder::Bitrate::Kbps48
        };
        let mut builder =
            mp3lame_encoder::Builder::new().ok_or_else(|| "unavailable".to_string())?;
        builder
            .set_num_channels(1)
            .map_err(|_| "unavailable".to_string())?;
        builder
            .set_sample_rate(rate)
            .map_err(|_| "unavailable".to_string())?;
        builder
            .set_output_sample_rate(out_rate)
            .map_err(|_| "unavailable".to_string())?;
        builder
            .set_brate(brate)
            .map_err(|_| "unavailable".to_string())?;
        builder
            .set_mode(mp3lame_encoder::Mode::Mono)
            .map_err(|_| "unavailable".to_string())?;
        builder
            .set_vbr_mode(mp3lame_encoder::VbrMode::Off)
            .map_err(|_| "unavailable".to_string())?;
        builder
            .set_to_write_vbr_tag(false)
            .map_err(|_| "unavailable".to_string())?;
        let encoder = builder.build().map_err(|_| "unavailable".to_string())?;
        Ok(Self {
            encoder,
            on_chunk: Box::new(on_chunk),
            buf: Vec::new(),
        })
    }

    fn write_pcm(&mut self, pcm: &[i16]) -> Result<(), String> {
        if pcm.is_empty() {
            return Ok(());
        }
        self.buf.clear();
        self.buf
            .reserve(mp3lame_encoder::max_required_buffer_size(pcm.len()));
        self.encoder
            .encode_to_vec(mp3lame_encoder::MonoPcm(pcm), &mut self.buf)
            .map_err(|_| "unavailable".to_string())?;
        if !self.buf.is_empty() {
            (self.on_chunk)(&self.buf);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), String> {
        self.buf.clear();
        self.buf
            .reserve(mp3lame_encoder::max_required_buffer_size(0));
        self.encoder
            .flush_to_vec::<mp3lame_encoder::FlushGap>(&mut self.buf)
            .map_err(|_| "unavailable".to_string())?;
        if !self.buf.is_empty() {
            (self.on_chunk)(&self.buf);
        }
        Ok(())
    }

    fn kill(&mut self) {}
}

struct LoadedModel {
    api: AudioCppApi,
    registry: *mut c_void,
    model: *mut c_void,
    session: *mut c_void,
    streaming: bool,
    backend: String,
    languages: Vec<String>,
    _env: Option<ScopedEnv>,
}

impl Drop for LoadedModel {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                (self.api.session_free)(self.session);
            }
            if !self.model.is_null() {
                (self.api.model_free)(self.model);
            }
            if !self.registry.is_null() {
                (self.api.registry_free)(self.registry);
            }
        }
    }
}

impl LoadedModel {
    fn load(
        lib_path: &Path,
        model_path: &Path,
        preferred_backend: &str,
        threads: c_int,
        task: &str,
        espeak_data: Option<PathBuf>,
        espeak_cache: Option<PathBuf>,
    ) -> Result<Self, String> {
        let env = match (espeak_data, espeak_cache) {
            (Some(data), Some(cache)) => Some(ScopedEnv::set(&[
                ("AUDIOCPP_ESPEAK_DATA", data),
                ("AUDIOCPP_ESPEAK_CACHE", cache),
            ])),
            _ => None,
        };
        let api = AudioCppApi::load(lib_path)?;
        let mut registry: *mut c_void = std::ptr::null_mut();
        api.check(
            unsafe { (api.registry_create)(std::ptr::null(), &mut registry) },
            "registry creation",
        )?;
        let model_cpath = CString::new(model_path.to_str().ok_or("Invalid model path.")?)
            .map_err(|e| e.to_string())?;
        let mut model: *mut c_void = std::ptr::null_mut();
        if let Err(err) = api.check(
            unsafe {
                (api.model_load)(
                    registry,
                    model_cpath.as_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut model,
                )
            },
            "model load",
        ) {
            unsafe { (api.registry_free)(registry) };
            return Err(err);
        }

        let c_task = CString::new(task).unwrap();
        let c_streaming = CString::new("streaming").unwrap();
        let c_offline = CString::new("offline").unwrap();
        let streaming = task == "tts"
            && unsafe { (api.model_supports)(model, c_task.as_ptr(), c_streaming.as_ptr()) } == 1;
        let mode = if streaming { &c_streaming } else { &c_offline };
        if !streaming
            && unsafe { (api.model_supports)(model, c_task.as_ptr(), c_offline.as_ptr()) } == 0
        {
            unsafe {
                (api.model_free)(model);
                (api.registry_free)(registry);
            }
            return Err(format!("This model does not support {task}."));
        }

        let open_session = |backend: &str| -> Result<*mut c_void, String> {
            let c_backend = CString::new(backend).map_err(|e| e.to_string())?;
            let cfg = BackendConfig {
                backend: c_backend.as_ptr(),
                device: 0,
                threads,
            };
            let mut session: *mut c_void = std::ptr::null_mut();
            api.check(
                unsafe {
                    (api.session_create)(
                        model,
                        c_task.as_ptr(),
                        mode.as_ptr(),
                        &cfg,
                        std::ptr::null_mut(),
                        &mut session,
                    )
                },
                "session creation",
            )?;
            Ok(session)
        };

        let mut backend = preferred_backend.to_string();
        let session = match open_session(preferred_backend) {
            Ok(s) => s,
            Err(err) => {
                if preferred_backend == "cpu" {
                    unsafe {
                        (api.model_free)(model);
                        (api.registry_free)(registry);
                    }
                    return Err(err);
                }
                backend = "cpu".to_string();
                match open_session("cpu") {
                    Ok(s) => s,
                    Err(cpu_err) => {
                        unsafe {
                            (api.model_free)(model);
                            (api.registry_free)(registry);
                        }
                        return Err(cpu_err);
                    }
                }
            }
        };

        let lang_count = unsafe { (api.language_count)(model) };
        let mut languages = Vec::with_capacity(lang_count);
        for idx in 0..lang_count {
            let mut ptr: *const c_char = std::ptr::null();
            if unsafe { (api.language)(model, idx, &mut ptr) } == 0 && !ptr.is_null() {
                if let Ok(s) = unsafe { CStr::from_ptr(ptr) }.to_str() {
                    if !s.is_empty() {
                        languages.push(s.to_string());
                    }
                }
            }
        }

        Ok(Self {
            api,
            registry,
            model,
            session,
            streaming,
            backend,
            languages,
            _env: env,
        })
    }

    fn align(
        &self,
        samples: &[f32],
        sample_rate: i32,
        channels: i32,
        text: &str,
        language: &str,
        options: &HashMap<String, String>,
    ) -> Result<Vec<AlignedWord>, String> {
        let req = unsafe { (self.api.request_create)() };
        if req.is_null() {
            return Err("audio.cpp could not allocate a request.".into());
        }
        let mut result_ptr: *mut c_void = std::ptr::null_mut();
        let res = (|| -> Result<Vec<AlignedWord>, String> {
            let c_text = CString::new(text).map_err(|e| e.to_string())?;
            let c_lang = CString::new(language).map_err(|e| e.to_string())?;
            self.api.check(
                unsafe { (self.api.request_set_text)(req, c_text.as_ptr(), c_lang.as_ptr()) },
                "request text",
            )?;
            let ch = channels.max(1) as usize;
            let frames = samples.len() / ch;
            self.api.check(
                unsafe {
                    (self.api.request_set_audio)(
                        req,
                        samples.as_ptr(),
                        frames,
                        sample_rate,
                        channels,
                    )
                },
                "request audio",
            )?;
            for (k, v) in options {
                let ck = CString::new(k.as_str()).map_err(|e| e.to_string())?;
                let cv = CString::new(v.as_str()).map_err(|e| e.to_string())?;
                self.api.check(
                    unsafe { (self.api.request_set_option)(req, ck.as_ptr(), cv.as_ptr()) },
                    "request option",
                )?;
            }
            self.api.check(
                unsafe { (self.api.session_run)(self.session, req, &mut result_ptr) },
                "alignment",
            )?;
            let count = unsafe { (self.api.word_count)(result_ptr) };
            let mut words = Vec::with_capacity(count);
            for idx in 0..count {
                let mut word_ptr: *const c_char = std::ptr::null();
                let mut start: i64 = 0;
                let mut end: i64 = 0;
                let mut score: f32 = 0.0;
                self.api.check(
                    unsafe {
                        (self.api.word)(
                            result_ptr,
                            idx,
                            &mut word_ptr,
                            &mut start,
                            &mut end,
                            &mut score,
                        )
                    },
                    "word read",
                )?;
                let word = if word_ptr.is_null() {
                    String::new()
                } else {
                    unsafe { CStr::from_ptr(word_ptr) }
                        .to_string_lossy()
                        .into_owned()
                };
                words.push(AlignedWord {
                    word,
                    start_seconds: start as f64 / sample_rate as f64,
                    end_seconds: end as f64 / sample_rate as f64,
                });
            }
            Ok(words)
        })();
        if !result_ptr.is_null() {
            unsafe { (self.api.result_free)(result_ptr) };
        }
        unsafe { (self.api.request_free)(req) };
        res
    }
}

/// Entry point for the isolated child-process speech worker (`--__speech-worker <synthesis|align>`).
/// Matches `localSynthesisWorker.ts`: kills itself immediately when stdin closes (parent gone).
pub fn run_worker_cli(_kind: &str) -> ! {
    use base64::Engine;
    use std::io::BufRead;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;

    let cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_rx = Arc::clone(&cancelled);
    let (cmd_tx, cmd_rx) = mpsc::channel::<Value>();

    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else {
                break;
            };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg.get("kind").and_then(Value::as_str) == Some("cancel") {
                cancelled_rx.store(true, Ordering::SeqCst);
                continue;
            }
            if cmd_tx.send(msg).is_err() {
                break;
            }
        }
        // Exit teardown under in-flight native inference can crash, so terminate immediately.
        std::process::exit(0);
    });

    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let mut loaded: Option<LoadedModel> = None;
    let mut clips: HashMap<String, AudioCppAudio> = HashMap::new();

    while let Ok(msg) = cmd_rx.recv() {
        let kind = msg.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "load" | "loadAligner" => {
                let lib_path =
                    PathBuf::from(msg.get("libraryPath").and_then(Value::as_str).unwrap_or(""));
                let model_path =
                    PathBuf::from(msg.get("modelPath").and_then(Value::as_str).unwrap_or(""));
                let backend = msg.get("backend").and_then(Value::as_str).unwrap_or("cpu");
                let threads = msg.get("threads").and_then(Value::as_i64).unwrap_or(1) as c_int;
                let espeak_data = msg
                    .get("espeakData")
                    .and_then(Value::as_str)
                    .map(PathBuf::from);
                let espeak_cache = msg
                    .get("espeakCache")
                    .and_then(Value::as_str)
                    .map(PathBuf::from);
                let task = if kind == "loadAligner" {
                    "align"
                } else {
                    "tts"
                };
                match LoadedModel::load(
                    &lib_path,
                    &model_path,
                    backend,
                    threads,
                    task,
                    espeak_data,
                    espeak_cache,
                ) {
                    Ok(m) => {
                        let reply = if kind == "loadAligner" {
                            json!({
                                "type": "t3-synthesis-reply",
                                "ok": true,
                                "backend": m.backend
                            })
                        } else {
                            json!({
                                "type": "t3-synthesis-reply",
                                "ok": true,
                                "backend": m.backend,
                                "languages": m.languages
                            })
                        };
                        loaded = Some(m);
                        emit_worker_msg(&stdout, &reply);
                    }
                    Err(err) => {
                        emit_worker_msg(
                            &stdout,
                            &json!({ "type": "t3-synthesis-reply", "ok": false, "error": err }),
                        );
                    }
                }
            }
            "align" => {
                let Some(model) = loaded.as_ref() else {
                    emit_worker_msg(
                        &stdout,
                        &json!({ "type": "t3-synthesis-reply", "ok": false, "error": "Aligner not loaded." }),
                    );
                    continue;
                };
                let req = msg.get("request").cloned().unwrap_or(json!({}));
                let text = req.get("text").and_then(Value::as_str).unwrap_or("");
                let language = req.get("language").and_then(Value::as_str).unwrap_or("und");
                let sample_rate = req
                    .pointer("/audio/sampleRate")
                    .and_then(Value::as_i64)
                    .unwrap_or(24000) as i32;
                let channels = req
                    .pointer("/audio/channels")
                    .and_then(Value::as_i64)
                    .unwrap_or(1) as i32;
                let samples_b64 = req
                    .pointer("/audio/samples")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(samples_b64)
                    .unwrap_or_default();
                let samples: Vec<f32> = raw
                    .chunks_exact(4)
                    .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
                    .collect();
                let options: HashMap<String, String> = req
                    .get("options")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                match model.align(&samples, sample_rate, channels, text, language, &options) {
                    Ok(words) => emit_worker_msg(
                        &stdout,
                        &json!({ "type": "t3-synthesis-reply", "ok": true, "words": words }),
                    ),
                    Err(err) => emit_worker_msg(
                        &stdout,
                        &json!({ "type": "t3-synthesis-reply", "ok": false, "error": err }),
                    ),
                }
            }
            "synthesize" => {
                cancelled.store(false, Ordering::SeqCst);
                let Some(model) = loaded.as_ref() else {
                    emit_worker_msg(
                        &stdout,
                        &json!({ "type": "t3-synthesis-reply", "ok": false, "error": "Model not loaded." }),
                    );
                    continue;
                };
                let req_val = msg.get("request").cloned().unwrap_or(json!({}));
                let res = run_worker_synthesize(model, &mut clips, &req_val, &cancelled, &stdout);
                match res {
                    Ok(()) => emit_worker_msg(
                        &stdout,
                        &json!({ "type": "t3-synthesis-reply", "ok": true }),
                    ),
                    Err(err) => emit_worker_msg(
                        &stdout,
                        &json!({ "type": "t3-synthesis-reply", "ok": false, "error": err }),
                    ),
                }
            }
            _ => {}
        }
    }
    std::process::exit(0);
}

fn run_worker_synthesize(
    model: &LoadedModel,
    clips: &mut HashMap<String, AudioCppAudio>,
    request: &Value,
    cancelled: &std::sync::atomic::AtomicBool,
    stdout: &std::sync::Arc<Mutex<std::io::Stdout>>,
) -> Result<(), String> {
    use base64::Engine;
    use std::sync::atomic::Ordering;

    if let Some(vc) = request.get("voiceClip").and_then(Value::as_str) {
        if !vc.is_empty() && !clips.contains_key(vc) {
            let bytes = std::fs::read(vc).map_err(|e| e.to_string())?;
            let audio = wav_audio(&bytes)?;
            clips.insert(vc.to_string(), audio);
        }
    }
    let voice_audio = request
        .get("voiceClip")
        .and_then(Value::as_str)
        .and_then(|vc| clips.get(vc));
    let language = request.get("language").and_then(Value::as_str);
    let options: HashMap<String, String> = request
        .get("options")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let mut pending: Vec<(String, SpeechSpan)> = request
        .get("lines")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|item| {
            let text = item
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let start = item.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
            let end = item.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;
            (text, SpeechSpan { start, end })
        })
        .collect();

    let unknown_re = Regex::new(r"no entry for codepoint (\d+)").unwrap();
    let too_long_re = Regex::new(r"exceeds \d+ symbols").unwrap();

    let mut encoder: Option<StreamingMp3Encoder> = None;
    let mut limiter: Option<PeakLimiter> = None;
    let mut sample_rate = 0i32;
    let mut channels = 1usize;

    let emit_pcm_and_encode = |samples: &[f32],
                               span: SpeechSpan,
                               sample_rate: i32,
                               channels: usize,
                               encoder: &mut Option<StreamingMp3Encoder>,
                               cancelled: &std::sync::atomic::AtomicBool|
     -> Result<(), String> {
        let pcm = pcm16_mono(samples, channels);
        if !pcm.is_empty() {
            let mut pcm_bytes = Vec::with_capacity(pcm.len() * 2);
            for &s in &pcm {
                pcm_bytes.extend_from_slice(&s.to_le_bytes());
            }
            emit_worker_msg(
                stdout,
                &json!({
                    "type": "t3-synthesis-pcm",
                    "pcm": base64::engine::general_purpose::STANDARD.encode(&pcm_bytes),
                    "rate": sample_rate,
                    "span": span
                }),
            );
        }
        if let Some(enc) = encoder.as_mut() {
            let mut start = 0usize;
            while start < pcm.len() && !cancelled.load(Ordering::SeqCst) {
                let end = (start + ENCODE_SLICE_SAMPLES).min(pcm.len());
                enc.write_pcm(&pcm[start..end])?;
                start = end;
            }
        }
        Ok(())
    };

    while !pending.is_empty() && !cancelled.load(Ordering::SeqCst) {
        let (line, span) = pending.remove(0);
        let mut spoke = false;
        let req = unsafe { (model.api.request_create)() };
        if req.is_null() {
            if let Some(mut enc) = encoder.take() {
                enc.kill();
            }
            return Err("audio.cpp could not allocate a request.".into());
        }
        let build_req = || -> Result<(), String> {
            let c_text = CString::new(line.as_str()).map_err(|e| e.to_string())?;
            let c_lang = language
                .map(CString::new)
                .transpose()
                .map_err(|e| e.to_string())?;
            let lang_ptr = c_lang
                .as_ref()
                .map(|c| c.as_ptr())
                .unwrap_or(std::ptr::null());
            model.api.check(
                unsafe { (model.api.request_set_text)(req, c_text.as_ptr(), lang_ptr) },
                "request text",
            )?;
            for (k, v) in &options {
                let ck = CString::new(k.as_str()).map_err(|e| e.to_string())?;
                let cv = CString::new(v.as_str()).map_err(|e| e.to_string())?;
                model.api.check(
                    unsafe { (model.api.request_set_option)(req, ck.as_ptr(), cv.as_ptr()) },
                    "request option",
                )?;
            }
            if let Some(va) = voice_audio {
                let frames = va.samples.len() / va.channels.max(1) as usize;
                model.api.check(
                    unsafe {
                        (model.api.request_set_voice_audio)(
                            req,
                            va.samples.as_ptr(),
                            frames,
                            va.sample_rate,
                            va.channels,
                        )
                    },
                    "voice audio",
                )?;
            }
            Ok(())
        };

        let mut handle_audio = |audio: AudioCppAudio| -> Result<(), String> {
            spoke = true;
            if sample_rate == 0 {
                sample_rate = audio.sample_rate;
                channels = audio.channels.max(1) as usize;
                limiter = Some(PeakLimiter::new(sample_rate, channels, 0.89));
                let out_clone = std::sync::Arc::clone(stdout);
                encoder = Some(StreamingMp3Encoder::start(sample_rate, move |chunk| {
                    emit_worker_msg(
                        &out_clone,
                        &json!({
                            "type": "t3-synthesis-chunk",
                            "bytes": base64::engine::general_purpose::STANDARD.encode(chunk)
                        }),
                    );
                })?);
            }
            if let Some(lim) = limiter.as_mut() {
                let limited = lim.limit(&audio.samples);
                emit_pcm_and_encode(
                    &limited,
                    span,
                    sample_rate,
                    channels,
                    &mut encoder,
                    cancelled,
                )?;
            }
            Ok(())
        };

        let line_res: Result<(), String> = if !model.streaming {
            let mut result_ptr: *mut c_void = std::ptr::null_mut();
            let r = build_req().and_then(|()| {
                model.api.check(
                    unsafe { (model.api.session_run)(model.session, req, &mut result_ptr) },
                    "synthesis",
                )?;
                let audio = model.api.read_audio(result_ptr)?;
                handle_audio(audio)
            });
            if !result_ptr.is_null() {
                unsafe { (model.api.result_free)(result_ptr) };
            }
            unsafe { (model.api.request_free)(req) };
            r
        } else {
            let start_res = build_req().and_then(|()| {
                model.api.check(
                    unsafe { (model.api.stream_start)(model.session, req) },
                    "stream start",
                )
            });
            unsafe { (model.api.request_free)(req) };
            match start_res {
                Err(e) => Err(e),
                Ok(()) => {
                    let mut r = Ok(());
                    while !cancelled.load(Ordering::SeqCst) {
                        let mut event: *mut c_void = std::ptr::null_mut();
                        if let Err(e) = model.api.check(
                            unsafe { (model.api.stream_next_event)(model.session, &mut event) },
                            "synthesis",
                        ) {
                            r = Err(e);
                            break;
                        }
                        if event.is_null() {
                            break;
                        }
                        let res_ptr = unsafe { (model.api.event_as_result)(event) };
                        let audio = model.api.read_audio(res_ptr);
                        unsafe { (model.api.event_free)(event) };
                        match audio {
                            Ok(a) => {
                                if let Err(e) = handle_audio(a) {
                                    r = Err(e);
                                    break;
                                }
                            }
                            Err(e) => {
                                r = Err(e);
                                break;
                            }
                        }
                    }
                    unsafe { (model.api.stream_reset)(model.session) };
                    r
                }
            }
        };

        if let Err(err) = line_res {
            if spoke {
                if let Some(mut enc) = encoder.take() {
                    enc.kill();
                }
                return Err(err);
            }
            if let Some(caps) = unknown_re.captures(&err) {
                if let Some(ch) = caps
                    .get(1)
                    .and_then(|m| m.as_str().parse::<u32>().ok())
                    .and_then(char::from_u32)
                {
                    let skipped = line.replace(ch, " ");
                    if skipped != line {
                        if !skipped.trim().is_empty() {
                            pending.insert(0, (skipped, span));
                        }
                        continue;
                    }
                }
            }
            if too_long_re.is_match(&err) {
                if let Some((a, b)) = split_at_punctuation(&line) {
                    pending.insert(0, (b, span));
                    pending.insert(0, (a, span));
                    continue;
                }
            }
            if let Some(mut enc) = encoder.take() {
                enc.kill();
            }
            return Err(err);
        }
    }

    if let Some(enc) = encoder.take() {
        if cancelled.load(Ordering::SeqCst) {
            let mut enc = enc;
            enc.kill();
        } else {
            let mut enc = Some(enc);
            if let Some(lim) = limiter.as_mut() {
                let tail = lim.flush();
                let last_span = SpeechSpan { start: 0, end: 0 };
                let _ = emit_pcm_and_encode(
                    &tail,
                    last_span,
                    sample_rate,
                    channels,
                    &mut enc,
                    cancelled,
                );
            }
            if let Some(enc) = enc.take() {
                enc.finish()?;
            }
        }
    }
    Ok(())
}

/// Handle to a running isolated speech worker child process.
pub struct WorkerProcess {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: Option<std::io::BufReader<std::process::ChildStdout>>,
    pub backend: String,
    pub languages: Vec<String>,
}

impl WorkerProcess {
    pub fn spawn_synthesis(
        lib_path: &Path,
        backend: &str,
        model_path: &Path,
        espeak_data: Option<&Path>,
        espeak_cache: Option<&Path>,
        threads: usize,
    ) -> Result<Self, String> {
        let mut msg = json!({
            "kind": "load",
            "libraryPath": lib_path.to_string_lossy(),
            "backend": backend,
            "modelPath": model_path.to_string_lossy(),
            "threads": threads
        });
        if let Some(ep) = espeak_data {
            msg["espeakData"] = json!(ep.to_string_lossy());
        }
        if let Some(ec) = espeak_cache {
            msg["espeakCache"] = json!(ec.to_string_lossy());
        }
        Self::spawn("synthesis", msg)
    }

    pub fn spawn_aligner(
        lib_path: &Path,
        backend: &str,
        model_path: &Path,
        threads: usize,
    ) -> Result<Self, String> {
        Self::spawn(
            "align",
            json!({
                "kind": "loadAligner",
                "libraryPath": lib_path.to_string_lossy(),
                "backend": backend,
                "modelPath": model_path.to_string_lossy(),
                "threads": threads
            }),
        )
    }

    fn spawn(kind: &str, load_msg: Value) -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = std::process::Command::new(exe)
            .args([WORKER_ARG, kind])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .map_err(|e| e.to_string())?;
        let stdin = child.stdin.take().ok_or("Missing worker stdin.")?;
        let stdout = std::io::BufReader::new(child.stdout.take().ok_or("Missing worker stdout.")?);
        let mut proc = Self {
            child,
            stdin: Some(stdin),
            stdout: Some(stdout),
            backend: String::new(),
            languages: Vec::new(),
        };
        if let Err(err) = proc.send_json(&load_msg) {
            proc.kill();
            return Err(err);
        }
        match proc.read_json() {
            Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
                proc.backend = reply
                    .get("backend")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                proc.languages = reply
                    .get("languages")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(proc)
            }
            Ok(reply) => {
                let err = reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("The speech process failed.")
                    .to_string();
                proc.kill();
                Err(err)
            }
            Err(err) => {
                proc.kill();
                Err(err)
            }
        }
    }

    pub fn send_json(&mut self, msg: &Value) -> Result<(), String> {
        use std::io::Write;
        let stdin = self.stdin.as_mut().ok_or("Speech process stopped.")?;
        serde_json::to_writer(&mut *stdin, msg).map_err(|e| e.to_string())?;
        stdin.write_all(b"\n").map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())
    }

    pub fn read_json(&mut self) -> Result<Value, String> {
        use std::io::BufRead;
        let stdout = self.stdout.as_mut().ok_or("Speech process stopped.")?;
        let mut line = String::new();
        let n = stdout.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("Speech process exited.".into());
        }
        serde_json::from_str(&line).map_err(|e| e.to_string())
    }

    /// Streams one synthesis request, invoking `on_part` for each MP3 chunk and PCM slice as it
    /// arrives from the isolated worker process.
    pub fn synthesize_stream(
        &mut self,
        request: &Value,
        cancelled: &std::sync::atomic::AtomicBool,
        mut on_part: impl FnMut(SynthesisPart),
    ) -> Result<(), String> {
        use base64::Engine;
        use std::sync::atomic::Ordering;

        self.send_json(&json!({ "kind": "synthesize", "request": request }))?;
        let mut sent_cancel = false;
        loop {
            if !sent_cancel && cancelled.load(Ordering::SeqCst) {
                sent_cancel = true;
                let _ = self.send_json(&json!({ "kind": "cancel" }));
            }
            let msg = self.read_json()?;
            match msg.get("type").and_then(Value::as_str) {
                Some("t3-synthesis-chunk") => {
                    if let Some(b64) = msg.get("bytes").and_then(Value::as_str) {
                        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            if !bytes.is_empty() {
                                on_part(SynthesisPart::Audio(bytes));
                            }
                        }
                    }
                }
                Some("t3-synthesis-pcm") => {
                    if let (Some(b64), Some(rate), Some(span)) = (
                        msg.get("pcm").and_then(Value::as_str),
                        msg.get("rate").and_then(Value::as_i64),
                        msg.get("span")
                            .and_then(|s| serde_json::from_value::<SpeechSpan>(s.clone()).ok()),
                    ) {
                        if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            let pcm: Vec<i16> = raw
                                .chunks_exact(2)
                                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                                .collect();
                            if !pcm.is_empty() && rate > 0 {
                                on_part(SynthesisPart::Pcm {
                                    pcm,
                                    rate: rate as i32,
                                    span,
                                });
                            }
                        }
                    }
                }
                Some("t3-synthesis-reply") => {
                    return if msg.get("ok").and_then(Value::as_bool) == Some(true) {
                        Ok(())
                    } else {
                        Err(msg
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("The speech process failed.")
                            .to_string())
                    };
                }
                _ => {}
            }
        }
    }

    pub fn align(
        &mut self,
        pcm: &[i16],
        sample_rate: i32,
        text: &str,
        language: &str,
    ) -> Result<Vec<AlignedWord>, String> {
        use base64::Engine;
        let mut bytes = Vec::with_capacity(pcm.len() * 4);
        for &s in pcm {
            let f = s as f32 / 32768.0;
            bytes.extend_from_slice(&f.to_le_bytes());
        }
        self.send_json(&json!({
            "kind": "align",
            "request": {
                "audio": {
                    "samples": base64::engine::general_purpose::STANDARD.encode(&bytes),
                    "sampleRate": sample_rate,
                    "channels": 1
                },
                "text": text,
                "language": language,
                "options": {
                    "text_normalization": "pre_romanized",
                    "star_frequency": "segment"
                }
            }
        }))?;
        let reply = self.read_json()?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Alignment failed.")
                .to_string());
        }
        Ok(reply
            .get("words")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default())
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Terminates the isolated worker immediately without invoking native dispose.
    pub fn kill(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

fn ensure_synthesis_worker(
    model_id: &str,
    lib_path: &Path,
    backend: &str,
    model_path: &Path,
    espeak_path: Option<&Path>,
    cache_dir: Option<&Path>,
) -> Result<(), String> {
    let cache = synthesis_cache();
    {
        let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
        let reusable = slot
            .worker
            .as_mut()
            .is_some_and(|w| w.model_id == model_id && w.worker.is_alive());
        if reusable {
            return Ok(());
        }
        let old = slot.worker.take();
        slot.deadline = None;
        drop(slot);
        drop(old);
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).clamp(1, 8))
        .unwrap_or(1);
    let worker = WorkerProcess::spawn_synthesis(
        lib_path,
        backend,
        model_path,
        espeak_path,
        cache_dir,
        threads,
    )?;
    let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
    slot.worker = Some(CachedSynthesisWorker {
        model_id: model_id.to_string(),
        worker,
    });
    slot.deadline = None;
    Ok(())
}

/// Loads an installed local synthesis model ahead of playback and schedules the 10-minute idle
/// unload, matching `LocalSpeechSynthesis.prepare`.
pub fn prepare(state: &AppState, model_id: &str) {
    let Some(model) = model_by_id(model_id) else {
        return;
    };
    let Ok(runtime) = current_runtime() else {
        return;
    };
    if !runtime_ready(state, runtime) || !file_ready(state, &model.file) {
        return;
    }
    let espeak_path = match &model.espeak_data {
        Some(espeak) if file_ready(state, espeak) => Some(file_path(state, espeak)),
        Some(_) => return,
        None => None,
    };
    let cache = synthesis_cache();
    let _permit = cache.permit.lock().unwrap_or_else(|e| e.into_inner());
    let lib_path = library_path(state, runtime);
    let model_path = file_path(state, &model.file);
    let cache_dir = espeak_cache_dir(state);
    let _ = ensure_synthesis_worker(
        &model.id,
        &lib_path,
        runtime.backend,
        &model_path,
        espeak_path.as_deref(),
        if espeak_path.is_some() {
            Some(cache_dir.as_path())
        } else {
            None
        },
    );
    cache.schedule_idle();
}

/// Runs local speech synthesis in a warm isolated child process (cached for 10 minutes idle) and
/// streams MP3 chunks and PCM slices as they are produced. Never falls back to CLI tools or
/// operating-system voices.
pub fn stream_synthesize(
    state: &AppState,
    request: &Value,
    cancelled: &std::sync::atomic::AtomicBool,
    on_part: impl FnMut(SynthesisPart),
) -> Result<(), String> {
    let resolved = resolve_request(state, request)?;
    let cache = synthesis_cache();
    let _permit = cache.permit.lock().unwrap_or_else(|e| e.into_inner());
    ensure_synthesis_worker(
        &resolved.model_id,
        &resolved.lib_path,
        resolved.runtime.backend,
        &resolved.model_path,
        resolved.espeak_path.as_deref(),
        if resolved.espeak_path.is_some() {
            Some(resolved.cache_dir.as_path())
        } else {
            None
        },
    )
    .map_err(|_| "unavailable".to_string())?;
    let mut cached = {
        let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.deadline = None;
        slot.worker.take()
    }
    .ok_or_else(|| "unavailable".to_string())?;
    let language = if resolved.takes_language {
        local_synthesis_language(&resolved.language_setting, &cached.worker.languages)
    } else {
        None
    };
    let lines: Vec<Value> = resolved
        .lines
        .iter()
        .map(|(text, span)| json!({ "text": text, "start": span.start, "end": span.end }))
        .collect();
    let mut worker_req = json!({
        "lines": lines,
        "options": resolved.options
    });
    if let Some(lang) = language {
        worker_req["language"] = json!(lang);
    }
    if let Some(vc) = &resolved.voice_clip {
        worker_req["voiceClip"] = json!(vc.to_string_lossy());
    }
    let res = cached
        .worker
        .synthesize_stream(&worker_req, cancelled, on_part);
    if res.is_ok() && cached.worker.is_alive() {
        let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.worker = Some(cached);
        drop(slot);
        cache.schedule_idle();
    } else {
        drop(cached);
    }
    res.map_err(|_| "unavailable".to_string())
}

/// Aligns a stretch of mono i16 PCM to the words in `span` using the warm isolated MMS-300M worker
/// (cached for 10 minutes idle).
pub fn align_span(
    state: &AppState,
    text: &str,
    language: &str,
    span: SpeechSpan,
    pcm: &[i16],
    rate: i32,
    start_seconds: f64,
) -> Vec<Value> {
    let start_secs = start_seconds + MP3_ENCODER_DELAY_SAMPLES as f64 / rate as f64;
    let end_secs = start_secs + pcm.len() as f64 / rate as f64;
    let words: Vec<SpeechSpan> = text_words(text)
        .into_iter()
        .filter(|w| w.start >= span.start && w.end <= span.end)
        .collect();
    if words.is_empty() || pcm.is_empty() || rate <= 0 {
        return Vec::new();
    }
    if !word_timing_ready(state) {
        return estimate_words_for_spans(text, &words, start_secs, end_secs);
    }
    let spellings: Vec<Option<String>> = words
        .iter()
        .map(|w| aligner_spelling(slice_utf16(text, w.start, w.end)))
        .collect();
    let spelled: Vec<bool> = spellings
        .iter()
        .map(|s| s.as_ref().is_some_and(|v| !v.is_empty()))
        .collect();
    let transcript = spellings
        .iter()
        .filter_map(|s| s.as_deref().filter(|v| !v.is_empty()))
        .collect::<Vec<_>>()
        .join(" ");
    if transcript.is_empty() {
        return estimate_words_for_spans(text, &words, start_secs, end_secs);
    }
    let Ok(runtime) = current_runtime() else {
        return estimate_words_for_spans(text, &words, start_secs, end_secs);
    };
    let code = language
        .to_lowercase()
        .split('-')
        .next()
        .unwrap_or("und")
        .to_string();
    let align_lang = if code == "auto" { "und" } else { &code };
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).clamp(1, 8))
        .unwrap_or(1);
    let lib_path = library_path(state, runtime);
    let model_path = file_path(state, &speech_aligner_file());
    let cache = aligner_cache();
    let aligned = {
        let _permit = cache.permit.lock().unwrap_or_else(|e| e.into_inner());
        let existing = {
            let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.deadline = None;
            slot.worker.take()
        };
        let mut worker_opt = match existing {
            Some(mut w) => {
                if w.is_alive() {
                    Some(w)
                } else {
                    drop(w);
                    WorkerProcess::spawn_aligner(&lib_path, runtime.backend, &model_path, threads)
                        .ok()
                }
            }
            None => {
                WorkerProcess::spawn_aligner(&lib_path, runtime.backend, &model_path, threads).ok()
            }
        };
        let res = worker_opt
            .as_mut()
            .and_then(|w| w.align(pcm, rate, &transcript, align_lang).ok());
        if let Some(mut w) = worker_opt {
            if res.is_some() && w.is_alive() {
                let mut slot = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
                slot.worker = Some(w);
                drop(slot);
                cache.schedule_idle();
            } else {
                drop(w);
            }
        }
        res.unwrap_or_default()
    };
    let expected = spelled.iter().filter(|&&b| b).count();
    let complete = aligned.len() == expected;
    if complete {
        time_span_words(text, span, &spelled, &aligned, start_secs, end_secs)
    } else {
        estimate_words_for_spans(text, &words, start_secs, end_secs)
    }
}

/// Convenience helper returning the full MP3 bytes (used by tests).
#[cfg(test)]
pub fn synthesize(state: &AppState, request: &Value) -> Result<Vec<u8>, String> {
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let mut audio = Vec::new();
    stream_synthesize(state, request, &cancelled, |part| {
        if let SynthesisPart::Audio(bytes) = part {
            audio.extend_from_slice(&bytes);
        }
    })?;
    if audio.is_empty() {
        return Err("unavailable".into());
    }
    Ok(audio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_selection_matches_typescript() {
        assert_eq!(
            runtime_for_host("win32", "x64", None, None)
                .unwrap()
                .library,
            "libs/audiocpp.dll"
        );
        assert_eq!(
            runtime_for_host("darwin", "arm64", None, None)
                .unwrap()
                .backend,
            "metal"
        );
        assert_eq!(
            runtime_for_host("linux", "x64", Some("gnu"), Some("2.35"))
                .unwrap()
                .backend,
            "vulkan"
        );
        assert!(runtime_for_host("linux", "x64", Some("gnu"), Some("2.27")).is_err());
        assert!(runtime_for_host("linux", "x64", Some("musl"), None).is_err());
        assert!(runtime_for_host("freebsd", "x64", None, None).is_err());
    }

    #[test]
    fn catalog_matches_typescript_models() {
        let models = catalog_models();
        assert_eq!(models.len(), 37);
        assert_eq!(models[0].id, "kokoro-82m");
        assert!(models[0].espeak_data.is_some());
        assert!(models[0].applies_speed);
        assert_eq!(models[0].voices.len(), 41);
        assert!(model_by_id("").is_some_and(|m| m.id == "kokoro-82m"));
        assert!(model_by_id("no-such-model").is_none());
    }

    #[test]
    fn language_matching_prefers_exact_then_base() {
        let langs = vec!["en".to_string(), "fr".to_string(), "es-MX".to_string()];
        assert_eq!(local_synthesis_language("en-US", &langs), Some("en"));
        assert_eq!(local_synthesis_language("es-MX", &langs), Some("es-MX"));
        assert_eq!(local_synthesis_language("es-ES", &langs), Some("es-MX"));
        assert_eq!(local_synthesis_language("auto", &langs), None);
    }

    #[test]
    fn audio_helpers_match_typescript() {
        assert_eq!(mp3_kbps(24_000), 48);
        assert_eq!(mp3_kbps(44_100), 64);
        assert_eq!(
            pcm16_mono(&[-2.0, 0.0, 0.5, 2.0, f32::NAN, 0.0], 2),
            vec![-32768, 32767, 0]
        );
        let mut lim = PeakLimiter::new(24_000, 1, 0.89);
        let mut out = lim.limit(&vec![1.5; 400]);
        out.extend(lim.flush());
        // PeakLimiter prepends `span` = round(24000 * 0.005) = 120 silent frames, matching TS.
        assert_eq!(out.len(), 520);
        assert!(out.iter().all(|s| s.abs() <= 0.9));
    }

    #[test]
    fn text_helpers_match_typescript() {
        assert_eq!(
            supertonic_text("hello — world @ e.g., 😀"),
            "hello - world at for example,"
        );
        let split = split_at_punctuation("First sentence. Second sentence is longer.").unwrap();
        assert_eq!(
            format!("{}{}", split.0, split.1),
            "First sentence. Second sentence is longer."
        );
        let spans = speech_sentence_spans("Hello world. How are you?\nSecond line.");
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].0, "Hello world.");
        assert_eq!(spans[2].0, "Second line.");
    }

    #[test]
    fn wav_parser_reads_16bit_pcm() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&40u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&24000u32.to_le_bytes());
        wav.extend_from_slice(&48000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&0i16.to_le_bytes());
        wav.extend_from_slice(&16384i16.to_le_bytes());
        let audio = wav_audio(&wav).unwrap();
        assert_eq!(audio.sample_rate, 24000);
        assert_eq!(audio.channels, 1);
        assert!((audio.samples[1] - 0.5).abs() < 0.001);
    }

    fn test_state(home: PathBuf) -> AppState {
        std::fs::create_dir_all(&home).unwrap();
        let db = crate::db::Database::open(&home).unwrap();
        let auth = crate::auth::Auth::load(&home, None).unwrap();
        let settings = crate::settings::SettingsStore::load(&home).unwrap();
        AppState::new(
            crate::bootstrap::Bootstrap::from_env(),
            home,
            db,
            auth,
            settings,
            None,
        )
    }

    #[test]
    fn synthesize_never_falls_back_to_os_voice() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path().to_path_buf());
        let missing_model = json!({
            "text": "Hello",
            "model": "kokoro-82m",
            "voice": "af_heart",
            "speed": 1.0,
            "language": "en"
        });
        assert_eq!(
            synthesize(&state, &missing_model).unwrap_err(),
            "missing-model"
        );
        let unknown_model = json!({
            "text": "Hello",
            "model": "not-a-model",
            "voice": "",
            "speed": 1.0,
            "language": "en"
        });
        assert_eq!(
            synthesize(&state, &unknown_model).unwrap_err(),
            "model-unavailable"
        );
    }

    #[test]
    fn word_timing_model_matches_typescript() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path().to_path_buf());
        let catalog = catalog_json(&state);
        assert_eq!(SPEECH_ALIGNER_FILE.filename, "mms-forced-aligner-q4_k.gguf");
        assert_eq!(SPEECH_ALIGNER_FILE.size, 205_171_744);
        assert_eq!(WORD_TIMING_MODEL_ID, "word-timing");
        if current_runtime().is_ok() {
            let wt = catalog.get("wordTimingModel").unwrap();
            assert_eq!(wt["state"], "downloadable");
            assert!(wt["size"].as_u64().unwrap() >= SPEECH_ALIGNER_FILE.size);
        }
    }

    #[test]
    fn aligner_spelling_and_time_span_words_match_typescript() {
        assert_eq!(aligner_spelling("café!"), Some("cafe".into()));
        assert_eq!(aligner_spelling("Straße"), Some("strasse".into()));
        assert_eq!(aligner_spelling("don't"), Some("don't".into()));
        assert_eq!(aligner_spelling("42"), Some("".into()));
        assert_eq!(aligner_spelling("привет"), None);

        let text = "Hello 42 world.";
        let span = SpeechSpan {
            start: 0,
            end: text.encode_utf16().count(),
        };
        let aligned = vec![
            AlignedWord {
                word: "hello".into(),
                start_seconds: 0.1,
                end_seconds: 0.5,
            },
            AlignedWord {
                word: "world".into(),
                start_seconds: 0.9,
                end_seconds: 1.4,
            },
        ];
        let words = time_span_words(text, span, &[true, false, true], &aligned, 1.0, 2.5);
        assert_eq!(words.len(), 3);
        assert!((words[0]["startSeconds"].as_f64().unwrap() - 1.1).abs() < 1e-6);
        assert!((words[0]["endSeconds"].as_f64().unwrap() - 1.5).abs() < 1e-6);
        assert!((words[1]["startSeconds"].as_f64().unwrap() - 1.5).abs() < 1e-6);
        assert!((words[1]["endSeconds"].as_f64().unwrap() - 1.9).abs() < 1e-6);
        assert!((words[2]["startSeconds"].as_f64().unwrap() - 1.9).abs() < 1e-6);
        assert!((words[2]["endSeconds"].as_f64().unwrap() - 2.4).abs() < 1e-6);
    }

    #[test]
    fn utf16_offsets_and_speech_levels_match_typescript() {
        let text = "😀 hi. bye.";
        let spans = speech_sentence_spans(text);
        assert_eq!(spans[0].0, "😀 hi.");
        assert_eq!(spans[0].1, 0);
        assert_eq!(spans[0].2, 6);
        assert_eq!(spans[1].0, "bye.");
        assert_eq!(spans[1].1, 7);
        assert_eq!(spans[1].2, 11);

        let pcm = vec![4096i16; 1200];
        let levels = speech_levels(&pcm, 24_000, 0.0);
        assert_eq!(levels.len(), 1);
        assert_eq!(levels[0]["seconds"], 0.025);
        assert_eq!(levels[0]["level"], 1.0);
    }

    #[test]
    fn mp3_frame_parser_and_duration_match_typescript() {
        // MPEG1 Layer III, 128 kbps, 44100 Hz, mono: frame length = floor(144 * 128000 / 44100) = 417 bytes
        let mut frame = vec![0u8; 417];
        frame[0] = 0xFF;
        frame[1] = 0xFB;
        frame[2] = 0x90;
        let mut stream = Vec::new();
        stream.extend_from_slice(&frame);
        stream.extend_from_slice(&frame);

        let (offset, start) = mp3_frame_at(&stream, 0.03).unwrap();
        assert_eq!(offset, 417);
        assert!((start - 1152.0 / 44100.0).abs() < 1e-6);

        let mut dur = Mp3Duration::default();
        dur.push(&stream[..200]);
        assert_eq!(dur.seconds, 0.0);
        dur.push(&stream[200..]);
        assert!((dur.seconds - (2.0 * 1152.0 / 44100.0)).abs() < 1e-6);
    }

    #[test]
    fn lame_streaming_encoder_matches_lamejs_params() {
        for (rate, expected_kbps, expected_version_bits, expected_sr_bits) in [
            (24_000, 48, 0b10u8, 0b01u8), // MPEG2, 24 kHz, 48 kbps
            (44_100, 64, 0b11u8, 0b00u8), // MPEG1, 44.1 kHz, 64 kbps
        ] {
            assert_eq!(mp3_kbps(rate), expected_kbps);
            let out = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
            let out_c = std::sync::Arc::clone(&out);
            let mut enc = StreamingMp3Encoder::start(rate, move |chunk| {
                out_c.lock().unwrap().extend_from_slice(chunk);
            })
            .expect("lame encoder should initialize without ffmpeg");
            // 0.25s sine wave at 440 Hz
            let n = (rate / 4) as usize;
            let pcm: Vec<i16> = (0..n)
                .map(|i| {
                    let t = i as f32 / rate as f32;
                    ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 12_000.0) as i16
                })
                .collect();
            enc.write_pcm(&pcm).expect("encode pcm");
            enc.finish().expect("flush encoder");

            let bytes = out.lock().unwrap();
            assert!(!bytes.is_empty());
            assert_ne!(&bytes[..3], b"ID3", "should not write ID3v2 tag");
            assert_eq!(bytes[0], 0xFF);
            assert_eq!(bytes[1] & 0xE0, 0xE0);
            let version = (bytes[1] >> 3) & 0x03;
            let layer = (bytes[1] >> 1) & 0x03;
            let sr_index = (bytes[2] >> 2) & 0x03;
            let mode = (bytes[3] >> 6) & 0x03;
            assert_eq!(version, expected_version_bits);
            assert_eq!(layer, 0b01, "Layer III");
            assert_eq!(sr_index, expected_sr_bits);
            assert_eq!(mode, 0b11, "mono");

            let mut dur = Mp3Duration::default();
            dur.push(&bytes);
            assert!(dur.seconds >= 0.25, "encoded duration={}", dur.seconds);
        }
    }
}
