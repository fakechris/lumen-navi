//! Daemon and intake configuration — media-first Observe defaults.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("parse: {0}")]
    Parse(#[from] toml::de::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub data_dir: PathBuf,
    pub sources: SourcesConfig,
    pub capture: CaptureConfig,
    pub privacy: PrivacyConfig,
    pub retention: RetentionConfig,
    #[serde(default)]
    pub ocr: OcrConfig,
    #[serde(default)]
    pub api: ApiConfig,
    #[serde(default)]
    pub browser: BrowserConfig,
    #[serde(default)]
    pub audio: AudioConfig,
    #[serde(default)]
    pub asr: AsrConfig,
    #[serde(default)]
    pub ax: AxConfig,
    #[serde(default)]
    pub input: InputConfig,
    #[serde(default)]
    pub assistant: AssistantConfig,
    #[serde(default)]
    pub agents: AgentsConfig,
    #[serde(default)]
    pub shortcuts: ShortcutsConfig,
}

/// Selection-popup assistant (desktop 划词弹窗) — OpenAI-compatible chat LLM.
///
/// Text is sent to the configured endpoint **only** on explicit user action
/// (translate / ask) from the popup; never during capture.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AssistantConfig {
    /// Master switch for the assistant feature.
    pub enabled: bool,
    /// Show popup automatically after mouse text selection.
    pub popup_enabled: bool,
    /// Provider preset id from the LLM catalog (e.g. "deepseek", "glm",
    /// "anthropic"). "custom" (default) means the user hand-filled base_url.
    pub provider_id: String,
    /// "cn" or "global" — picks the endpoint for dual-region providers.
    pub region: String,
    /// OpenAI-compatible base URL (…/v1). Used when provider_id == "custom";
    /// for preset providers the catalog endpoint wins.
    pub base_url: String,
    /// Bearer token (env `LUMEN_NAVI_LLM_API_KEY` / `OPENAI_API_KEY` overrides).
    pub api_key: String,
    /// Chat model id, e.g. `gpt-4o-mini`, `deepseek-chat`, `qwen-plus`.
    pub model: String,
    /// Translate target language, e.g. `中文`, `English`.
    pub target_lang: String,
    /// Selection text is truncated beyond this many chars before sending.
    pub max_selection_chars: usize,
    /// HTTP request timeout (connect + read).
    pub timeout_ms: u64,
    /// When AX exposes no selection (canvas editors, GPU terminals), grab it
    /// via simulated ⌘C with full pasteboard save/restore.
    pub clipboard_fallback: bool,
    /// Attach the latest screen OCR as <attached-screen-ocr> context on Ask.
    pub context_screen: bool,
    /// Attach recent 15-min history cards as <attached-history-slot> context
    /// on Ask (matching the origin app when known).
    pub context_history: bool,
}

impl Default for AssistantConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            popup_enabled: false,
            provider_id: "custom".into(),
            region: "cn".into(),
            base_url: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4o-mini".into(),
            target_lang: "中文".into(),
            max_selection_chars: 4_000,
            timeout_ms: 120_000,
            context_screen: true,
            context_history: true,
            clipboard_fallback: true,
        }
    }
}

/// Local CLI agent templates (ProcessAgentRunner). Disabled by default — the
/// user opts in per agent. Commands embed the Atat-style sandbox discipline
/// (`--safe-mode` / `--sandbox read-only` / `--ephemeral` / read-only tool
/// whitelists) so a spawned agent cannot write or prompt mid-run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentsConfig {
    pub templates: Vec<AgentTemplate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTemplate {
    /// Stable id referenced by the popup ("claude", "codex", …).
    pub id: String,
    /// UI label.
    pub label: String,
    /// Command line; must contain `{prompt}` (validated before spawn).
    /// Split on whitespace — quote-free argv only.
    pub command: String,
    /// Off by default; user opts in.
    pub enabled: bool,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            templates: vec![
                AgentTemplate {
                    id: "claude".into(),
                    label: "Claude Code（本地 CLI）".into(),
                    command: "claude --safe-mode --no-session-persistence \
                              --permission-mode dontAsk --tools Read Glob Grep \
                              -p --output-format text {prompt}"
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                    enabled: false,
                },
                AgentTemplate {
                    id: "codex".into(),
                    label: "Codex（本地 CLI）".into(),
                    command: "codex exec --skip-git-repo-check --ephemeral \
                              --sandbox read-only --ignore-user-config \
                              --ignore-rules {prompt}"
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                    enabled: false,
                },
            ],
        }
    }
}

