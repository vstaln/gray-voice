//! voice: speech in and out for gray. One /voice page picks the speech-to-text
//! and text-to-speech providers; the talk key dictates into the prompt,
//! finished answers can be read aloud, and an ambient listener can push
//! what it hears into the conversation.

use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

mod cloud;
mod page;
mod speech;

const NAME: &str = "voice";
const DEFAULT_HOTKEY: &str = "ctrl+space";
const HOTKEY_ID: &str = "plugin.voice.dictate";
static CONFIG_SEQ: AtomicU64 = AtomicU64::new(0);
const MODEL_MISSING: &str = "No whisper model \u{b7} enter to download";
const MODEL_FILE: &str = "ggml-base.en.bin";
const MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin";
const MODEL_BYTES: u64 = 147_951_465;
const STT_NAMES: [(&str, &str); 3] = [
    ("local", "whisper.cpp"),
    ("deepgram", "Deepgram"),
    ("groq", "Groq"),
];

fn manifest() -> Value {
    json!({
        "name": NAME, "display_name": "Voice",
        "version": env!("CARGO_PKG_VERSION"), "protocol": "1.1",
        "capabilities": ["host.turn"],
        "hooks": ["prompt/context"],
        "autostart": true,
        "tools": [
            {"name": "voice_say", "label": "Said", "preview": "{text|firstline}",
             "description": "Speak text aloud with the voice chosen in /voice.",
             "parameters": {"type": "object", "properties": {
                "text": {"type": "string"},
                "engine": {"type": "string", "description": "pin a voice: say|windows|piper|espeak-ng|espeak|spd-say|deepgram|fish"},
                "rate": {"type": "integer", "description": "words per minute where supported"}},
             "required": ["text"]}},
            {"name": "voice_listen", "label": "Listened", "preview": "{seconds}s",
             "description": "Record N seconds from the mic and transcribe with the speech-to-text chosen in /voice.",
             "parameters": {"type": "object", "properties": {
                "seconds": {"type": "integer"}},
             }},
            {"name": "voice_transcribe", "label": "Transcribed", "preview": "{path}",
             "description": "Transcribe an audio file (wav, ogg/opus, mp3, m4a, flac, webm) with the speech-to-text chosen in /voice. Gateways call it for inbound voice notes.",
             "parameters": {"type": "object", "properties": {
                "path": {"type": "string", "description": "absolute path to the audio file"},
                "provider": {"type": "string", "description": "override the speech-to-text provider for this call"}},
             "required": ["path"]}},
        ],
        "description": "speech in and out: dictation and spoken answers",
        "commands": ["/voice"], "subcommands": ["voice"],
        "completion": [
            {"arg": "setup", "description": "choose the tts/stt engines"},
            {"arg": "status", "description": "which engines are live"},
            {"arg": "key", "description": "save a provider api key"},
            {"arg": "test", "description": "check mic and speaker"},
            {"arg": "dictate", "description": "record and transcribe speech"},
            {"arg": "say", "description": "speak the text that follows"},
            {"arg": "on", "description": "listen for the dictation hotkey"},
            {"arg": "off", "description": "stop listening for the hotkey"},
            {"arg": "page", "description": "open the voice panel"},
            {"arg": "provider", "description": "list or switch the speech-to-text provider"},
            {"arg": "transcribe", "description": "transcribe an audio file"},
        ],
        "command_descriptions": {"/voice": "speech in and out"},
        "composer_actions": [
            {"id": "dictate", "keys": [DEFAULT_HOTKEY], "argv": ["dictate"], "busy": "\u{25cf} 0:00"},
            {"id": "speak", "keys": [], "argv": ["speak-answer"], "on": "turn_end", "busy": "\u{25d6}"},
        ],
    })
}

struct Shared {
    enabled: AtomicBool,
    pump_q: Mutex<VecDeque<String>>,
    cv: Condvar,
    heard: Mutex<VecDeque<String>>,
    inflight: Mutex<HashMap<String, String>>,
    denied: AtomicBool,
    seq: AtomicU64,
    listener_started: AtomicBool,
}

fn have(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        || in_path(bin)
}

/// Extensions a command-line binary can carry. `PATHEXT` on Windows also lists
/// shell handlers that are not programs (`.CPL`, `.MSC`, `.VBS`, `.JS`, …), so
/// appending it verbatim matched `C:\WINDOWS\system32\main.cpl` as
/// whisper.cpp's legacy `main` binary and made whisper look installed when it
/// was not — which sent the user after a model instead of whisper itself.
const RUNNABLE_EXT: [&str; 4] = [".exe", ".com", ".bat", ".cmd"];

fn in_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    in_dirs(bin, &std::env::split_paths(&paths).collect::<Vec<_>>())
}

fn in_dirs(bin: &str, dirs: &[PathBuf]) -> bool {
    if dirs.iter().any(|d| d.join(bin).is_file()) {
        return true;
    }
    if cfg!(windows) {
        return RUNNABLE_EXT
            .iter()
            .any(|ext| dirs.iter().any(|d| d.join(format!("{bin}{ext}")).is_file()));
    }
    false
}

fn pick(cands: &[&str]) -> Option<String> {
    cands.iter().find(|b| have(b)).map(|s| s.to_string())
}

#[cfg(target_os = "linux")]
fn bound(cmd: &mut Command) -> std::io::Result<Child> {
    use std::os::unix::process::CommandExt;
    extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }
    unsafe {
        cmd.pre_exec(|| {
            prctl(1, 9);
            Ok(())
        });
    }
    cmd.spawn()
}

#[cfg(not(target_os = "linux"))]
fn bound(cmd: &mut Command) -> std::io::Result<Child> {
    cmd.spawn()
}

fn tmp(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{tag}-{}.wav", std::process::id()))
}

fn gray_home() -> PathBuf {
    std::env::var_os("GRAY_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .or_else(|| std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()))
                .map(|h| PathBuf::from(h).join(".gray"))
        })
        .unwrap_or_else(|| PathBuf::from("."))
}

fn config_path() -> PathBuf {
    gray_home().join("voice").join("config.json")
}

fn read_config() -> Value {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..6 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(20 << attempt));
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

fn write_private(path: &Path, data: &str) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(data.as_bytes())?;
    f.sync_all()
}

fn config_note(e: &dyn std::fmt::Display) -> String {
    format!("could not save voice settings ({e}) \u{b7} change them in /voice inside gray")
}

fn update_config(f: impl FnOnce(&mut Value)) -> Result<(), String> {
    let cfg = config_path();
    let dir = cfg
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir).map_err(|e| config_note(&e))?;
    let mut c = read_config();
    if !c.is_object() {
        c = json!({});
    }
    f(&mut c);
    let data = serde_json::to_string_pretty(&c).unwrap_or_default();
    let tmp = dir.join(format!(
        ".config.json.{}.{}.tmp",
        std::process::id(),
        CONFIG_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(e) = write_private(&tmp, &data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(config_note(&e));
    }
    if let Err(e) = rename_retry(&tmp, &cfg) {
        let _ = std::fs::remove_file(&tmp);
        return Err(config_note(&e));
    }
    Ok(())
}

fn read_json(path: PathBuf) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null)
}

