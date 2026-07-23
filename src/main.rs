use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod ui;

use ui::{
    build_ui_render_options, clear_progress_area, conversion_percent, draw_compact_frame,
    format_final_summary, open_output_command_for, parse_ffmpeg_out_time_ms,
    parse_ffmpeg_progress_end, parse_ffmpeg_speed, parse_pf_progress_line, print_event_line,
    push_log_line, yt_dlp_progress_args, ProgressState, TerminalGuard, UiEvent, UiRenderOptions,
};

const MAX_TITLE_CHARS: usize = 150;
const DEFAULT_OUTPUT_DIR: &str = "downloads";
const DEFAULT_RETRIES: u32 = 3;
const MAX_RETRIES: u32 = 10;
const MAX_JOBS: usize = 8;
const MAX_CONCURRENT_FRAGMENTS: usize = 8;
const MAX_FFMPEG_THREADS: usize = 16;
const FALLBACK_LOGICAL_CPUS: usize = 4;
const MAX_NETWORK_CONCURRENCY_SOFT: usize = 24;
const MAX_NETWORK_CONCURRENCY_HARD: usize = 32;
const STDERR_TRUNCATE_CHARS: usize = 800;
const MIN_DENO_VERSION: (u32, u32, u32) = (2, 3, 0);
const LOG_BUFFER_CAPACITY: usize = 40;
const PROGRESS_REDRAW_MS: u64 = 150;
const PROGRESS_BAR_WIDTH: usize = 24;
const PF_PROGRESS_PREFIX: &str = "PF_PROGRESS|";
static STEM_SEQUENCE: AtomicU64 = AtomicU64::new(1);

const HELP: &str = "\
PlaylistForge (auto_download_ytb_playlist) — download YouTube media as MP3 or MP4

Usage:
  auto_download_ytb_playlist
  auto_download_ytb_playlist [OPTIONS] <URL>

Sans argument :
  lance l’assistant interactif.

Avec arguments :
  utilise le mode CLI.

Arguments:
  <URL>                  Single video URL or playlist URL

Options:
  --format mp3|mp4       Output format (default: mp3)
  --quality VALUE        Quality for the selected format
                         MP3: 128k, 192k, 256k, 320k (default: 320k)
                         MP4: 480p, 720p, 1080p, 1440p, 2160p, best
                         (default: 1080p)
  --output PATH          Output root directory (default: downloads)
  --retries N            Extra yt-dlp attempts after the first (0-10,
                         default: 3). Total attempts = N + 1.
                         Progressive delays: 1s, 2s, 4s, then 8s max.
                         yt-dlp itself uses --retries 1 / --fragment-retries 1
                         on downloads so Rust owns the global retry budget.
  --performance MODE     Concurrency profile (default: auto).
                         auto      detect CPUs and pick a balanced setup
                         safe      minimal CPU/network load
                         balanced  fixed compromise scaled by CPU count
                         fast      higher concurrency, still hard-capped
                         Manual --jobs / --concurrent-fragments /
                         --ffmpeg-threads always override the profile.
                         Network and YouTube may still limit throughput;
                         fast does not guarantee a speedup.
  --jobs N               Parallel playlist workers (1-8). Overrides the
                         profile for jobs only. Ignored for single-video URLs.
  --concurrent-fragments N
                         yt-dlp DASH/HLS fragment parallelism per download
                         (1-8). Overrides the profile for fragments only.
                         Applied only to media downloads, not probes.
  --ffmpeg-threads N     FFmpeg -threads for MP3 encoding only (1-16).
                         Overrides the profile for threads only. Does not
                         force MP4 re-encode.
  --logs MODE            Console presentation (default: compact).
                         compact   progress bar + concise status lines
                         verbose   inherit yt-dlp/FFmpeg terminal output
  --verbose              Alias for `--logs verbose`
  --no-color             Disable ANSI colors and in-place redraw
  --open-output          Open the output folder when finished (CLI default: off)
  --no-open-output       Do not open the output folder (default for CLI)
  --use-system-certs     Use the system certificate store instead of
                         yt-dlp’s certifi bundle (--compat-options
                         no-certifi). Useful with a local, corporate, or
                         otherwise special TLS environment. TLS stays
                         verified. Not enabled by default.
  -h, --help             Show this help

Examples:
  auto_download_ytb_playlist
  auto_download_ytb_playlist \"URL\"
  auto_download_ytb_playlist --format mp4 --quality 1080p \"URL\"
  auto_download_ytb_playlist --performance safe \"URL\"
  auto_download_ytb_playlist --performance fast \"URL_PLAYLIST\"
  auto_download_ytb_playlist --performance auto --jobs 4 \"URL_PLAYLIST\"
  auto_download_ytb_playlist --logs verbose --open-output \"URL\"
  auto_download_ytb_playlist --use-system-certs \"URL_PLAYLIST\"
  auto_download_ytb_playlist --output \"media\" --use-system-certs \"URL_PLAYLIST\"

Output layout:
  Video    : <output>/<title> [<id>] [<requested-quality>].mp3|.mp4
  Playlist : <output>/<playlist-title> [<playlist-id>]/
               <NN> - <title> [<id>] [<requested-quality>].mp3|.mp4
  Temp     : <output>/.tmp/ (unique stems, removed after success)

Notes:
  The quality suffix is the requested variant (e.g. 1080p), not always the
  exact delivered resolution. Older files without a quality suffix are not
  treated as matches and may be re-downloaded once.
  Playlist timing sums can exceed wall-clock time because workers run in
  parallel; wall time is measured around the full playlist run.
  Autoconfiguration is local and deterministic: no network speed test,
  disk benchmark, or GPU/CUDA detection.
  In a portable package, yt-dlp, FFmpeg, and Deno next to this binary are
  preferred over PATH. When available, Deno 2.3.0 or newer handles YouTube's
  JavaScript challenges and is passed explicitly to every network operation.
  A Cargo-built binary can continue without Deno with reduced reliability.
  Colors follow the terminal: disabled when stdout is not a TTY, when
  `--no-color` is set, or when the NO_COLOR environment variable is set.

Playlist exit status: non-zero if any entry failed after the full run.
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogMode {
    Compact,
    Verbose,
}

impl LogMode {
    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "compact" => Ok(Self::Compact),
            "verbose" => Ok(Self::Verbose),
            other => Err(format!(
                "invalid --logs value `{other}` (expected compact or verbose)"
            )),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Verbose => "logs détaillés",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Mp3,
    Mp4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioQuality {
    K128,
    K192,
    K256,
    K320,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoQuality {
    P480,
    P720,
    P1080,
    P1440,
    P2160,
    Best,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PerformanceProfile {
    Auto,
    Safe,
    Balanced,
    Fast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PerformanceValues {
    jobs: usize,
    concurrent_fragments: usize,
    ffmpeg_threads: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RequestedPerformance {
    profile: PerformanceProfile,
    jobs: Option<usize>,
    concurrent_fragments: Option<usize>,
    ffmpeg_threads: Option<usize>,
    retries: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedPerformance {
    logical_cpus: usize,
    jobs: usize,
    concurrent_fragments: usize,
    ffmpeg_threads: usize,
    retries: u32,
    profile: PerformanceProfile,
    jobs_manual: bool,
    fragments_manual: bool,
    threads_manual: bool,
    adjustments: Vec<String>,
    network_warning: Option<&'static str>,
    cpu_warning: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Config {
    url: String,
    output_dir: PathBuf,
    format: OutputFormat,
    audio_quality: Option<AudioQuality>,
    video_quality: Option<VideoQuality>,
    use_system_certs: bool,
    log_mode: LogMode,
    open_output: bool,
    no_color: bool,
    is_interactive: bool,
    requested: RequestedPerformance,
    resolved: ResolvedPerformance,
    tools: Option<ExternalTools>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolSource {
    Portable,
    Path,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetOs {
    Windows,
    Linux,
    MacOs,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetArch {
    X86_64,
    Aarch64,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolKind {
    YtDlp,
    Ffmpeg,
    Ffprobe,
    Deno,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedTool {
    path: PathBuf,
    source: ToolSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExternalTools {
    yt_dlp: ResolvedTool,
    ffmpeg: ResolvedTool,
    ffprobe: Option<ResolvedTool>,
    deno: Option<ResolvedTool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalToolKind {
    Missing,
    File,
    Directory,
    Other,
}

struct VideoMetadata {
    id: String,
    title: String,
    duration_seconds: Option<f64>,
}

struct PlaylistMetadata {
    id: String,
    title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlaylistEntry {
    index: usize,
    id: String,
    url: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProcessingTimings {
    metadata: Duration,
    download: Duration,
    conversion: Duration,
    total: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProcessStatus {
    Downloaded(PathBuf),
    Skipped(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessResult {
    status: ProcessStatus,
    timings: ProcessingTimings,
}

#[derive(Debug)]
struct EntryResult {
    index: usize,
    video_id: String,
    outcome: Result<ProcessResult, String>,
}

#[derive(Debug)]
enum CliAction {
    Help,
    Run(Box<Config>),
}

#[derive(Debug, PartialEq, Eq)]
enum InteractiveOutcome {
    Launch(Box<Config>),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YesNoAnswer {
    Yes,
    No,
    Invalid,
}

struct PlaylistSummary {
    downloaded: usize,
    skipped: usize,
    failed: usize,
    failures: Vec<(usize, String, String)>,
    timings_sum: ProcessingTimings,
}

trait PromptSource {
    fn read_line(&mut self, prompt: &str) -> Result<String, String>;
}

struct StdinPrompt;

impl PromptSource for StdinPrompt {
    fn read_line(&mut self, prompt: &str) -> Result<String, String> {
        prompt_line(prompt)
    }
}

impl AudioQuality {
    fn label(&self) -> &'static str {
        match self {
            Self::K128 => "128k",
            Self::K192 => "192k",
            Self::K256 => "256k",
            Self::K320 => "320k",
        }
    }

    fn as_bitrate(self) -> &'static str {
        self.label()
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "128k" => Ok(Self::K128),
            "192k" => Ok(Self::K192),
            "256k" => Ok(Self::K256),
            "320k" => Ok(Self::K320),
            other => Err(format!(
                "invalid MP3 quality `{other}` (expected 128k, 192k, 256k, or 320k)"
            )),
        }
    }
}

impl VideoQuality {
    fn label(&self) -> &'static str {
        match self {
            Self::P480 => "480p",
            Self::P720 => "720p",
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
            Self::P2160 => "2160p",
            Self::Best => "best",
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "480p" => Ok(Self::P480),
            "720p" => Ok(Self::P720),
            "1080p" => Ok(Self::P1080),
            "1440p" => Ok(Self::P1440),
            "2160p" => Ok(Self::P2160),
            "best" => Ok(Self::Best),
            other => Err(format!(
                "invalid MP4 quality `{other}` \
(expected 480p, 720p, 1080p, 1440p, 2160p, or best)"
            )),
        }
    }
}

impl OutputFormat {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "mp3" => Ok(Self::Mp3),
            "mp4" => Ok(Self::Mp4),
            other => Err(format!("invalid format `{other}` (expected mp3 or mp4)")),
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Mp4 => "mp4",
        }
    }
}

impl PerformanceProfile {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Self::Auto),
            "safe" => Ok(Self::Safe),
            "balanced" => Ok(Self::Balanced),
            "fast" => Ok(Self::Fast),
            other => Err(format!(
                "invalid --performance value `{other}` \
(expected auto, safe, balanced, or fast)"
            )),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Safe => "safe",
            Self::Balanced => "balanced",
            Self::Fast => "fast",
        }
    }
}

impl Config {
    fn resolved_audio_quality(&self) -> AudioQuality {
        self.audio_quality.unwrap_or(AudioQuality::K320)
    }

    fn resolved_video_quality(&self) -> VideoQuality {
        self.video_quality.unwrap_or(VideoQuality::P1080)
    }

    fn requested_quality_label(&self) -> &'static str {
        match self.format {
            OutputFormat::Mp3 => self.resolved_audio_quality().label(),
            OutputFormat::Mp4 => self.resolved_video_quality().label(),
        }
    }

    fn tmp_dir(&self) -> PathBuf {
        self.output_dir.join(".tmp")
    }

    fn jobs(&self) -> usize {
        self.resolved.jobs
    }

    fn concurrent_fragments(&self) -> usize {
        self.resolved.concurrent_fragments
    }

    fn ffmpeg_threads(&self) -> usize {
        self.resolved.ffmpeg_threads
    }

    fn retries(&self) -> u32 {
        self.resolved.retries
    }

    fn tools(&self) -> Result<&ExternalTools, String> {
        self.tools
            .as_ref()
            .ok_or_else(|| "internal error: external tools were not resolved".into())
    }
}

fn mp4_format_selector(quality: VideoQuality) -> &'static str {
    match quality {
        VideoQuality::P480 => "bestvideo[height<=480]+bestaudio/best[height<=480]",
        VideoQuality::P720 => "bestvideo[height<=720]+bestaudio/best[height<=720]",
        VideoQuality::P1080 => "bestvideo[height<=1080]+bestaudio/best[height<=1080]",
        VideoQuality::P1440 => "bestvideo[height<=1440]+bestaudio/best[height<=1440]",
        VideoQuality::P2160 => "bestvideo[height<=2160]+bestaudio/best[height<=2160]",
        VideoQuality::Best => "bestvideo+bestaudio/best",
    }
}

fn yt_dlp_command(tools: &ExternalTools, use_system_certs: bool) -> Command {
    let mut command = Command::new(&tools.yt_dlp.path);
    if let Some(deno) = &tools.deno {
        command.args([
            "--js-runtimes",
            &format!("deno:{}", deno.path.to_string_lossy()),
        ]);
    }
    if use_system_certs {
        command.args(["--compat-options", "no-certifi"]);
    }
    command
}

fn ffmpeg_command(tools: &ExternalTools) -> Command {
    Command::new(&tools.ffmpeg.path)
}

fn tool_source_label(source: ToolSource) -> &'static str {
    match source {
        ToolSource::Portable => "portable",
        ToolSource::Path => "PATH",
    }
}

fn parse_target_os(os: &str) -> TargetOs {
    match os {
        "windows" => TargetOs::Windows,
        "linux" => TargetOs::Linux,
        "macos" => TargetOs::MacOs,
        _ => TargetOs::Other,
    }
}

fn parse_target_arch(arch: &str) -> TargetArch {
    match arch {
        "x86_64" => TargetArch::X86_64,
        "aarch64" => TargetArch::Aarch64,
        _ => TargetArch::Other,
    }
}

fn current_target_os() -> TargetOs {
    parse_target_os(std::env::consts::OS)
}

fn current_target_arch() -> TargetArch {
    parse_target_arch(std::env::consts::ARCH)
}

fn executable_filename(os: TargetOs, tool: ToolKind) -> &'static str {
    match (os, tool) {
        (TargetOs::Windows, ToolKind::YtDlp) => "yt-dlp.exe",
        (TargetOs::Windows, ToolKind::Ffmpeg) => "ffmpeg.exe",
        (TargetOs::Windows, ToolKind::Ffprobe) => "ffprobe.exe",
        (TargetOs::Windows, ToolKind::Deno) => "deno.exe",
        (_, ToolKind::YtDlp) => "yt-dlp",
        (_, ToolKind::Ffmpeg) => "ffmpeg",
        (_, ToolKind::Ffprobe) => "ffprobe",
        (_, ToolKind::Deno) => "deno",
    }
}

fn path_command_name(tool: ToolKind) -> &'static str {
    match tool {
        ToolKind::YtDlp => "yt-dlp",
        ToolKind::Ffmpeg => "ffmpeg",
        ToolKind::Ffprobe => "ffprobe",
        ToolKind::Deno => "deno",
    }
}

fn platform_label(os: TargetOs, arch: TargetArch) -> String {
    let os_label = match os {
        TargetOs::Windows => "windows",
        TargetOs::Linux => "linux",
        TargetOs::MacOs => "macos",
        TargetOs::Other => "unknown-os",
    };
    let arch_label = match arch {
        TargetArch::X86_64 => "x86_64",
        TargetArch::Aarch64 => "aarch64",
        TargetArch::Other => "unknown-arch",
    };
    format!("{os_label}-{arch_label}")
}

fn directory_of_executable(exe_path: &Path) -> Result<PathBuf, String> {
    match exe_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Ok(parent.to_path_buf()),
        _ => Err(format!(
            "cannot determine directory of executable `{}`",
            exe_path.display()
        )),
    }
}

fn classify_local_tool_kind(path: &Path) -> LocalToolKind {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => LocalToolKind::File,
        Ok(metadata) if metadata.is_dir() => LocalToolKind::Directory,
        Ok(_) => LocalToolKind::Other,
        Err(_) => LocalToolKind::Missing,
    }
}

fn select_resolved_tool(
    local_path: PathBuf,
    local_kind: LocalToolKind,
    path_command: &str,
) -> Result<ResolvedTool, String> {
    match local_kind {
        LocalToolKind::File => Ok(ResolvedTool {
            path: local_path,
            source: ToolSource::Portable,
        }),
        LocalToolKind::Directory => Err(format!(
            "local tool path `{}` is a directory, expected a file",
            local_path.display()
        )),
        LocalToolKind::Missing | LocalToolKind::Other => Ok(ResolvedTool {
            path: PathBuf::from(path_command),
            source: ToolSource::Path,
        }),
    }
}

fn resolve_tool(
    executable_dir: &Path,
    local_filename: &str,
    path_command: &str,
) -> Result<ResolvedTool, String> {
    let local_path = executable_dir.join(local_filename);
    let kind = classify_local_tool_kind(&local_path);
    select_resolved_tool(local_path, kind, path_command)
}

fn resolve_optional_local_tool(
    executable_dir: &Path,
    local_filename: &str,
) -> Option<ResolvedTool> {
    let local_path = executable_dir.join(local_filename);
    match classify_local_tool_kind(&local_path) {
        LocalToolKind::File => Some(ResolvedTool {
            path: local_path,
            source: ToolSource::Portable,
        }),
        _ => None,
    }
}

fn resolve_external_tools_for_os(
    executable_dir: &Path,
    os: TargetOs,
) -> Result<ExternalTools, String> {
    let yt_name = executable_filename(os, ToolKind::YtDlp);
    let ffmpeg_name = executable_filename(os, ToolKind::Ffmpeg);
    let ffprobe_name = executable_filename(os, ToolKind::Ffprobe);
    let deno_name = executable_filename(os, ToolKind::Deno);
    Ok(ExternalTools {
        yt_dlp: resolve_tool(executable_dir, yt_name, path_command_name(ToolKind::YtDlp))?,
        ffmpeg: resolve_tool(
            executable_dir,
            ffmpeg_name,
            path_command_name(ToolKind::Ffmpeg),
        )?,
        ffprobe: resolve_optional_local_tool(executable_dir, ffprobe_name),
        deno: Some(resolve_tool(
            executable_dir,
            deno_name,
            path_command_name(ToolKind::Deno),
        )?),
    })
}

fn resolve_external_tools_from(executable_dir: &Path) -> Result<ExternalTools, String> {
    resolve_external_tools_for_os(executable_dir, current_target_os())
}

fn resolve_external_tools() -> Result<ExternalTools, String> {
    let exe =
        env::current_exe().map_err(|error| format!("cannot locate current executable: {error}"))?;
    let dir = directory_of_executable(&exe)?;
    resolve_external_tools_from(&dir)
}

fn print_external_tools(tools: &ExternalTools) {
    println!(
        "Platform: {}",
        platform_label(current_target_os(), current_target_arch())
    );
    println!("External tools");
    println!(
        "yt-dlp: {} (source: {})",
        tools.yt_dlp.path.display(),
        tool_source_label(tools.yt_dlp.source)
    );
    println!(
        "FFmpeg: {} (source: {})",
        tools.ffmpeg.path.display(),
        tool_source_label(tools.ffmpeg.source)
    );
    if let Some(ffprobe) = &tools.ffprobe {
        println!(
            "ffprobe: {} (source: {})",
            ffprobe.path.display(),
            tool_source_label(ffprobe.source)
        );
    }
}

fn max_attempts(retries: u32) -> u32 {
    retries.saturating_add(1)
}

fn retry_delay_secs_after_attempt(failed_attempt: u32) -> u64 {
    match failed_attempt {
        0 | 1 => 1,
        2 => 2,
        3 => 4,
        _ => 8,
    }
}

fn truncate_message(message: &str) -> String {
    let trimmed = message.trim();
    let count = trimmed.chars().count();
    if count <= STDERR_TRUNCATE_CHARS {
        trimmed.to_string()
    } else {
        let truncated: String = trimmed.chars().take(STDERR_TRUNCATE_CHARS).collect();
        format!("{truncated}…")
    }
}

fn with_retry<T, F, S>(
    description: &str,
    retries: u32,
    mut sleep_fn: S,
    quiet: bool,
    mut attempt_fn: F,
) -> Result<T, String>
where
    F: FnMut(u32) -> Result<T, String>,
    S: FnMut(u64),
{
    let attempts = max_attempts(retries);
    let mut last_error = String::from("unknown error");

    for attempt in 1..=attempts {
        match attempt_fn(attempt) {
            Ok(value) => return Ok(value),
            Err(error) => {
                last_error = truncate_message(&error);
                if !quiet {
                    eprintln!("yt-dlp failed during {description} (attempt {attempt}/{attempts})");
                }
                if attempt < attempts {
                    let delay = retry_delay_secs_after_attempt(attempt);
                    if !quiet {
                        eprintln!("retrying in {delay}s…");
                    }
                    sleep_fn(delay);
                }
            }
        }
    }

    Err(format!(
        "yt-dlp failed during {description} after {attempts} attempts:\n{last_error}"
    ))
}

fn default_sleep(seconds: u64) {
    if seconds > 0 {
        thread::sleep(Duration::from_secs(seconds));
    }
}

fn run_yt_dlp_output_with_retry(
    description: &str,
    retries: u32,
    mut command_factory: impl FnMut() -> Command,
) -> Result<Output, String> {
    with_retry(description, retries, default_sleep, false, |_| {
        let output = command_factory()
            .output()
            .map_err(|error| format!("failed to run yt-dlp: {error}"))?;
        if output.status.success() {
            Ok(output)
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!(
                "exited with status {}: {}",
                status_code(output.status),
                truncate_message(&stderr)
            ))
        }
    })
}

fn run_yt_dlp_status_with_retry(
    description: &str,
    retries: u32,
    quiet: bool,
    mut before_attempt: impl FnMut(u32),
    mut on_failure: impl FnMut(u32, u32, &str),
    mut command_factory: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    with_retry(description, retries, default_sleep, quiet, |attempt| {
        before_attempt(attempt);
        match command_factory() {
            Ok(()) => Ok(()),
            Err(error) => {
                on_failure(attempt, max_attempts(retries), &error);
                Err(error)
            }
        }
    })
}

fn check_tool(tool: &ResolvedTool, version_arg: &str) -> Result<(), String> {
    let display = tool.path.display().to_string();
    let status = Command::new(&tool.path)
        .arg(version_arg)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| {
            format!(
                "`{display}` is missing or cannot be executed \
(source: {}). Details: {error}",
                tool_source_label(tool.source)
            )
        })?;

    if !status.success() {
        let exit_status = status
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "unknown code".to_string());

        return Err(format!(
            "`{display} {version_arg}` failed with exit status {exit_status}"
        ));
    }

    Ok(())
}

fn parse_deno_version(stdout: &str) -> Result<(u32, u32, u32), String> {
    let first_line = stdout
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| "Deno returned an empty version response".to_string())?;
    let raw = first_line
        .strip_prefix("deno ")
        .ok_or_else(|| format!("unexpected Deno version output: {first_line}"))?;
    let core = raw.split_whitespace().next().unwrap_or(raw);
    let mut parts = core.split('.');
    let parse_part = |part: Option<&str>| -> Result<u32, String> {
        part.ok_or_else(|| format!("incomplete Deno version: {core}"))?
            .parse::<u32>()
            .map_err(|_| format!("invalid Deno version: {core}"))
    };
    let version = (
        parse_part(parts.next())?,
        parse_part(parts.next())?,
        parse_part(parts.next())?,
    );
    if parts.next().is_some() {
        return Err(format!("invalid Deno version: {core}"));
    }
    Ok(version)
}