impl AssistantConfig {
    /// Effective API key: env override then config.
    pub fn effective_api_key(&self) -> String {
        if let Ok(k) = std::env::var("LUMEN_NAVI_LLM_API_KEY") {
            if !k.is_empty() {
                return k;
            }
        }
        if let Ok(k) = std::env::var("OPENAI_API_KEY") {
            if !k.is_empty() {
                return k;
            }
        }
        self.api_key.clone()
    }
}

/// Microphone intake (S3). Enable flag is `sources.audio`.
///
/// Timing defaults align with the product reference path: **16 kHz mono**,
/// short capture windows for VAD; voiced windows are merged into ASR trunks
/// (same family as Lumen ASR / native 16 kHz capture — dictation product stays
/// separate).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// `continuous` | `session`
    pub mode: String,
    /// Target / preferred sample rate (16_000 product default).
    pub sample_rate: u32,
    pub channels: u16,
    /// Capture quantum used by the VAD/trunk state machine (500ms default).
    pub chunk_ms: u64,
    /// Hard cap: never emit a single chunk longer than this (ms).
    pub max_chunk_ms: u64,
    pub queue_capacity: usize,
    /// 0 = run until stop; >0 = finite chunks (smoke).
    pub ticks: u64,
    /// End a voice trunk after this much trailing silence (1.2s default).
    pub session_silence_ms: u64,
    /// Maximum duration of one merged voice trunk (12s default).
    pub trunk_max_ms: u64,
    /// Audio padding retained around a detected voice trunk (300ms default).
    pub trunk_padding_ms: u64,
    /// Force-close an open session after this duration (10 min).
    pub max_session_ms: u64,
    /// Energy VAD threshold (RMS of float samples in [-1, 1]).
    pub vad_rms_threshold: f32,
    /// Drop chunks below VAD threshold — default on: storing ambient silence
    /// only floods the timeline and wastes ASR work.
    pub drop_silent_chunks: bool,
    /// Reject / skip chunks larger than this after WAV encode.
    pub max_audio_bytes: u64,
    /// Empty = system default input device.
    pub device: String,
    /// Enqueue `transcribe_audio` jobs after each stored chunk.
    pub enqueue_transcribe: bool,
    /// Capture system/loopback audio (ScreenCaptureKit). **Not implemented yet** —
    /// reserved flag for P1; mic path remains default.
    pub system_audio: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            mode: "continuous".into(),
            sample_rate: 16_000,
            channels: 1,
            chunk_ms: 500,
            max_chunk_ms: 30_000,
            queue_capacity: 8,
            ticks: 0,
            session_silence_ms: 1_200,
            trunk_max_ms: 12_000,
            trunk_padding_ms: 300,
            max_session_ms: 600_000,
            vad_rms_threshold: 0.01,
            drop_silent_chunks: true,
            max_audio_bytes: 8 * 1024 * 1024,
            device: String::new(),
            enqueue_transcribe: true,
            system_audio: false,
        }
    }
}

impl AudioConfig {
    pub fn is_session_mode(&self) -> bool {
        self.mode.eq_ignore_ascii_case("session")
    }

    /// Effective mic open chunk length (clamped by max_chunk_ms).
    pub fn effective_chunk_ms(&self) -> u64 {
        self.chunk_ms.clamp(200, self.max_chunk_ms.max(200))
    }
}