fn migrate() {
    let c = read_config();
    let legacy_stt = c["stt"].is_array();
    if c["migrated"].as_bool().unwrap_or(false) && !legacy_stt {
        return;
    }
    let old_keys = read_json(gray_home().join("voice").join("keys.json"));
    let pro = read_json(gray_home().join("voicepro").join("config.json"));
    let _ = update_config(|c| {
        if !c["keys"].is_object() {
            c["keys"] = json!({});
        }
        let mut found: Vec<(String, String)> = Vec::new();
        if let Some(o) = old_keys.as_object() {
            found.extend(
                o.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))),
            );
        }
        for (id, field) in [("deepgram", "deepgram_api_key"), ("fish", "fish_api_key")] {
            if let Some(v) = pro[field].as_str() {
                found.push((id.into(), v.into()));
            }
        }
        if !c["migrated"].as_bool().unwrap_or(false) {
            for (id, v) in found {
                if !v.is_empty() && c["keys"][&id].is_null() {
                    c["keys"][&id] = json!(v);
                }
            }
            c["migrated"] = json!(true);
        }
        if let Some(list) = c["stt"].as_array() {
            let pick = list
                .iter()
                .filter_map(Value::as_str)
                .find(|id| STT_NAMES.iter().any(|(n, _)| n == id))
                .unwrap_or("local")
                .to_string();
            c["stt"] = json!(pick);
        }
    });
}

fn provider_key(id: &str) -> Option<String> {
    std::env::var(format!("{}_API_KEY", id.to_uppercase()))
        .ok()
        .or_else(|| read_config()["keys"][id].as_str().map(str::to_string))
        .filter(|k| !k.is_empty())
}

pub(crate) fn custom_list(kind: &str) -> Vec<Value> {
    read_config()["custom"][kind]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn custom_entry(kind: &str, id: &str) -> Option<Value> {
    custom_list(kind)
        .into_iter()
        .find(|e| e["id"].as_str() == Some(id))
}

pub(crate) fn custom_stt(id: &str) -> Option<Value> {
    custom_entry("stt", id)
}

pub(crate) fn custom_tts(id: &str) -> Option<Value> {
    custom_entry("tts", id)
}

fn custom_name(e: &Value, fallback: &str) -> String {
    e["name"]
        .as_str()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

pub(crate) fn custom_id(taken: &[Value]) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    let mut seed =
        nanos ^ (u64::from(std::process::id()) << 40) ^ CONFIG_SEQ.load(Ordering::Relaxed);
    loop {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let id = format!("c-{:06x}", seed & 0xff_ffff);
        if !taken.iter().any(|e| e["id"].as_str() == Some(id.as_str())) {
            return id;
        }
    }
}

fn stt_active() -> String {
    read_config()["stt"].as_str().unwrap_or("local").to_string()
}

fn hold_to_talk() -> bool {
    read_config()["dictate_mode"] == "hold"
}

fn hotkey() -> String {
    let user = std::fs::read_to_string(gray_home().join("keybindings.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get(HOTKEY_ID).cloned());
    let first = match user {
        Some(Value::String(k)) => Some(k),
        Some(Value::Array(a)) => a.first().and_then(|k| k.as_str()).map(str::to_string),
        _ => None,
    };
    first.unwrap_or_else(|| DEFAULT_HOTKEY.to_string())
}

fn set_hotkey(key: &str) -> Result<(), String> {
    let path = gray_home().join("keybindings.json");
    let mut map = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Map<String, Value>>(&t).ok())
        .unwrap_or_default();
    map.insert(HOTKEY_ID.into(), json!([key]));
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&map).unwrap_or_default() + "\n",
    )
    .map_err(|e| e.to_string())
}

fn voice_gate() -> f64 {
    std::env::var("VOICE_RMS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(150.0)
}

fn wav_data_offset(path: &Path) -> Option<u64> {
    use std::io::Read;
    let mut head = vec![0u8; 512];
    let n = std::fs::File::open(path).ok()?.read(&mut head).ok()?;
    head[..n]
        .windows(4)
        .position(|w| w == b"data")
        .map(|p| p as u64 + 8)
}

fn read_range(path: &Path, from: u64, len: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    if len == 0 {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn wav_bytes(pcm: &[u8]) -> Vec<u8> {
    let n = pcm.len() as u32;
    let mut w = Vec::with_capacity(44 + pcm.len());
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + n).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&16_000u32.to_le_bytes());
    w.extend_from_slice(&32_000u32.to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&n.to_le_bytes());
    w.extend_from_slice(pcm);
    w
}

fn level_of(mean: f64) -> usize {
    (((mean.max(1.0).ln() - 5.0) / 3.5 * 7.0).clamp(0.0, 7.0)) as usize
}

pub(crate) fn samples(b: &[u8]) -> impl Iterator<Item = i16> + '_ {
    (0..b.len() / 2).map(move |i| i16::from_le_bytes([b[i * 2], b[i * 2 + 1]]))
}

fn tail_mean(path: &Path) -> (u64, f64) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return (0, 0.0);
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len < 44 + 3200 {
        return (len, 0.0);
    }
    let mut buf = vec![0u8; 3200];
    if f.seek(SeekFrom::Start((len - 3200) & !1)).is_err() || f.read_exact(&mut buf).is_err() {
        return (len, 0.0);
    }
    let mean = samples(&buf).map(|s| f64::from(s).abs()).sum::<f64>() / 1600.0;
    (len, mean)
}

fn loud(path: &Path) -> bool {
    let gate = voice_gate();
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    if bytes.len() < 400 {
        return false;
    }
    let mut sum = 0u64;
    let mut n = 0u64;
    for s in samples(&bytes[44..]) {
        sum += s.unsigned_abs() as u64;
        n += 1;
    }
    n > 0 && (sum as f64 / n as f64) > gate
}

fn recorder_program() -> Option<&'static str> {
    #[cfg(windows)]
    if in_path("ffmpeg") {
        return Some("ffmpeg");
    }
    ["pw-record", "arecord", "sox"]
        .iter()
        .find(|r| in_path(r))
        .copied()
}

#[cfg(windows)]
fn dshow_devices() -> Vec<String> {
    let Ok(out) = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    text.lines()
        .filter(|l| l.contains("(audio)"))
        .filter_map(|l| {
            let rest = &l[l.find('"')? + 1..];
            Some(rest[..rest.rfind('"')?].to_string())
        })
        .collect()
}

#[cfg(windows)]
fn mic_device() -> Option<String> {
    if let Some(d) = read_config()["mic_device"]
        .as_str()
        .filter(|d| !d.trim().is_empty())
    {
        return Some(d.to_string());
    }
    let device = dshow_devices().into_iter().next()?;
    let _ = update_config(|c| c["mic_device"] = json!(device));
    Some(device)
}

