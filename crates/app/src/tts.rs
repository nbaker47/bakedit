//! Cross-platform background text-to-speech owned by the running `bakedit` process.
//!
//! Because `bakedit` owns the audio playback child process, speech continues smoothly after
//! an agent's short-lived shell command exits, never overlaps across steps, and stops cleanly
//! on `--stop-speaking` or when `bakedit` exits.
//!
//! Prefers local neural TTS via Kokoro-82M (`kokoro-en`, ONNX Runtime with CoreML/CPU)
//! auto-cached under `~/.local/state/bakedit/tts/kokoro/`, falling back to `edge-tts`
//! (or `uvx edge-tts`) and finally OS-native TTS (`say`, `spd-say`, `espeak-ng`, `espeak`,
//! `powershell.exe`) when offline before the model is cached.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use kokoro_en::{KokoroTts, Voice};

use crate::format::which;

const DEFAULT_EDGE_VOICE: &str = "en-US-AndrewNeural";
const DEFAULT_EDGE_RATE: &str = "+10%";

const DEFAULT_KOKORO_VOICE: &str = "af_heart";
const KOKORO_MODEL_FILENAME: &str = "model_quantized.onnx";
const KOKORO_HF_BASE: &str =
    "https://huggingface.co/onnx-community/Kokoro-82M-v1.0-ONNX/resolve/main";
const KOKORO_SAMPLE_RATE: u32 = 24_000;

#[derive(Default)]
struct State {
    generation: u64,
    active: Option<Child>,
}

/// Manages at most one active spoken utterance at a time.
#[derive(Clone, Default)]
pub struct Speaker {
    state: Arc<Mutex<State>>,
}

impl Speaker {
    pub fn new() -> Speaker {
        Speaker::default()
    }