/// Background Observe ASR (enrichment), not dictation.
/// Dictation remains https://github.com/fakechris/lumen-asr .
///
/// Engines (shared `lumen-asr-engine` crate from lumen-suite):
/// - `sensevoice` — local sherpa-onnx SenseVoice (**default**)
/// - `whisper` — local sherpa-onnx Whisper
/// - `speech` — macOS Speech.framework
/// - `openai_audio` / `qwen` — OpenAI-compatible HTTP (e.g. Qwen ASR 0.8B)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AsrConfig {
    pub enabled: bool,
    /// `sensevoice` | `whisper` | `speech` | `openai_audio` | `qwen`
    pub engine: String,
    /// Shared Lumen cluster models root (sensevoice/whisper install + scan).
    /// Empty = `LUMEN_MODELS_DIR`, else the platform default:
    /// `~/Library/Application Support/Lumen/models` (macOS) or
    /// `%LOCALAPPDATA%\Lumen\models` (Windows).
    /// All Lumen apps (navi, asr, …) should share this so models download once.
    pub models_root: String,
    /// Specific engine model directory. Empty = auto under `models_root` / discovery.
    /// User may point at any ready folder (shared, legacy, or custom).
    pub model_dir: String,
    /// BCP-47 locale (Speech / language hints), e.g. `zh-CN`, `en-US`.
    pub locale: String,
    /// If preferred engine is not ready, fall back to macOS Speech.
    pub fallback_speech: bool,
    /// OpenAI-compatible base URL (…/v1). Required for `openai_audio` / `qwen`.
    pub http_base_url: String,
    /// Bearer token for HTTP ASR (env `LUMEN_NAVI_ASR_API_KEY` overrides if set).
    pub http_api_key: String,
    /// Remote model id, e.g. `whisper-1`, `qwen3-asr-0.8b`, `qwen-audio-asr`.
    pub http_model: String,
    /// Label written into `transcript.v1.engine` for HTTP path (empty = auto).
    pub http_engine_label: String,
    pub poll_interval_ms: u64,
    pub batch_size: usize,
    pub max_attempts: u32,
    pub retry_base_ms: u64,
    pub retry_max_ms: u64,
    pub timeout_ms: u64,
    pub stale_running_ms: u64,
    pub max_audio_bytes: u64,
    pub max_text_chars: u64,
    pub shutdown_drain_ms: u64,
}

impl Default for AsrConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            engine: "sensevoice".into(),
            models_root: String::new(),
            model_dir: String::new(),
            locale: "zh-CN".into(),
            fallback_speech: true,
            http_base_url: String::new(),
            http_api_key: String::new(),
            http_model: "qwen3-asr-0.8b".into(),
            http_engine_label: String::new(),
            poll_interval_ms: 1_500,
            batch_size: 1,
            max_attempts: 5,
            retry_base_ms: 2_000,
            retry_max_ms: 60_000,
            timeout_ms: 120_000,
            stale_running_ms: 300_000,
            max_audio_bytes: 8 * 1024 * 1024,
            max_text_chars: 200_000,
            shutdown_drain_ms: 30_000,
        }
    }
}

impl AsrConfig {
    /// Normalized engine name (lowercase).
    pub fn engine_name(&self) -> &str {
        self.engine.trim()
    }

    /// Shared cluster models root if configured; `None` → engine default resolution.
    pub fn models_root_path(&self) -> Option<std::path::PathBuf> {
        let t = self.models_root.trim();
        if !t.is_empty() {
            return Some(std::path::PathBuf::from(t));
        }
        // `None` lets the shared lumen-models crate pick the cluster default,
        // which is correct on macOS. Its non-macOS fallback is `~/.lumen/models`,
        // so Windows names the Local AppData root explicitly to stay in the same
        // shared location Lumen ASR downloads into.
        #[cfg(target_os = "windows")]
        {
            if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
                return Some(std::path::PathBuf::from(local).join("Lumen").join("models"));
            }
        }
        None
    }

    /// Effective API key: env override then config.
    pub fn effective_http_api_key(&self) -> String {
        if let Ok(k) = std::env::var("LUMEN_NAVI_ASR_API_KEY") {
            if !k.is_empty() {
                return k;
            }
        }
        if let Ok(k) = std::env::var("OPENAI_API_KEY") {
            if !k.is_empty() {
                return k;
            }
        }
        self.http_api_key.clone()
    }
}

/// Local control API (loopback HTTP).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiConfig {
    /// Serve control plane while daemon is running.
    pub enabled: bool,
    /// Bind address. Default loopback only.
    pub bind: String,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind: "127.0.0.1:7420".into(),
        }
    }
}