fn recorder_cmd() -> Option<Command> {
    match recorder_program()? {
        "pw-record" => {
            let mut c = Command::new("pw-record");
            c.args(["--rate", "16000", "--channels", "1", "--format", "s16"]);
            Some(c)
        }
        "arecord" => {
            let mut c = Command::new("arecord");
            c.args(["-q", "-f", "S16_LE", "-r", "16000", "-c", "1"]);
            Some(c)
        }
        "sox" => {
            let mut c = Command::new("sox");
            c.args(["-q", "-d", "-r", "16000", "-c", "1", "-b", "16"]);
            #[cfg(windows)]
            c.env("AUDIODRIVER", "waveaudio");
            Some(c)
        }
        #[cfg(windows)]
        "ffmpeg" => {
            let dev = mic_device()?;
            let mut c = Command::new("ffmpeg");
            c.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "dshow",
                "-i",
                &format!("audio=\"{dev}\""),
                "-ar",
                "16000",
                "-ac",
                "1",
                "-f",
                "wav",
            ]);
            Some(c)
        }
        _ => None,
    }
}

fn have_recorder() -> bool {
    recorder_program().is_some()
}

fn no_recorder_line() -> String {
    if cfg!(windows) {
        "none \u{b7} install ffmpeg (winget install Gyan.FFmpeg) so the mic can be recorded".into()
    } else {
        "none \u{b7} install pipewire or alsa-utils".into()
    }
}

fn recorder_label() -> Option<String> {
    let program = recorder_program()?;
    #[cfg(windows)]
    if program == "ffmpeg" {
        return Some(match mic_device() {
            Some(d) => format!("ffmpeg dshow \u{b7} {d}"),
            None => "ffmpeg dshow \u{b7} no input device".to_string(),
        });
    }
    Some(program.to_string())
}

fn no_speaker_line() -> String {
    if cfg!(windows) {
        "none \u{b7} PowerShell with System.Speech was not found".into()
    } else {
        "none \u{b7} install espeak-ng".into()
    }
}

struct Capture {
    rec: Option<Child>,
    path: PathBuf,
    data_at: Option<u64>,
    voiced: bool,
    quiet: u32,
    gate: f64,
}

impl Capture {
    fn start(path: PathBuf) -> Result<Self, String> {
        let _ = std::fs::remove_file(&path);
        let mut cmd = recorder_cmd().ok_or_else(no_recorder_line)?;
        let rec = bound(
            cmd.arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .map_err(|_| "Recording failed".to_string())?;
        Ok(Capture {
            rec: Some(rec),
            path,
            data_at: None,
            voiced: false,
            quiet: 0,
            gate: voice_gate(),
        })
    }

    fn alive(&mut self) -> bool {
        matches!(self.rec.as_mut().map(Child::try_wait), Some(Ok(None)))
    }

    fn len(&self) -> u64 {
        std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0)
    }

    fn idle_len(&self) -> Option<u64> {
        (!self.voiced).then(|| self.len())
    }

    fn skip(&mut self) {
        self.data_at = Some(self.len().max(44) & !1);
        self.voiced = false;
        self.quiet = 0;
    }

    fn tick(&mut self) -> (usize, Option<Vec<u8>>) {
        let (len, mean) = tail_mean(&self.path);
        if self.data_at.is_none() {
            if len < 44 {
                return (0, None);
            }
            self.data_at = Some(wav_data_offset(&self.path).unwrap_or(44));
        }
        let at = self.data_at.unwrap_or(44);
        if mean > self.gate {
            self.voiced = true;
            self.quiet = 0;
        } else {
            self.quiet += 1;
        }
        let seg_len = len.saturating_sub(at) & !1;
        let mut seg = None;
        if (self.voiced && self.quiet >= 7 && seg_len >= 32_000) || seg_len >= 32_000 * 25 {
            seg = read_range(&self.path, at, seg_len);
            self.data_at = Some(at + seg_len);
            self.voiced = false;
        } else if !self.voiced && seg_len > 16_000 {
            self.data_at = Some(at + seg_len - 16_000);
        }
        (level_of(mean), seg)
    }

    fn stop(&mut self) {
        if let Some(mut rec) = self.rec.take() {
            let interrupted = !cfg!(windows)
                && Command::new("kill")
                    .args(["-INT", &rec.id().to_string()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
            if !interrupted {
                let _ = rec.kill();
            }
            let _ = rec.wait();
        }
    }

    fn rest(&mut self) -> Option<Vec<u8>> {
        self.stop();
        let at = self
            .data_at
            .unwrap_or_else(|| wav_data_offset(&self.path).unwrap_or(44));
        read_range(&self.path, at, self.len().saturating_sub(at) & !1).filter(|p| p.len() >= 3_200)
    }

    fn all(&mut self) -> Option<Vec<u8>> {
        self.data_at = None;
        self.rest()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_file(&self.path);
    }
}

fn whisper_bin() -> Option<String> {
    pick(&["whisper-cli", "whisper", "main", "whisper-cpp"])
}

fn whisper_model() -> Option<String> {
    let cfg = read_config();
    let explicit = std::env::var("VOICE_MODEL")
        .or_else(|_| std::env::var("WHISPER_MODEL"))
        .ok()
        .or_else(|| cfg["whisper_model"].as_str().map(str::to_string))
        .filter(|m| Path::new(m).is_file());
    if explicit.is_some() {
        return explicit;
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let dirs = [
        gray_home().join("voice").join("models"),
        home.join(".cache").join("whisper"),
        home.join("whisper.cpp").join("models"),
        home.join("src").join("whisper.cpp").join("models"),
        PathBuf::from("/usr/share/whisper.cpp/models"),
        PathBuf::from("/usr/local/share/whisper.cpp/models"),
    ];
    let prefer = [
        "base.en",
        "small.en",
        "base",
        "small",
        "tiny.en",
        "tiny",
        "medium.en",
        "medium",
    ];
    let mut found: Vec<(usize, PathBuf)> = Vec::new();
    for d in dirs {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(stem) = name
                .strip_prefix("ggml-")
                .and_then(|n| n.strip_suffix(".bin"))
            else {
                continue;
            };
            let rank = prefer
                .iter()
                .position(|p| *p == stem)
                .unwrap_or(prefer.len());
            found.push((rank, e.path()));
        }
    }
    found.sort_by_key(|(r, _)| *r);
    found.first().map(|(_, p)| p.display().to_string())
}

fn local_stt_problem() -> Option<String> {
    if whisper_bin().is_none() {
        Some("No whisper.cpp \u{b7} install whisper-cli".into())
    } else if whisper_model().is_none() {
        Some(MODEL_MISSING.into())
    } else {
        None
    }
}

fn stt_problem() -> Option<String> {
    stt_available(&stt_active()).map(|p| {
        if p.starts_with("No ") {
            format!("{p} \u{b7} add one in /voice")
        } else {
            p
        }
    })
}

fn ambient_problem() -> Option<String> {
    if !have_recorder() {
        return Some(no_recorder_line());
    }
    stt_problem()
}

fn download_model(mut progress: impl FnMut(u8)) -> Result<(), String> {
    let dir = gray_home().join("voice").join("models");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dest = dir.join(MODEL_FILE);
    let part = dir.join(format!("{MODEL_FILE}.part"));
    let mut child = Command::new("curl")
        .args(["-fsSL", "-o"])
        .arg(&part)
        .arg(MODEL_URL)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "No curl \u{b7} install curl".to_string())?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                let got = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
                progress((got * 100 / MODEL_BYTES).min(99) as u8);
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    if !status.success() {
        let _ = std::fs::remove_file(&part);
        return Err("Download failed \u{b7} check your connection".into());
    }
    std::fs::rename(&part, &dest).map_err(|e| e.to_string())
}

fn whisper_transcribe(wav: &Path) -> Result<String, String> {
    let bin = whisper_bin().ok_or("No whisper.cpp \u{b7} install whisper-cli")?;
    let model = whisper_model().ok_or(MODEL_MISSING)?;
    let out = Command::new(bin)
        .args(["-m", &model, "-f"])
        .arg(wav)
        .args(["-nt", "-np"])
        .output()
        .map_err(|e| format!("whisper: {e}"))?;
    if !out.status.success() {
        return Err("whisper failed".into());
    }
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let l = t.to_lowercase();
    if l.starts_with('[') && l.ends_with(']') {
        return Ok(String::new());
    }
    Ok(t)
}

fn split_status(stdout: &[u8]) -> (String, String) {
    let s = String::from_utf8_lossy(stdout);
    let mut parts = s.trim_end().rsplitn(2, '\n');
    let code = parts.next().unwrap_or("").trim().to_string();
    let body = parts.next().unwrap_or("").trim_end().to_string();
    (code, body)
}

fn reply_error(name: &str, code: &str, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body.trim_start())
        .ok()
        .and_then(|v| {
            ["/error/message", "/message", "/detail", "/error"]
                .iter()
                .find_map(|p| v.pointer(p).and_then(Value::as_str))
                .map(str::to_string)
        })
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| body.trim().chars().take(80).collect::<String>());
    if detail.is_empty() {
        return format!("{name} {code}");
    }
    format!("{name} {code} {detail}")
}