fn check_deno(tool: &ResolvedTool) -> Result<(u32, u32, u32), String> {
    let output = Command::new(&tool.path)
        .arg("--version")
        .output()
        .map_err(|error| {
            format!(
                "`{}` is missing or cannot be executed (source: {}). Details: {error}. \
Install Deno >= 2.3.0 or use a PlaylistForge portable package.",
                tool.path.display(),
                tool_source_label(tool.source)
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "`{} --version` failed with exit status {}",
            tool.path.display(),
            status_code(output.status)
        ));
    }
    let version = parse_deno_version(&String::from_utf8_lossy(&output.stdout))?;
    if version < MIN_DENO_VERSION {
        return Err(format!(
            "Deno {}.{}.{} is too old; yt-dlp requires Deno >= {}.{}.{}",
            version.0,
            version.1,
            version.2,
            MIN_DENO_VERSION.0,
            MIN_DENO_VERSION.1,
            MIN_DENO_VERSION.2
        ));
    }
    Ok(version)
}

fn status_code(status: std::process::ExitStatus) -> String {
    status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "terminated by signal".into())
}

fn unique_stem() -> Result<String, String> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("system clock error: {error}"))?
        .as_millis();
    let pid = std::process::id();
    let seq = STEM_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    Ok(format!("dl_{pid}_{timestamp}_{seq}"))
}

fn take_value<'a>(args: &'a [String], index: &mut usize, option: &str) -> Result<&'a str, String> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value after `{option}`"))
}

fn parse_args(args: &[String]) -> Result<CliAction, String> {
    let mut url: Option<String> = None;
    let mut output_dir = PathBuf::from(DEFAULT_OUTPUT_DIR);
    let mut format = OutputFormat::Mp3;
    let mut quality_raw: Option<String> = None;
    let mut use_system_certs = false;
    let mut retries = DEFAULT_RETRIES;
    let mut performance = PerformanceProfile::Auto;
    let mut jobs: Option<usize> = None;
    let mut concurrent_fragments: Option<usize> = None;
    let mut ffmpeg_threads: Option<usize> = None;
    let mut log_mode = LogMode::Compact;
    let mut open_output = false;
    let mut no_color = false;
    let mut help = false;

    let mut index = 1usize;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--help" | "-h" => help = true,
            "--use-system-certs" => use_system_certs = true,
            "--verbose" => log_mode = LogMode::Verbose,
            "--no-color" => no_color = true,
            "--open-output" => open_output = true,
            "--no-open-output" => open_output = false,
            "--logs" => {
                let value = take_value(args, &mut index, "--logs")?;
                log_mode = LogMode::parse(value)?;
            }
            "--format" => {
                let value = take_value(args, &mut index, "--format")?;
                format = OutputFormat::parse(value)?;
            }
            "--quality" => {
                let value = take_value(args, &mut index, "--quality")?;
                quality_raw = Some(value.to_string());
            }
            "--output" => {
                let value = take_value(args, &mut index, "--output")?;
                if value.is_empty() {
                    return Err("missing value after `--output`".into());
                }
                output_dir = PathBuf::from(value);
            }
            "--retries" => {
                let value = take_value(args, &mut index, "--retries")?;
                retries = parse_retries(value)?;
            }
            "--performance" => {
                let value = take_value(args, &mut index, "--performance")?;
                performance = PerformanceProfile::parse(value)?;
            }
            "--jobs" => {
                let value = take_value(args, &mut index, "--jobs")?;
                jobs = Some(parse_jobs(value)?);
            }
            "--concurrent-fragments" => {
                let value = take_value(args, &mut index, "--concurrent-fragments")?;
                concurrent_fragments = Some(parse_concurrent_fragments(value)?);
            }
            "--ffmpeg-threads" => {
                let value = take_value(args, &mut index, "--ffmpeg-threads")?;
                ffmpeg_threads = Some(parse_ffmpeg_threads(value)?);
            }
            value if value.starts_with('-') => {
                return Err(format!(
                    "unknown option `{value}`\n\nRun with --help for usage."
                ));
            }
            value => {
                if url.is_some() {
                    return Err("only one URL is accepted\n\nRun with --help for usage.".into());
                }
                url = Some(value.to_string());
            }
        }
        index += 1;
    }

    if help {
        return Ok(CliAction::Help);
    }

    let url = url.ok_or_else(|| "missing youtube URL\n\nRun with --help for usage.".to_string())?;

    let (audio_quality, video_quality) = match format {
        OutputFormat::Mp3 => {
            let audio = match quality_raw.as_deref() {
                None => AudioQuality::K320,
                Some(value) => {
                    if VideoQuality::parse(value).is_ok() {
                        return Err(format!(
                            "quality `{value}` is incompatible with format mp3 \
(expected 128k, 192k, 256k, or 320k)"
                        ));
                    }
                    AudioQuality::parse(value)?
                }
            };
            (Some(audio), None)
        }
        OutputFormat::Mp4 => {
            let video = match quality_raw.as_deref() {
                None => VideoQuality::P1080,
                Some(value) => {
                    if AudioQuality::parse(value).is_ok() {
                        return Err(format!(
                            "quality `{value}` is incompatible with format mp4 \
(expected 480p, 720p, 1080p, 1440p, 2160p, or best)"
                        ));
                    }
                    VideoQuality::parse(value)?
                }
            };
            (None, Some(video))
        }
    };

    let requested = RequestedPerformance {
        profile: performance,
        jobs,
        concurrent_fragments,
        ffmpeg_threads,
        retries,
    };
    let resolved = resolve_performance(&requested, FALLBACK_LOGICAL_CPUS);

    Ok(CliAction::Run(Box::new(Config {
        url,
        output_dir,
        format,
        audio_quality,
        video_quality,
        use_system_certs,
        log_mode,
        open_output,
        no_color,
        is_interactive: false,
        requested,
        resolved,
        tools: None,
    })))
}

fn finalize_config(mut config: Config, logical_cpus: usize) -> Config {
    config.resolved = resolve_performance(&config.requested, logical_cpus);
    config
}

fn effective_logical_cpus(detected: Option<usize>) -> usize {
    match detected {
        Some(cpus) if cpus > 0 => cpus,
        _ => FALLBACK_LOGICAL_CPUS,
    }
}

fn network_concurrency(jobs: usize, fragments: usize) -> usize {
    jobs.saturating_mul(fragments)
}

fn ffmpeg_thread_budget(jobs: usize, threads: usize) -> usize {
    jobs.saturating_mul(threads)
}

fn auto_values(logical_cpus: usize) -> PerformanceValues {
    let cpus = logical_cpus.max(1);
    let (jobs, concurrent_fragments) = match cpus {
        1 | 2 => (1, 2),
        3 | 4 => (2, 3),
        5..=8 => (3, 4),
        9..=12 => (4, 4),
        13..=16 => (5, 4),
        _ => (6, 4),
    };
    PerformanceValues {
        jobs,
        concurrent_fragments,
        ffmpeg_threads: 1,
    }
}

fn profile_values(profile: PerformanceProfile, logical_cpus: usize) -> PerformanceValues {
    let cpus = logical_cpus.max(1);
    match profile {
        PerformanceProfile::Auto => auto_values(cpus),
        PerformanceProfile::Safe => PerformanceValues {
            jobs: 1,
            concurrent_fragments: 2,
            ffmpeg_threads: 1,
        },
        PerformanceProfile::Balanced => PerformanceValues {
            jobs: 3.min(cpus),
            concurrent_fragments: 4,
            ffmpeg_threads: 1,
        },
        PerformanceProfile::Fast => {
            let jobs = if cpus == 1 {
                1
            } else {
                (cpus / 2).clamp(2, MAX_JOBS)
            };
            PerformanceValues {
                jobs,
                concurrent_fragments: 4,
                ffmpeg_threads: 1,
            }
        }
    }
}

fn clamp_jobs(value: usize) -> usize {
    value.clamp(1, MAX_JOBS)
}

fn clamp_fragments(value: usize) -> usize {
    value.clamp(1, MAX_CONCURRENT_FRAGMENTS)
}

fn clamp_ffmpeg_threads(value: usize) -> usize {
    value.clamp(1, MAX_FFMPEG_THREADS)
}

fn network_concurrency_warning(total: usize) -> Option<&'static str> {
    if total <= MAX_NETWORK_CONCURRENCY_SOFT {
        None
    } else if total <= MAX_NETWORK_CONCURRENCY_HARD {
        Some("warning: network concurrency is high (25-32); throttling or HTTP 403 may increase")
    } else {
        Some("warning: network concurrency exceeds 32; throttling or HTTP 403 is likely")
    }
}

fn resolve_performance(
    requested: &RequestedPerformance,
    logical_cpus: usize,
) -> ResolvedPerformance {
    let logical_cpus = effective_logical_cpus(Some(logical_cpus).filter(|n| *n > 0));
    let base = profile_values(requested.profile, logical_cpus);

    let jobs_manual = requested.jobs.is_some();
    let fragments_manual = requested.concurrent_fragments.is_some();
    let threads_manual = requested.ffmpeg_threads.is_some();

    let mut jobs = clamp_jobs(requested.jobs.unwrap_or(base.jobs));
    let mut concurrent_fragments = clamp_fragments(
        requested
            .concurrent_fragments
            .unwrap_or(base.concurrent_fragments),
    );
    let mut ffmpeg_threads =
        clamp_ffmpeg_threads(requested.ffmpeg_threads.unwrap_or(base.ffmpeg_threads));

    let mut adjustments = Vec::new();
    let fully_manual_network = jobs_manual && fragments_manual;
    let fully_manual_cpu = jobs_manual && threads_manual;

    if requested.profile == PerformanceProfile::Auto && !fully_manual_network && !fragments_manual {
        let original_fragments = concurrent_fragments;
        while network_concurrency(jobs, concurrent_fragments) > MAX_NETWORK_CONCURRENCY_SOFT
            && concurrent_fragments > 1
        {
            concurrent_fragments -= 1;
        }
        if concurrent_fragments != original_fragments {
            adjustments.push(format!(
                "Auto-adjusted fragments from {original_fragments} to {concurrent_fragments} \
to keep network concurrency at {}",
                network_concurrency(jobs, concurrent_fragments)
            ));
        }
    }

    if !fully_manual_network {
        // Calculated profiles must never exceed the hard network cap.
        let can_reduce_fragments = !fragments_manual;
        let can_reduce_jobs = !jobs_manual;
        while network_concurrency(jobs, concurrent_fragments) > MAX_NETWORK_CONCURRENCY_HARD {
            if can_reduce_fragments && concurrent_fragments > 1 {
                let before = concurrent_fragments;
                concurrent_fragments -= 1;
                adjustments.push(format!(
                    "Reduced fragments from {before} to {concurrent_fragments} \
to keep network concurrency ≤ {MAX_NETWORK_CONCURRENCY_HARD}"
                ));
            } else if can_reduce_jobs && jobs > 1 {
                let before = jobs;
                jobs -= 1;
                adjustments.push(format!(
                    "Reduced jobs from {before} to {jobs} \
to keep network concurrency ≤ {MAX_NETWORK_CONCURRENCY_HARD}"
                ));
            } else {
                break;
            }
        }
    }

    if !fully_manual_cpu {
        let cpu_cap = logical_cpus.saturating_mul(2).max(1);
        while ffmpeg_thread_budget(jobs, ffmpeg_threads) > cpu_cap {
            if !threads_manual && ffmpeg_threads > 1 {
                ffmpeg_threads -= 1;
                adjustments.push(format!(
                    "Reduced FFmpeg threads to {ffmpeg_threads} to keep CPU budget ≤ {cpu_cap}"
                ));
            } else if !jobs_manual && jobs > 1 {
                jobs -= 1;
                adjustments.push(format!(
                    "Reduced jobs to {jobs} to keep FFmpeg thread budget ≤ {cpu_cap}"
                ));
            } else {
                break;
            }
        }

        // Soft aim: prefer budget ≤ logical CPU count when adjustable.
        while ffmpeg_thread_budget(jobs, ffmpeg_threads) > logical_cpus {
            if !threads_manual && ffmpeg_threads > 1 {
                ffmpeg_threads -= 1;
            } else if !jobs_manual && jobs > 1 && requested.profile == PerformanceProfile::Auto {
                // Keep soft reductions conservative for auto only when threads already 1.
                break;
            } else {
                break;
            }
        }
    }

    let network_total = network_concurrency(jobs, concurrent_fragments);
    let network_warning = network_concurrency_warning(network_total);
    let cpu_budget = ffmpeg_thread_budget(jobs, ffmpeg_threads);
    let cpu_warning = if cpu_budget > logical_cpus.saturating_mul(2) {
        Some("warning: FFmpeg thread budget exceeds 2× logical CPU count")
    } else {
        None
    };

    ResolvedPerformance {
        logical_cpus,
        jobs,
        concurrent_fragments,
        ffmpeg_threads,
        retries: requested.retries,
        profile: requested.profile,
        jobs_manual,
        fragments_manual,
        threads_manual,
        adjustments,
        network_warning,
        cpu_warning,
    }
}

fn format_override_label(manual: bool) -> &'static str {
    if manual {
        " (manual override)"
    } else {
        ""
    }
}

fn print_performance_configuration(resolved: &ResolvedPerformance) {
    println!("Performance configuration");
    println!("Profile: {}", resolved.profile.label());
    println!("Logical CPUs: {}", resolved.logical_cpus);
    println!(
        "Jobs: {}{}",
        resolved.jobs,
        format_override_label(resolved.jobs_manual)
    );
    println!(
        "Concurrent fragments: {}{}",
        resolved.concurrent_fragments,
        format_override_label(resolved.fragments_manual)
    );
    println!(
        "FFmpeg threads per MP3 conversion: {}{}",
        resolved.ffmpeg_threads,
        format_override_label(resolved.threads_manual)
    );
    println!(
        "Maximum network fragment concurrency: {}",
        network_concurrency(resolved.jobs, resolved.concurrent_fragments)
    );
    println!(
        "Maximum FFmpeg thread budget: {}",
        ffmpeg_thread_budget(resolved.jobs, resolved.ffmpeg_threads)
    );
    for note in &resolved.adjustments {
        println!("{note}");
    }
    if let Some(warning) = resolved.network_warning {
        println!("{warning}");
    }
    if let Some(warning) = resolved.cpu_warning {
        println!("{warning}");
    }
}

fn parse_retries(value: &str) -> Result<u32, String> {
    let parsed: i64 = value.parse().map_err(|_| {
        format!("invalid --retries value `{value}` (expected an integer from 0 to {MAX_RETRIES})")
    })?;
    if parsed < 0 {
        return Err(format!(
            "invalid --retries value `{value}` (must be between 0 and {MAX_RETRIES})"
        ));
    }
    if parsed > i64::from(MAX_RETRIES) {
        return Err(format!(
            "invalid --retries value `{value}` (must be between 0 and {MAX_RETRIES})"
        ));
    }
    Ok(parsed as u32)
}

fn parse_jobs(value: &str) -> Result<usize, String> {
    let parsed: i64 = value.parse().map_err(|_| {
        format!("invalid --jobs value `{value}` (expected an integer from 1 to {MAX_JOBS})")
    })?;
    if parsed < 1 || parsed > MAX_JOBS as i64 {
        return Err(format!(
            "invalid --jobs value `{value}` (must be between 1 and {MAX_JOBS})"
        ));
    }
    Ok(parsed as usize)
}

fn parse_concurrent_fragments(value: &str) -> Result<usize, String> {
    let parsed: i64 = value.parse().map_err(|_| {
        format!(
            "invalid --concurrent-fragments value `{value}` \
(expected an integer from 1 to {MAX_CONCURRENT_FRAGMENTS})"
        )
    })?;
    if parsed < 1 || parsed > MAX_CONCURRENT_FRAGMENTS as i64 {
        return Err(format!(
            "invalid --concurrent-fragments value `{value}` \
(must be between 1 and {MAX_CONCURRENT_FRAGMENTS})"
        ));
    }
    Ok(parsed as usize)
}

fn parse_ffmpeg_threads(value: &str) -> Result<usize, String> {
    let parsed: i64 = value.parse().map_err(|_| {
        format!(
            "invalid --ffmpeg-threads value `{value}` \
(expected an integer from 1 to {MAX_FFMPEG_THREADS})"
        )
    })?;
    if parsed < 1 || parsed > MAX_FFMPEG_THREADS as i64 {
        return Err(format!(
            "invalid --ffmpeg-threads value `{value}` \
(must be between 1 and {MAX_FFMPEG_THREADS})"
        ));
    }
    Ok(parsed as usize)
}

fn theoretical_max_fragment_downloads(jobs: usize, concurrent_fragments: usize) -> usize {
    network_concurrency(jobs, concurrent_fragments)
}

#[cfg(test)]
fn high_fragment_concurrency_warning(
    jobs: usize,
    concurrent_fragments: usize,
) -> Option<&'static str> {
    network_concurrency_warning(network_concurrency(jobs, concurrent_fragments))
}

fn theoretical_max_ffmpeg_threads(jobs: usize, ffmpeg_threads: usize) -> usize {
    ffmpeg_thread_budget(jobs, ffmpeg_threads)
}

fn logical_cpu_count() -> Option<usize> {
    thread::available_parallelism().ok().map(|n| n.get())
}

#[cfg(test)]
fn high_ffmpeg_thread_warning(
    jobs: usize,
    ffmpeg_threads: usize,
    logical_cpus: Option<usize>,
) -> Option<&'static str> {
    let cpus = effective_logical_cpus(logical_cpus);
    let budget = ffmpeg_thread_budget(jobs, ffmpeg_threads);
    if budget > cpus.saturating_mul(2) {
        Some("warning: FFmpeg thread budget exceeds 2× logical CPU count")
    } else {
        None
    }
}

fn format_duration_secs(duration: Duration) -> String {
    format!("{:.1}", duration.as_secs_f64())
}

fn sum_timings(left: ProcessingTimings, right: ProcessingTimings) -> ProcessingTimings {
    ProcessingTimings {
        metadata: left.metadata.saturating_add(right.metadata),
        download: left.download.saturating_add(right.download),
        conversion: left.conversion.saturating_add(right.conversion),
        total: left.total.saturating_add(right.total),
    }
}

fn average_duration(total: Duration, count: usize) -> Option<Duration> {
    if count == 0 {
        None
    } else {
        Some(total / (count as u32))
    }
}

fn format_process_timing_lines(format: OutputFormat, result: &ProcessResult) -> String {
    let timings = &result.timings;
    match &result.status {
        ProcessStatus::Skipped(_) => format!(
            "         metadata={}s total={}s",
            format_duration_secs(timings.metadata),
            format_duration_secs(timings.total)
        ),
        ProcessStatus::Downloaded(_) => match format {
            OutputFormat::Mp4 => format!(
                "         metadata={}s download+merge={}s total={}s",
                format_duration_secs(timings.metadata),
                format_duration_secs(timings.download),
                format_duration_secs(timings.total)
            ),
            OutputFormat::Mp3 => format!(
                "         metadata={}s download={}s conversion={}s total={}s",
                format_duration_secs(timings.metadata),
                format_duration_secs(timings.download),
                format_duration_secs(timings.conversion),
                format_duration_secs(timings.total)
            ),
        },
    }
}

fn video_metadata_yt_dlp_args(url: &str) -> Vec<String> {
    vec![
        "--no-playlist".into(),
        "--print".into(),
        "%(id)s\t%(title)s\t%(duration)s".into(),
        url.into(),
    ]
}

fn playlist_probe_yt_dlp_args(url: &str) -> Vec<String> {
    vec![
        "--flat-playlist".into(),
        "--playlist-items".into(),
        "1".into(),
        "--print".into(),
        "%(playlist_id)s\t%(playlist_title)s".into(),
        url.into(),
    ]
}

fn playlist_enumeration_yt_dlp_args(url: &str) -> Vec<String> {
    vec![
        "--flat-playlist".into(),
        "--print".into(),
        "%(playlist_index)s\t%(id)s\t%(url)s".into(),
        url.into(),
    ]
}