/// Local browser-extension intake. Content is off until hosts are explicitly allowed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    /// Shared secret expected in `Authorization: Bearer ...` on loopback ingest.
    pub ingest_token: String,
    /// Hosts allowed to send Readability Markdown. Empty means metadata only.
    pub content_allow_hosts: Vec<String>,
    /// Hosts rejected before any browser observation is persisted.
    pub excluded_hosts: Vec<String>,
    pub max_batch_size: usize,
    pub max_artifact_bytes: usize,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            ingest_token: String::new(),
            content_allow_hosts: Vec::new(),
            excluded_hosts: vec![
                "mail.google.com".into(),
                "outlook.office.com".into(),
                "slack.com".into(),
                "discord.com".into(),
                "web.whatsapp.com".into(),
                "web.telegram.org".into(),
            ],
            max_batch_size: 100,
            max_artifact_bytes: 2 * 1024 * 1024,
        }
    }
}

impl BrowserConfig {
    pub fn effective_ingest_token(&self) -> String {
        std::env::var("LUMEN_NAVI_BROWSER_TOKEN")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| self.ingest_token.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SourcesConfig {
    pub screen: bool,
    pub audio: bool,
    pub video: bool,
    pub browser: bool,
}

impl Default for SourcesConfig {
    fn default() -> Self {
        Self {
            screen: true,
            audio: true,
            video: false,
            browser: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub screen_interval_ms: u64,
    pub screen_dedup_window_ms: u64,
    pub screen_max_edge: u32,
    pub screen_ticks: u64,
    pub probe_scale: u32,
    pub visual_change_threshold: f64,
    pub debounce_default_ms: u64,
    pub debounce_churn_ms: u64,
    pub same_app_min_ms: u64,
    pub idle_session_ms: u64,
    pub queue_capacity: usize,
    pub focus_poll_ms: u64,
    pub displays: String,
    pub encode: String,
    pub jpeg_quality: u8,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            screen_interval_ms: 3_000,
            screen_dedup_window_ms: 5_000,
            screen_max_edge: 1440,
            screen_ticks: 0,
            probe_scale: 6,
            visual_change_threshold: 0.05,
            debounce_default_ms: 1_000,
            debounce_churn_ms: 3_000,
            same_app_min_ms: 10_000,
            idle_session_ms: 300_000,
            queue_capacity: 8,
            focus_poll_ms: 500,
            displays: "all".into(),
            encode: "jpeg".into(),
            jpeg_quality: 65,
        }
    }
}

impl CaptureConfig {
    pub fn all_displays(&self) -> bool {
        !self.displays.eq_ignore_ascii_case("main")
    }

    pub fn use_jpeg(&self) -> bool {
        self.encode.eq_ignore_ascii_case("jpeg")
    }

    pub fn use_webp(&self) -> bool {
        self.encode.eq_ignore_ascii_case("webp")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacyConfig {
    pub paused: bool,
    pub closed_eyes: bool,
    /// Bundle IDs that must never produce Observe facts (screen or HID).
    #[serde(default)]
    pub app_blocklist: Vec<String>,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            paused: false,
            closed_eyes: false,
            app_blocklist: Vec::new(),
        }
    }
}

impl PrivacyConfig {
    pub fn blocks_bundle(&self, bundle_id: Option<&str>) -> bool {
        let Some(id) = bundle_id else {
            return false;
        };
        self.app_blocklist.iter().any(|b| b == id)
    }
}

/// Hard Observe gate evaluated before any screen / HID write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyGate {
    Allow,
    Paused,
    ClosedEyes,
    Locked,
    AppBlocklist,
    FrontmostUnknown,
}

impl PolicyGate {
    pub fn allows(self) -> bool {
        matches!(self, Self::Allow)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Paused => "paused",
            Self::ClosedEyes => "closed_eyes",
            Self::Locked => "locked",
            Self::AppBlocklist => "app_blocklist",
            Self::FrontmostUnknown => "frontmost_unknown",
        }
    }