fn transcribe_groq(key: &str, wav: &Path) -> Result<String, String> {
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "90",
            "-w",
            "\n%{http_code}",
            "-K",
            "-",
            "-X",
            "POST",
            "https://api.groq.com/openai/v1/audio/transcriptions",
            "-F",
            &format!("file=@{}", wav.display()),
            "-F",
            "model=whisper-large-v3-turbo",
            "-F",
            "response_format=text",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    if let Some(mut si) = child.stdin.take() {
        let _ = writeln!(si, "header = \"Authorization: Bearer {key}\"");
    }
    let out = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    let (code, body) = split_status(&out.stdout);
    if !out.status.success() {
        return Err("Groq offline".into());
    }
    if !code.starts_with('2') {
        return Err(reply_error("Groq", &code, &body));
    }
    if body.starts_with('{') {
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        return match v["text"].as_str() {
            Some(t) => Ok(t.to_string()),
            None => Err(reply_error("Groq", &code, &body)),
        };
    }
    Ok(body)
}

fn transcribe_custom(e: &Value, wav: &Path) -> Result<String, String> {
    let name = custom_name(e, "Endpoint");
    let base = e["base_url"].as_str().unwrap_or("").trim_end_matches('/');
    if base.is_empty() {
        return Err(format!("{name} no base url"));
    }
    let url = format!("{base}/audio/transcriptions");
    let model = e["model"].as_str().unwrap_or("");
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "90",
            "-w",
            "\n%{http_code}",
            "-K",
            "-",
            "-X",
            "POST",
            &url,
            "-F",
            &format!("file=@{}", wav.display()),
            "-F",
            &format!("model={model}"),
            "-F",
            "response_format=text",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("curl: {err}"))?;
    if let Some(key) = e["key"].as_str().filter(|k| !k.is_empty()) {
        if let Some(mut si) = child.stdin.take() {
            let _ = writeln!(si, "header = \"Authorization: Bearer {key}\"");
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|err| format!("curl: {err}"))?;
    let (code, body) = split_status(&out.stdout);
    if !out.status.success() {
        return Err(format!("{name} offline"));
    }
    if !code.starts_with('2') {
        return Err(reply_error(&name, &code, &body));
    }
    if body.starts_with('{') {
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if let Some(t) = v["text"].as_str() {
            return Ok(t.to_string());
        }
        return Err(reply_error(&name, &code, &body));
    }
    if body.is_empty() {
        return Err(format!("{name} empty reply"));
    }
    Ok(body)
}

fn is_silence_hallucination(t: &str) -> bool {
    let norm: String = t
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .trim()
        .to_lowercase();
    matches!(
        norm.as_str(),
        "" | "you"
            | "thank you"
            | "thanks"
            | "thank you for watching"
            | "thanks for watching"
            | "bye"
            | "silence"
    )
}

const NOISE: &str = "heard only room noise";

fn stt_transcribe(wav: &Path) -> Result<String, String> {
    transcribe_with(&stt_active(), wav)
}

fn stt_providers() -> Vec<String> {
    let mut ids: Vec<String> = STT_NAMES.iter().map(|(n, _)| (*n).to_string()).collect();
    ids.extend(
        custom_list("stt")
            .iter()
            .filter_map(|e| e["id"].as_str().map(str::to_string)),
    );
    ids
}

fn stt_available(id: &str) -> Option<String> {
    match id {
        "deepgram" | "groq" if provider_key(id).is_none() => {
            Some(format!("No {} key", provider_label(id)))
        }
        "deepgram" | "groq" => None,
        other if custom_stt(other).is_some() => None,
        _ => local_stt_problem(),
    }
}

fn stt_provider_list() -> String {
    let active = stt_label_id();
    let rows: Vec<String> = stt_providers()
        .iter()
        .map(|id| {
            let mark = if *id == active {
                "\u{25cf}"
            } else {
                "\u{25cb}"
            };
            let state = match stt_available(id) {
                None => "ready".to_string(),
                Some(p) => p,
            };
            format!("{mark} {id} \u{b7} {} \u{b7} {state}", provider_label(id))
        })
        .collect();
    format!(
        "speech-to-text  {}\n{}\n\nswitch with /voice provider <id>",
        provider_label(&active),
        rows.join("\n")
    )
}

fn stt_choose(id: &str) -> Result<String, String> {
    let id = id.trim().to_lowercase();
    if id.is_empty() {
        return Ok(stt_provider_list());
    }
    if !stt_providers().contains(&id) {
        return Err(format!(
            "unknown provider {id} \u{b7} {}",
            stt_providers().join(", ")
        ));
    }
    update_config(|c| c["stt"] = json!(id))?;
    Ok(match stt_available(&id) {
        None => format!("\u{2713} speech-to-text: {}", provider_label(&id)),
        Some(p) => format!(
            "\u{2713} speech-to-text: {} \u{b7} {p}",
            provider_label(&id)
        ),
    })
}

fn is_wav(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 12];
    let Ok(n) = std::fs::File::open(path).and_then(|mut f| f.read(&mut head)) else {
        return false;
    };
    n >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE"
}

