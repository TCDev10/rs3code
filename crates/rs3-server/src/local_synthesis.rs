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
const CATALOG_JSON: &str = include_str!("../assets/local-synthesis-catalog.json");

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

/// Splits text into non-empty sentence spans across lines.
pub fn speech_sentence_spans(text: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut offset = 0usize;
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
                    let abs_start = offset + start + lead;
                    out.push((trimmed.to_string(), abs_start, abs_start + trimmed.len()));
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
                let abs_start = offset + start + lead;
                out.push((trimmed.to_string(), abs_start, abs_start + trimmed.len()));
            }
        }
        offset += line.len() + 1;
    }
    out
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
type FnRequestSetVoiceAudio =
    unsafe extern "C" fn(*mut c_void, *const f32, usize, c_int, c_int) -> c_int;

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
    request_set_voice_audio: FnRequestSetVoiceAudio,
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
            request_set_voice_audio: load_sym!(
                lib,
                "audiocpp_request_set_voice_audio",
                FnRequestSetVoiceAudio
            ),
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

fn synthesis_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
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

/// Synthesizes local speech using the native `audio.cpp` library and the exact model/eSpeak/voice
/// files used by TypeScript. Never falls back to CLI tools or operating-system voices.
///
/// Error strings are `SpeechSynthesisError.reason` values:
/// `"unavailable"`, `"model-unavailable"`, or `"missing-model"`.
pub fn synthesize(state: &AppState, request: &Value) -> Result<Vec<u8>, String> {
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
        .unwrap_or("auto");

    let lib_path = library_path(state, runtime);
    let model_path = file_path(state, &definition.file);
    let cache_dir = espeak_cache_dir(state);
    let voice_audio = match (&voice.clip, &voice_path) {
        (Some(_), Some(vp)) => {
            let bytes = std::fs::read(vp).map_err(|_| "unavailable".to_string())?;
            Some(wav_audio(&bytes).map_err(|_| "unavailable".to_string())?)
        }
        _ => None,
    };

    let _guard = synthesis_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _env = espeak_path.as_ref().map(|ep| {
        ScopedEnv::set(&[
            ("AUDIOCPP_ESPEAK_DATA", ep.clone()),
            ("AUDIOCPP_ESPEAK_CACHE", cache_dir.clone()),
        ])
    });

    let api = AudioCppApi::load(&lib_path).map_err(|_| "unavailable".to_string())?;
    let mut registry: *mut c_void = std::ptr::null_mut();
    api.check(
        unsafe { (api.registry_create)(std::ptr::null(), &mut registry) },
        "registry creation",
    )
    .map_err(|_| "unavailable".to_string())?;

    let synth_result = (|| -> Result<(Vec<i16>, i32), String> {
        let model_cpath = CString::new(model_path.to_str().ok_or("unavailable")?)
            .map_err(|_| "unavailable".to_string())?;
        let mut model: *mut c_void = std::ptr::null_mut();
        api.check(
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
        )
        .map_err(|_| "unavailable".to_string())?;

        let session_result = (|| -> Result<(Vec<i16>, i32), String> {
            let c_tts = CString::new("tts").unwrap();
            let c_streaming = CString::new("streaming").unwrap();
            let c_offline = CString::new("offline").unwrap();
            let streaming =
                unsafe { (api.model_supports)(model, c_tts.as_ptr(), c_streaming.as_ptr()) } == 1;
            let mode = if streaming { &c_streaming } else { &c_offline };
            if !streaming
                && unsafe { (api.model_supports)(model, c_tts.as_ptr(), c_offline.as_ptr()) } == 0
            {
                return Err("unavailable".into());
            }
            let threads = std::thread::available_parallelism()
                .map(|n| n.get().saturating_sub(1).clamp(1, 8) as c_int)
                .unwrap_or(1);

            let open_session = |backend: &str| -> Result<*mut c_void, String> {
                let c_backend = CString::new(backend).map_err(|_| "unavailable".to_string())?;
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
                            c_tts.as_ptr(),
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

            let session = open_session(runtime.backend)
                .or_else(|_| {
                    if runtime.backend == "cpu" {
                        Err("unavailable".into())
                    } else {
                        open_session("cpu")
                    }
                })
                .map_err(|_| "unavailable".to_string())?;

            let run_result = (|| -> Result<(Vec<i16>, i32), String> {
                let lang_count = unsafe { (api.language_count)(model) };
                let mut model_languages = Vec::with_capacity(lang_count);
                for idx in 0..lang_count {
                    let mut ptr: *const c_char = std::ptr::null();
                    if unsafe { (api.language)(model, idx, &mut ptr) } == 0 && !ptr.is_null() {
                        if let Ok(s) = unsafe { CStr::from_ptr(ptr) }.to_str() {
                            if !s.is_empty() {
                                model_languages.push(s.to_string());
                            }
                        }
                    }
                }
                let language = if definition.takes_language == Some(false) {
                    None
                } else {
                    local_synthesis_language(language_setting, &model_languages)
                };

                let mut options: Vec<(String, String)> = definition
                    .options
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if let Some(clip) = &voice.clip {
                    if let Some(key) = &definition.clip_text {
                        options.push((key.clone(), clip.text.clone()));
                    }
                } else if let Some(vp) = &voice_path {
                    if let Some(s) = vp.to_str() {
                        options.push(("voice_embedding_file".into(), s.to_string()));
                    }
                } else if definition.voice_option != Some(false) {
                    options.push(("voice_id".into(), voice.id.clone()));
                }
                if definition.applies_speed {
                    options.push(("speed".into(), speed.to_string()));
                }

                let mut pending: Vec<String> = speech_sentence_spans(text)
                    .into_iter()
                    .map(|(line, _, _)| {
                        if definition.speakable.as_deref() == Some("supertonic") {
                            supertonic_text(&line)
                        } else {
                            line
                        }
                    })
                    .filter(|l| !l.trim().is_empty())
                    .collect();

                let unknown_re = Regex::new(r"no entry for codepoint (\d+)").unwrap();
                let too_long_re = Regex::new(r"exceeds \d+ symbols").unwrap();

                let mut pcm = Vec::new();
                let mut limiter: Option<PeakLimiter> = None;
                let mut sample_rate = 0i32;
                let mut channels = 1usize;

                while let Some(line) = pending.first().cloned() {
                    pending.remove(0);
                    let mut spoke = false;
                    let req = unsafe { (api.request_create)() };
                    if req.is_null() {
                        return Err("unavailable".into());
                    }
                    let build_req = || -> Result<(), String> {
                        let c_text =
                            CString::new(line.as_str()).map_err(|_| "unavailable".to_string())?;
                        let c_lang = language
                            .map(CString::new)
                            .transpose()
                            .map_err(|_| "unavailable".to_string())?;
                        let lang_ptr = c_lang
                            .as_ref()
                            .map(|c| c.as_ptr())
                            .unwrap_or(std::ptr::null());
                        api.check(
                            unsafe { (api.request_set_text)(req, c_text.as_ptr(), lang_ptr) },
                            "request text",
                        )?;
                        for (k, v) in &options {
                            let ck =
                                CString::new(k.as_str()).map_err(|_| "unavailable".to_string())?;
                            let cv =
                                CString::new(v.as_str()).map_err(|_| "unavailable".to_string())?;
                            api.check(
                                unsafe { (api.request_set_option)(req, ck.as_ptr(), cv.as_ptr()) },
                                "request option",
                            )?;
                        }
                        if let Some(va) = &voice_audio {
                            let frames = va.samples.len() / va.channels.max(1) as usize;
                            api.check(
                                unsafe {
                                    (api.request_set_voice_audio)(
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

                    let mut emit_audio = |audio: AudioCppAudio| {
                        spoke = true;
                        if sample_rate == 0 {
                            sample_rate = audio.sample_rate;
                            channels = audio.channels.max(1) as usize;
                            limiter = Some(PeakLimiter::new(sample_rate, channels, 0.89));
                        }
                        if let Some(lim) = limiter.as_mut() {
                            let limited = lim.limit(&audio.samples);
                            pcm.extend(pcm16_mono(&limited, channels));
                        }
                    };

                    let line_res: Result<(), String> = if !streaming {
                        let mut result_ptr: *mut c_void = std::ptr::null_mut();
                        let r = build_req().and_then(|()| {
                            api.check(
                                unsafe { (api.session_run)(session, req, &mut result_ptr) },
                                "synthesis",
                            )?;
                            let audio = api.read_audio(result_ptr)?;
                            emit_audio(audio);
                            Ok(())
                        });
                        if !result_ptr.is_null() {
                            unsafe { (api.result_free)(result_ptr) };
                        }
                        unsafe { (api.request_free)(req) };
                        r
                    } else {
                        let start_res = build_req().and_then(|()| {
                            api.check(unsafe { (api.stream_start)(session, req) }, "stream start")
                        });
                        unsafe { (api.request_free)(req) };
                        match start_res {
                            Err(e) => Err(e),
                            Ok(()) => {
                                let mut r = Ok(());
                                loop {
                                    let mut event: *mut c_void = std::ptr::null_mut();
                                    if let Err(e) = api.check(
                                        unsafe { (api.stream_next_event)(session, &mut event) },
                                        "synthesis",
                                    ) {
                                        r = Err(e);
                                        break;
                                    }
                                    if event.is_null() {
                                        break;
                                    }
                                    let res_ptr = unsafe { (api.event_as_result)(event) };
                                    let audio = api.read_audio(res_ptr);
                                    unsafe { (api.event_free)(event) };
                                    match audio {
                                        Ok(a) => emit_audio(a),
                                        Err(e) => {
                                            r = Err(e);
                                            break;
                                        }
                                    }
                                }
                                unsafe { (api.stream_reset)(session) };
                                r
                            }
                        }
                    };

                    if let Err(err) = line_res {
                        if spoke {
                            return Err("unavailable".into());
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
                                        pending.insert(0, skipped);
                                    }
                                    continue;
                                }
                            }
                        }
                        if too_long_re.is_match(&err) {
                            if let Some((a, b)) = split_at_punctuation(&line) {
                                pending.insert(0, b);
                                pending.insert(0, a);
                                continue;
                            }
                        }
                        return Err("unavailable".into());
                    }
                }

                if let Some(lim) = limiter.as_mut() {
                    let tail = lim.flush();
                    pcm.extend(pcm16_mono(&tail, channels));
                }
                if pcm.is_empty() || sample_rate <= 0 {
                    return Err("unavailable".into());
                }
                Ok((pcm, sample_rate))
            })();

            unsafe { (api.session_free)(session) };
            run_result
        })();

        unsafe { (api.model_free)(model) };
        session_result
    })();

    unsafe { (api.registry_free)(registry) };
    let (pcm, sample_rate) = synth_result?;
    encode_mp3_pcm16(&pcm, sample_rate)
}

fn encode_mp3_pcm16(pcm: &[i16], sample_rate: i32) -> Result<Vec<u8>, String> {
    let ffmpeg = crate::voice::which_cli(&["ffmpeg"]).ok_or_else(|| "unavailable".to_string())?;
    let kbps = mp3_kbps(sample_rate);
    let mut child = std::process::Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "s16le",
            "-ar",
            &sample_rate.to_string(),
            "-ac",
            "1",
            "-i",
            "pipe:0",
            "-codec:a",
            "libmp3lame",
            "-b:a",
            &format!("{kbps}k"),
            "-f",
            "mp3",
            "pipe:1",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|_| "unavailable".to_string())?;
    {
        use std::io::Write;
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| "unavailable".to_string())?;
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for s in pcm {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        stdin
            .write_all(&bytes)
            .map_err(|_| "unavailable".to_string())?;
    }
    let output = child
        .wait_with_output()
        .map_err(|_| "unavailable".to_string())?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err("unavailable".into());
    }
    Ok(output.stdout)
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
}