    /// Order: pause → closed_eyes → lock → unknown frontmost (if a blocklist
    /// exists) → bundle blocklist.
    pub fn evaluate(
        paused: bool,
        closed_eyes: bool,
        locked: bool,
        privacy: &PrivacyConfig,
        bundle_id: Option<&str>,
        frontmost_known: bool,
    ) -> Self {
        if paused || privacy.paused {
            return Self::Paused;
        }
        if closed_eyes || privacy.closed_eyes {
            return Self::ClosedEyes;
        }
        if locked {
            return Self::Locked;
        }
        if !frontmost_known && !privacy.app_blocklist.is_empty() {
            return Self::FrontmostUnknown;
        }
        if privacy.blocks_bundle(bundle_id) {
            return Self::AppBlocklist;
        }
        Self::Allow
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionConfig {
    pub max_blob_mb: u64,
    pub wipe_on_request: bool,
    /// Maximum age in days for raw screenshot blobs (0 = keep indefinitely). Default: 30 days.
    pub screenshot_retention_days: u32,
    /// Maximum age in hours for completed/skipped job rows (0 = keep indefinitely). Default: 24 hours.
    pub jobs_retention_hours: u32,
    /// Whether automatic background maintenance and rolling pruning are enabled. Default: true.
    pub auto_prune: bool,
    /// Hard cap for the whole data directory (blobs + database + caches), in MB.
    /// When exceeded, maintenance trims oldest media first, then old metadata.
    /// 0 = unlimited. Default: 0.
    pub max_total_mb: u64,
    /// Deep metadata pruning never touches events younger than this many days,
    /// so recent history stays fully searchable even under a tight total cap.
    /// 0 = no floor. Default: 7 days.
    pub metadata_min_age_days: u32,
    /// Maximum age in days for raw activity heartbeat samples and the
    /// heartbeat-derived `activity_segments` rows (0 = keep indefinitely).
    ///
    /// The activity source emits a heartbeat every few seconds, so a day of
    /// use adds tens of thousands of rows. Default: 14 days.
    pub activity_samples_retention_days: u32,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            max_blob_mb: 20_480,
            wipe_on_request: true,
            screenshot_retention_days: 30,
            jobs_retention_hours: 24,
            auto_prune: true,
            max_total_mb: 0,
            metadata_min_age_days: 7,
            activity_samples_retention_days: 14,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OcrConfig {
    pub enabled: bool,
    pub languages: Vec<String>,
    pub poll_interval_ms: u64,
    pub batch_size: usize,
    pub include_boxes: bool,
    /// Only run layout OCR when accurate text is empty (default true — cheaper).
    pub boxes_when_empty_only: bool,
    pub max_attempts: u32,
    pub retry_base_ms: u64,
    pub retry_max_ms: u64,
    pub timeout_ms: u64,
    /// Diagnostic only: disables native crash isolation. Defaults to false.
    pub diagnostic_in_process_fallback: bool,
    pub circuit_failure_threshold: u64,
    pub circuit_cooldown_ms: u64,
    pub stale_running_ms: u64,
    pub max_image_bytes: u64,
    pub max_text_chars: u64,
    pub shutdown_drain_ms: u64,
}

impl Default for OcrConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            languages: vec!["zh-Hans".into(), "en-US".into()],
            poll_interval_ms: 1_500,
            batch_size: 2,
            include_boxes: true,
            boxes_when_empty_only: true,
            max_attempts: 5,
            retry_base_ms: 2_000,
            retry_max_ms: 60_000,
            timeout_ms: 90_000,
            diagnostic_in_process_fallback: false,
            circuit_failure_threshold: 3,
            circuit_cooldown_ms: 60_000,
            stale_running_ms: 300_000,
            max_image_bytes: 25 * 1024 * 1024,
            max_text_chars: 500_000,
            shutdown_drain_ms: 30_000,
        }
    }
}

/// AX (Accessibility) tree capture — deep text extraction from app UI for
/// recall/search. Runs alongside OCR as an async worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AxConfig {
    pub enabled: bool,
    pub max_depth: u32,
    pub max_nodes: u32,
    pub walk_timeout_ms: u64,
    pub element_timeout_ms: u64,
    pub max_text_chars: u64,
    pub poll_interval_ms: u64,
    pub batch_size: usize,
    pub max_attempts: u32,
    pub retry_base_ms: u64,
    pub retry_max_ms: u64,
    pub stale_running_ms: u64,
    pub shutdown_drain_ms: u64,
}