fn audio_download_yt_dlp_args(
    template: &str,
    url: &str,
    concurrent_fragments: usize,
) -> Vec<String> {
    vec![
        "--format".into(),
        "bestaudio/best".into(),
        "--no-playlist".into(),
        "--no-mtime".into(),
        "--no-overwrites".into(),
        "--retries".into(),
        "1".into(),
        "--fragment-retries".into(),
        "1".into(),
        "--concurrent-fragments".into(),
        concurrent_fragments.to_string(),
        "-o".into(),
        template.into(),
        url.into(),
    ]
}

fn audio_download_yt_dlp_args_compact(
    template: &str,
    url: &str,
    concurrent_fragments: usize,
) -> Vec<String> {
    let mut args = yt_dlp_progress_args();
    args.extend(audio_download_yt_dlp_args(
        template,
        url,
        concurrent_fragments,
    ));
    args
}

fn mp4_download_yt_dlp_args(
    selector: &str,
    template: &str,
    url: &str,
    concurrent_fragments: usize,
) -> Vec<String> {
    vec![
        "--format".into(),
        selector.into(),
        "--merge-output-format".into(),
        "mp4".into(),
        "--no-playlist".into(),
        "--no-mtime".into(),
        "--no-overwrites".into(),
        "--retries".into(),
        "1".into(),
        "--fragment-retries".into(),
        "1".into(),
        "--concurrent-fragments".into(),
        concurrent_fragments.to_string(),
        "-o".into(),
        template.into(),
        url.into(),
    ]
}

fn mp4_download_yt_dlp_args_compact(
    selector: &str,
    template: &str,
    url: &str,
    concurrent_fragments: usize,
) -> Vec<String> {
    let mut args = yt_dlp_progress_args();
    args.extend(mp4_download_yt_dlp_args(
        selector,
        template,
        url,
        concurrent_fragments,
    ));
    args
}

fn ffmpeg_mp3_args(input: &str, output: &str, bitrate: &str, threads: usize) -> Vec<String> {
    vec![
        "-nostdin".into(),
        "-y".into(),
        "-i".into(),
        input.into(),
        "-map".into(),
        "0:a:0".into(),
        "-vn".into(),
        "-codec:a".into(),
        "libmp3lame".into(),
        "-b:a".into(),
        bitrate.into(),
        "-threads".into(),
        threads.to_string(),
        output.into(),
    ]
}

fn ffmpeg_mp3_args_compact(
    input: &str,
    output: &str,
    bitrate: &str,
    threads: usize,
) -> Vec<String> {
    vec![
        "-nostdin".into(),
        "-y".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-i".into(),
        input.into(),
        "-map".into(),
        "0:a:0".into(),
        "-vn".into(),
        "-codec:a".into(),
        "libmp3lame".into(),
        "-b:a".into(),
        bitrate.into(),
        "-threads".into(),
        threads.to_string(),
        output.into(),
    ]
}

#[cfg(test)]
fn args_include_concurrent_fragments(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--concurrent-fragments")
}

#[cfg(test)]
fn ffmpeg_args_threads_value(args: &[String]) -> Option<&str> {
    args.iter()
        .position(|arg| arg == "-threads")
        .and_then(|index| args.get(index + 1).map(String::as_str))
}

#[cfg(test)]
fn mp4_path_forces_reencode(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-c:v"
                | "-codec:v"
                | "-vcodec"
                | "libx264"
                | "libx265"
                | "h264_nvenc"
                | "hevc_nvenc"
                | "-recode-video"
        ) || arg == "--recode-video"
            || arg.starts_with("--postprocessor-args")
    })
}

fn worker_count(jobs: usize, task_count: usize) -> usize {
    if task_count == 0 {
        0
    } else {
        jobs.min(task_count)
    }
}

#[derive(Debug)]
enum WorkerEvent<R> {
    Result(R),
    Panicked,
}

fn run_bounded_pool<T, R, F>(jobs: usize, tasks: Vec<T>, handler: F) -> Result<Vec<R>, String>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(T) -> R + Send + Sync + 'static,
{
    let task_count = tasks.len();
    if task_count == 0 {
        return Ok(Vec::new());
    }

    let workers = worker_count(jobs, task_count);
    let (task_tx, task_rx) = mpsc::channel::<T>();
    let (event_tx, event_rx) = mpsc::channel::<WorkerEvent<R>>();
    let task_rx = Arc::new(Mutex::new(task_rx));
    let handler = Arc::new(handler);

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let task_rx = Arc::clone(&task_rx);
        let event_tx = event_tx.clone();
        let handler = Arc::clone(&handler);
        handles.push(thread::spawn(move || loop {
            let task = {
                let receiver = match task_rx.lock() {
                    Ok(guard) => guard,
                    Err(_) => break,
                };
                match receiver.recv() {
                    Ok(task) => task,
                    Err(_) => break,
                }
            };

            let event = match catch_unwind(AssertUnwindSafe(|| handler(task))) {
                Ok(result) => WorkerEvent::Result(result),
                Err(_) => WorkerEvent::Panicked,
            };

            if event_tx.send(event).is_err() {
                break;
            }
        }));
    }
    drop(event_tx);

    for task in tasks {
        task_tx
            .send(task)
            .map_err(|_| "failed to enqueue playlist task".to_string())?;
    }
    drop(task_tx);

    let mut results = Vec::with_capacity(task_count);
    for _ in 0..task_count {
        match event_rx.recv() {
            Ok(WorkerEvent::Result(result)) => results.push(result),
            Ok(WorkerEvent::Panicked) => {
                for handle in handles {
                    let _ = handle.join();
                }
                return Err("a playlist worker panicked".into());
            }
            Err(_) => {
                let mut join_errors = Vec::new();
                for handle in handles {
                    if handle.join().is_err() {
                        join_errors.push("worker panicked".to_string());
                    }
                }
                if !join_errors.is_empty() {
                    return Err(format!(
                        "worker pool failed before all results arrived: {}",
                        join_errors.join("; ")
                    ));
                }
                return Err(format!(
                    "worker pool closed early: received {}/{} results",
                    results.len(),
                    task_count
                ));
            }
        }
    }

    for handle in handles {
        if handle.join().is_err() {
            return Err("a playlist worker panicked after sending results".into());
        }
    }

    Ok(results)
}

fn aggregate_entry_results(mut results: Vec<EntryResult>) -> PlaylistSummary {
    results.sort_by_key(|result| result.index);

    let mut summary = PlaylistSummary {
        downloaded: 0,
        skipped: 0,
        failed: 0,
        failures: Vec::new(),
        timings_sum: ProcessingTimings::default(),
    };

    for result in results {
        match result.outcome {
            Ok(process) => {
                summary.timings_sum = sum_timings(summary.timings_sum, process.timings);
                match process.status {
                    ProcessStatus::Downloaded(_) => summary.downloaded += 1,
                    ProcessStatus::Skipped(_) => summary.skipped += 1,
                }
            }
            Err(error) => {
                summary.failed += 1;
                summary
                    .failures
                    .push((result.index, result.video_id, error));
            }
        }
    }

    summary
}

#[cfg_attr(not(test), allow(dead_code))]
fn progress_label(position: usize, total: usize) -> String {
    let width = index_width(total);
    format!("[{position:0width$}/{total:0width$}]")
}

fn is_reserved_windows_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_filename(value: &str) -> String {
    let mut cleaned = String::with_capacity(value.len());

    for ch in value.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else if ch.is_control() {
            continue;
        } else {
            cleaned.push(ch);
        }
    }

    let mut collapsed = String::with_capacity(cleaned.len());
    let mut previous_was_space = false;
    for ch in cleaned.chars() {
        if ch == ' ' {
            if !previous_was_space {
                collapsed.push(' ');
                previous_was_space = true;
            }
        } else {
            collapsed.push(ch);
            previous_was_space = false;
        }
    }

    let trimmed = collapsed.trim_matches(|ch: char| ch == ' ' || ch == '.');
    let mut result: String = trimmed.chars().take(MAX_TITLE_CHARS).collect();
    result = result
        .trim_matches(|ch: char| ch == ' ' || ch == '.')
        .to_string();

    if result.is_empty() {
        result = "untitled".to_string();
    }

    if is_reserved_windows_name(&result) {
        result.push('_');
    }

    result
}

fn index_width(total_entries: usize) -> usize {
    let digits = if total_entries == 0 {
        1
    } else {
        total_entries.to_string().len()
    };
    digits.max(2)
}

fn format_index_prefix(index: usize, width: usize) -> String {
    format!("{index:0width$} - ")
}

fn is_missing_yt_field(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("NA") || trimmed == "nan"
}

fn normalize_video_url(id: &str, raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://www.youtube.com/watch?v={id}")
    }
}

fn parse_playlist_entry_line(line: &str) -> Result<PlaylistEntry, String> {
    let line = line.trim();
    if line.is_empty() {
        return Err("empty playlist entry line".into());
    }

    let (index_raw, rest) = line
        .split_once('\t')
        .ok_or_else(|| format!("invalid playlist entry (missing fields): {line}"))?;
    let (id_raw, url_raw) = rest
        .split_once('\t')
        .ok_or_else(|| format!("invalid playlist entry (missing url field): {line}"))?;

    let index: usize = index_raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid playlist index `{index_raw}`"))?;

    let id = id_raw.trim();
    if is_missing_yt_field(id) {
        return Err(format!("empty video id in playlist entry: {line}"));
    }

    let url = normalize_video_url(id, url_raw);
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!("unusable video url in playlist entry: {line}"));
    }

    Ok(PlaylistEntry {
        index,
        id: id.to_string(),
        url,
    })
}

fn playlist_output_dir(root_dir: &Path, metadata: &PlaylistMetadata) -> PathBuf {
    let folder_name = if is_missing_yt_field(&metadata.title) {
        format!("playlist [{}]", metadata.id)
    } else {
        let sanitized = sanitize_filename(&metadata.title);
        format!("{sanitized} [{}]", metadata.id)
    };
    root_dir.join(folder_name)
}

fn final_filename(
    metadata: &VideoMetadata,
    filename_prefix: Option<&str>,
    config: &Config,
) -> String {
    let sanitized = sanitize_filename(&metadata.title);
    let prefix = filename_prefix.unwrap_or("");
    format!(
        "{prefix}{sanitized} [{}] [{}].{}",
        metadata.id,
        config.requested_quality_label(),
        config.format.extension()
    )
}

fn final_media_path(
    output_dir: &Path,
    metadata: &VideoMetadata,
    filename_prefix: Option<&str>,
    config: &Config,
) -> PathBuf {
    output_dir.join(final_filename(metadata, filename_prefix, config))
}

fn existing_non_empty_file(path: &Path) -> Result<bool, String> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() > 0 => Ok(true),
        Ok(metadata) if metadata.is_file() && metadata.len() == 0 => {
            fs::remove_file(path).map_err(|error| {
                format!(
                    "cannot remove empty existing file {}: {error}",
                    path.display()
                )
            })?;
            Ok(false)
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

fn first_non_empty_line(stdout: &str) -> Option<&str> {
    stdout.lines().map(str::trim).find(|line| !line.is_empty())
}

fn parse_duration_field(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if is_missing_yt_field(trimmed) {
        return None;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn parse_video_metadata_line(line: &str) -> Result<VideoMetadata, String> {
    let mut parts = line.splitn(3, '\t');
    let id = parts
        .next()
        .ok_or_else(|| format!("unexpected metadata format (missing id): {line}"))?
        .trim();
    let title = parts
        .next()
        .ok_or_else(|| format!("unexpected metadata format (missing title): {line}"))?
        .trim();
    let duration_raw = parts.next().unwrap_or("").trim();

    if is_missing_yt_field(id) {
        return Err("video id from yt-dlp is empty".into());
    }
    if is_missing_yt_field(title) {
        return Err("video title from yt-dlp is empty".into());
    }

    Ok(VideoMetadata {
        id: id.to_string(),
        title: title.to_string(),
        duration_seconds: parse_duration_field(duration_raw),
    })
}

fn fetch_video_metadata(
    url: &str,
    use_system_certs: bool,
    retries: u32,
    tools: &ExternalTools,
) -> Result<VideoMetadata, String> {
    let output = run_yt_dlp_output_with_retry("video metadata", retries, || {
        let mut command = yt_dlp_command(tools, use_system_certs);
        command.args(video_metadata_yt_dlp_args(url));
        command
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = first_non_empty_line(&stdout)
        .ok_or_else(|| "yt-dlp metadata query returned empty stdout".to_string())?;

    parse_video_metadata_line(line)
}

fn probe_playlist(
    url: &str,
    use_system_certs: bool,
    retries: u32,
    tools: &ExternalTools,
) -> Result<Option<PlaylistMetadata>, String> {
    let output = run_yt_dlp_output_with_retry("playlist probe", retries, || {
        let mut command = yt_dlp_command(tools, use_system_certs);
        command.args(playlist_probe_yt_dlp_args(url));
        command
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(line) = first_non_empty_line(&stdout) else {
        return Ok(None);
    };

    let (id_raw, title_raw) = match line.split_once('\t') {
        Some(parts) => parts,
        None => (line, ""),
    };

    let id = id_raw.trim();
    if is_missing_yt_field(id) {
        return Ok(None);
    }

    Ok(Some(PlaylistMetadata {
        id: id.to_string(),
        title: title_raw.trim().to_string(),
    }))
}

fn fetch_playlist_entries(
    url: &str,
    use_system_certs: bool,
    retries: u32,
    tools: &ExternalTools,
) -> Result<Vec<PlaylistEntry>, String> {
    let output = run_yt_dlp_output_with_retry("playlist enumeration", retries, || {
        let mut command = yt_dlp_command(tools, use_system_certs);
        command.args(playlist_enumeration_yt_dlp_args(url));
        command
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    let mut invalid_lines = 0usize;

    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_playlist_entry_line(line) {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                invalid_lines += 1;
                eprintln!("warning: skipping invalid playlist entry: {error}");
            }
        }
    }

    if entries.is_empty() {
        return Err(format!(
            "playlist enumeration produced no usable entries (invalid lines: {invalid_lines})"
        ));
    }

    Ok(entries)
}

fn path_as_str(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("invalid path (non-UTF8): {}", path.display()))
}

fn yt_dlp_output_template(tmp_dir: &Path, stem: &str) -> Result<String, String> {
    let template_path = tmp_dir.join(format!("{stem}.%(ext)s"));
    Ok(path_as_str(&template_path)?.to_string())
}

fn find_temp_file(tmp_dir: &Path, stem: &str) -> Result<PathBuf, String> {
    let matches: Vec<PathBuf> = fs::read_dir(tmp_dir)
        .map_err(|error| format!("cannot read {}: {error}", tmp_dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .is_some_and(|name| name == stem)
        })
        .collect();

    match matches.as_slice() {
        [path] => Ok(path.clone()),
        [] => Err(format!(
            "download succeeded but no file matching stem `{stem}` was found in {}",
            tmp_dir.display()
        )),
        _ => Err(format!(
            "expected exactly one temporary file for stem `{stem}`, found {}",
            matches.len()
        )),
    }
}

fn cleanup_temp_stem(tmp_dir: &Path, stem: &str) {
    let entries = match fs::read_dir(tmp_dir) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!(
                "warning: cannot scan temp dir {} for cleanup: {error}",
                tmp_dir.display()
            );
            return;
        }
    };

    let prefix = format!("{stem}.");
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if name == stem || name.starts_with(&prefix) {
            if let Err(error) = fs::remove_file(&path) {
                eprintln!(
                    "warning: could not remove temporary file {}: {error}",
                    path.display()
                );
            }
        }
    }
}

fn cleanup_temp_file(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        eprintln!(
            "warning: output created, but temporary file could not be removed ({}): {error}",
            path.display()
        );
    }
}

fn staged_output_path(final_path: &Path, stem: &str) -> Result<PathBuf, String> {
    let file_stem = final_path
        .file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| format!("invalid final filename: {}", final_path.display()))?;
    let extension = final_path
        .extension()
        .and_then(|value| value.to_str())
        .ok_or_else(|| format!("final filename has no extension: {}", final_path.display()))?;
    Ok(final_path.with_file_name(format!(".{file_stem}.{stem}.tmp.{extension}")))
}

fn move_file(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }

    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            let copy_stem = unique_stem()?;
            let staged = staged_output_path(to, &copy_stem)?;
            let copy_result = fs::copy(from, &staged).map_err(|error| {
                format!(
                    "cannot stage copy {} -> {}: {error}",
                    from.display(),
                    staged.display()
                )
            });
            if let Err(error) = copy_result {
                let _ = fs::remove_file(&staged);
                return Err(error);
            }
            if let Err(error) = fs::rename(&staged, to) {
                let _ = fs::remove_file(&staged);
                return Err(format!(
                    "cannot publish staged output {} -> {}: {error}",
                    staged.display(),
                    to.display()
                ));
            }
            fs::remove_file(from).map_err(|error| {
                format!(
                    "copied output, but failed to remove temp {}: {error}",
                    from.display()
                )
            })?;
            Ok(())
        }
    }
}

fn verify_output_file(path: &Path, kind: &str) -> Result<(), String> {
    let metadata = fs::metadata(path).map_err(|error| {
        format!(
            "{kind} output missing after conversion ({}): {error}",
            path.display()
        )
    })?;

    if !metadata.is_file() {
        return Err(format!("{kind} output is not a file: {}", path.display()));
    }

    if metadata.len() == 0 {
        return Err(format!("{kind} output is empty: {}", path.display()));
    }

    Ok(())
}

#[derive(Clone)]
struct ItemUiContext {
    index: usize,
    total: usize,
    tx: mpsc::Sender<UiEvent>,
    log_mode: LogMode,
}

fn emit_ui(ui: &ItemUiContext, event: UiEvent) {
    let _ = ui.tx.send(event);
}

fn drain_stream_lines<R, F>(reader: R, mut on_line: F)
where
    R: std::io::Read + Send,
    F: FnMut(String),
{
    let buffered = BufReader::new(reader);
    for line in buffered.lines().map_while(Result::ok) {
        on_line(line);
    }
}

fn run_yt_dlp_compact(mut command: Command, ui: &ItemUiContext) -> Result<(), String> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to run yt-dlp: {error}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "yt-dlp stdout missing".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "yt-dlp stderr missing".to_string())?;

    let tx_out = ui.tx.clone();
    let index_out = ui.index;
    let stdout_handle = thread::spawn(move || {
        let mut logs = VecDeque::new();
        drain_stream_lines(stdout, |line| {
            if let Some(progress) = parse_pf_progress_line(&line) {
                let _ = tx_out.send(UiEvent::DownloadProgress {
                    index: index_out,
                    progress,
                });
            } else {
                push_log_line(&mut logs, &line);
            }
        });
        logs
    });

    let tx_err = ui.tx.clone();
    let index_err = ui.index;
    let stderr_handle = thread::spawn(move || {
        let mut logs = VecDeque::new();
        drain_stream_lines(stderr, |line| {
            if let Some(progress) = parse_pf_progress_line(&line) {
                let _ = tx_err.send(UiEvent::DownloadProgress {
                    index: index_err,
                    progress,
                });
            } else {
                push_log_line(&mut logs, &line);
            }
        });
        logs
    });

    let status = child
        .wait()
        .map_err(|error| format!("failed to wait for yt-dlp: {error}"))?;
    let mut logs = stdout_handle.join().unwrap_or_else(|_| VecDeque::new());
    if let Ok(mut stderr_logs) = stderr_handle.join() {
        logs.append(&mut stderr_logs);
    }

    if status.success() {
        Ok(())
    } else {
        for line in logs.iter().take(8) {
            let _ = ui.tx.send(UiEvent::LogLine {
                message: format!("! {line}"),
            });
        }
        let detail = if logs.is_empty() {
            format!("exited with status {}", status_code(status))
        } else {
            format!(
                "exited with status {}: {}",
                status_code(status),
                truncate_message(&logs.into_iter().collect::<Vec<_>>().join(" | "))
            )
        };
        Err(detail)
    }
}

fn run_ffmpeg_compact(
    mut command: Command,
    ui: &ItemUiContext,
    duration_seconds: Option<f64>,
) -> Result<(), String> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to run ffmpeg: {error}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg stdout missing".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "ffmpeg stderr missing".to_string())?;

    let tx = ui.tx.clone();
    let index = ui.index;
    let stdout_handle = thread::spawn(move || {
        let mut last_speed: Option<String> = None;
        drain_stream_lines(stdout, |line| {
            if let Some(secs) = parse_ffmpeg_out_time_ms(&line) {
                let percent = conversion_percent(secs, duration_seconds);
                let _ = tx.send(UiEvent::ConversionProgress {
                    index,
                    percent,
                    processed_secs: Some(secs),
                    speed: last_speed.clone(),
                });
            } else if let Some(speed) = parse_ffmpeg_speed(&line) {
                last_speed = Some(speed);
            } else {
                let _ = parse_ffmpeg_progress_end(&line);
            }
        });
    });

    let stderr_handle = thread::spawn(move || {
        let mut logs = VecDeque::new();
        drain_stream_lines(stderr, |line| {
            push_log_line(&mut logs, &line);
        });
        logs
    });

    let status = child
        .wait()
        .map_err(|error| format!("failed to wait for ffmpeg: {error}"))?;
    let _ = stdout_handle.join();
    let logs = stderr_handle.join().unwrap_or_default();

    if status.success() {
        Ok(())
    } else {
        let detail = if logs.is_empty() {
            format!("ffmpeg exited with status {}", status_code(status))
        } else {
            format!(
                "ffmpeg exited with status {}: {}",
                status_code(status),
                truncate_message(&logs.into_iter().collect::<Vec<_>>().join(" | "))
            )
        };
        Err(detail)
    }
}

fn open_output_directory(path: &Path) -> Result<(), String> {
    if !path.is_dir() {
        return Err(format!("output folder does not exist: {}", path.display()));
    }
    let (program, args) = open_output_command_for(current_target_os(), path)?;
    let status = Command::new(&program)
        .args(&args)
        .status()
        .map_err(|error| format!("failed to open folder with `{program}`: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "`{program}` exited with status {}",
            status_code(status)
        ))
    }
}