    /// Stop any in-flight speech and speak `text` in the background.
    pub fn speak(&self, text: String) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.stop();
            return;
        }
        let text = trimmed.to_string();
        let generation = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.generation = state.generation.wrapping_add(1);
            kill_child(&mut state.active);
            state.generation
        };
        let state = Arc::clone(&self.state);
        let _ = std::thread::Builder::new().name("bakedit-tts".into()).spawn(move || {
            run_utterance(&state, generation, &text);
        });
    }

    /// Stop any currently playing or synthesizing speech.
    pub fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.generation = state.generation.wrapping_add(1);
        kill_child(&mut state.active);
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn kill_child(slot: &mut Option<Child>) {
    if let Some(mut child) = slot.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn is_current(state: &Mutex<State>, generation: u64) -> bool {
    state.lock().unwrap_or_else(|e| e.into_inner()).generation == generation
}

fn run_utterance(state: &Mutex<State>, generation: u64, text: &str) {
    let wav = std::env::temp_dir().join(format!("bakedit-tts-{}-{generation}.wav", std::process::id()));
    if synthesize_kokoro(text, &wav) {
        if !is_current(state, generation) {
            let _ = fs::remove_file(&wav);
            return;
        }
        if let Some(child) = spawn_audio_player(&wav) {
            track_and_wait(state, generation, child);
            let _ = fs::remove_file(&wav);
            return;
        }
        let _ = fs::remove_file(&wav);
    }
    if !is_current(state, generation) {
        return;
    }

    let mp3 = std::env::temp_dir().join(format!("bakedit-tts-{}-{generation}.mp3", std::process::id()));
    let synthesized = synthesize_edge(text, &mp3);
    if !is_current(state, generation) {
        let _ = fs::remove_file(&mp3);
        return;
    }
    if synthesized {
        if let Some(child) = spawn_audio_player(&mp3) {
            track_and_wait(state, generation, child);
            let _ = fs::remove_file(&mp3);
            return;
        }
        let _ = fs::remove_file(&mp3);
    }
    if !is_current(state, generation) {
        return;
    }
    if let Some(child) = spawn_native_tts(text) {
        track_and_wait(state, generation, child);
    }
}

fn track_and_wait(state: &Mutex<State>, generation: u64, mut child: Child) {
    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.generation != generation {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        kill_child(&mut guard.active);
        guard.active = Some(child);
    }
    // Poll briefly so `stop()` can lock and kill the child immediately without waiting on `wait()`.
    loop {
        let done = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.generation != generation {
                return;
            }
            match guard.active.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(_)) | Err(_) => {
                        guard.active = None;
                        true
                    }
                    Ok(None) => false,
                },
                None => true,
            }
        };
        if done {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Return the Kokoro voice name, honoring `BAKEDIT_TTS_VOICE` when set.
fn kokoro_voice_name() -> String {
    std::env::var("BAKEDIT_TTS_VOICE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_KOKORO_VOICE.to_string())
}

/// Return the local cache directory for Kokoro-82M weights and voice packs.
fn kokoro_cache_dir() -> PathBuf {
    if let Some(base) = dirs::state_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
        .or_else(dirs::data_local_dir)
    {
        return base.join("bakedit/tts/kokoro");
    }
    std::env::temp_dir().join("bakedit-tts-kokoro")
}

/// Download `url` into `dest` atomically via a `.part` file using `curl`.
fn download_file(url: &str, dest: &Path) -> bool {
    if fs::metadata(dest).is_ok_and(|m| m.len() > 0) {
        return true;
    }
    let Some(curl) = which("curl") else {
        return false;
    };
    if let Some(parent) = dest.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    let part = dest.with_extension("part");
    let ok = Command::new(curl)
        .args(["-fsSL", "--retry", "2", "--connect-timeout", "15", "-o"])
        .arg(&part)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok || !fs::metadata(&part).is_ok_and(|m| m.len() > 0) {
        let _ = fs::remove_file(&part);
        return false;
    }
    if fs::rename(&part, dest).is_err() {
        let _ = fs::remove_file(&part);
        return false;
    }
    true
}

/// Ensure the quantized Kokoro model and requested voice pack exist locally.
fn ensure_kokoro_files(voice: &str) -> Option<(PathBuf, PathBuf)> {
    static DOWNLOAD_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = DOWNLOAD_LOCK.get_or_init(|| Mutex::new(())).lock().ok()?;

    let root = kokoro_cache_dir();
    let model_path = root.join("models").join(KOKORO_MODEL_FILENAME);
    let voices_dir = root.join("voices");
    let voice_path = voices_dir.join(format!("{voice}.bin"));

    let model_url = format!("{KOKORO_HF_BASE}/onnx/{KOKORO_MODEL_FILENAME}");
    let voice_url = format!("{KOKORO_HF_BASE}/voices/{voice}.bin");

    if !download_file(&model_url, &model_path) {
        return None;
    }
    if !download_file(&voice_url, &voice_path) {
        return None;
    }
    Some((model_path, voices_dir))
}

struct KokoroSession {
    rt: tokio::runtime::Runtime,
    engine: KokoroTts,
    loaded_voice: String,
}

/// Synthesize `text` into a 24 kHz mono WAV at `out_path` using the cached Kokoro-82M model.
fn synthesize_kokoro(text: &str, out_path: &Path) -> bool {
    static SESSION: OnceLock<Mutex<Option<KokoroSession>>> = OnceLock::new();
    let voice = kokoro_voice_name();
    let Some((model_path, voices_dir)) = ensure_kokoro_files(&voice) else {
        return false;
    };

    let mut guard = match SESSION.get_or_init(|| Mutex::new(None)).lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };

    // Reload the engine if it hasn't been initialized yet or if the requested voice changed.
    let needs_load = guard.as_ref().is_none_or(|s| s.loaded_voice != voice);
    if needs_load {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return false;
        };
        let engine = match rt.block_on(KokoroTts::new(&model_path, &voices_dir)) {
            Ok(e) => e,
            Err(err) => {
                log::warn!("kokoro-tts init failed: {err}");
                return false;
            }
        };
        *guard = Some(KokoroSession { rt, engine, loaded_voice: voice.clone() });
    }

    let Some(session) = guard.as_ref() else {
        return false;
    };
    let samples = match session.rt.block_on(session.engine.synth(text, Voice::new(&voice))) {
        Ok((audio, _took)) if !audio.is_empty() => audio,
        Ok(_) => return false,
        Err(err) => {
            log::warn!("kokoro-tts synth failed: {err}");
            return false;
        }
    };

    write_wav_24k_mono(&samples, out_path).is_ok()
        && fs::metadata(out_path).is_ok_and(|meta| meta.len() > 44)
}

/// Write 24 kHz mono `f32` PCM samples in `[-1.0, 1.0]` as a 16-bit WAV file.
fn write_wav_24k_mono(samples: &[f32], out_path: &Path) -> std::io::Result<()> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = KOKORO_SAMPLE_RATE * 2;

    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&KOKORO_SAMPLE_RATE.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes()); // block align
    buf.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in samples {
        let clamped = sample.clamp(-1.0, 1.0);
        let pcm = (clamped * i16::MAX as f32).round() as i16;
        buf.extend_from_slice(&pcm.to_le_bytes());
    }

    let mut file = fs::File::create(out_path)?;
    file.write_all(&buf)?;
    Ok(())
}