impl Default for AxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_depth: 30,
            max_nodes: 3000,
            walk_timeout_ms: 200,
            element_timeout_ms: 150,
            max_text_chars: 50_000,
            poll_interval_ms: 1_500,
            batch_size: 2,
            max_attempts: 3,
            retry_base_ms: 2_000,
            retry_max_ms: 60_000,
            stale_running_ms: 300_000,
            shutdown_drain_ms: 30_000,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("data"),
            sources: SourcesConfig {
                screen: true,
                audio: true,
                video: false,
                browser: false,
            },
            capture: CaptureConfig::default(),
            privacy: PrivacyConfig::default(),
            retention: RetentionConfig::default(),
            ocr: OcrConfig::default(),
            api: ApiConfig::default(),
            browser: BrowserConfig::default(),
            audio: AudioConfig::default(),
            asr: AsrConfig::default(),
            assistant: AssistantConfig::default(),
            agents: AgentsConfig::default(),
            ax: AxConfig::default(),
            input: InputConfig::default(),
            shortcuts: ShortcutsConfig::default(),
        }
    }
}

/// Input event counting for the roast feature. Records only behavioral keys
/// (Delete/Tab/Esc/arrows) + shortcut combos (Cmd+C/V/X/Z) + click counts —
/// never keystroke content. Requires Input Monitoring TCC (opt-in).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    pub enabled: bool,
    /// How often to flush counters as an `input.stats.v1` event (seconds).
    pub flush_interval_s: u64,
    /// Persist discrete click / shortcut / text / drag events (Observe).
    pub observe_interactions: bool,
    /// Include coalesced typed text on `keyboard.text_input.v1`.
    pub record_text: bool,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            flush_interval_s: 300, // 5 minutes
            observe_interactions: false,
            record_text: false,
        }
    }
}

/// Desktop-shell global shortcuts (tauri global-shortcut accelerator syntax).
/// Daemon-independent: these live in the shell process only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutsConfig {
    /// Global accelerator for the quick composer (e.g. "Alt+Space",
    /// "CommandOrControl+Shift+P"). Empty string disables the shortcut.
    pub composer: String,
}

impl Default for ShortcutsConfig {
    fn default() -> Self {
        Self {
            composer: "Alt+Space".into(),
        }
    }
}

impl Config {
    pub fn load_or_default(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&raw)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_ocr_config_keeps_native_fallback_disabled() {
        let old: Config = toml::from_str("[ocr]\ntimeout_ms = 1234\n").unwrap();
        assert_eq!(old.ocr.timeout_ms, 1234);
        assert!(!old.ocr.diagnostic_in_process_fallback);
        assert_eq!(old.ocr.circuit_failure_threshold, 3);
        let diagnostic: Config =
            toml::from_str("[ocr]\ndiagnostic_in_process_fallback = true\n").unwrap();
        assert!(diagnostic.ocr.diagnostic_in_process_fallback);
    }

    #[test]
    fn defaults_product_observe() {
        let c = Config::default();
        assert!(c.sources.screen);
        assert!(!c.privacy.closed_eyes);
        assert_eq!(c.capture.probe_scale, 6);
        assert!(c.ocr.enabled);
        assert_eq!(c.ocr.batch_size, 2);
        assert!(c.ocr.boxes_when_empty_only);
        assert!(c.api.enabled);
        assert_eq!(c.api.bind, "127.0.0.1:7420");
        assert!(c.sources.audio);
        assert_eq!(c.audio.sample_rate, 16_000);
        assert_eq!(c.audio.chunk_ms, 500);
        assert_eq!(c.audio.trunk_max_ms, 12_000);
        assert_eq!(c.audio.trunk_padding_ms, 300);
        assert!(c.audio.device.is_empty());
        assert_eq!(c.audio.session_silence_ms, 1_200);
        assert_eq!(c.audio.max_session_ms, 600_000);
        assert!(c.audio.enqueue_transcribe);
        assert!(c.audio.drop_silent_chunks);
        assert!(!c.audio.is_session_mode());
        assert!(c.asr.enabled);
        assert_eq!(c.asr.locale, "zh-CN");
        assert_eq!(c.asr.engine, "sensevoice");
        assert!(c.asr.fallback_speech);
        assert!(!c.assistant.enabled);
        assert!(!c.assistant.popup_enabled);
        assert_eq!(c.assistant.model, "gpt-4o-mini");
    }