fn spawn_ui_thread(
    total: usize,
    options: UiRenderOptions,
    rx: mpsc::Receiver<UiEvent>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let _guard = TerminalGuard::new(
            options.tty && options.color && options.log_mode == LogMode::Compact,
        );
        let mut state = ProgressState::new(total);
        let mut drawn_lines = 0usize;
        let mut last_draw = Instant::now()
            .checked_sub(Duration::from_millis(PROGRESS_REDRAW_MS))
            .unwrap_or_else(Instant::now);
        let compact_live = options.log_mode == LogMode::Compact && options.tty && options.color;

        while let Ok(event) = rx.recv() {
            if let UiEvent::LogLine { message } = &event {
                if compact_live && drawn_lines > 0 {
                    clear_progress_area(drawn_lines);
                    drawn_lines = 0;
                }
                println!("{message}");
                state.apply(&event);
                continue;
            }

            state.apply(&event);

            match options.log_mode {
                LogMode::Verbose => {
                    print_event_line(&event, total);
                }
                LogMode::Compact => {
                    if compact_live {
                        let due = last_draw.elapsed() >= Duration::from_millis(PROGRESS_REDRAW_MS)
                            || matches!(
                                event,
                                UiEvent::Downloaded { .. }
                                    | UiEvent::Skipped { .. }
                                    | UiEvent::Failed { .. }
                                    | UiEvent::Started { .. }
                                    | UiEvent::Retry { .. }
                                    | UiEvent::Converting { .. }
                            );
                        if due {
                            if drawn_lines > 0 {
                                clear_progress_area(drawn_lines);
                            }
                            drawn_lines = draw_compact_frame(&state, &options);
                            last_draw = Instant::now();
                        }
                    } else {
                        print_event_line(&event, total);
                    }
                }
            }
        }

        if compact_live && drawn_lines > 0 {
            clear_progress_area(drawn_lines);
            let _ = draw_compact_frame(&state, &options);
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn download_audio_temp(
    url: &str,
    template: &str,
    stem: &str,
    tmp_dir: &Path,
    use_system_certs: bool,
    retries: u32,
    concurrent_fragments: usize,
    tools: &ExternalTools,
    ui: Option<&ItemUiContext>,
) -> Result<PathBuf, String> {
    let compact = ui.is_some_and(|ctx| ctx.log_mode == LogMode::Compact);
    let quiet = compact;
    let status_result = run_yt_dlp_status_with_retry(
        "audio download",
        retries,
        quiet,
        |attempt| {
            if attempt > 1 {
                cleanup_temp_stem(tmp_dir, stem);
            }
        },
        |attempt, max_attempts, reason| {
            if let Some(ui) = ui {
                emit_ui(
                    ui,
                    UiEvent::Retry {
                        index: ui.index,
                        attempt,
                        max_attempts,
                        reason: truncate_message(reason),
                    },
                );
            }
        },
        || {
            let mut command = yt_dlp_command(tools, use_system_certs);
            if compact {
                command.args(audio_download_yt_dlp_args_compact(
                    template,
                    url,
                    concurrent_fragments,
                ));
                run_yt_dlp_compact(command, ui.expect("compact ui"))
            } else {
                command.args(audio_download_yt_dlp_args(
                    template,
                    url,
                    concurrent_fragments,
                ));
                let status = command
                    .status()
                    .map_err(|error| format!("failed to run yt-dlp: {error}"))?;
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("exited with status {}", status_code(status)))
                }
            }
        },
    );
    if status_result.is_err() {
        cleanup_temp_stem(tmp_dir, stem);
    }
    status_result?;

    match find_temp_file(tmp_dir, stem) {
        Ok(path) => Ok(path),
        Err(error) => {
            cleanup_temp_stem(tmp_dir, stem);
            Err(error)
        }
    }
}

fn convert_to_mp3(
    input: &Path,
    output: &Path,
    bitrate: &str,
    threads: usize,
    tools: &ExternalTools,
    ui: Option<&ItemUiContext>,
    duration_seconds: Option<f64>,
) -> Result<(), String> {
    let input_str = path_as_str(input)?;
    let output_str = path_as_str(output)?;
    let compact = ui.is_some_and(|ctx| ctx.log_mode == LogMode::Compact);

    if compact {
        if let Some(ui) = ui {
            emit_ui(ui, UiEvent::Converting { index: ui.index });
        }
        let mut command = ffmpeg_command(tools);
        command.args(ffmpeg_mp3_args_compact(
            input_str, output_str, bitrate, threads,
        ));
        run_ffmpeg_compact(command, ui.expect("compact ui"), duration_seconds)
    } else {
        let status = ffmpeg_command(tools)
            .args(ffmpeg_mp3_args(input_str, output_str, bitrate, threads))
            .status()
            .map_err(|error| format!("failed to run ffmpeg: {error}"))?;

        if !status.success() {
            return Err(format!("ffmpeg exited with status {}", status_code(status)));
        }
        Ok(())
    }
}

fn download_and_convert_mp3(
    url: &str,
    final_path: &Path,
    config: &Config,
    ui: Option<&ItemUiContext>,
    duration_seconds: Option<f64>,
) -> Result<(Duration, Duration), String> {
    let tools = config.tools()?;
    let tmp_dir = config.tmp_dir();
    let stem = unique_stem()?;
    let template = yt_dlp_output_template(&tmp_dir, &stem)?;
    let bitrate = config.resolved_audio_quality().as_bitrate();

    if config.log_mode == LogMode::Verbose {
        println!("downloading audio…");
    }
    let download_start = Instant::now();
    let temp_path = download_audio_temp(
        url,
        &template,
        &stem,
        &tmp_dir,
        config.use_system_certs,
        config.retries(),
        config.concurrent_fragments(),
        tools,
        ui,
    )?;
    let download_duration = download_start.elapsed();
    if config.log_mode == LogMode::Verbose {
        println!("downloaded temp: {}", temp_path.display());
    }

    let encoded_stem = unique_stem()?;
    let encoded_path = staged_output_path(final_path, &encoded_stem)?;
    if config.log_mode == LogMode::Verbose {
        println!("converting to MP3 {bitrate}…");
    }
    let conversion_start = Instant::now();
    let conversion_result = convert_to_mp3(
        &temp_path,
        &encoded_path,
        bitrate,
        config.ffmpeg_threads(),
        tools,
        ui,
        duration_seconds,
    );
    if let Err(error) = conversion_result {
        let _ = fs::remove_file(&encoded_path);
        return Err(error);
    }
    let conversion_duration = conversion_start.elapsed();
    if let Err(error) = verify_output_file(&encoded_path, "MP3") {
        let _ = fs::remove_file(&encoded_path);
        return Err(error);
    }
    move_file(&encoded_path, final_path)?;
    cleanup_temp_file(&temp_path);
    Ok((download_duration, conversion_duration))
}

fn download_mp4(
    url: &str,
    final_path: &Path,
    config: &Config,
    ui: Option<&ItemUiContext>,
) -> Result<Duration, String> {
    let tools = config.tools()?;
    let tmp_dir = config.tmp_dir();
    let stem = unique_stem()?;
    let template = yt_dlp_output_template(&tmp_dir, &stem)?;
    let selector = mp4_format_selector(config.resolved_video_quality());
    let compact = ui.is_some_and(|ctx| ctx.log_mode == LogMode::Compact);
    let quiet = compact;

    if config.log_mode == LogMode::Verbose {
        println!("downloading MP4 ({selector})…");
    }
    let download_start = Instant::now();
    let status_result = run_yt_dlp_status_with_retry(
        "mp4 download",
        config.retries(),
        quiet,
        |attempt| {
            if attempt > 1 {
                cleanup_temp_stem(&tmp_dir, &stem);
            }
        },
        |attempt, max_attempts, reason| {
            if let Some(ui) = ui {
                emit_ui(
                    ui,
                    UiEvent::Retry {
                        index: ui.index,
                        attempt,
                        max_attempts,
                        reason: truncate_message(reason),
                    },
                );
            }
        },
        || {
            let mut command = yt_dlp_command(tools, config.use_system_certs);
            if compact {
                command.args(mp4_download_yt_dlp_args_compact(
                    selector,
                    &template,
                    url,
                    config.concurrent_fragments(),
                ));
                run_yt_dlp_compact(command, ui.expect("compact ui"))
            } else {
                command.args(mp4_download_yt_dlp_args(
                    selector,
                    &template,
                    url,
                    config.concurrent_fragments(),
                ));
                let status = command
                    .status()
                    .map_err(|error| format!("failed to run yt-dlp: {error}"))?;
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("exited with status {}", status_code(status)))
                }
            }
        },
    );
    if status_result.is_err() {
        cleanup_temp_stem(&tmp_dir, &stem);
    }
    status_result?;

    let temp_path = match find_temp_file(&tmp_dir, &stem) {
        Ok(path) => path,
        Err(error) => {
            cleanup_temp_stem(&tmp_dir, &stem);
            return Err(error);
        }
    };
    if config.log_mode == LogMode::Verbose {
        println!("downloaded temp: {}", temp_path.display());
    }

    move_file(&temp_path, final_path)?;
    verify_output_file(final_path, "MP4")?;
    Ok(download_start.elapsed())
}

fn process_video(
    url: &str,
    output_dir: &Path,
    filename_prefix: Option<&str>,
    config: &Config,
    ui: Option<&ItemUiContext>,
) -> Result<ProcessResult, String> {
    let total_start = Instant::now();

    fs::create_dir_all(output_dir)
        .map_err(|error| format!("cannot create {}: {error}", output_dir.display()))?;
    fs::create_dir_all(config.tmp_dir())
        .map_err(|error| format!("cannot create {}: {error}", config.tmp_dir().display()))?;

    let metadata_start = Instant::now();
    let metadata = fetch_video_metadata(
        url,
        config.use_system_certs,
        config.retries(),
        config.tools()?,
    )?;
    let metadata_duration = metadata_start.elapsed();

    let final_path = final_media_path(output_dir, &metadata, filename_prefix, config);
    if let Some(ui) = ui {
        emit_ui(
            ui,
            UiEvent::Started {
                index: ui.index,
                total: ui.total,
                title: metadata.title.clone(),
            },
        );
    } else if config.log_mode == LogMode::Verbose {
        println!(
            "video: {} [{}] requested={}",
            metadata.title,
            metadata.id,
            config.requested_quality_label()
        );
    }

    if existing_non_empty_file(&final_path)? {
        let result = ProcessResult {
            status: ProcessStatus::Skipped(final_path.clone()),
            timings: ProcessingTimings {
                metadata: metadata_duration,
                download: Duration::ZERO,
                conversion: Duration::ZERO,
                total: total_start.elapsed(),
            },
        };
        if let Some(ui) = ui {
            emit_ui(
                ui,
                UiEvent::Skipped {
                    index: ui.index,
                    path: final_path,
                },
            );
        }
        return Ok(result);
    }

    let (download_duration, conversion_duration) = match config.format {
        OutputFormat::Mp3 => {
            download_and_convert_mp3(url, &final_path, config, ui, metadata.duration_seconds)?
        }
        OutputFormat::Mp4 => (download_mp4(url, &final_path, config, ui)?, Duration::ZERO),
    };

    if let Some(ui) = ui {
        emit_ui(
            ui,
            UiEvent::Downloaded {
                index: ui.index,
                path: final_path.clone(),
            },
        );
    }

    Ok(ProcessResult {
        status: ProcessStatus::Downloaded(final_path),
        timings: ProcessingTimings {
            metadata: metadata_duration,
            download: download_duration,
            conversion: conversion_duration,
            total: total_start.elapsed(),
        },
    })
}

fn process_playlist(
    url: &str,
    playlist: &PlaylistMetadata,
    config: &Config,
) -> Result<(PathBuf, Option<String>), String> {
    let output_dir = playlist_output_dir(&config.output_dir, playlist);
    fs::create_dir_all(&output_dir)
        .map_err(|error| format!("cannot create {}: {error}", output_dir.display()))?;
    fs::create_dir_all(config.tmp_dir())
        .map_err(|error| format!("cannot create {}: {error}", config.tmp_dir().display()))?;

    println!(
        "playlist: {} [{}]",
        if is_missing_yt_field(&playlist.title) {
            "playlist"
        } else {
            playlist.title.as_str()
        },
        playlist.id
    );
    println!("output directory: {}", output_dir.display());

    println!("enumerating playlist entries…");
    let entries = fetch_playlist_entries(
        url,
        config.use_system_certs,
        config.retries(),
        config.tools()?,
    )?;
    let total = entries.len();
    let width = index_width(total);
    let workers = worker_count(config.jobs(), total);
    let theoretical_max =
        theoretical_max_fragment_downloads(config.jobs(), config.concurrent_fragments());
    println!("found {total} entries");
    println!("parallel jobs: {} (workers={workers})", config.jobs());
    println!(
        "workers={}, fragments={}, theoretical max fragment downloads={theoretical_max}",
        config.jobs(),
        config.concurrent_fragments()
    );
    if let Some(warning) = config.resolved.network_warning {
        println!("{warning}");
    }
    if config.format == OutputFormat::Mp3 {
        let max_ffmpeg = theoretical_max_ffmpeg_threads(config.jobs(), config.ffmpeg_threads());
        println!(
            "workers={}, ffmpeg_threads={}, theoretical max FFmpeg threads={max_ffmpeg}",
            config.jobs(),
            config.ffmpeg_threads()
        );
        if let Some(warning) = config.resolved.cpu_warning {
            println!("{warning}");
        }
    }

    #[derive(Debug)]
    struct PlaylistTask {
        position: usize,
        entry: PlaylistEntry,
        filename_prefix: String,
    }

    let tasks: Vec<PlaylistTask> = entries
        .into_iter()
        .enumerate()
        .map(|(offset, entry)| {
            let position = offset + 1;
            let filename_prefix = format_index_prefix(entry.index, width);
            PlaylistTask {
                position,
                entry,
                filename_prefix,
            }
        })
        .collect();

    let config = Arc::new(config.clone());
    let output_format = config.format;
    let output_dir = Arc::new(output_dir);
    let wall_start = Instant::now();

    let ui_options = build_ui_render_options(config.log_mode, config.no_color);
    let (ui_tx, ui_rx) = mpsc::channel::<UiEvent>();
    let ui_thread = spawn_ui_thread(total, ui_options, ui_rx);
    let ui_tx = Arc::new(ui_tx);

    let results = run_bounded_pool(config.jobs(), tasks, {
        let ui_tx = Arc::clone(&ui_tx);
        let config = Arc::clone(&config);
        let output_dir = Arc::clone(&output_dir);
        move |task| {
            let ui = ItemUiContext {
                index: task.position,
                total,
                tx: (*ui_tx).clone(),
                log_mode: config.log_mode,
            };

            let outcome = process_video(
                &task.entry.url,
                output_dir.as_path(),
                Some(task.filename_prefix.as_str()),
                config.as_ref(),
                Some(&ui),
            );

            if let Err(error) = &outcome {
                emit_ui(
                    &ui,
                    UiEvent::Failed {
                        index: ui.index,
                        error: error.clone(),
                    },
                );
            } else if config.log_mode == LogMode::Verbose {
                if let Ok(result) = &outcome {
                    println!("{}", format_process_timing_lines(config.format, result));
                }
            }

            EntryResult {
                index: task.entry.index,
                video_id: task.entry.id,
                outcome,
            }
        }
    });

    drop(ui_tx);
    let _ = ui_thread.join();

    let results = results?;
    let wall = wall_start.elapsed();

    if results.len() != total {
        return Err(format!(
            "internal pool error: expected {total} results, got {}",
            results.len()
        ));
    }

    let summary = aggregate_entry_results(results);
    let failure_lines: Vec<(usize, String)> = summary
        .failures
        .iter()
        .map(|(index, video_id, error)| (*index, format!("{video_id}: {error}")))
        .collect();

    println!();
    println!(
        "{}",
        format_final_summary(
            summary.downloaded,
            summary.skipped,
            summary.failed,
            total,
            output_dir.as_path(),
            &format_duration_secs(wall),
            &failure_lines,
        )
    );
    println!();
    println!(
        "Somme métadonnées : {}s",
        format_duration_secs(summary.timings_sum.metadata)
    );
    println!(
        "Somme téléchargements : {}s",
        format_duration_secs(summary.timings_sum.download)
    );
    println!(
        "Somme conversions : {}s",
        format_duration_secs(summary.timings_sum.conversion)
    );
    println!("(les sommes peuvent dépasser le temps mur à cause du parallélisme)");
    if let Some(avg_download) = average_duration(summary.timings_sum.download, summary.downloaded) {
        println!(
            "Téléchargement moyen : {}s",
            format_duration_secs(avg_download)
        );
    }
    if output_format == OutputFormat::Mp3 {
        if let Some(avg_conversion) =
            average_duration(summary.timings_sum.conversion, summary.downloaded)
        {
            println!(
                "Conversion MP3 moyenne : {}s",
                format_duration_secs(avg_conversion)
            );
        }
    }

    if summary.failed > 0 {
        return Ok((
            output_dir.as_path().to_path_buf(),
            Some(format!(
                "playlist completed with {} failed entr{}",
                summary.failed,
                if summary.failed == 1 { "y" } else { "ies" }
            )),
        ));
    }

    Ok((output_dir.as_path().to_path_buf(), None))
}

fn strip_line_ending(line: &str) -> String {
    line.trim_end_matches(['\r', '\n']).to_string()
}

fn prompt_line(prompt: &str) -> Result<String, String> {
    let mut stdout = io::stdout();
    write!(stdout, "{prompt}").map_err(|error| format!("cannot write prompt: {error}"))?;
    stdout
        .flush()
        .map_err(|error| format!("cannot flush prompt: {error}"))?;

    let mut line = String::new();
    let bytes = io::stdin()
        .read_line(&mut line)
        .map_err(|error| format!("cannot read from stdin: {error}"))?;
    if bytes == 0 {
        return Err("stdin closed before input was provided".into());
    }
    Ok(strip_line_ending(&line))
}

fn parse_yes_no(raw: &str, default_yes: bool) -> YesNoAnswer {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return if default_yes {
            YesNoAnswer::Yes
        } else {
            YesNoAnswer::No
        };
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "o" | "oui" | "y" | "yes" => YesNoAnswer::Yes,
        "n" | "non" | "no" => YesNoAnswer::No,
        _ => YesNoAnswer::Invalid,
    }
}

fn parse_format_choice(raw: &str) -> Result<OutputFormat, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(OutputFormat::Mp3);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "1" | "mp3" => Ok(OutputFormat::Mp3),
        "2" | "mp4" => Ok(OutputFormat::Mp4),
        other => Err(format!(
            "invalid format choice `{other}` (expected 1/mp3 or 2/mp4)"
        )),
    }
}

fn parse_mp3_quality_choice(raw: &str) -> Result<AudioQuality, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(AudioQuality::K320);
    }
    match trimmed {
        "1" => Ok(AudioQuality::K128),
        "2" => Ok(AudioQuality::K192),
        "3" => Ok(AudioQuality::K256),
        "4" => Ok(AudioQuality::K320),
        other => AudioQuality::parse(&other.to_ascii_lowercase()),
    }
}

fn parse_mp4_quality_choice(raw: &str) -> Result<VideoQuality, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(VideoQuality::P1080);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "1" => Ok(VideoQuality::P480),
        "2" => Ok(VideoQuality::P720),
        "3" => Ok(VideoQuality::P1080),
        "4" => Ok(VideoQuality::P1440),
        "5" => Ok(VideoQuality::P2160),
        "6" | "best" | "meilleure" | "meilleure disponible" => Ok(VideoQuality::Best),
        other => VideoQuality::parse(other),
    }
}

fn parse_performance_choice(raw: &str) -> Result<PerformanceProfile, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(PerformanceProfile::Auto);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "1" | "auto" => Ok(PerformanceProfile::Auto),
        "2" | "safe" => Ok(PerformanceProfile::Safe),
        "3" | "balanced" => Ok(PerformanceProfile::Balanced),
        "4" | "fast" => Ok(PerformanceProfile::Fast),
        other => PerformanceProfile::parse(other),
    }
}

fn parse_output_dir_choice(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        PathBuf::from(DEFAULT_OUTPUT_DIR)
    } else {
        PathBuf::from(trimmed)
    }
}

fn parse_optional_override_usize(
    raw: &str,
    parser: fn(&str) -> Result<usize, String>,
) -> Result<Option<usize>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        Ok(None)
    } else {
        parser(trimmed).map(Some)
    }
}

fn parse_retries_choice(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Ok(DEFAULT_RETRIES)
    } else {
        parse_retries(trimmed)
    }
}

fn prompt_until<T, F, S>(source: &mut S, prompt: &str, mut parse: F) -> Result<T, String>
where
    S: PromptSource,
    F: FnMut(&str) -> Result<T, String>,
{
    loop {
        let line = source.read_line(prompt)?;
        match parse(&line) {
            Ok(value) => return Ok(value),
            Err(error) => println!("{error}"),
        }
    }
}

fn prompt_yes_no<S: PromptSource>(
    source: &mut S,
    prompt: &str,
    default_yes: bool,
) -> Result<bool, String> {
    loop {
        let line = source.read_line(prompt)?;
        match parse_yes_no(&line, default_yes) {
            YesNoAnswer::Yes => return Ok(true),
            YesNoAnswer::No => return Ok(false),
            YesNoAnswer::Invalid => {
                println!("Réponse invalide. Entrez oui ou non.");
            }
        }
    }
}

fn prompt_required_url<S: PromptSource>(source: &mut S) -> Result<String, String> {
    loop {
        let line = source.read_line("URL YouTube de la vidéo ou playlist :\n> ")?;
        let url = line.trim().to_string();
        if url.is_empty() {
            println!("URL obligatoire.");
            continue;
        }
        return Ok(url);
    }
}

fn print_interactive_banner() {
    println!("========================================");
    println!(" PlaylistForge");
    println!("========================================");
    println!("Téléchargement vidéo ou playlist");
    println!("Formats : MP3 / MP4");
    println!("Mode performance automatique disponible");
    println!();
}