fn to_wav(src: &Path) -> Result<PathBuf, String> {
    if is_wav(src) {
        return Ok(src.to_path_buf());
    }
    if !in_path("ffmpeg") {
        return Err("no ffmpeg \u{b7} install it to transcribe compressed audio".into());
    }
    let out = std::env::temp_dir().join(format!(
        "voice-in-{}-{}.wav",
        std::process::id(),
        CONFIG_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(src)
        .args(["-ar", "16000", "-ac", "1"])
        .arg(&out)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    if !o.status.success() || !out.is_file() {
        let _ = std::fs::remove_file(&out);
        return Err("could not decode that audio".into());
    }
    Ok(out)
}

fn transcribe_file(path: &Path) -> Result<String, String> {
    transcribe_path(path, &stt_active())
}

fn transcribe_path(path: &Path, provider: &str) -> Result<String, String> {
    if !path.is_file() {
        return Err(format!("no such file: {}", path.display()));
    }
    if let Some(p) = stt_available(provider) {
        return Err(p);
    }
    let wav = to_wav(path)?;
    let r = transcribe_with(provider, &wav);
    if wav != path {
        let _ = std::fs::remove_file(&wav);
    }
    r
}

fn transcribe_with(id: &str, wav: &Path) -> Result<String, String> {
    let t = match id {
        "deepgram" => {
            cloud::deepgram_transcribe(&provider_key("deepgram").ok_or("No Deepgram key")?, wav)
        }
        "groq" => transcribe_groq(&provider_key("groq").ok_or("No Groq key")?, wav),
        other => match custom_stt(other) {
            Some(e) => transcribe_custom(&e, wav),
            None => whisper_transcribe(wav),
        },
    }?;
    let trimmed = t.trim();
    if trimmed.is_empty() {
        return Err(NOISE.into());
    }
    Ok(trimmed.to_string())
}

#[cfg(windows)]
fn input_label() -> Option<String> {
    mic_device()
}

#[cfg(not(windows))]
fn input_label() -> Option<String> {
    let out = Command::new("wpctl")
        .args(["inspect", "@DEFAULT_AUDIO_SOURCE@"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    ["node.description", "node.name"].iter().find_map(|want| {
        text.lines().find_map(|l| {
            let (k, v) = l.trim_start_matches([' ', '*']).split_once(" = ")?;
            (k == *want).then(|| v.trim_matches('"').to_string())
        })
    })
}

fn transcribe_pcm(pcm: &[u8], tag: &str) -> Result<String, String> {
    if samples(pcm).all(|s| s == 0) {
        return Err(match input_label() {
            Some(d) => format!("No signal from {d} \u{b7} switch the input device"),
            None => "No signal from the mic \u{b7} check the input device".into(),
        });
    }
    let wav = std::env::temp_dir().join(format!("{tag}-{}.wav", std::process::id()));
    std::fs::write(&wav, wav_bytes(pcm)).map_err(|e| e.to_string())?;
    let r = if loud(&wav) {
        stt_transcribe(&wav).and_then(|t| {
            if is_silence_hallucination(&t) {
                Err(NOISE.into())
            } else {
                Ok(t)
            }
        })
    } else {
        Err("too quiet".into())
    };
    let _ = std::fs::remove_file(&wav);
    r
}

enum TestEvent {
    Level(usize, u64),
    Transcribing,
}

fn test_mic(mut on: impl FnMut(TestEvent)) -> Result<Option<String>, String> {
    if !have_recorder() {
        return Err(no_recorder_line());
    }
    if let Some(p) = stt_problem() {
        return Err(p);
    }
    let mut cap = Capture::start(tmp("voice-test"))?;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(3) && cap.alive() {
        std::thread::sleep(Duration::from_millis(100));
        on(TestEvent::Level(
            level_of(tail_mean(&cap.path).1),
            t0.elapsed().as_millis() as u64,
        ));
    }
    let pcm = cap.all().ok_or("No mic input \u{b7} check the device")?;
    on(TestEvent::Transcribing);
    match transcribe_pcm(&pcm, "voice-test") {
        Ok(t) => Ok(Some(t)),
        Err(e) if e == NOISE => Ok(None),
        Err(e) if e == "too quiet" => Err("No sound \u{b7} check your mic".into()),
        Err(e) => Err(e),
    }
}

fn dictate_live(hold: bool, key: &str) -> Result<String, String> {
    use std::io::BufRead;
    let mut cap = Capture::start(tmp("voice-dictate"))?;
    enum KeyMsg {
        Down,
        Up,
        Stop,
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let msg = match line.trim() {
                "down" => KeyMsg::Down,
                "stop" => KeyMsg::Stop,
                _ => KeyMsg::Up,
            };
            if tx.send(msg).is_err() {
                return;
            }
        }
        let _ = tx.send(KeyMsg::Stop);
    });
    let key = key.to_lowercase();
    let hint = if hold {
        format!("release {key}")
    } else {
        format!("{key} stop")
    };
    let (seg_tx, seg_rx) = mpsc::channel::<Vec<u8>>();
    let worker = std::thread::spawn(move || {
        let mut all = String::new();
        let mut last_err = String::from("No speech heard");
        for (n, pcm) in seg_rx.into_iter().enumerate() {
            match transcribe_pcm(&pcm, &format!("voice-seg{n}")) {
                Ok(t) => {
                    if !all.is_empty() {
                        all.push(' ');
                    }
                    all.push_str(&t.replace(['\n', '\t'], " "));
                }
                Err(e) if e == "too quiet" || e == NOISE => {}
                Err(e) => last_err = e,
            }
        }
        if all.is_empty() {
            Err(last_err)
        } else {
            Ok(all)
        }
    });
    let start = Instant::now();
    let mut last_down = start;
    let mut levels: VecDeque<usize> = VecDeque::new();
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let mut stop = false;
        while let Ok(msg) = rx.try_recv() {
            let now = Instant::now();
            match msg {
                KeyMsg::Stop => stop = true,
                KeyMsg::Up => stop |= hold,
                KeyMsg::Down => {
                    if !hold
                        && now - start > Duration::from_millis(700)
                        && now - last_down > Duration::from_millis(150)
                    {
                        stop = true;
                    }
                    last_down = now;
                }
            }
        }
        if hold && last_down.elapsed() > Duration::from_millis(800) {
            stop = true;
        }
        if start.elapsed() > Duration::from_secs(600) || !cap.alive() {
            stop = true;
        }
        let (lvl, seg) = cap.tick();
        if let Some(pcm) = seg {
            let _ = seg_tx.send(pcm);
        }
        levels.push_back(lvl);
        if levels.len() > 7 {
            levels.pop_front();
        }
        let bars = [
            '\u{2581}', '\u{2582}', '\u{2583}', '\u{2584}', '\u{2585}', '\u{2586}', '\u{2587}',
            '\u{2588}',
        ];
        let mut meter: String = levels.iter().map(|&i| bars[i]).collect();
        while meter.chars().count() < 7 {
            meter.push(bars[0]);
        }
        let secs = start.elapsed().as_secs();
        eprintln!("\u{25cf} {}:{:02} {meter}\t{hint}", secs / 60, secs % 60);
        if stop {
            break;
        }
    }
    if let Some(pcm) = cap.rest() {
        let _ = seg_tx.send(pcm);
    }
    drop(seg_tx);
    eprintln!("Transcribing\u{2026}");
    worker
        .join()
        .unwrap_or_else(|_| Err("Transcriber crashed".into()))
}

fn listener(sh: Arc<Shared>) {
    let (seg_tx, seg_rx) = mpsc::channel::<Vec<u8>>();
    let sh2 = Arc::clone(&sh);
    std::thread::spawn(move || {
        for pcm in seg_rx {
            if let Ok(text) = transcribe_pcm(&pcm, "voice-ambient") {
                sh2.pump_q.lock().unwrap().push_back(text);
                sh2.cv.notify_one();
            }
        }
    });
    let mut cap: Option<Capture> = None;
    let mut warned = false;
    let mut last_speaking: Option<Instant> = None;
    let path = tmp("voice-ambient");
    while sh.enabled.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        if cap.as_mut().is_some_and(|c| !c.alive()) {
            cap = None;
        }
        if cap.is_none() {
            if let Some(p) = ambient_problem() {
                if !warned {
                    warned = true;
                    eprintln!("voice: {p}");
                }
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
            cap = Capture::start(path.clone()).ok();
            continue;
        }
        let c = cap.as_mut().expect("capture started");
        if speech::is_speaking() {
            last_speaking = Some(Instant::now());
        }
        if last_speaking.is_some_and(|t| t.elapsed() < Duration::from_millis(800)) {
            c.skip();
            continue;
        }
        let (_, seg) = c.tick();
        if let Some(pcm) = seg {
            let _ = seg_tx.send(pcm);
        }
        if c.idle_len().is_some_and(|l| l > 6_400_000) {
            cap = None;
        }
    }
    sh.listener_started.store(false, Ordering::Relaxed);
}

fn pump(sh: Arc<Shared>, out: Arc<Mutex<std::io::Stdout>>) {
    loop {
        let text = {
            let mut q = sh.pump_q.lock().unwrap();
            loop {
                if let Some(t) = q.pop_front() {
                    break t;
                }
                q = sh.cv.wait(q).unwrap();
            }
        };
        if sh.denied.load(Ordering::Relaxed) {
            sh.heard.lock().unwrap().push_back(text);
            continue;
        }
        let n = sh.seq.fetch_add(1, Ordering::Relaxed);
        let wid = format!("vc-{n}");
        sh.inflight
            .lock()
            .unwrap()
            .insert(wid.clone(), text.clone());
        let mut w = out.lock().unwrap();
        let _ = writeln!(
            w,
            "{}",
            json!({"id": wid, "method": "host/run",
            "params": {"prompt": format!("[voice] {text}")}})
        );
        let _ = w.flush();
    }
}

fn apply_listen(sh: &Arc<Shared>, on: bool) {
    sh.enabled.store(on, Ordering::Relaxed);
    if on && !sh.listener_started.swap(true, Ordering::Relaxed) {
        let sh2 = Arc::clone(sh);
        std::thread::spawn(move || listener(sh2));
    }
}

fn set_listen(sh: Option<&Arc<Shared>>, on: bool) -> Result<(), String> {
    if on {
        if let Some(p) = ambient_problem() {
            return Err(p);
        }
    }
    update_config(|c| c["listen"] = json!(on))?;
    if let Some(sh) = sh {
        apply_listen(sh, on);
    }
    Ok(())
}

fn voice_say(a: &Value) -> Result<String, String> {
    let text = a["text"].as_str().ok_or("text required")?;
    let spoke = speech::say(text, a["engine"].as_str(), a["rate"].as_u64())?;
    Ok(format!("spoke via {spoke}"))
}

fn voice_listen(a: &Value) -> Result<String, String> {
    let secs = a["seconds"].as_u64().unwrap_or(5).clamp(1, 60);
    if !have_recorder() {
        return Err(no_recorder_line());
    }
    if let Some(p) = stt_problem() {
        return Err(p);
    }
    let mut cap = Capture::start(tmp("voice-listen"))?;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(secs) && cap.alive() {
        std::thread::sleep(Duration::from_millis(100));
    }
    let pcm = cap.all().ok_or("No mic input \u{b7} check the device")?;
    transcribe_pcm(&pcm, "voice-listen")
}

fn voice_transcribe(a: &Value) -> Result<String, String> {
    let path = a["path"].as_str().ok_or("path required")?;
    match a["provider"].as_str().filter(|p| !p.trim().is_empty()) {
        Some(p) => transcribe_path(Path::new(path), &p.trim().to_lowercase()),
        None => transcribe_file(Path::new(path)),
    }
}

fn tool(name: &str, args: &Value) -> Value {
    let r = match name {
        "voice_say" => voice_say(args),
        "voice_listen" => voice_listen(args),
        "voice_transcribe" => voice_transcribe(args),
        t => Err(format!("unknown tool {t}")),
    };
    match r {
        Ok(c) => json!({"result": {"content": c}}),
        Err(e) => json!({"result": {"content": e, "is_error": true}}),
    }
}

fn key_label(key: &str) -> String {
    key.split('+')
        .map(|p| {
            let mut c = p.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        })
        .collect::<Vec<String>>()
        .join("+")
}

fn stt_label_id() -> String {
    let id = stt_active();
    if custom_stt(&id).is_some() {
        return id;
    }
    match id.as_str() {
        "local" | "deepgram" | "groq" => id,
        _ => "local".to_string(),
    }
}

fn provider_label(id: &str) -> String {
    if let Some((_, l)) = STT_NAMES.iter().find(|(n, _)| *n == id) {
        return (*l).to_string();
    }
    custom_stt(id)
        .and_then(|e| e["name"].as_str().map(str::to_string))
        .unwrap_or_else(|| id.to_string())
}

fn keys_state() -> String {
    ["groq", "deepgram", "fish"]
        .iter()
        .map(|id| {
            format!(
                "{id} {}",
                if provider_key(id).is_some() {
                    "\u{2713}"
                } else {
                    "\u{2717}"
                }
            )
        })
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

fn whisper_state() -> String {
    match (whisper_bin(), whisper_model()) {
        (Some(bin), Some(model)) => {
            let name = Path::new(&model)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or(model);
            format!("{name} \u{b7} {bin}")
        }
        (None, _) => "whisper.cpp not installed".into(),
        (Some(bin), None) => format!("{bin} \u{b7} no model yet (downloads on first dictation)"),
    }
}

fn speaker_line() -> String {
    let id = speech::tts_active();
    match id.as_str() {
        "deepgram" => return "Deepgram Aura".into(),
        "fish" => return "Fish Audio".into(),
        "local" => {}
        other => {
            if let Some(name) = custom_tts(other).as_ref().map(|e| custom_name(e, other)) {
                return name;
            }
        }
    }
    match speech::local_engine() {
        Some(e) if e == "windows" => "Windows voice (System.Speech)".into(),
        Some(e) => e,
        None => no_speaker_line(),
    }
}

fn status_text(verbose: bool) -> String {
    let id = stt_label_id();
    let stt = match stt_problem() {
        None => {
            let label = provider_label(&id);
            if id == "local" {
                format!("{label} (ready)")
            } else if custom_stt(&id).is_some() {
                label
            } else {
                format!("{label} (key saved)")
            }
        }
        Some(p) => format!("{} \u{b7} {p}", provider_label(&id)),
    };
    let mic = recorder_label().unwrap_or_else(no_recorder_line);
    let mut out = vec![
        format!("speech-to-text  {stt}"),
        format!("speaker         {}", speaker_line()),
        format!("microphone      {mic}"),
    ];
    if verbose {
        out.push(format!(
            "dictate key     {} \u{b7} {}",
            key_label(&hotkey()),
            if hold_to_talk() {
                "hold to talk"
            } else {
                "toggle"
            }
        ));
        out.push(format!(
            "ambient listen  {}",
            if read_config()["listen"].as_bool().unwrap_or(false) {
                "on"
            } else {
                "off"
            }
        ));
        out.push(format!(
            "read answers    {}",
            if speech::read_answers() { "on" } else { "off" }
        ));
        out.push(format!("whisper         {}", whisper_state()));
        out.push(format!("keys            {}", keys_state()));
        out.push(format!("config          {}", config_path().display()));
    }
    out.join("\n")
}

fn pick_stt() -> Option<&'static str> {
    if provider_key("groq").is_some() {
        return Some("groq");
    }
    if provider_key("deepgram").is_some() {
        return Some("deepgram");
    }
    if whisper_bin().is_some() {
        return Some("local");
    }
    None
}

fn setup_text() -> String {
    migrate();
    let picked = pick_stt();
    let saved = update_config(|c| {
        if c["stt"].is_null() {
            if let Some(id) = picked {
                c["stt"] = json!(id);
            }
        }
        if c["tts"].is_null() {
            c["tts"] = json!("local");
        }
        if c["read_answers"].is_null() {
            c["read_answers"] = json!(false);
        }
    });
    let ready = stt_problem().is_none() && have_recorder() && speech::local_engine().is_some();
    let mut out = vec![
        if ready {
            "\u{2713} Voice ready".to_string()
        } else {
            "\u{2717} Voice is not ready on this machine yet".to_string()
        },
        status_text(false),
    ];
    if let Err(e) = saved {
        out.push(format!("\u{2717} {e}"));
    }
    if stt_problem().is_some() {
        out.push(format!(
            "fix  paste a key: echo KEY | gray voice key groq{}",
            if whisper_bin().is_none() || whisper_model().is_none() {
                " (or run /voice and pick whisper.cpp)"
            } else {
                ""
            }
        ));
    }
    if !have_recorder() {
        out.push(format!("fix  {}", no_recorder_line()));
    }
    if speech::local_engine().is_none() && speech::tts_active() == "local" {
        out.push(format!("fix  {}", no_speaker_line()));
    }
    out.push("check it  gray voice test".to_string());
    out.join("\n")
}

fn save_key(id: &str, key: &str) -> Result<String, String> {
    let id = id.trim().to_lowercase();
    if !STT_NAMES.iter().any(|(n, _)| *n == id) && id != "fish" {
        return Err(format!(
            "unknown provider {id} \u{b7} use groq, deepgram, fish or local"
        ));
    }
    if key.trim().is_empty() {
        return Err("empty key \u{b7} echo KEY | gray voice key groq".into());
    }
    let select = read_config()["stt"].is_null() && id != "local" && id != "fish";
    update_config(|c| {
        c["keys"][&id] = json!(key.trim());
        if select {
            c["stt"] = json!(id);
        }
    })?;
    let label = if id == "fish" {
        "Fish Audio".to_string()
    } else {
        provider_label(&id)
    };
    Ok(if select {
        format!("\u{2713} {label} key saved \u{b7} speech-to-text: {label}")
    } else {
        format!("\u{2713} {label} key saved")
    })
}

fn usage() -> String {
    [
        "voice \u{2014} speech in and out for gray",
        "",
        "start here   gray voice setup",
        "with a key   echo KEY | gray voice key groq",
        "",
        "gray voice status [--verbose]   what is set up and what is missing",
        "gray voice test                 record 3s and transcribe it",
        "gray voice dictate [secs]       type what you say into the prompt",
        "gray voice say TEXT             speak it",
        "gray voice on | off             ambient listening",
        "gray voice provider [id]        list or switch speech-to-text",
        "gray voice transcribe PATH      transcribe an audio file",
        "gray voice                      the /voice screen",
    ]
    .join("\n")
}

fn test_line() -> String {
    match test_mic(|_| {}) {
        Ok(Some(t)) => format!("\u{2713} Ready \u{b7} \u{201c}{t}\u{201d}"),
        Ok(None) => "\u{2713} Ready".into(),
        Err(e) => format!("\u{2717} {e}"),
    }
}

fn command_run(sh: &Arc<Shared>, params: &Value) -> Value {
    let argv: Vec<&str> = params["argv"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let text = match argv.as_slice() {
        [] => return json!({"result": {"terminal": ["page", "--gray-modal"]}}),
        ["on"] => match set_listen(Some(sh), true) {
            Ok(()) => "Ambient on".to_string(),
            Err(e) => format!("\u{2717} {e}"),
        },
        ["off"] => match set_listen(Some(sh), false) {
            Ok(()) => "Ambient off".to_string(),
            Err(e) => format!("\u{2717} {e}"),
        },
        ["say", rest @ ..] if !rest.is_empty() => match speech::say(&rest.join(" "), None, None) {
            Ok(_) => String::new(),
            Err(e) => format!("\u{2717} {e}"),
        },
        ["test"] => test_line(),
        ["provider"] => stt_provider_list(),
        ["provider", id] => match stt_choose(id) {
            Ok(t) => t,
            Err(e) => format!("\u{2717} {e}"),
        },
        ["transcribe", path] => match transcribe_file(Path::new(path)) {
            Ok(t) => t,
            Err(e) => format!("\u{2717} {e}"),
        },
        ["status"] => status_text(false),
        ["status", "--verbose"] | ["status", "-v"] => status_text(true),
        ["setup"] => setup_text(),
        ["key", id] => match save_key(id, "") {
            Ok(t) => t,
            Err(e) => format!("\u{2717} {e} \u{b7} paste the key in /voice"),
        },
        _ => "/voice [setup|status [--verbose]|on|off|test|provider [id]|transcribe PATH|say TEXT]"
            .to_string(),
    };
    json!({"result": {"text": text}})
}

fn sidecar() -> std::io::Result<()> {
    migrate();
    let env_on = std::env::var("VOICE_LISTEN")
        .map(|v| v != "0" && !v.is_empty())
        .unwrap_or(false);
    let sh = Arc::new(Shared {
        enabled: AtomicBool::new(false),
        pump_q: Mutex::new(VecDeque::new()),
        cv: Condvar::new(),
        heard: Mutex::new(VecDeque::new()),
        inflight: Mutex::new(HashMap::new()),
        denied: AtomicBool::new(false),
        seq: AtomicU64::new(0),
        listener_started: AtomicBool::new(false),
    });
    let out = Arc::new(Mutex::new(std::io::stdout()));
    {
        let (sh2, out2) = (Arc::clone(&sh), Arc::clone(&out));
        std::thread::spawn(move || pump(sh2, out2));
    }
    {
        let sh2 = Arc::clone(&sh);
        std::thread::spawn(move || loop {
            let want = env_on || read_config()["listen"].as_bool().unwrap_or(false);
            if want != sh2.enabled.load(Ordering::Relaxed) {
                apply_listen(&sh2, want);
            } else if want && !sh2.listener_started.load(Ordering::Relaxed) {
                apply_listen(&sh2, true);
            }
            std::thread::sleep(Duration::from_secs(2));
        });
    }
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("method").is_none() {
            if let Some(id) = v["id"].as_str() {
                if let Some(text) = sh.inflight.lock().unwrap().remove(id) {
                    if v.get("error").is_some() {
                        sh.denied.store(true, Ordering::Relaxed);
                        sh.heard.lock().unwrap().push_back(text);
                    }
                }
            }
            continue;
        }
        let method = v["method"].as_str().unwrap_or("");
        match v.get("id").cloned() {
            None if method == "plugin/shutdown" => {
                sh.enabled.store(false, Ordering::Relaxed);
                return Ok(());
            }
            None => {}
            Some(id) => {
                if method == "tool/call" || method == "command/run" {
                    let (sh2, out2) = (Arc::clone(&sh), Arc::clone(&out));
                    let params = v["params"].clone();
                    let name = params["name"].as_str().unwrap_or("").to_string();
                    let is_command = method == "command/run";
                    std::thread::spawn(move || {
                        let mut r = if is_command {
                            command_run(&sh2, &params)
                        } else {
                            tool(&name, &params["args"])
                        };
                        r["id"] = id;
                        let mut w = out2.lock().unwrap();
                        let _ = writeln!(w, "{r}");
                        let _ = w.flush();
                    });
                    continue;
                }
                let reply = match method {
                    "plugin/manifest" => json!({"id": id, "result": manifest()}),
                    "prompt/context" => {
                        let heard: Vec<String> = sh.heard.lock().unwrap().drain(..).collect();
                        let text = if heard.is_empty() {
                            String::new()
                        } else {
                            format!("Voice messages from the user: {}", heard.join(" | "))
                        };
                        json!({"id": id, "result": {"text": text}})
                    }
                    other => json!({"id": id, "error": {"code": -32601,
                        "message": format!("method not found: {other}")}}),
                };
                let mut w = out.lock().unwrap();
                writeln!(w, "{reply}")?;
                w.flush()?;
            }
        }
    }
    sh.enabled.store(false, Ordering::Relaxed);
    Ok(())
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<String> = match args.first().map(String::as_str) {
        Some(NAME) => args[1..].to_vec(),
        _ => args,
    };
    match args.first().map(String::as_str) {
        Some("manifest") => println!("{}", manifest()),
        Some("sidecar") => {
            let _ = sidecar();
        }
        Some("page") => {
            migrate();
            if let Err(e) = page::run() {
                fail(&e);
            }
        }
        Some("test") => {
            migrate();
            println!("{}", test_line());
        }
        Some("status") => {
            migrate();
            println!(
                "{}",
                status_text(args.iter().any(|a| a == "--verbose" || a == "-v"))
            );
        }
        Some("setup") => println!("{}", setup_text()),
        Some("key") => {
            migrate();
            let Some(id) = args.get(1) else {
                fail("usage: echo KEY | gray voice key groq");
            };
            let mut key = String::new();
            if std::io::stdin().read_to_string(&mut key).is_err() {
                fail("could not read the key from stdin");
            }
            match save_key(id, &key) {
                Ok(t) => println!("{t}"),
                Err(e) => fail(&e),
            }
        }
        Some("help" | "-h" | "--help") => println!("{}", usage()),
        Some("on") | Some("off") => {
            migrate();
            let on = args[0] == "on";
            match set_listen(None, on) {
                Ok(()) => println!("Ambient {}", if on { "on" } else { "off" }),
                Err(e) => fail(&e),
            }
        }
        Some("provider") => {
            migrate();
            match stt_choose(args.get(1).map(String::as_str).unwrap_or("")) {
                Ok(t) => println!("{t}"),
                Err(e) => fail(&e),
            }
        }
        Some("transcribe") => {
            migrate();
            let Some(path) = args.get(1) else {
                fail("usage: gray voice transcribe PATH");
            };
            match transcribe_file(Path::new(path)) {
                Ok(t) => println!("{t}"),
                Err(e) => fail(&e),
            }
        }
        Some("say") => {
            migrate();
            if let Err(e) = speech::say(&args[1..].join(" "), None, None) {
                fail(&e);
            }
        }
        Some("speak-answer") => {
            if let Err(e) = speech::speak_answer() {
                fail(&e);
            }
        }
        Some("dictate") => {
            migrate();
            if let Some(p) = ambient_problem() {
                fail(&p);
            }
            match args.get(1).and_then(|s| s.parse::<u64>().ok()) {
                Some(n) => match voice_listen(&json!({"seconds": n})) {
                    Ok(t) => println!("{t}"),
                    Err(e) => fail(&e),
                },
                None => match dictate_live(hold_to_talk(), &key_label(&hotkey())) {
                    Ok(t) => println!("{t}"),
                    Err(e) => fail(&e),
                },
            }
        }
        _ => {
            if args.is_empty() && !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                let _ = sidecar();
                return;
            }
            fail(&usage());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::in_dirs;
    use std::path::PathBuf;

    fn dir_with(tag: &str, files: &[&str]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voice-bin-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("temp dir");
        for f in files {
            std::fs::write(d.join(f), b"").expect("write");
        }
        d
    }

    #[test]
    fn a_control_panel_applet_is_not_whisper() {
        // PATHEXT carries `.CPL` (and `.MSC`, `.VBS`, …), so appending every
        // extension it lists made `main` resolve to C:\WINDOWS\system32\main.cpl
        // and the plugin believe whisper.cpp was installed.
        let system32 = dir_with("sys", &["main.cpl", "main.CPL", "whisper-cli.CPL"]);
        assert!(!in_dirs("main", std::slice::from_ref(&system32)));
        assert!(!in_dirs("whisper-cli", &[system32]));
    }

    #[test]
    #[cfg(windows)]
    fn a_real_executable_on_the_path_is_found() {
        let bin = dir_with("bin", &["whisper-cli.exe", "whisper-cpp.bat"]);
        assert!(in_dirs("whisper-cli", std::slice::from_ref(&bin)));
        assert!(in_dirs("whisper-cpp", &[bin]));
    }
}

#[cfg(test)]
mod config_tests {
    use super::update_config;
    use serde_json::json;

    #[test]
    fn saving_the_config_keeps_the_file_and_the_keys_it_had() {
        // Point gray_home() at a scratch directory so the real one is untouched.
        let home = std::env::temp_dir().join(format!("voice-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join("voice");
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("config.json");
        std::env::set_var("GRAY_HOME", &home);

        let before = json!({"whisper_model": "ggml-tiny.en.bin", "keys": {"groq": "k"}});
        std::fs::write(&path, before.to_string()).expect("seed");

        update_config(|c| c["migrated"] = json!(true)).expect("save");

        let text = std::fs::read_to_string(&path).expect("read back");
        let after: serde_json::Value = serde_json::from_str(&text).expect("parse");
        // A save must not empty the file: opening it a second time to truncate
        // fails on Windows once the first handle holds the lock, which wiped
        // every setting on the next run.
        assert!(text.len() > 2, "config was truncated to {text:?}");
        assert_eq!(after["whisper_model"], "ggml-tiny.en.bin");
        assert_eq!(after["keys"]["groq"], "k");
        assert_eq!(after["migrated"], true);
    }
}