    #[test]
    fn asr_model_selection_survives_toml_roundtrip() {
        let mut config = Config::default();
        config.asr.engine = "whisper".into();
        config.asr.model_dir = "/models/custom-whisper".into();

        let encoded = toml::to_string_pretty(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();

        assert_eq!(decoded.asr.engine, "whisper");
        assert_eq!(decoded.asr.model_dir, "/models/custom-whisper");
    }

    #[test]
    fn shortcuts_default_and_roundtrip() {
        // Default keeps the historical Alt+Space so existing installs are stable.
        assert_eq!(Config::default().shortcuts.composer, "Alt+Space");

        let mut config = Config::default();
        config.shortcuts.composer = "CommandOrControl+Shift+P".into();
        let encoded = toml::to_string_pretty(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.shortcuts.composer, "CommandOrControl+Shift+P");

        // Empty string = explicitly disabled, and must survive a roundtrip too.
        config.shortcuts.composer = String::new();
        let encoded = toml::to_string_pretty(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.shortcuts.composer, "");

        // A config file without a [shortcuts] section falls back to the default.
        let legacy = toml::from_str::<Config>("").unwrap();
        assert_eq!(legacy.shortcuts.composer, "Alt+Space");
    }

    #[test]
    fn audio_device_selection_survives_toml_roundtrip() {
        let mut config = Config::default();
        config.audio.device = "USB Microphone".into();

        let encoded = toml::to_string_pretty(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();

        assert_eq!(decoded.audio.device, "USB Microphone");
    }

    #[test]
    fn assistant_config_survives_toml_roundtrip() {
        let mut config = Config::default();
        config.assistant.enabled = true;
        config.assistant.popup_enabled = true;
        config.assistant.base_url = "https://api.deepseek.com/v1".into();
        config.assistant.model = "deepseek-chat".into();
        config.assistant.target_lang = "English".into();

        let encoded = toml::to_string_pretty(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();

        assert!(decoded.assistant.enabled);
        assert!(decoded.assistant.popup_enabled);
        assert_eq!(decoded.assistant.base_url, "https://api.deepseek.com/v1");
        assert_eq!(decoded.assistant.model, "deepseek-chat");
        assert_eq!(decoded.assistant.target_lang, "English");
    }

    #[test]
    fn browser_ingest_is_disabled_until_a_token_is_configured() {
        let config = Config::default();
        assert!(!config.sources.browser);
        assert!(config.browser.effective_ingest_token().is_empty());
        assert!(config.browser.content_allow_hosts.is_empty());
    }

    #[test]
    fn browser_privacy_lists_survive_toml_roundtrip() {
        let mut config = Config::default();
        config.sources.browser = true;
        config.browser.ingest_token = "fixture-token".into();
        config.browser.content_allow_hosts = vec!["example.test".into()];
        config.browser.excluded_hosts = vec!["private.example.test".into()];

        let encoded = toml::to_string_pretty(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();

        assert!(decoded.sources.browser);
        assert_eq!(decoded.browser.ingest_token, "fixture-token");
        assert_eq!(decoded.browser.content_allow_hosts, vec!["example.test"]);
        assert_eq!(decoded.browser.excluded_hosts, vec!["private.example.test"]);
    }

    #[test]
    fn policy_gate_order_is_pause_then_eyes_then_lock_then_blocklist() {
        let mut privacy = PrivacyConfig::default();
        assert_eq!(
            PolicyGate::evaluate(true, false, false, &privacy, Some("a.b"), true),
            PolicyGate::Paused
        );
        assert_eq!(
            PolicyGate::evaluate(false, true, true, &privacy, Some("a.b"), true),
            PolicyGate::ClosedEyes
        );
        assert_eq!(
            PolicyGate::evaluate(false, false, true, &privacy, Some("a.b"), true),
            PolicyGate::Locked
        );
        privacy.app_blocklist = vec!["com.secret".into()];
        assert_eq!(
            PolicyGate::evaluate(false, false, false, &privacy, None, false),
            PolicyGate::FrontmostUnknown
        );
        assert_eq!(
            PolicyGate::evaluate(false, false, false, &privacy, Some("com.secret"), true),
            PolicyGate::AppBlocklist
        );
        assert!(PolicyGate::evaluate(false, false, false, &privacy, Some("ok"), true).allows());
    }
}