fn voice_and_rate() -> (String, String) {
    let voice = std::env::var("WALKTHROUGH_VOICE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_EDGE_VOICE.to_string());
    let rate = std::env::var("WALKTHROUGH_RATE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_EDGE_RATE.to_string());
    (voice, rate)
}

fn synthesize_edge(text: &str, out_path: &Path) -> bool {
    let (voice, rate) = voice_and_rate();
    let rate_arg = format!("--rate={rate}");
    let out_str = out_path.to_string_lossy().into_owned();
    let mut cmd = if let Some(bin) = which("edge-tts") {
        Command::new(bin)
    } else if let Some(uvx) = which("uvx") {
        let mut c = Command::new(uvx);
        c.arg("edge-tts");
        c
    } else {
        return false;
    };
    let ok = cmd
        .args(["--voice", &voice, &rate_arg, "--text", text, "--write-media", &out_str])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    ok && fs::metadata(out_path).is_ok_and(|meta| meta.len() > 0)
}

fn spawn_audio_player(audio_path: &Path) -> Option<Child> {
    let is_wav = audio_path.extension().and_then(|e| e.to_str()) == Some("wav");
    let candidates: &[(&str, &[&str])] = if is_wav {
        &[
            ("afplay", &[]),
            ("ffplay", &["-nodisp", "-autoexit", "-loglevel", "quiet"]),
            ("mpv", &["--no-video", "--really-quiet"]),
            ("aplay", &["-q"]),
        ]
    } else {
        &[
            ("afplay", &[]),
            ("ffplay", &["-nodisp", "-autoexit", "-loglevel", "quiet"]),
            ("mpv", &["--no-video", "--really-quiet"]),
            ("mpg123", &["-q"]),
        ]
    };
    for &(name, args) in candidates {
        if let Some(bin) = which(name) {
            if let Ok(child) = Command::new(bin)
                .args(args)
                .arg(audio_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                return Some(child);
            }
        }
    }
    None
}

fn spawn_native_tts(text: &str) -> Option<Child> {
    if let Some(bin) = which("say") {
        return Command::new(bin)
            .args(["-v", "Samantha", "-r", "200", "--", text])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    }
    if let Some(bin) = which("spd-say") {
        return Command::new(bin)
            .args(["-w", "--", text])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    }
    for name in ["espeak-ng", "espeak"] {
        if let Some(bin) = which(name) {
            return Command::new(bin)
                .args(["--", text])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
        }
    }
    if let Some(bin) = which("powershell.exe") {
        return Command::new(bin)
            .args([
                "-NoProfile",
                "-Command",
                "Add-Type -AssemblyName System.Speech; (New-Object System.Speech.Synthesis.SpeechSynthesizer).Speak($args[0])",
                text,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    }
    None
}

/// Speak `text` synchronously in-process when no `bakedit` window is running.
pub fn speak_blocking(text: &str) {
    let wav: PathBuf = std::env::temp_dir().join(format!("bakedit-tts-cli-{}.wav", std::process::id()));
    if synthesize_kokoro(text, &wav) {
        if let Some(mut child) = spawn_audio_player(&wav) {
            let _ = child.wait();
            let _ = fs::remove_file(&wav);
            return;
        }
        let _ = fs::remove_file(&wav);
    }
    let mp3: PathBuf = std::env::temp_dir().join(format!("bakedit-tts-cli-{}.mp3", std::process::id()));
    if synthesize_edge(text, &mp3) {
        if let Some(mut child) = spawn_audio_player(&mp3) {
            let _ = child.wait();
            let _ = fs::remove_file(&mp3);
            return;
        }
        let _ = fs::remove_file(&mp3);
    }
    if let Some(mut child) = spawn_native_tts(text) {
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_stop_advances_generation_cleanly() {
        let speaker = Speaker::new();
        speaker.stop();
        assert_eq!(speaker.state.lock().unwrap().generation, 1);
        speaker.speak("   ".into());
        assert_eq!(speaker.state.lock().unwrap().generation, 2);
    }

    #[test]
    fn write_wav_24k_mono_writes_valid_header_and_samples() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.wav");
        write_wav_24k_mono(&[0.0, 1.0, -1.0, 2.5], &path).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 44 + 8);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 1);
        assert_eq!(u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]), 24_000);
        assert_eq!(u16::from_le_bytes([bytes[34], bytes[35]]), 16);
        assert_eq!(i16::from_le_bytes([bytes[44], bytes[45]]), 0);
        assert_eq!(i16::from_le_bytes([bytes[46], bytes[47]]), i16::MAX);
        assert_eq!(i16::from_le_bytes([bytes[48], bytes[49]]), -i16::MAX);
        assert_eq!(i16::from_le_bytes([bytes[50], bytes[51]]), i16::MAX);
    }

    #[test]
    fn kokoro_cache_dir_ends_with_kokoro() {
        assert!(kokoro_cache_dir().ends_with("bakedit/tts/kokoro"));
    }
}