fn print_interactive_summary(config: &Config) {
    println!();
    println!("Configuration");
    println!("-------------");
    println!("URL : {}", config.url);
    println!(
        "Format : {}",
        match config.format {
            OutputFormat::Mp3 => "MP3",
            OutputFormat::Mp4 => "MP4",
        }
    );
    println!("Qualité demandée : {}", config.requested_quality_label());
    println!("Dossier : {}", config.output_dir.display());
    println!("Performance : {}", config.requested.profile.label());
    println!(
        "Certificats système : {}",
        if config.use_system_certs {
            "oui"
        } else {
            "non"
        }
    );
    println!("Affichage : {}", config.log_mode.label());
    println!(
        "Ouvrir le dossier : {}",
        if config.open_output { "oui" } else { "non" }
    );
    println!();
    println!("Paramètres résolus");
    println!("------------------");
    println!("CPU logiques : {}", config.resolved.logical_cpus);
    println!(
        "Jobs : {}{}",
        config.resolved.jobs,
        format_override_label(config.resolved.jobs_manual)
    );
    println!(
        "Fragments : {}{}",
        config.resolved.concurrent_fragments,
        format_override_label(config.resolved.fragments_manual)
    );
    println!(
        "Threads FFmpeg : {}{}",
        config.resolved.ffmpeg_threads,
        format_override_label(config.resolved.threads_manual)
    );
    println!("Retries : {}", config.resolved.retries);
    println!();
}

fn interactive_config() -> Result<InteractiveOutcome, String> {
    interactive_config_with(
        &mut StdinPrompt,
        effective_logical_cpus(logical_cpu_count()),
    )
}

fn interactive_config_with<S: PromptSource>(
    source: &mut S,
    logical_cpus: usize,
) -> Result<InteractiveOutcome, String> {
    print_interactive_banner();

    let url = prompt_required_url(source)?;

    println!("Format de sortie :");
    println!("  1. MP3");
    println!("  2. MP4");
    let format = prompt_until(source, "Choix [1] :\n> ", parse_format_choice)?;

    let (audio_quality, video_quality) = match format {
        OutputFormat::Mp3 => {
            println!("Qualité MP3 :");
            println!("  1. 128k");
            println!("  2. 192k");
            println!("  3. 256k");
            println!("  4. 320k");
            let quality = prompt_until(source, "Choix [4] :\n> ", parse_mp3_quality_choice)?;
            (Some(quality), None)
        }
        OutputFormat::Mp4 => {
            println!("Qualité MP4 :");
            println!("  1. 480p");
            println!("  2. 720p");
            println!("  3. 1080p");
            println!("  4. 1440p");
            println!("  5. 2160p");
            println!("  6. Meilleure disponible");
            let quality = prompt_until(source, "Choix [3] :\n> ", parse_mp4_quality_choice)?;
            (None, Some(quality))
        }
    };

    let output_dir =
        parse_output_dir_choice(&source.read_line("Dossier de sortie [downloads] :\n> ")?);

    println!("Profil de performance :");
    println!("  1. Auto — recommandé");
    println!("  2. Safe — charge minimale");
    println!("  3. Balanced — compromis fixe");
    println!("  4. Fast — concurrence plus élevée");
    let profile = prompt_until(source, "Choix [1] :\n> ", parse_performance_choice)?;

    let configure_advanced = prompt_yes_no(
        source,
        "Configurer les options avancées ? [o/N] :\n> ",
        false,
    )?;

    let mut jobs = None;
    let mut concurrent_fragments = None;
    let mut ffmpeg_threads = None;
    let mut retries = DEFAULT_RETRIES;
    let use_system_certs;

    if configure_advanced {
        jobs = prompt_until(source, "Jobs [auto] :\n> ", |raw| {
            parse_optional_override_usize(raw, parse_jobs)
        })?;
        concurrent_fragments = prompt_until(source, "Concurrent fragments [auto] :\n> ", |raw| {
            parse_optional_override_usize(raw, parse_concurrent_fragments)
        })?;
        ffmpeg_threads = prompt_until(source, "Threads FFmpeg [auto] :\n> ", |raw| {
            parse_optional_override_usize(raw, parse_ffmpeg_threads)
        })?;
        retries = prompt_until(source, "Retries [3] :\n> ", parse_retries_choice)?;
        println!(
            "Utilise le magasin de certificats système à la place du bundle certifi de yt-dlp."
        );
        println!(
            "Peut être utile avec un certificat local, d’entreprise ou un environnement TLS particulier."
        );
        use_system_certs = prompt_yes_no(
            source,
            "Utiliser les certificats système ? [o/N] :\n> ",
            false,
        )?;
    } else {
        println!(
            "Utilise le magasin de certificats système à la place du bundle certifi de yt-dlp."
        );
        println!(
            "Peut être utile avec un certificat local, d’entreprise ou un environnement TLS particulier."
        );
        use_system_certs = prompt_yes_no(
            source,
            "Utiliser les certificats système ? [o/N] :\n> ",
            false,
        )?;
    }

    let verbose_logs = prompt_yes_no(source, "Afficher les logs détaillés ? [o/N] :\n> ", false)?;
    let open_output = prompt_yes_no(source, "Ouvrir le dossier à la fin ? [O/n] :\n> ", true)?;

    let requested = RequestedPerformance {
        profile,
        jobs,
        concurrent_fragments,
        ffmpeg_threads,
        retries,
    };
    let resolved = resolve_performance(&requested, logical_cpus);
    let config = Config {
        url,
        output_dir,
        format,
        audio_quality,
        video_quality,
        use_system_certs,
        log_mode: if verbose_logs {
            LogMode::Verbose
        } else {
            LogMode::Compact
        },
        open_output,
        no_color: false,
        is_interactive: true,
        requested,
        resolved,
        tools: None,
    };

    print_interactive_summary(&config);

    let launch = prompt_yes_no(source, "Lancer le téléchargement ? [O/n] :\n> ", true)?;
    if launch {
        Ok(InteractiveOutcome::Launch(Box::new(config)))
    } else {
        println!("Téléchargement annulé.");
        Ok(InteractiveOutcome::Cancelled)
    }
}

fn run_download(config: Config) -> Result<(), String> {
    let mut config = finalize_config(config, effective_logical_cpus(logical_cpu_count()));
    let mut tools = resolve_external_tools()?;
    check_tool(&tools.yt_dlp, "--version")?;
    check_tool(&tools.ffmpeg, "-version")?;
    let deno_status = tools.deno.as_ref().map(check_deno);
    let mut deno_error = None;
    let deno_version = match deno_status {
        Some(Ok(version)) => Some(version),
        Some(Err(error)) => {
            tools.deno = None;
            deno_error = Some(error);
            None
        }
        None => None,
    };
    print_external_tools(&tools);
    if let Some(deno_version) = deno_version {
        let deno = tools.deno.as_ref().expect("validated Deno must be present");
        println!(
            "Runtime JavaScript : Deno {}.{}.{} (source: {}, path: {})",
            deno_version.0,
            deno_version.1,
            deno_version.2,
            tool_source_label(deno.source),
            deno.path.display()
        );
    } else {
        println!("Runtime JavaScript : non détecté");
        eprintln!(
            "Avertissement : l’extraction YouTube peut être moins fiable et certains formats peuvent manquer."
        );
        if config.log_mode == LogMode::Verbose {
            if let Some(error) = deno_error {
                eprintln!("Détail Deno : {error}");
            }
        }
    }
    config.tools = Some(tools);

    if config.use_system_certs {
        println!(
            "using system certificate store \
(--compat-options no-certifi); TLS verification remains enabled"
        );
    }

    match config.format {
        OutputFormat::Mp3 | OutputFormat::Mp4 => {
            println!(
                "format={} requested_quality={}",
                config.format.extension(),
                config.requested_quality_label()
            );
        }
    }
    println!("output root: {}", config.output_dir.display());
    println!(
        "retries={} (max attempts={})",
        config.retries(),
        max_attempts(config.retries())
    );
    print_performance_configuration(&config.resolved);
    println!("affichage: {}", config.log_mode.label());

    fs::create_dir_all(&config.output_dir)
        .map_err(|error| format!("cannot create {}: {error}", config.output_dir.display()))?;
    fs::create_dir_all(config.tmp_dir())
        .map_err(|error| format!("cannot create {}: {error}", config.tmp_dir().display()))?;

    let mut output_folder = config.output_dir.clone();
    let download_result = match probe_playlist(
        &config.url,
        config.use_system_certs,
        config.retries(),
        config.tools()?,
    )? {
        Some(playlist) => match process_playlist(&config.url, &playlist, &config) {
            Ok((folder, None)) => {
                output_folder = folder;
                Ok(())
            }
            Ok((folder, Some(error))) => {
                output_folder = folder;
                Err(error)
            }
            Err(error) => Err(error),
        },
        None => {
            println!("detected single video URL");
            let ui_options = build_ui_render_options(config.log_mode, config.no_color);
            let (ui_tx, ui_rx) = mpsc::channel::<UiEvent>();
            let ui_thread = spawn_ui_thread(1, ui_options, ui_rx);
            let ui = ItemUiContext {
                index: 1,
                total: 1,
                tx: ui_tx,
                log_mode: config.log_mode,
            };
            let wall_start = Instant::now();
            let result = process_video(&config.url, &config.output_dir, None, &config, Some(&ui));
            if let Err(error) = &result {
                emit_ui(
                    &ui,
                    UiEvent::Failed {
                        index: ui.index,
                        error: error.clone(),
                    },
                );
            }
            drop(ui);
            let _ = ui_thread.join();

            match result {
                Ok(process) => {
                    let (downloaded, skipped, failed, failures) = match &process.status {
                        ProcessStatus::Downloaded(path) => {
                            if config.log_mode == LogMode::Verbose {
                                println!("downloaded: {}", path.display());
                                println!(
                                    "{}",
                                    format_process_timing_lines(config.format, &process)
                                );
                            }
                            (1, 0, 0, Vec::new())
                        }
                        ProcessStatus::Skipped(path) => {
                            if config.log_mode == LogMode::Verbose {
                                println!("skipped: {}", path.display());
                                println!(
                                    "{}",
                                    format_process_timing_lines(config.format, &process)
                                );
                            }
                            (0, 1, 0, Vec::new())
                        }
                    };
                    println!();
                    println!(
                        "{}",
                        format_final_summary(
                            downloaded,
                            skipped,
                            failed,
                            1,
                            &config.output_dir,
                            &format_duration_secs(wall_start.elapsed()),
                            &failures,
                        )
                    );
                    output_folder = config.output_dir.clone();
                    Ok(())
                }
                Err(error) => {
                    println!();
                    println!(
                        "{}",
                        format_final_summary(
                            0,
                            0,
                            1,
                            1,
                            &config.output_dir,
                            &format_duration_secs(wall_start.elapsed()),
                            &[(1usize, error.clone())],
                        )
                    );
                    Err(error)
                }
            }
        }
    };

    if config.open_output {
        if let Err(error) = open_output_directory(&output_folder) {
            eprintln!("warning: impossible d’ouvrir le dossier : {error}");
        }
    }

    if config.is_interactive {
        println!();
        let _ = prompt_line("Appuyez sur Entrée pour quitter…");
    }

    download_result
}

fn main() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    let action = if args.len() <= 1 {
        match interactive_config()? {
            InteractiveOutcome::Cancelled => return Ok(()),
            InteractiveOutcome::Launch(config) => CliAction::Run(config),
        }
    } else {
        parse_args(&args)?
    };

    match action {
        CliAction::Help => {
            print!("{HELP}");
            Ok(())
        }
        CliAction::Run(config) => run_download(*config),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn args(values: &[&str]) -> Vec<String> {
        std::iter::once("auto_download_ytb_playlist".to_string())
            .chain(values.iter().map(|value| (*value).to_string()))
            .collect()
    }

    fn run_config(values: &[&str]) -> Config {
        run_config_with_cpus(values, 8)
    }

    fn run_config_with_cpus(values: &[&str], logical_cpus: usize) -> Config {
        match parse_args(&args(values)).expect("parse should succeed") {
            CliAction::Run(config) => finalize_config(*config, logical_cpus),
            CliAction::Help => panic!("expected Run, got Help"),
        }
    }

    fn requested(values: &[&str]) -> RequestedPerformance {
        run_config(values).requested
    }

    #[test]
    fn replaces_windows_forbidden_characters() {
        assert_eq!(
            sanitize_filename(r#"a<b>c:d"e/f\g|h?i*j"#),
            "a_b_c_d_e_f_g_h_i_j"
        );
    }

    #[test]
    fn collapses_multiple_spaces() {
        assert_eq!(sanitize_filename("hello    world"), "hello world");
    }

    #[test]
    fn trims_trailing_spaces_and_dots() {
        assert_eq!(sanitize_filename("track name . . "), "track name");
    }

    #[test]
    fn empty_title_becomes_untitled() {
        assert_eq!(sanitize_filename("   ...   "), "untitled");
        assert_eq!(sanitize_filename(""), "untitled");
    }

    #[test]
    fn reserved_windows_names_are_escaped() {
        assert_eq!(sanitize_filename("CON"), "CON_");
        assert_eq!(sanitize_filename("prn"), "prn_");
        assert_eq!(sanitize_filename("COM1"), "COM1_");
        assert_eq!(sanitize_filename("lpt9"), "lpt9_");
    }

    #[test]
    fn keeps_accents_and_unicode() {
        assert_eq!(
            sanitize_filename("Été déjà 日本語 🎵"),
            "Été déjà 日本語 🎵"
        );
    }

    #[test]
    fn truncates_overlong_titles() {
        let long = "あ".repeat(200);
        let sanitized = sanitize_filename(&long);
        assert_eq!(sanitized.chars().count(), 150);
    }

    #[test]
    fn removes_control_characters() {
        assert_eq!(sanitize_filename("hello\u{0001}world\n"), "helloworld");
    }

    #[test]
    fn index_width_uses_minimum_two_digits() {
        assert_eq!(index_width(1), 2);
        assert_eq!(index_width(9), 2);
        assert_eq!(index_width(10), 2);
        assert_eq!(index_width(99), 2);
        assert_eq!(index_width(100), 3);
        assert_eq!(index_width(1000), 4);
    }

    #[test]
    fn formats_zero_padded_index_prefix() {
        assert_eq!(format_index_prefix(1, 2), "01 - ");
        assert_eq!(format_index_prefix(3, 3), "003 - ");
        assert_eq!(format_index_prefix(24, 2), "24 - ");
    }

    #[test]
    fn parses_valid_playlist_entry_line() {
        let entry = parse_playlist_entry_line("3\tabc123\thttps://www.youtube.com/watch?v=abc123")
            .expect("valid entry");
        assert_eq!(entry.index, 3);
        assert_eq!(entry.id, "abc123");
        assert_eq!(entry.url, "https://www.youtube.com/watch?v=abc123");
    }

    #[test]
    fn builds_watch_url_when_url_field_is_not_absolute() {
        let entry = parse_playlist_entry_line("1\tMt6DSkL18Lo\tMt6DSkL18Lo").expect("valid");
        assert_eq!(entry.url, "https://www.youtube.com/watch?v=Mt6DSkL18Lo");
    }

    #[test]
    fn rejects_invalid_playlist_entry_lines() {
        assert!(parse_playlist_entry_line("").is_err());
        assert!(parse_playlist_entry_line("1\tonly-two-fields").is_err());
        assert!(parse_playlist_entry_line("x\tid\thttps://example.com").is_err());
        assert!(parse_playlist_entry_line("1\tNA\thttps://example.com").is_err());
        assert!(parse_playlist_entry_line("1\t\thttps://example.com").is_err());
    }

    #[test]
    fn builds_playlist_directory_with_unicode_title() {
        let metadata = PlaylistMetadata {
            id: "PLdemo".into(),
            title: "Été déjà 日本語".into(),
        };
        let path = playlist_output_dir(Path::new("downloads"), &metadata);
        assert_eq!(
            path,
            Path::new("downloads").join("Été déjà 日本語 [PLdemo]")
        );
    }

    #[test]
    fn playlist_directory_falls_back_when_title_missing() {
        let metadata = PlaylistMetadata {
            id: "PLempty".into(),
            title: "NA".into(),
        };
        let path = playlist_output_dir(Path::new("downloads"), &metadata);
        assert_eq!(path, Path::new("downloads").join("playlist [PLempty]"));

        let empty_title = PlaylistMetadata {
            id: "PLempty2".into(),
            title: String::new(),
        };
        let path = playlist_output_dir(Path::new("downloads"), &empty_title);
        assert_eq!(path, Path::new("downloads").join("playlist [PLempty2]"));
    }

    #[test]
    fn parse_defaults_to_mp3_320k_downloads() {
        let config = run_config(&["https://example.com/watch?v=1"]);
        assert_eq!(config.format, OutputFormat::Mp3);
        assert_eq!(config.audio_quality, Some(AudioQuality::K320));
        assert_eq!(config.video_quality, None);
        assert_eq!(config.output_dir, PathBuf::from("downloads"));
        assert!(!config.use_system_certs);
        assert_eq!(config.retries(), 3);
        assert_eq!(config.requested.profile, PerformanceProfile::Auto);
        assert_eq!(config.requested.jobs, None);
        assert_eq!(config.requested.concurrent_fragments, None);
        assert_eq!(config.requested.ffmpeg_threads, None);
        assert_eq!(config.jobs(), 3);
        assert_eq!(config.concurrent_fragments(), 4);
        assert_eq!(config.ffmpeg_threads(), 1);
    }

    #[test]
    fn parse_mp3_192k() {
        let config = run_config(&[
            "--format",
            "mp3",
            "--quality",
            "192k",
            "https://example.com/v",
        ]);
        assert_eq!(config.format, OutputFormat::Mp3);
        assert_eq!(config.audio_quality, Some(AudioQuality::K192));
        assert_eq!(config.resolved_audio_quality().as_bitrate(), "192k");
    }

    #[test]
    fn parse_mp4_1080p() {
        let config = run_config(&[
            "--format",
            "mp4",
            "--quality",
            "1080p",
            "https://example.com/v",
        ]);
        assert_eq!(config.format, OutputFormat::Mp4);
        assert_eq!(config.video_quality, Some(VideoQuality::P1080));
        assert_eq!(config.audio_quality, None);
    }

    #[test]
    fn parse_rejects_invalid_quality() {
        let err = parse_args(&args(&[
            "--format",
            "mp3",
            "--quality",
            "999k",
            "https://example.com/v",
        ]))
        .expect_err("invalid quality");
        assert!(err.contains("invalid MP3 quality"));
    }

    #[test]
    fn parse_rejects_incompatible_quality() {
        let err = parse_args(&args(&[
            "--format",
            "mp3",
            "--quality",
            "1080p",
            "https://example.com/v",
        ]))
        .expect_err("incompatible");
        assert!(err.contains("incompatible"));

        let err = parse_args(&args(&[
            "--format",
            "mp4",
            "--quality",
            "320k",
            "https://example.com/v",
        ]))
        .expect_err("incompatible");
        assert!(err.contains("incompatible"));
    }

    #[test]
    fn parse_rejects_unknown_option() {
        let err = parse_args(&args(&["--nope", "https://example.com/v"])).expect_err("unknown");
        assert!(err.contains("unknown option"));
    }

    #[test]
    fn parse_rejects_missing_output_value() {
        let err = parse_args(&args(&["--output"])).expect_err("missing");
        assert!(err.contains("missing value after `--output`"));
    }

    #[test]
    fn parse_custom_output_path() {
        let config = run_config(&["--output", r"D:\Media", "https://example.com/v"]);
        assert_eq!(config.output_dir, PathBuf::from(r"D:\Media"));
    }

    #[test]
    fn final_extension_depends_on_format() {
        let metadata = VideoMetadata {
            id: "abc".into(),
            title: "Song".into(),
            duration_seconds: None,
        };
        let mp3 = run_config(&["--format", "mp3", "--quality", "320k", "https://x"]);
        let mp4 = run_config(&["--format", "mp4", "--quality", "1080p", "https://x"]);
        assert_eq!(
            final_filename(&metadata, None, &mp3),
            "Song [abc] [320k].mp3"
        );
        assert_eq!(
            final_filename(&metadata, Some("01 - "), &mp4),
            "01 - Song [abc] [1080p].mp4"
        );
    }

    #[test]
    fn mp4_selector_matches_resolution() {
        assert_eq!(
            mp4_format_selector(VideoQuality::P480),
            "bestvideo[height<=480]+bestaudio/best[height<=480]"
        );
        assert_eq!(
            mp4_format_selector(VideoQuality::P720),
            "bestvideo[height<=720]+bestaudio/best[height<=720]"
        );
        assert_eq!(
            mp4_format_selector(VideoQuality::P1080),
            "bestvideo[height<=1080]+bestaudio/best[height<=1080]"
        );
        assert_eq!(
            mp4_format_selector(VideoQuality::Best),
            "bestvideo+bestaudio/best"
        );
    }

    #[test]
    fn ffmpeg_bitrate_matches_audio_quality() {
        assert_eq!(AudioQuality::K128.as_bitrate(), "128k");
        assert_eq!(AudioQuality::K192.as_bitrate(), "192k");
        assert_eq!(AudioQuality::K256.as_bitrate(), "256k");
        assert_eq!(AudioQuality::K320.as_bitrate(), "320k");
    }

    #[test]
    fn filename_mp3_192k() {
        let metadata = VideoMetadata {
            id: "Mt6DSkL18Lo".into(),
            title: "Marcus King - Sucker Lyrics".into(),
            duration_seconds: None,
        };
        let config = run_config(&[
            "--format",
            "mp3",
            "--quality",
            "192k",
            "https://example.com/v",
        ]);
        assert_eq!(
            final_filename(&metadata, None, &config),
            "Marcus King - Sucker Lyrics [Mt6DSkL18Lo] [192k].mp3"
        );
    }

    #[test]
    fn filename_mp3_320k() {
        let metadata = VideoMetadata {
            id: "Mt6DSkL18Lo".into(),
            title: "Marcus King - Sucker Lyrics".into(),
            duration_seconds: None,
        };
        let config = run_config(&[
            "--format",
            "mp3",
            "--quality",
            "320k",
            "https://example.com/v",
        ]);
        assert_eq!(
            final_filename(&metadata, None, &config),
            "Marcus King - Sucker Lyrics [Mt6DSkL18Lo] [320k].mp3"
        );
    }

    #[test]
    fn filename_mp4_720p() {
        let metadata = VideoMetadata {
            id: "Mt6DSkL18Lo".into(),
            title: "Marcus King - Sucker Lyrics".into(),
            duration_seconds: None,
        };
        let config = run_config(&[
            "--format",
            "mp4",
            "--quality",
            "720p",
            "https://example.com/v",
        ]);
        assert_eq!(
            final_filename(&metadata, None, &config),
            "Marcus King - Sucker Lyrics [Mt6DSkL18Lo] [720p].mp4"
        );
    }

    #[test]
    fn filename_mp4_best() {
        let metadata = VideoMetadata {
            id: "abc123".into(),
            title: "Demo".into(),
            duration_seconds: None,
        };
        let config = run_config(&[
            "--format",
            "mp4",
            "--quality",
            "best",
            "https://example.com/v",
        ]);
        assert_eq!(
            final_filename(&metadata, None, &config),
            "Demo [abc123] [best].mp4"
        );
    }

    #[test]
    fn filename_playlist_prefix_with_quality() {
        let metadata = VideoMetadata {
            id: "vid1".into(),
            title: "Track One".into(),
            duration_seconds: None,
        };
        let config = run_config(&[
            "--format",
            "mp3",
            "--quality",
            "192k",
            "https://example.com/v",
        ]);
        assert_eq!(
            final_filename(&metadata, Some("01 - "), &config),
            "01 - Track One [vid1] [192k].mp3"
        );
    }

    #[test]
    fn distinct_paths_for_mp3_qualities() {
        let metadata = VideoMetadata {
            id: "id".into(),
            title: "Song".into(),
            duration_seconds: None,
        };
        let q192 = run_config(&["--format", "mp3", "--quality", "192k", "https://x"]);
        let q320 = run_config(&["--format", "mp3", "--quality", "320k", "https://x"]);
        let path_192 = final_media_path(Path::new("out"), &metadata, None, &q192);
        let path_320 = final_media_path(Path::new("out"), &metadata, None, &q320);
        assert_ne!(path_192, path_320);
        assert!(path_192.to_string_lossy().contains("[192k].mp3"));
        assert!(path_320.to_string_lossy().contains("[320k].mp3"));
    }

    #[test]
    fn distinct_paths_for_mp4_resolutions() {
        let metadata = VideoMetadata {
            id: "id".into(),
            title: "Song".into(),
            duration_seconds: None,
        };
        let p720 = run_config(&["--format", "mp4", "--quality", "720p", "https://x"]);
        let p1080 = run_config(&["--format", "mp4", "--quality", "1080p", "https://x"]);
        let path_720 = final_media_path(Path::new("out"), &metadata, None, &p720);
        let path_1080 = final_media_path(Path::new("out"), &metadata, None, &p1080);
        assert_ne!(path_720, path_1080);
    }

    #[test]
    fn distinct_paths_for_mp3_and_mp4() {
        let metadata = VideoMetadata {
            id: "id".into(),
            title: "Song".into(),
            duration_seconds: None,
        };
        let mp3 = run_config(&["--format", "mp3", "--quality", "320k", "https://x"]);
        let mp4 = run_config(&["--format", "mp4", "--quality", "1080p", "https://x"]);
        assert_ne!(
            final_media_path(Path::new("out"), &metadata, None, &mp3),
            final_media_path(Path::new("out"), &metadata, None, &mp4)
        );
    }

    #[test]
    fn quality_suffix_is_before_extension() {
        let metadata = VideoMetadata {
            id: "id".into(),
            title: "Song".into(),
            duration_seconds: None,
        };
        let config = run_config(&["--format", "mp3", "--quality", "256k", "https://x"]);
        let name = final_filename(&metadata, None, &config);
        assert!(name.ends_with("[256k].mp3"));
        assert!(!name.ends_with(".mp3[256k]"));
    }

    #[test]
    fn filename_keeps_unicode_and_sanitization() {
        let metadata = VideoMetadata {
            id: "uid".into(),
            title: "Été déjà: 日本語?".into(),
            duration_seconds: None,
        };
        let config = run_config(&["--format", "mp4", "--quality", "720p", "https://x"]);
        assert_eq!(
            final_filename(&metadata, Some("02 - "), &config),
            "02 - Été déjà_ 日本語_ [uid] [720p].mp4"
        );
    }

    #[test]
    fn requested_quality_label_matches_format() {
        let mp3 = run_config(&["--format", "mp3", "--quality", "192k", "https://x"]);
        let mp4 = run_config(&["--format", "mp4", "--quality", "best", "https://x"]);
        assert_eq!(mp3.requested_quality_label(), "192k");
        assert_eq!(mp4.requested_quality_label(), "best");
    }

    #[test]
    fn parse_retries_default_is_three() {
        let config = run_config(&["https://example.com/v"]);
        assert_eq!(config.retries(), DEFAULT_RETRIES);
        assert_eq!(max_attempts(config.retries()), 4);
    }

    #[test]
    fn parse_retries_zero() {
        let config = run_config(&["--retries", "0", "https://example.com/v"]);
        assert_eq!(config.retries(), 0);
        assert_eq!(max_attempts(config.retries()), 1);
    }

    #[test]
    fn parse_retries_ten() {
        let config = run_config(&["--retries", "10", "https://example.com/v"]);
        assert_eq!(config.retries(), 10);
        assert_eq!(max_attempts(config.retries()), 11);
    }

    #[test]
    fn parse_rejects_retries_eleven() {
        let err = parse_args(&args(&["--retries", "11", "https://example.com/v"]))
            .expect_err("retries 11");
        assert!(err.contains("0") && err.contains("10"));
    }

    #[test]
    fn parse_rejects_non_numeric_retries() {
        let err = parse_args(&args(&["--retries", "invalid", "https://example.com/v"]))
            .expect_err("non numeric");
        assert!(err.contains("invalid --retries"));
    }

    #[test]
    fn parse_rejects_missing_retries_value() {
        let err = parse_args(&args(&["--retries"])).expect_err("missing");
        assert!(err.contains("missing value after `--retries`"));
    }

    #[test]
    fn retry_delay_sequence_is_progressive_and_capped() {
        assert_eq!(retry_delay_secs_after_attempt(1), 1);
        assert_eq!(retry_delay_secs_after_attempt(2), 2);
        assert_eq!(retry_delay_secs_after_attempt(3), 4);
        assert_eq!(retry_delay_secs_after_attempt(4), 8);
        assert_eq!(retry_delay_secs_after_attempt(5), 8);
    }

    #[test]
    fn with_retry_succeeds_immediately_without_sleep() {
        let mut sleeps = Vec::new();
        let mut calls = 0u32;
        let result = with_retry(
            "unit",
            3,
            |delay| sleeps.push(delay),
            false,
            |_| {
                calls += 1;
                Ok(42)
            },
        );
        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls, 1);
        assert!(sleeps.is_empty());
    }

    #[test]
    fn with_retry_recovers_after_transient_failure() {
        let mut sleeps = Vec::new();
        let mut calls = 0u32;
        let result = with_retry(
            "unit",
            3,
            |delay| sleeps.push(delay),
            false,
            |_| {
                calls += 1;
                if calls == 1 {
                    Err("temporary".into())
                } else {
                    Ok("ok")
                }
            },
        );
        assert_eq!(result.unwrap(), "ok");
        assert_eq!(calls, 2);
        assert_eq!(sleeps, vec![1]);
    }

    #[test]
    fn with_retry_exhausts_attempts_on_permanent_failure() {
        let mut sleeps = Vec::new();
        let mut calls = 0u32;
        let result: Result<(), String> = with_retry(
            "unit",
            2,
            |delay| sleeps.push(delay),
            false,
            |_| {
                calls += 1;
                Err(format!("boom {calls}"))
            },
        );
        let err = result.expect_err("should fail");
        assert!(err.contains("after 3 attempts"));
        assert!(err.contains("boom 3"));
        assert_eq!(calls, 3);
        assert_eq!(sleeps, vec![1, 2]);
    }

    #[test]
    fn with_retry_zero_means_single_attempt() {
        let mut sleeps = Vec::new();
        let mut calls = 0u32;
        let result: Result<(), String> = with_retry(
            "unit",
            0,
            |delay| sleeps.push(delay),
            false,
            |_| {
                calls += 1;
                Err("fail".into())
            },
        );
        assert!(result.expect_err("fail").contains("after 1 attempts"));
        assert_eq!(calls, 1);
        assert!(sleeps.is_empty());
    }

    #[test]
    fn parse_jobs_default_is_unspecified_then_auto_resolved() {
        let config = run_config(&["https://example.com/v"]);
        assert_eq!(config.requested.jobs, None);
        assert_eq!(config.jobs(), 3);
    }

    #[test]
    fn parse_jobs_one() {
        let config = run_config(&["--jobs", "1", "https://example.com/v"]);
        assert_eq!(config.requested.jobs, Some(1));
        assert_eq!(config.jobs(), 1);
        assert!(config.resolved.jobs_manual);
    }

    #[test]
    fn parse_jobs_eight() {
        let config = run_config(&["--jobs", "8", "https://example.com/v"]);
        assert_eq!(config.requested.jobs, Some(8));
        assert_eq!(config.jobs(), 8);
    }

    #[test]
    fn parse_rejects_jobs_zero() {
        let err = parse_args(&args(&["--jobs", "0", "https://example.com/v"])).expect_err("jobs 0");
        assert!(err.contains("1") && err.contains("8"));
    }

    #[test]
    fn parse_rejects_jobs_nine() {
        let err = parse_args(&args(&["--jobs", "9", "https://example.com/v"])).expect_err("jobs 9");
        assert!(err.contains("must be between 1 and 8"));
    }

    #[test]
    fn parse_rejects_invalid_jobs() {
        let err =
            parse_args(&args(&["--jobs", "nope", "https://example.com/v"])).expect_err("invalid");
        assert!(err.contains("invalid --jobs"));
    }

    #[test]
    fn parse_rejects_missing_jobs_value() {
        let err = parse_args(&args(&["--jobs"])).expect_err("missing");
        assert!(err.contains("missing value after `--jobs`"));
    }

    #[test]
    fn worker_count_is_capped_by_task_count() {
        assert_eq!(worker_count(3, 0), 0);
        assert_eq!(worker_count(3, 1), 1);
        assert_eq!(worker_count(3, 3), 3);
        assert_eq!(worker_count(3, 10), 3);
        assert_eq!(worker_count(8, 2), 2);
    }

    #[test]
    fn bounded_pool_runs_every_task_exactly_once() {
        let tasks: Vec<usize> = (1..=10).collect();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_worker = Arc::clone(&seen);
        let results = run_bounded_pool(3, tasks, move |value| {
            seen_worker.lock().expect("lock").push(value);
            value * 2
        })
        .expect("pool");
        assert_eq!(results.len(), 10);
        let mut seen = seen.lock().expect("lock").clone();
        seen.sort_unstable();
        assert_eq!(seen, (1..=10).collect::<Vec<_>>());
        let mut doubled = results;
        doubled.sort_unstable();
        assert_eq!(doubled, (1..=10).map(|n| n * 2).collect::<Vec<_>>());
    }

    #[test]
    fn bounded_pool_handles_single_and_empty_task_lists() {
        let empty: Vec<usize> = Vec::new();
        assert!(run_bounded_pool(3, empty, |n| n).unwrap().is_empty());

        let one = run_bounded_pool(4, vec![7], |n| n + 1).expect("one");
        assert_eq!(one, vec![8]);
    }

    fn sample_result(status: ProcessStatus, timings: ProcessingTimings) -> ProcessResult {
        ProcessResult { status, timings }
    }

    #[test]
    fn bounded_pool_counts_success_skip_and_error() {
        let tasks = vec![
            EntryResult {
                index: 2,
                video_id: "b".into(),
                outcome: Ok(sample_result(
                    ProcessStatus::Skipped(PathBuf::from("b.mp3")),
                    ProcessingTimings::default(),
                )),
            },
            EntryResult {
                index: 1,
                video_id: "a".into(),
                outcome: Ok(sample_result(
                    ProcessStatus::Downloaded(PathBuf::from("a.mp3")),
                    ProcessingTimings {
                        metadata: Duration::from_millis(100),
                        download: Duration::from_millis(500),
                        conversion: Duration::from_millis(200),
                        total: Duration::from_millis(800),
                    },
                )),
            },
            EntryResult {
                index: 3,
                video_id: "c".into(),
                outcome: Err("boom".into()),
            },
        ];
        // Simulate pool identity passthrough then aggregate.
        let results = run_bounded_pool(2, tasks, |item| item).expect("pool");
        let summary = aggregate_entry_results(results);
        assert_eq!(summary.downloaded, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(summary.failures[0].0, 3);
        assert_eq!(summary.failures[0].1, "c");
        assert_eq!(summary.timings_sum.download, Duration::from_millis(500));
        assert_eq!(summary.timings_sum.conversion, Duration::from_millis(200));
    }

    #[test]
    fn aggregate_sorts_failures_by_index() {
        let summary = aggregate_entry_results(vec![
            EntryResult {
                index: 5,
                video_id: "e".into(),
                outcome: Err("five".into()),
            },
            EntryResult {
                index: 2,
                video_id: "b".into(),
                outcome: Err("two".into()),
            },
            EntryResult {
                index: 4,
                video_id: "d".into(),
                outcome: Ok(sample_result(
                    ProcessStatus::Downloaded(PathBuf::from("d.mp3")),
                    ProcessingTimings::default(),
                )),
            },
        ]);
        assert_eq!(
            summary
                .failures
                .iter()
                .map(|(index, _, _)| *index)
                .collect::<Vec<_>>(),
            vec![2, 5]
        );
    }

    #[test]
    fn bounded_pool_survives_task_errors_without_deadlock() {
        let results = run_bounded_pool(3, vec![1, 2, 3, 4], |n| {
            if n % 2 == 0 {
                Err::<usize, String>(format!("fail {n}"))
            } else {
                Ok(n)
            }
        })
        .expect("pool");
        assert_eq!(results.len(), 4);
        assert!(results.iter().any(|r| r.is_err()));
        assert!(results.iter().any(|r| r.is_ok()));
    }

    #[test]
    fn bounded_pool_detects_worker_panic() {
        let err = run_bounded_pool(2, vec![1, 2, 3], |n| {
            if n == 2 {
                panic!("simulated worker panic");
            }
            n
        })
        .expect_err("panic should surface");
        assert!(err.to_lowercase().contains("panic"));
    }

    #[test]
    fn progress_label_is_zero_padded() {
        assert_eq!(progress_label(2, 24), "[02/24]");
        assert_eq!(progress_label(3, 6), "[03/06]");
    }

    #[test]
    fn parse_concurrent_fragments_default_is_unspecified_then_auto_resolved() {
        let config = run_config(&["https://example.com/v"]);
        assert_eq!(config.requested.concurrent_fragments, None);
        assert_eq!(config.concurrent_fragments(), 4);
    }

    #[test]
    fn parse_concurrent_fragments_one() {
        let config = run_config(&["--concurrent-fragments", "1", "https://example.com/v"]);
        assert_eq!(config.requested.concurrent_fragments, Some(1));
        assert_eq!(config.concurrent_fragments(), 1);
    }

    #[test]
    fn parse_concurrent_fragments_eight() {
        let config = run_config(&["--concurrent-fragments", "8", "https://example.com/v"]);
        assert_eq!(config.requested.concurrent_fragments, Some(8));
        assert_eq!(config.concurrent_fragments(), 8);
    }

    #[test]
    fn parse_rejects_concurrent_fragments_zero() {
        let err = parse_args(&args(&[
            "--concurrent-fragments",
            "0",
            "https://example.com/v",
        ]))
        .expect_err("fragments 0");
        assert!(err.contains("1") && err.contains("8"));
    }

    #[test]
    fn parse_rejects_concurrent_fragments_nine() {
        let err = parse_args(&args(&[
            "--concurrent-fragments",
            "9",
            "https://example.com/v",
        ]))
        .expect_err("fragments 9");
        assert!(err.contains("must be between 1 and 8"));
    }

    #[test]
    fn parse_rejects_invalid_concurrent_fragments() {
        let err = parse_args(&args(&[
            "--concurrent-fragments",
            "nope",
            "https://example.com/v",
        ]))
        .expect_err("invalid");
        assert!(err.contains("invalid --concurrent-fragments"));
    }

    #[test]
    fn parse_rejects_missing_concurrent_fragments_value() {
        let err = parse_args(&args(&["--concurrent-fragments"])).expect_err("missing");
        assert!(err.contains("missing value after `--concurrent-fragments`"));
    }

    #[test]
    fn theoretical_max_fragment_downloads_is_jobs_times_fragments() {
        assert_eq!(theoretical_max_fragment_downloads(3, 4), 12);
        assert_eq!(theoretical_max_fragment_downloads(3, 8), 24);
        assert_eq!(theoretical_max_fragment_downloads(4, 8), 32);
        assert_eq!(theoretical_max_fragment_downloads(1, 1), 1);
    }

    #[test]
    fn high_fragment_concurrency_warning_above_threshold() {
        assert!(high_fragment_concurrency_warning(3, 8).is_none());
        assert!(high_fragment_concurrency_warning(3, 4).is_none());
        let warning = high_fragment_concurrency_warning(4, 8).expect("warn");
        assert!(warning.contains("25-32") || warning.contains("HTTP 403"));
        assert!(high_fragment_concurrency_warning(8, 4).is_some());
    }

    #[test]
    fn probe_commands_omit_concurrent_fragments() {
        let url = "https://example.com/playlist";
        assert!(!args_include_concurrent_fragments(
            &video_metadata_yt_dlp_args(url)
        ));
        assert!(!args_include_concurrent_fragments(
            &playlist_probe_yt_dlp_args(url)
        ));
        assert!(!args_include_concurrent_fragments(
            &playlist_enumeration_yt_dlp_args(url)
        ));
    }

    #[test]
    fn media_download_commands_include_concurrent_fragments() {
        let audio = audio_download_yt_dlp_args("tmp/a.%(ext)s", "https://example.com/a", 4);
        assert!(args_include_concurrent_fragments(&audio));
        let frag_idx = audio
            .iter()
            .position(|arg| arg == "--concurrent-fragments")
            .expect("flag");
        assert_eq!(audio[frag_idx + 1], "4");

        let video = mp4_download_yt_dlp_args(
            "bestvideo+bestaudio/best",
            "tmp/v.%(ext)s",
            "https://example.com/v",
            8,
        );
        assert!(args_include_concurrent_fragments(&video));
        let frag_idx = video
            .iter()
            .position(|arg| arg == "--concurrent-fragments")
            .expect("flag");
        assert_eq!(video[frag_idx + 1], "8");
        assert!(video.iter().any(|arg| arg == "--merge-output-format"));
    }

    #[test]
    fn parse_ffmpeg_threads_default_is_unspecified_then_auto_resolved() {
        let config = run_config(&["https://example.com/v"]);
        assert_eq!(config.requested.ffmpeg_threads, None);
        assert_eq!(config.ffmpeg_threads(), 1);
    }

    #[test]
    fn parse_ffmpeg_threads_one() {
        let config = run_config(&["--ffmpeg-threads", "1", "https://example.com/v"]);
        assert_eq!(config.requested.ffmpeg_threads, Some(1));
        assert_eq!(config.ffmpeg_threads(), 1);
    }

    #[test]
    fn parse_ffmpeg_threads_sixteen() {
        let config = run_config(&["--ffmpeg-threads", "16", "https://example.com/v"]);
        assert_eq!(config.requested.ffmpeg_threads, Some(16));
        assert_eq!(config.ffmpeg_threads(), 16);
    }

    #[test]
    fn parse_rejects_ffmpeg_threads_zero() {
        let err = parse_args(&args(&["--ffmpeg-threads", "0", "https://example.com/v"]))
            .expect_err("threads 0");
        assert!(err.contains("1") && err.contains("16"));
    }

    #[test]
    fn parse_rejects_ffmpeg_threads_seventeen() {
        let err = parse_args(&args(&["--ffmpeg-threads", "17", "https://example.com/v"]))
            .expect_err("threads 17");
        assert!(err.contains("must be between 1 and 16"));
    }

    #[test]
    fn parse_rejects_invalid_ffmpeg_threads() {
        let err = parse_args(&args(&[
            "--ffmpeg-threads",
            "nope",
            "https://example.com/v",
        ]))
        .expect_err("invalid");
        assert!(err.contains("invalid --ffmpeg-threads"));
    }

    #[test]
    fn parse_rejects_missing_ffmpeg_threads_value() {
        let err = parse_args(&args(&["--ffmpeg-threads"])).expect_err("missing");
        assert!(err.contains("missing value after `--ffmpeg-threads`"));
    }

    #[test]
    fn theoretical_max_ffmpeg_threads_is_jobs_times_threads() {
        assert_eq!(theoretical_max_ffmpeg_threads(3, 1), 3);
        assert_eq!(theoretical_max_ffmpeg_threads(3, 2), 6);
        assert_eq!(theoretical_max_ffmpeg_threads(3, 4), 12);
        assert_eq!(theoretical_max_ffmpeg_threads(8, 16), 128);
    }

    #[test]
    fn high_ffmpeg_thread_warning_respects_cpu_threshold() {
        assert!(high_ffmpeg_thread_warning(3, 1, Some(8)).is_none());
        assert!(high_ffmpeg_thread_warning(3, 4, Some(8)).is_none()); // 12 <= 16
        let warning = high_ffmpeg_thread_warning(3, 8, Some(8)).expect("warn"); // 24 > 16
        assert!(warning.contains("FFmpeg thread budget"));
        assert!(high_ffmpeg_thread_warning(8, 16, None).is_some());
    }

    #[test]
    fn format_duration_secs_uses_one_decimal() {
        assert_eq!(format_duration_secs(Duration::from_millis(800)), "0.8");
        assert_eq!(format_duration_secs(Duration::from_millis(5200)), "5.2");
        assert_eq!(format_duration_secs(Duration::from_secs(25)), "25.0");
    }

    #[test]
    fn sum_timings_adds_each_component() {
        let left = ProcessingTimings {
            metadata: Duration::from_millis(100),
            download: Duration::from_millis(200),
            conversion: Duration::from_millis(300),
            total: Duration::from_millis(600),
        };
        let right = ProcessingTimings {
            metadata: Duration::from_millis(50),
            download: Duration::from_millis(150),
            conversion: Duration::from_millis(250),
            total: Duration::from_millis(450),
        };
        let sum = sum_timings(left, right);
        assert_eq!(sum.metadata, Duration::from_millis(150));
        assert_eq!(sum.download, Duration::from_millis(350));
        assert_eq!(sum.conversion, Duration::from_millis(550));
        assert_eq!(sum.total, Duration::from_millis(1050));
    }

    #[test]
    fn average_duration_avoids_division_by_zero() {
        assert!(average_duration(Duration::from_secs(10), 0).is_none());
        assert_eq!(
            average_duration(Duration::from_secs(10), 2),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn skip_timings_have_zero_download_and_conversion() {
        let result = sample_result(
            ProcessStatus::Skipped(PathBuf::from("x.mp3")),
            ProcessingTimings {
                metadata: Duration::from_millis(700),
                download: Duration::ZERO,
                conversion: Duration::ZERO,
                total: Duration::from_millis(800),
            },
        );
        assert_eq!(result.timings.download, Duration::ZERO);
        assert_eq!(result.timings.conversion, Duration::ZERO);
        let lines = format_process_timing_lines(OutputFormat::Mp3, &result);
        assert!(lines.contains("metadata=0.7s"));
        assert!(lines.contains("total=0.8s"));
        assert!(!lines.contains("download="));
        assert!(!lines.contains("conversion="));
    }

    #[test]
    fn ffmpeg_mp3_args_include_threads() {
        let args = ffmpeg_mp3_args("in.webm", "out.mp3", "320k", 2);
        assert_eq!(ffmpeg_args_threads_value(&args), Some("2"));
        assert!(args.iter().any(|arg| arg == "libmp3lame"));
        assert!(args.windows(2).any(|w| w[0] == "-b:a" && w[1] == "320k"));
    }

    #[test]
    fn mp4_path_does_not_force_reencode() {
        let args = mp4_download_yt_dlp_args(
            "bestvideo[height<=1080]+bestaudio/best[height<=1080]",
            "tmp/v.%(ext)s",
            "https://example.com/v",
            4,
        );
        assert!(!mp4_path_forces_reencode(&args));
        assert!(!args.iter().any(|arg| arg == "-threads"));
        assert!(args.iter().any(|arg| arg == "--merge-output-format"));
        let downloaded = sample_result(
            ProcessStatus::Downloaded(PathBuf::from("v.mp4")),
            ProcessingTimings {
                metadata: Duration::from_millis(700),
                download: Duration::from_millis(6400),
                conversion: Duration::ZERO,
                total: Duration::from_millis(7200),
            },
        );
        let lines = format_process_timing_lines(OutputFormat::Mp4, &downloaded);
        assert!(lines.contains("download+merge=6.4s"));
        assert!(!lines.contains("conversion="));
    }

    #[test]
    fn performance_default_profile_is_auto() {
        let req = requested(&["https://example.com/v"]);
        assert_eq!(req.profile, PerformanceProfile::Auto);
    }

    #[test]
    fn parse_performance_profiles() {
        assert_eq!(
            run_config(&["--performance", "safe", "https://example.com/v"])
                .requested
                .profile,
            PerformanceProfile::Safe
        );
        assert_eq!(
            run_config(&["--performance", "balanced", "https://example.com/v"])
                .requested
                .profile,
            PerformanceProfile::Balanced
        );
        assert_eq!(
            run_config(&["--performance", "fast", "https://example.com/v"])
                .requested
                .profile,
            PerformanceProfile::Fast
        );
    }

    #[test]
    fn parse_rejects_invalid_performance_profile() {
        let err = parse_args(&args(&["--performance", "turbo", "https://example.com/v"]))
            .expect_err("invalid");
        assert!(err.contains("invalid --performance"));
    }

    #[test]
    fn auto_values_scale_with_cpu_count() {
        assert_eq!(
            auto_values(1),
            PerformanceValues {
                jobs: 1,
                concurrent_fragments: 2,
                ffmpeg_threads: 1
            }
        );
        assert_eq!(
            auto_values(2),
            PerformanceValues {
                jobs: 1,
                concurrent_fragments: 2,
                ffmpeg_threads: 1
            }
        );
        assert_eq!(
            auto_values(4),
            PerformanceValues {
                jobs: 2,
                concurrent_fragments: 3,
                ffmpeg_threads: 1
            }
        );
        assert_eq!(
            auto_values(8),
            PerformanceValues {
                jobs: 3,
                concurrent_fragments: 4,
                ffmpeg_threads: 1
            }
        );
        assert_eq!(
            auto_values(12),
            PerformanceValues {
                jobs: 4,
                concurrent_fragments: 4,
                ffmpeg_threads: 1
            }
        );
        assert_eq!(
            auto_values(16),
            PerformanceValues {
                jobs: 5,
                concurrent_fragments: 4,
                ffmpeg_threads: 1
            }
        );
        assert_eq!(
            auto_values(32),
            PerformanceValues {
                jobs: 6,
                concurrent_fragments: 4,
                ffmpeg_threads: 1
            }
        );
    }

    #[test]
    fn effective_logical_cpus_falls_back_to_four() {
        assert_eq!(effective_logical_cpus(None), 4);
        assert_eq!(effective_logical_cpus(Some(0)), 4);
        assert_eq!(effective_logical_cpus(Some(8)), 8);
    }

    #[test]
    fn safe_profile_values_are_minimal() {
        assert_eq!(
            profile_values(PerformanceProfile::Safe, 16),
            PerformanceValues {
                jobs: 1,
                concurrent_fragments: 2,
                ffmpeg_threads: 1
            }
        );
    }

    #[test]
    fn balanced_profile_scales_jobs_by_cpu() {
        assert_eq!(profile_values(PerformanceProfile::Balanced, 2).jobs, 2);
        assert_eq!(profile_values(PerformanceProfile::Balanced, 8).jobs, 3);
        assert_eq!(
            profile_values(PerformanceProfile::Balanced, 8).concurrent_fragments,
            4
        );
    }

    #[test]
    fn fast_profile_values_across_cpu_counts() {
        assert_eq!(profile_values(PerformanceProfile::Fast, 1).jobs, 1);
        assert_eq!(profile_values(PerformanceProfile::Fast, 4).jobs, 2);
        assert_eq!(profile_values(PerformanceProfile::Fast, 8).jobs, 4);
        assert_eq!(profile_values(PerformanceProfile::Fast, 16).jobs, 8);
        assert_eq!(profile_values(PerformanceProfile::Fast, 32).jobs, 8);
        assert_eq!(
            profile_values(PerformanceProfile::Fast, 32).concurrent_fragments,
            4
        );
    }

    fn req(
        profile: PerformanceProfile,
        jobs: Option<usize>,
        fragments: Option<usize>,
        threads: Option<usize>,
    ) -> RequestedPerformance {
        RequestedPerformance {
            profile,
            jobs,
            concurrent_fragments: fragments,
            ffmpeg_threads: threads,
            retries: DEFAULT_RETRIES,
        }
    }

    #[test]
    fn resolve_manual_jobs_override_only() {
        let resolved = resolve_performance(&req(PerformanceProfile::Auto, Some(5), None, None), 8);
        assert_eq!(resolved.jobs, 5);
        assert!(resolved.jobs_manual);
        assert!(!resolved.fragments_manual);
        assert_eq!(resolved.concurrent_fragments, 4);
        assert_eq!(resolved.ffmpeg_threads, 1);
    }

    #[test]
    fn resolve_manual_fragments_override_only() {
        let resolved = resolve_performance(&req(PerformanceProfile::Safe, None, Some(4), None), 8);
        assert_eq!(resolved.jobs, 1);
        assert_eq!(resolved.concurrent_fragments, 4);
        assert!(resolved.fragments_manual);
        assert_eq!(resolved.ffmpeg_threads, 1);
    }

    #[test]
    fn resolve_manual_threads_override_only() {
        let resolved =
            resolve_performance(&req(PerformanceProfile::Balanced, None, None, Some(2)), 8);
        assert_eq!(resolved.jobs, 3);
        assert_eq!(resolved.concurrent_fragments, 4);
        assert_eq!(resolved.ffmpeg_threads, 2);
        assert!(resolved.threads_manual);
    }

    #[test]
    fn resolve_multiple_manual_overrides() {
        let resolved =
            resolve_performance(&req(PerformanceProfile::Auto, Some(2), Some(3), Some(2)), 8);
        assert_eq!(resolved.jobs, 2);
        assert_eq!(resolved.concurrent_fragments, 3);
        assert_eq!(resolved.ffmpeg_threads, 2);
        assert!(resolved.jobs_manual && resolved.fragments_manual && resolved.threads_manual);
        assert!(resolved.adjustments.is_empty());
    }

    #[test]
    fn auto_reduces_fragments_to_keep_network_at_or_below_24() {
        let resolved = resolve_performance(&req(PerformanceProfile::Auto, Some(8), None, None), 8);
        assert_eq!(resolved.jobs, 8);
        assert!(resolved.concurrent_fragments <= 3);
        assert!(network_concurrency(resolved.jobs, resolved.concurrent_fragments) <= 24);
        assert!(!resolved.adjustments.is_empty());
        assert!(resolved.adjustments[0].contains("Auto-adjusted fragments"));
    }

    #[test]
    fn fully_manual_network_is_not_auto_reduced() {
        let resolved =
            resolve_performance(&req(PerformanceProfile::Auto, Some(8), Some(4), Some(1)), 8);
        assert_eq!(resolved.jobs, 8);
        assert_eq!(resolved.concurrent_fragments, 4);
        assert_eq!(
            network_concurrency(resolved.jobs, resolved.concurrent_fragments),
            32
        );
        assert!(resolved
            .adjustments
            .iter()
            .all(|note| !note.contains("Auto-adjusted fragments")));
        assert!(resolved.network_warning.is_some());
    }

    #[test]
    fn ffmpeg_thread_budget_helper() {
        assert_eq!(ffmpeg_thread_budget(3, 1), 3);
        assert_eq!(ffmpeg_thread_budget(3, 4), 12);
    }

    #[test]
    fn resolve_emits_cpu_warning_for_manual_overbudget() {
        let resolved =
            resolve_performance(&req(PerformanceProfile::Safe, Some(8), Some(1), Some(8)), 4);
        assert_eq!(
            ffmpeg_thread_budget(resolved.jobs, resolved.ffmpeg_threads),
            64
        );
        assert!(resolved.cpu_warning.is_some());
    }

    #[test]
    fn resolve_emits_network_warning_in_25_to_32_band() {
        let resolved = resolve_performance(
            &req(PerformanceProfile::Fast, Some(7), Some(4), Some(1)),
            16,
        );
        let total = network_concurrency(resolved.jobs, resolved.concurrent_fragments);
        assert!((25..=32).contains(&total));
        assert!(resolved.network_warning.is_some());
    }

    #[test]
    fn resolved_values_always_respect_cli_limits() {
        for cpus in [1usize, 2, 4, 8, 12, 16, 32] {
            for profile in [
                PerformanceProfile::Auto,
                PerformanceProfile::Safe,
                PerformanceProfile::Balanced,
                PerformanceProfile::Fast,
            ] {
                let resolved = resolve_performance(&req(profile, None, None, None), cpus);
                assert!((1..=MAX_JOBS).contains(&resolved.jobs));
                assert!((1..=MAX_CONCURRENT_FRAGMENTS).contains(&resolved.concurrent_fragments));
                assert!((1..=MAX_FFMPEG_THREADS).contains(&resolved.ffmpeg_threads));
            }
        }
    }

    #[test]
    fn resolve_auto_on_fallback_cpus_matches_four_cpu_table() {
        let resolved = resolve_performance(
            &req(PerformanceProfile::Auto, None, None, None),
            effective_logical_cpus(None),
        );
        assert_eq!(resolved.logical_cpus, 4);
        assert_eq!(resolved.jobs, 2);
        assert_eq!(resolved.concurrent_fragments, 3);
        assert_eq!(resolved.ffmpeg_threads, 1);
    }

    struct ScriptedPrompt {
        answers: std::vec::IntoIter<String>,
    }

    impl ScriptedPrompt {
        fn new(answers: &[&str]) -> Self {
            Self {
                answers: answers
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect::<Vec<_>>()
                    .into_iter(),
            }
        }
    }

    impl PromptSource for ScriptedPrompt {
        fn read_line(&mut self, _prompt: &str) -> Result<String, String> {
            self.answers
                .next()
                .ok_or_else(|| "no more scripted answers".into())
        }
    }

    #[test]
    fn interactive_format_defaults_and_aliases() {
        assert_eq!(parse_format_choice("").unwrap(), OutputFormat::Mp3);
        assert_eq!(parse_format_choice("1").unwrap(), OutputFormat::Mp3);
        assert_eq!(parse_format_choice("mp4").unwrap(), OutputFormat::Mp4);
        assert_eq!(parse_format_choice("MP4").unwrap(), OutputFormat::Mp4);
        assert!(parse_format_choice("3").is_err());
    }

    #[test]
    fn interactive_quality_defaults_and_text() {
        assert_eq!(parse_mp3_quality_choice("").unwrap(), AudioQuality::K320);
        assert_eq!(parse_mp3_quality_choice("2").unwrap(), AudioQuality::K192);
        assert_eq!(
            parse_mp3_quality_choice("256k").unwrap(),
            AudioQuality::K256
        );
        assert_eq!(parse_mp4_quality_choice("").unwrap(), VideoQuality::P1080);
        assert_eq!(
            parse_mp4_quality_choice("720p").unwrap(),
            VideoQuality::P720
        );
        assert_eq!(
            parse_mp4_quality_choice("best").unwrap(),
            VideoQuality::Best
        );
        assert!(parse_mp3_quality_choice("999k").is_err());
        assert!(parse_mp4_quality_choice("9").is_err());
    }

    #[test]
    fn interactive_performance_defaults_and_fast() {
        assert_eq!(
            parse_performance_choice("").unwrap(),
            PerformanceProfile::Auto
        );
        assert_eq!(
            parse_performance_choice("fast").unwrap(),
            PerformanceProfile::Fast
        );
        assert_eq!(
            parse_performance_choice("4").unwrap(),
            PerformanceProfile::Fast
        );
    }

    #[test]
    fn interactive_output_dir_keeps_inner_spaces() {
        assert_eq!(parse_output_dir_choice(""), PathBuf::from("downloads"));
        assert_eq!(
            parse_output_dir_choice("  my media folder  "),
            PathBuf::from("my media folder")
        );
    }

    #[test]
    fn interactive_yes_no_fr_en_and_invalid() {
        assert_eq!(parse_yes_no("", true), YesNoAnswer::Yes);
        assert_eq!(parse_yes_no("", false), YesNoAnswer::No);
        assert_eq!(parse_yes_no("oui", false), YesNoAnswer::Yes);
        assert_eq!(parse_yes_no("O", false), YesNoAnswer::Yes);
        assert_eq!(parse_yes_no("yes", false), YesNoAnswer::Yes);
        assert_eq!(parse_yes_no("non", true), YesNoAnswer::No);
        assert_eq!(parse_yes_no("NO", true), YesNoAnswer::No);
        assert_eq!(parse_yes_no("maybe", true), YesNoAnswer::Invalid);
    }

    #[test]
    fn interactive_optional_override_and_bounds() {
        assert_eq!(parse_optional_override_usize("", parse_jobs).unwrap(), None);
        assert_eq!(
            parse_optional_override_usize("auto", parse_jobs).unwrap(),
            None
        );
        assert_eq!(
            parse_optional_override_usize("2", parse_jobs).unwrap(),
            Some(2)
        );
        assert!(parse_optional_override_usize("0", parse_jobs).is_err());
        assert!(parse_optional_override_usize("9", parse_jobs).is_err());
        assert_eq!(parse_retries_choice("").unwrap(), 3);
        assert_eq!(parse_retries_choice("2").unwrap(), 2);
    }

    #[test]
    fn interactive_session_builds_final_config() {
        let mut prompt = ScriptedPrompt::new(&[
            "https://example.com/watch?v=abc",
            "",  // MP3
            "",  // 320k
            "",  // downloads
            "",  // auto
            "n", // no advanced
            "o", // system certs yes
            "",  // compact logs (default N)
            "",  // open output (default O)
            "",  // launch yes (default)
        ]);
        let outcome = interactive_config_with(&mut prompt, 8).expect("session");
        match outcome {
            InteractiveOutcome::Launch(config) => {
                assert_eq!(config.url, "https://example.com/watch?v=abc");
                assert_eq!(config.format, OutputFormat::Mp3);
                assert_eq!(config.audio_quality, Some(AudioQuality::K320));
                assert_eq!(config.output_dir, PathBuf::from("downloads"));
                assert_eq!(config.requested.profile, PerformanceProfile::Auto);
                assert!(config.use_system_certs);
                assert_eq!(config.jobs(), 3);
                assert_eq!(config.concurrent_fragments(), 4);
                assert_eq!(config.ffmpeg_threads(), 1);
                assert_eq!(config.retries(), 3);
                assert_eq!(config.log_mode, LogMode::Compact);
                assert!(config.open_output);
                assert!(config.is_interactive);
            }
            InteractiveOutcome::Cancelled => panic!("expected launch"),
        }
    }

    #[test]
    fn interactive_advanced_overrides_are_manual() {
        let mut prompt = ScriptedPrompt::new(&[
            "https://example.com/playlist",
            "2", // MP4
            "2", // 720p
            "custom out",
            "1",   // auto
            "oui", // advanced
            "2",   // jobs
            "3",   // fragments
            "1",   // ffmpeg threads
            "2",   // retries
            "n",   // certs
            "",    // compact logs
            "",    // open output default yes
            "y",   // launch
        ]);
        let outcome = interactive_config_with(&mut prompt, 8).expect("session");
        let InteractiveOutcome::Launch(config) = outcome else {
            panic!("expected launch");
        };
        assert_eq!(config.format, OutputFormat::Mp4);
        assert_eq!(config.video_quality, Some(VideoQuality::P720));
        assert_eq!(config.output_dir, PathBuf::from("custom out"));
        assert!(config.resolved.jobs_manual);
        assert!(config.resolved.fragments_manual);
        assert!(config.resolved.threads_manual);
        assert_eq!(config.jobs(), 2);
        assert_eq!(config.concurrent_fragments(), 3);
        assert_eq!(config.ffmpeg_threads(), 1);
        assert_eq!(config.retries(), 2);
        assert!(!config.use_system_certs);
    }

    #[test]
    fn interactive_cancel_before_launch_does_not_produce_run_config() {
        let mut prompt = ScriptedPrompt::new(&[
            "https://example.com/watch?v=cancel",
            "1",
            "4",
            "downloads",
            "1",
            "n",
            "n",
            "",    // compact logs
            "n",   // do not open
            "non", // cancel launch
        ]);
        let outcome = interactive_config_with(&mut prompt, 8).expect("session");
        assert_eq!(outcome, InteractiveOutcome::Cancelled);
    }

    #[test]
    fn interactive_invalid_menu_value_is_rejected_by_parser() {
        assert!(parse_format_choice("video").is_err());
        assert!(parse_performance_choice("turbo").is_err());
    }

    #[test]
    fn strip_line_ending_removes_crlf_only() {
        assert_eq!(strip_line_ending("abc\r\n"), "abc");
        assert_eq!(strip_line_ending("  spaced  \n"), "  spaced  ");
    }

    #[test]
    fn directory_of_executable_uses_parent() {
        let path = Path::new("C:/tools/auto_download_ytb_playlist.exe");
        assert_eq!(
            directory_of_executable(path).unwrap(),
            PathBuf::from("C:/tools")
        );
        assert!(directory_of_executable(Path::new("auto_download_ytb_playlist.exe")).is_err());
    }

    #[test]
    fn select_resolved_tool_prefers_local_file() {
        let tool = select_resolved_tool(
            PathBuf::from("C:/pkg/yt-dlp.exe"),
            LocalToolKind::File,
            "yt-dlp",
        )
        .unwrap();
        assert_eq!(tool.path, PathBuf::from("C:/pkg/yt-dlp.exe"));
        assert_eq!(tool.source, ToolSource::Portable);
        assert_eq!(tool_source_label(tool.source), "portable");
    }

    #[test]
    fn select_resolved_tool_falls_back_to_path_command() {
        let tool = select_resolved_tool(
            PathBuf::from("C:/pkg/yt-dlp.exe"),
            LocalToolKind::Missing,
            "yt-dlp",
        )
        .unwrap();
        assert_eq!(tool.path, PathBuf::from("yt-dlp"));
        assert_eq!(tool.source, ToolSource::Path);
        assert_eq!(tool_source_label(tool.source), "PATH");
    }

    #[test]
    fn select_resolved_tool_rejects_local_directory() {
        let err = select_resolved_tool(
            PathBuf::from("C:/pkg/yt-dlp.exe"),
            LocalToolKind::Directory,
            "yt-dlp",
        )
        .expect_err("directory");
        assert!(err.contains("directory"));
    }

    #[test]
    fn resolve_tools_from_empty_dir_uses_path_names() {
        let dir = std::env::temp_dir().join(format!("auto-download-tools-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let tools = resolve_external_tools_from(&dir).unwrap();
        assert_eq!(tools.yt_dlp.path, PathBuf::from("yt-dlp"));
        assert_eq!(tools.yt_dlp.source, ToolSource::Path);
        assert_eq!(tools.ffmpeg.path, PathBuf::from("ffmpeg"));
        assert_eq!(tools.ffmpeg.source, ToolSource::Path);
        assert!(tools.ffprobe.is_none());
        assert_eq!(
            tools.deno.as_ref().map(|tool| tool.path.as_path()),
            Some(Path::new("deno"))
        );
        assert_eq!(
            tools.deno.as_ref().map(|tool| tool.source),
            Some(ToolSource::Path)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_tools_prefers_local_executables_windows_names() {
        let dir =
            std::env::temp_dir().join(format!("auto-download-portable-win-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let yt = dir.join("yt-dlp.exe");
        let ff = dir.join("ffmpeg.exe");
        let fp = dir.join("ffprobe.exe");
        let deno = dir.join("deno.exe");
        fs::write(&yt, b"fake").unwrap();
        fs::write(&ff, b"fake").unwrap();
        fs::write(&fp, b"fake").unwrap();
        fs::write(&deno, b"fake").unwrap();
        let tools = resolve_external_tools_for_os(&dir, TargetOs::Windows).unwrap();
        assert_eq!(tools.yt_dlp.path, yt);
        assert_eq!(tools.yt_dlp.source, ToolSource::Portable);
        assert_eq!(tools.ffmpeg.path, ff);
        assert_eq!(tools.ffmpeg.source, ToolSource::Portable);
        assert_eq!(tools.ffprobe.as_ref().map(|t| t.path.clone()), Some(fp));
        assert_eq!(tools.deno.as_ref().map(|t| t.path.clone()), Some(deno));
        assert_eq!(
            tools.deno.as_ref().map(|t| t.source),
            Some(ToolSource::Portable)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_tools_prefers_local_executables_unix_names() {
        let dir = std::env::temp_dir().join(format!(
            "auto-download-portable-unix-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let yt = dir.join("yt-dlp");
        let ff = dir.join("ffmpeg");
        let fp = dir.join("ffprobe");
        fs::write(&yt, b"fake").unwrap();
        fs::write(&ff, b"fake").unwrap();
        fs::write(&fp, b"fake").unwrap();
        let tools = resolve_external_tools_for_os(&dir, TargetOs::Linux).unwrap();
        assert_eq!(tools.yt_dlp.path, yt);
        assert_eq!(tools.yt_dlp.source, ToolSource::Portable);
        assert_eq!(tools.ffmpeg.path, ff);
        assert_eq!(tools.ffmpeg.source, ToolSource::Portable);
        assert_eq!(tools.ffprobe.as_ref().map(|t| t.path.clone()), Some(fp));
        let macos_tools = resolve_external_tools_for_os(&dir, TargetOs::MacOs).unwrap();
        assert_eq!(macos_tools.yt_dlp.path, yt);
        assert_eq!(macos_tools.ffmpeg.path, ff);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn executable_filename_windows_and_unix() {
        assert_eq!(
            executable_filename(TargetOs::Windows, ToolKind::YtDlp),
            "yt-dlp.exe"
        );
        assert_eq!(
            executable_filename(TargetOs::Windows, ToolKind::Ffmpeg),
            "ffmpeg.exe"
        );
        assert_eq!(
            executable_filename(TargetOs::Windows, ToolKind::Ffprobe),
            "ffprobe.exe"
        );
        assert_eq!(
            executable_filename(TargetOs::Linux, ToolKind::YtDlp),
            "yt-dlp"
        );
        assert_eq!(
            executable_filename(TargetOs::Linux, ToolKind::Ffmpeg),
            "ffmpeg"
        );
        assert_eq!(
            executable_filename(TargetOs::Linux, ToolKind::Ffprobe),
            "ffprobe"
        );
        assert_eq!(
            executable_filename(TargetOs::MacOs, ToolKind::YtDlp),
            "yt-dlp"
        );
        assert_eq!(
            executable_filename(TargetOs::MacOs, ToolKind::Ffmpeg),
            "ffmpeg"
        );
        assert_eq!(
            executable_filename(TargetOs::MacOs, ToolKind::Ffprobe),
            "ffprobe"
        );
    }

    #[test]
    fn platform_label_covers_supported_targets() {
        assert_eq!(
            platform_label(TargetOs::Windows, TargetArch::X86_64),
            "windows-x86_64"
        );
        assert_eq!(
            platform_label(TargetOs::Linux, TargetArch::X86_64),
            "linux-x86_64"
        );
        assert_eq!(
            platform_label(TargetOs::MacOs, TargetArch::X86_64),
            "macos-x86_64"
        );
        assert_eq!(
            platform_label(TargetOs::MacOs, TargetArch::Aarch64),
            "macos-aarch64"
        );
    }

    #[test]
    fn path_join_builds_portable_tool_paths() {
        let base = PathBuf::from("pkg");
        assert_eq!(
            base.join(executable_filename(TargetOs::Windows, ToolKind::YtDlp)),
            PathBuf::from("pkg").join("yt-dlp.exe")
        );
        assert_eq!(
            base.join(executable_filename(TargetOs::Linux, ToolKind::Ffmpeg)),
            PathBuf::from("pkg").join("ffmpeg")
        );
        let tmp = PathBuf::from("downloads").join(".tmp");
        let template = yt_dlp_output_template(&tmp, "stem1").unwrap();
        assert!(template.ends_with("stem1.%(ext)s"));
        assert!(template.contains(".tmp"));
    }

    #[test]
    fn yt_dlp_output_template_uses_path_join() {
        let tmp = PathBuf::from("out").join(".tmp");
        let template = yt_dlp_output_template(&tmp, "abc").unwrap();
        let expected = tmp.join("abc.%(ext)s");
        assert_eq!(template, path_as_str(&expected).unwrap());
    }

    #[test]
    fn staged_output_stays_next_to_final_and_keeps_tmp_suffix() {
        let final_path = Path::new("downloads").join("title [id] [320k].mp3");
        let staged = staged_output_path(&final_path, "unique").expect("staged path");
        assert_eq!(staged.parent(), final_path.parent());
        assert_eq!(
            staged.file_name().and_then(|value| value.to_str()),
            Some(".title [id] [320k].unique.tmp.mp3")
        );
        assert_eq!(
            staged.extension().and_then(|value| value.to_str()),
            Some("mp3")
        );
        assert_ne!(staged, final_path);
    }

    #[test]
    fn help_and_certs_are_not_windows_only() {
        assert!(!HELP.to_lowercase().contains("windows system certificate"));
        assert!(!HELP.contains("certificats système Windows"));
        assert!(HELP.contains("--use-system-certs"));
        assert!(HELP.contains("system certificate store"));
        assert!(HELP.contains("certifi"));
        assert!(!HELP.contains("D:\\Media"));
    }

    #[test]
    fn yt_dlp_command_adds_system_certs_compat_option() {
        let tools = ExternalTools {
            yt_dlp: ResolvedTool {
                path: PathBuf::from("/opt/portable/yt-dlp"),
                source: ToolSource::Portable,
            },
            ffmpeg: ResolvedTool {
                path: PathBuf::from("/opt/portable/ffmpeg"),
                source: ToolSource::Portable,
            },
            ffprobe: None,
            deno: Some(ResolvedTool {
                path: PathBuf::from("/opt/portable/deno"),
                source: ToolSource::Portable,
            }),
        };
        let with_certs = yt_dlp_command(&tools, true);
        assert_eq!(with_certs.get_program(), Path::new("/opt/portable/yt-dlp"));
        let args: Vec<&std::ffi::OsStr> = with_certs.get_args().collect();
        assert!(args.iter().any(|a| *a == "--compat-options"));
        assert!(args.iter().any(|a| *a == "no-certifi"));
        assert!(args.iter().any(|a| *a == "--js-runtimes"));
        assert!(args.iter().any(|a| *a == "deno:/opt/portable/deno"));
        let without = yt_dlp_command(&tools, false);
        let args_without: Vec<&std::ffi::OsStr> = without.get_args().collect();
        assert!(!args_without.iter().any(|a| *a == "no-certifi"));

        let tools_without_deno = ExternalTools {
            deno: None,
            ..tools
        };
        let no_deno = yt_dlp_command(&tools_without_deno, false);
        let no_deno_args: Vec<&std::ffi::OsStr> = no_deno.get_args().collect();
        assert!(!no_deno_args.iter().any(|a| *a == "--js-runtimes"));
    }

    #[test]
    fn portable_scripts_and_docs_require_packaged_deno() {
        let windows = include_str!("../scripts/build-portable.ps1");
        let linux = include_str!("../scripts/build-portable-linux.sh");
        let macos = include_str!("../scripts/build-portable-macos.sh");
        let release = include_str!("../.github/workflows/release.yml");
        let readme = include_str!("../README.md");

        assert!(windows.contains("[switch]$FetchDeno"));
        assert!(windows.contains("deno-x86_64-pc-windows-msvc.zip"));
        assert!(windows.contains("Deno archive SHA-256 mismatch"));
        assert!(linux.contains("assert_elf_arch \"$deno\" \"deno\""));
        assert!(macos.contains("assert_mach_arch \"$deno\" \"deno\" 0"));
        assert!(release.contains("deno-x86_64-unknown-linux-gnu.zip"));
        assert!(release.contains("deno-x86_64-apple-darwin.zip"));
        assert!(release.contains("deno-aarch64-apple-darwin.zip"));
        assert!(readme.contains("A Cargo-built binary can run without Deno"));
        assert!(readme.contains("Compact progress UI by default"));
    }

    #[test]
    fn sanitize_filename_identical_across_simulated_platforms() {
        let raw = "My <Video>: \"Title\"/Part|1?*";
        let cleaned = sanitize_filename(raw);
        assert_eq!(cleaned, sanitize_filename(raw));
        assert!(!cleaned.contains('<'));
        assert!(!cleaned.contains('>'));
        assert!(!cleaned.contains(':'));
        assert!(!cleaned.contains('"'));
        assert!(!cleaned.contains('/'));
        assert!(!cleaned.contains('\\'));
        assert!(!cleaned.contains('|'));
        assert!(!cleaned.contains('?'));
        assert!(!cleaned.contains('*'));
        // Same cleaning rules regardless of host OS.
        assert_eq!(
            sanitize_filename("café résumé"),
            sanitize_filename("café résumé")
        );
    }

    #[test]
    fn command_builders_use_resolved_paths() {
        let tools = ExternalTools {
            yt_dlp: ResolvedTool {
                path: PathBuf::from("C:/portable/yt-dlp.exe"),
                source: ToolSource::Portable,
            },
            ffmpeg: ResolvedTool {
                path: PathBuf::from("C:/portable/ffmpeg.exe"),
                source: ToolSource::Portable,
            },
            ffprobe: None,
            deno: Some(ResolvedTool {
                path: PathBuf::from("C:/portable/deno.exe"),
                source: ToolSource::Portable,
            }),
        };
        let yt = yt_dlp_command(&tools, false);
        assert_eq!(yt.get_program(), Path::new("C:/portable/yt-dlp.exe"));
        let ff = ffmpeg_command(&tools);
        assert_eq!(ff.get_program(), Path::new("C:/portable/ffmpeg.exe"));

        let unix_tools = ExternalTools {
            yt_dlp: ResolvedTool {
                path: PathBuf::from("/opt/bin/yt-dlp"),
                source: ToolSource::Path,
            },
            ffmpeg: ResolvedTool {
                path: PathBuf::from("/opt/bin/ffmpeg"),
                source: ToolSource::Path,
            },
            ffprobe: None,
            deno: Some(ResolvedTool {
                path: PathBuf::from("/opt/bin/deno"),
                source: ToolSource::Path,
            }),
        };
        assert_eq!(
            yt_dlp_command(&unix_tools, false).get_program(),
            Path::new("/opt/bin/yt-dlp")
        );
        assert_eq!(
            ffmpeg_command(&unix_tools).get_program(),
            Path::new("/opt/bin/ffmpeg")
        );
    }

    #[test]
    fn parses_supported_deno_versions() {
        assert_eq!(
            parse_deno_version("deno 2.3.0\nv8 13.5\n").unwrap(),
            (2, 3, 0)
        );
        assert_eq!(parse_deno_version("deno 2.9.3\n").unwrap(), (2, 9, 3));
    }

    #[test]
    fn rejects_invalid_deno_version_output() {
        assert!(parse_deno_version("").is_err());
        assert!(parse_deno_version("node 24.0.0").is_err());
        assert!(parse_deno_version("deno 2.3").is_err());
        assert!(parse_deno_version("deno nope").is_err());
    }

    #[test]
    fn deno_minimum_version_matches_yt_dlp_requirement() {
        assert!((2, 2, 9) < MIN_DENO_VERSION);
        assert!((2, 3, 0) >= MIN_DENO_VERSION);
    }

    #[test]
    fn parse_logs_compact_and_verbose() {
        assert_eq!(LogMode::parse("compact").unwrap(), LogMode::Compact);
        assert_eq!(LogMode::parse("VERBOSE").unwrap(), LogMode::Verbose);
        assert!(LogMode::parse("debug").is_err());
    }

    #[test]
    fn parse_verbose_alias_sets_verbose_logs() {
        let config = run_config(&["--verbose", "https://example.com/v"]);
        assert_eq!(config.log_mode, LogMode::Verbose);
        assert!(!config.open_output);
        assert!(!config.is_interactive);
    }

    #[test]
    fn parse_logs_option_and_invalid_value() {
        let config = run_config(&["--logs", "compact", "https://example.com/v"]);
        assert_eq!(config.log_mode, LogMode::Compact);
        let err = parse_args(&args(&["--logs", "noisy", "https://example.com/v"]))
            .expect_err("invalid logs");
        assert!(err.contains("invalid --logs value"));
    }

    #[test]
    fn parse_no_color_and_open_output_flags() {
        let config = run_config(&["--no-color", "--open-output", "https://example.com/v"]);
        assert!(config.no_color);
        assert!(config.open_output);
        let closed = run_config(&["--open-output", "--no-open-output", "https://example.com/v"]);
        assert!(!closed.open_output);
    }

    #[test]
    fn colors_disabled_when_no_color_flag_or_not_tty() {
        assert!(!ui::colors_enabled(true, true));
        assert!(!ui::colors_enabled(false, false));
        assert!(!ui::colors_allowed(false, true, true));
        assert!(ui::colors_allowed(false, true, false));
        assert!(!ui::colors_allowed(true, true, false));
    }

    #[test]
    fn render_progress_bar_bounds_and_ascii() {
        assert_eq!(ui::render_progress_bar(0, 10, 10, true), "----------");
        assert_eq!(ui::render_progress_bar(5, 10, 10, true), "#####-----");
        assert_eq!(ui::render_progress_bar(10, 10, 10, true), "##########");
        assert_eq!(ui::render_progress_bar(1, 0, 8, true), "--------");
        let unicode = ui::render_progress_bar(1, 2, 4, false);
        assert!(unicode.contains('█') || unicode.contains('░'));
        assert_eq!(unicode.chars().count(), 4);
    }

    #[test]
    fn parse_pf_progress_line_accepts_valid_and_rejects_noise() {
        let parsed = ui::parse_pf_progress_line("PF_PROGRESS|12.5%|1.2MiB/s|00:10|1.00MiB|8.00MiB")
            .expect("progress");
        assert_eq!(parsed.percent, Some(12.5));
        assert_eq!(parsed.speed.as_deref(), Some("1.2MiB/s"));
        assert_eq!(parsed.eta.as_deref(), Some("00:10"));
        assert_eq!(parsed.downloaded.as_deref(), Some("1.00MiB"));
        assert_eq!(parsed.total.as_deref(), Some("8.00MiB"));

        let na = ui::parse_pf_progress_line("PF_PROGRESS|NA|N/A|NA|NA|NA").expect("na");
        assert!(na.percent.is_none());
        assert!(na.speed.is_none());
        assert!(ui::parse_pf_progress_line("download 12%").is_none());
    }

    #[test]
    fn parse_ffmpeg_progress_fields() {
        assert_eq!(
            ui::parse_ffmpeg_out_time_ms("out_time_ms=1500000"),
            Some(1.5)
        );
        assert_eq!(
            ui::parse_ffmpeg_speed("speed=1.25x").as_deref(),
            Some("1.25x")
        );
        assert!(ui::parse_ffmpeg_progress_end("progress=end"));
        assert!(!ui::parse_ffmpeg_progress_end("progress=continue"));
    }

    #[test]
    fn conversion_percent_with_and_without_duration() {
        assert_eq!(ui::conversion_percent(30.0, Some(60.0)), Some(50.0));
        assert_eq!(ui::conversion_percent(90.0, Some(60.0)), Some(100.0));
        assert!(ui::conversion_percent(12.0, None).is_none());
        assert!(ui::conversion_percent(12.0, Some(0.0)).is_none());
    }

    #[test]
    fn progress_state_aggregates_and_sorts_failures() {
        let mut state = ProgressState::new(3);
        state.apply(&UiEvent::Started {
            index: 1,
            total: 3,
            title: "a".into(),
        });
        state.apply(&UiEvent::Downloaded {
            index: 1,
            path: PathBuf::from("a.mp3"),
        });
        state.apply(&UiEvent::Skipped {
            index: 2,
            path: PathBuf::from("b.mp3"),
        });
        state.apply(&UiEvent::Failed {
            index: 3,
            error: "boom".into(),
        });
        assert_eq!(state.downloaded, 1);
        assert_eq!(state.skipped, 1);
        assert_eq!(state.failed, 1);
        assert_eq!(state.completed(), 3);
        assert!((state.percent() - 100.0).abs() < f64::EPSILON);
        assert_eq!(state.failures, vec![(3, "boom".into())]);

        let mut empty = ProgressState::new(0);
        assert_eq!(empty.percent(), 0.0);
        empty.apply(&UiEvent::Failed {
            index: 2,
            error: "later".into(),
        });
        empty.apply(&UiEvent::Failed {
            index: 1,
            error: "first".into(),
        });
        assert_eq!(
            empty.failures,
            vec![(1, "first".into()), (2, "later".into())]
        );
    }

    #[test]
    fn open_output_command_builders_per_os_and_spaces() {
        let path = Path::new(r"C:\My Music\Playlist Forge");
        let (win_prog, win_args) =
            open_output_command_for(TargetOs::Windows, path).expect("windows");
        assert_eq!(win_prog, "explorer.exe");
        assert_eq!(win_args, vec![path.to_string_lossy().to_string()]);

        let (mac_prog, mac_args) =
            open_output_command_for(TargetOs::MacOs, Path::new("/tmp/out dir")).expect("mac");
        assert_eq!(mac_prog, "open");
        assert_eq!(mac_args, vec!["/tmp/out dir".to_string()]);

        let (linux_prog, linux_args) =
            open_output_command_for(TargetOs::Linux, Path::new("/home/me/out")).expect("linux");
        assert_eq!(linux_prog, "xdg-open");
        assert_eq!(linux_args, vec!["/home/me/out".to_string()]);

        assert!(open_output_command_for(TargetOs::Other, Path::new("/x")).is_err());
    }

    #[test]
    fn open_output_directory_missing_path_is_error_only() {
        let missing = Path::new("definitely-missing-output-folder-xyz");
        let err = open_output_directory(missing).expect_err("missing");
        assert!(err.contains("does not exist"));
    }

    #[test]
    fn interactive_logs_and_open_defaults() {
        let mut prompt_yes = ScriptedPrompt::new(&[
            "https://example.com/v",
            "",
            "",
            "",
            "",
            "n",
            "n",
            "oui", // verbose logs
            "",    // open default yes
            "",    // launch
        ]);
        let InteractiveOutcome::Launch(verbose) =
            interactive_config_with(&mut prompt_yes, 4).expect("ok")
        else {
            panic!("expected launch");
        };
        assert_eq!(verbose.log_mode, LogMode::Verbose);
        assert!(verbose.open_output);

        let mut prompt_no = ScriptedPrompt::new(&[
            "https://example.com/v",
            "",
            "",
            "",
            "",
            "n",
            "n",
            "",  // compact
            "n", // no open
            "",
        ]);
        let InteractiveOutcome::Launch(compact) =
            interactive_config_with(&mut prompt_no, 4).expect("ok")
        else {
            panic!("expected launch");
        };
        assert_eq!(compact.log_mode, LogMode::Compact);
        assert!(!compact.open_output);
    }

    #[test]
    fn compact_download_args_include_progress_template() {
        let audio = audio_download_yt_dlp_args_compact("t.%(ext)s", "https://x", 2);
        assert!(audio.iter().any(|arg| arg == "--newline"));
        assert!(audio.iter().any(|arg| arg == "--progress"));
        assert!(audio.iter().any(|arg| arg.contains("PF_PROGRESS|")));
        assert!(args_include_concurrent_fragments(&audio));

        let video = mp4_download_yt_dlp_args_compact(
            "bestvideo+bestaudio/best",
            "t.%(ext)s",
            "https://x",
            3,
        );
        assert!(video.iter().any(|arg| arg.contains("PF_PROGRESS|")));
    }

    #[test]
    fn ffmpeg_compact_args_include_progress_pipe() {
        let args = ffmpeg_mp3_args_compact("in.webm", "out.mp3", "320k", 2);
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-progress" && w[1] == "pipe:1"));
        assert!(args.iter().any(|arg| arg == "-nostats"));
        let verbose = ffmpeg_mp3_args("in.webm", "out.mp3", "320k", 2);
        assert!(!verbose.iter().any(|arg| arg == "-progress"));
    }

    #[test]
    fn video_metadata_args_include_duration_and_parser() {
        let args = video_metadata_yt_dlp_args("https://x");
        assert!(args.iter().any(|arg| arg.contains("%(duration)s")));
        let meta = parse_video_metadata_line("id1\tTitle\t125.5").unwrap();
        assert_eq!(meta.duration_seconds, Some(125.5));
        let na = parse_video_metadata_line("id1\tTitle\tNA").unwrap();
        assert!(na.duration_seconds.is_none());
        let empty = parse_video_metadata_line("id1\tTitle\t").unwrap();
        assert!(empty.duration_seconds.is_none());
    }

    #[test]
    fn log_buffer_is_bounded() {
        let mut buffer = std::collections::VecDeque::new();
        for i in 0..(LOG_BUFFER_CAPACITY + 25) {
            ui::push_log_line(&mut buffer, &format!("ERROR line {i}"));
        }
        assert_eq!(buffer.len(), LOG_BUFFER_CAPACITY);
        assert!(buffer.front().unwrap().contains("ERROR line 25"));
        ui::push_log_line(&mut buffer, "info only");
        assert_eq!(buffer.len(), LOG_BUFFER_CAPACITY);
    }

    #[test]
    fn help_documents_new_console_flags() {
        assert!(HELP.contains("--logs"));
        assert!(HELP.contains("--verbose"));
        assert!(HELP.contains("--no-color"));
        assert!(HELP.contains("--open-output"));
        assert!(HELP.contains("PlaylistForge"));
    }

    #[test]
    fn ui_render_options_respect_no_color() {
        let options = build_ui_render_options(LogMode::Compact, true);
        assert!(!options.color);
        assert!(options.ascii);
    }

    #[test]
    fn final_summary_lists_sorted_failures() {
        let text = format_final_summary(
            1,
            0,
            2,
            3,
            Path::new("downloads/out"),
            "12.0",
            &[(3, "c".into()), (1, "a".into())],
        );
        assert!(text.contains("Téléchargés"));
        assert!(text.contains("downloads/out") || text.contains("downloads\\out"));
        let first = text.find("- [1] a").expect("first");
        let second = text.find("- [3] c").expect("second");
        assert!(first < second);
    }
}
