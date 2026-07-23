use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::{LogMode, TargetOs, LOG_BUFFER_CAPACITY, PF_PROGRESS_PREFIX, PROGRESS_BAR_WIDTH};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DownloadProgress {
    pub percent: Option<f64>,
    pub speed: Option<String>,
    pub eta: Option<String>,
    pub downloaded: Option<String>,
    pub total: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum UiEvent {
    Started {
        index: usize,
        total: usize,
        title: String,
    },
    DownloadProgress {
        index: usize,
        progress: DownloadProgress,
    },
    Converting {
        index: usize,
    },
    ConversionProgress {
        index: usize,
        percent: Option<f64>,
        processed_secs: Option<f64>,
        speed: Option<String>,
    },
    Retry {
        index: usize,
        attempt: u32,
        max_attempts: u32,
        reason: String,
    },
    Downloaded {
        index: usize,
        path: PathBuf,
    },
    Skipped {
        index: usize,
        path: PathBuf,
    },
    Failed {
        index: usize,
        error: String,
    },
    LogLine {
        message: String,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct ActiveEntry {
    pub title: String,
    pub phase: ActivePhase,
    pub download: Option<DownloadProgress>,
    pub conversion_percent: Option<f64>,
    pub conversion_processed_secs: Option<f64>,
    pub conversion_speed: Option<String>,
    pub retry_attempt: Option<u32>,
    pub retry_max: Option<u32>,
    pub retry_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivePhase {
    Downloading,
    Converting,
    Retrying,
}

#[derive(Debug)]
pub(crate) struct ProgressState {
    pub total: usize,
    pub downloaded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub active: BTreeMap<usize, ActiveEntry>,
    pub started_at: Instant,
    pub failures: Vec<(usize, String)>,
}

impl ProgressState {
    pub fn new(total: usize) -> Self {
        Self {
            total,
            downloaded: 0,
            skipped: 0,
            failed: 0,
            active: BTreeMap::new(),
            started_at: Instant::now(),
            failures: Vec::new(),
        }
    }

    pub fn completed(&self) -> usize {
        self.downloaded
            .saturating_add(self.skipped)
            .saturating_add(self.failed)
    }

    pub fn percent(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.completed() as f64 / self.total as f64) * 100.0
        }
    }

    pub fn apply(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Started { index, title, .. } => {
                self.active.insert(
                    *index,
                    ActiveEntry {
                        title: title.clone(),
                        phase: ActivePhase::Downloading,
                        download: None,
                        conversion_percent: None,
                        conversion_processed_secs: None,
                        conversion_speed: None,
                        retry_attempt: None,
                        retry_max: None,
                        retry_reason: None,
                    },
                );
            }
            UiEvent::DownloadProgress { index, progress } => {
                if let Some(entry) = self.active.get_mut(index) {
                    entry.phase = ActivePhase::Downloading;
                    entry.download = Some(progress.clone());
                    entry.retry_attempt = None;
                    entry.retry_max = None;
                    entry.retry_reason = None;
                }
            }
            UiEvent::Converting { index } => {
                if let Some(entry) = self.active.get_mut(index) {
                    entry.phase = ActivePhase::Converting;
                    entry.download = None;
                    entry.retry_attempt = None;
                    entry.retry_max = None;
                    entry.retry_reason = None;
                }
            }
            UiEvent::ConversionProgress {
                index,
                percent,
                processed_secs,
                speed,
            } => {
                if let Some(entry) = self.active.get_mut(index) {
                    entry.phase = ActivePhase::Converting;
                    entry.conversion_percent = *percent;
                    entry.conversion_processed_secs = *processed_secs;
                    entry.conversion_speed = speed.clone();
                }
            }
            UiEvent::Retry {
                index,
                attempt,
                max_attempts,
                reason,
            } => {
                if let Some(entry) = self.active.get_mut(index) {
                    entry.phase = ActivePhase::Retrying;
                    entry.retry_attempt = Some(*attempt);
                    entry.retry_max = Some(*max_attempts);
                    entry.retry_reason = Some(reason.clone());
                }
            }
            UiEvent::Downloaded { index, .. } => {
                self.active.remove(index);
                self.downloaded = self.downloaded.saturating_add(1);
            }
            UiEvent::Skipped { index, .. } => {
                self.active.remove(index);
                self.skipped = self.skipped.saturating_add(1);
            }
            UiEvent::Failed { index, error } => {
                self.active.remove(index);
                self.failed = self.failed.saturating_add(1);
                self.failures.push((*index, error.clone()));
                self.failures.sort_by_key(|(idx, _)| *idx);
            }
            UiEvent::LogLine { .. } => {}
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct UiRenderOptions {
    pub color: bool,
    pub tty: bool,
    pub ascii: bool,
    pub log_mode: LogMode,
}

pub(crate) struct TerminalGuard {
    restore: bool,
}

impl TerminalGuard {
    pub fn new(hide_cursor: bool) -> Self {
        if hide_cursor {
            let _ = write!(io::stdout(), "\x1b[?25l");
            let _ = io::stdout().flush();
        }
        Self {
            restore: hide_cursor,
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.restore {
            let _ = write!(io::stdout(), "\x1b[?25h\x1b[0m");
            let _ = io::stdout().flush();
        }
    }
}

pub(crate) fn env_no_color_set() -> bool {
    env::var_os("NO_COLOR").is_some()
}

pub(crate) fn stdout_is_terminal() -> bool {
    io::stdout().is_terminal()
}

pub(crate) fn colors_allowed(no_color_flag: bool, tty: bool, no_color_env: bool) -> bool {
    tty && !no_color_flag && !no_color_env
}

pub(crate) fn colors_enabled(no_color_flag: bool, tty: bool) -> bool {
    colors_allowed(no_color_flag, tty, env_no_color_set())
}

pub(crate) fn build_ui_render_options(log_mode: LogMode, no_color: bool) -> UiRenderOptions {
    let tty = stdout_is_terminal();
    let color = colors_enabled(no_color, tty);
    UiRenderOptions {
        color,
        tty,
        ascii: !color,
        log_mode,
    }
}

pub(crate) fn render_progress_bar(
    completed: usize,
    total: usize,
    width: usize,
    ascii: bool,
) -> String {
    let width = width.max(1);
    let ratio = if total == 0 {
        0.0
    } else {
        (completed as f64 / total as f64).clamp(0.0, 1.0)
    };
    let filled = ((ratio * width as f64).round() as usize).min(width);
    let empty = width.saturating_sub(filled);
    let (fill_ch, empty_ch) = if ascii { ('#', '-') } else { ('█', '░') };
    let mut bar = String::with_capacity(width);
    for _ in 0..filled {
        bar.push(fill_ch);
    }
    for _ in 0..empty {
        bar.push(empty_ch);
    }
    bar
}

pub(crate) fn optional_progress_field(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("NA")
        || trimmed.eq_ignore_ascii_case("N/A")
        || trimmed == "nan"
        || trimmed == "Unknown"
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn parse_percent_field(raw: &str) -> Option<f64> {
    let trimmed = optional_progress_field(raw)?;
    let cleaned = trimmed.trim_end_matches('%').trim();
    cleaned
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

pub(crate) fn parse_pf_progress_line(line: &str) -> Option<DownloadProgress> {
    let trimmed = line.trim();
    let payload = trimmed.strip_prefix(PF_PROGRESS_PREFIX)?;
    let parts: Vec<&str> = payload.split('|').collect();
    if parts.len() < 5 {
        return None;
    }
    Some(DownloadProgress {
        percent: parse_percent_field(parts[0]),
        speed: optional_progress_field(parts[1]),
        eta: optional_progress_field(parts[2]),
        downloaded: optional_progress_field(parts[3]),
        total: optional_progress_field(parts.get(4).copied().unwrap_or("")),
    })
}

pub(crate) fn parse_ffmpeg_out_time_ms(line: &str) -> Option<f64> {
    let trimmed = line.trim();
    let value = trimmed.strip_prefix("out_time_ms=")?;
    let micros: f64 = value.trim().parse().ok()?;
    if !micros.is_finite() || micros < 0.0 {
        return None;
    }
    Some(micros / 1_000_000.0)
}

pub(crate) fn parse_ffmpeg_speed(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let value = trimmed.strip_prefix("speed=")?;
    let cleaned = value.trim();
    if cleaned.is_empty() || cleaned == "N/A" || cleaned == "nan" {
        None
    } else {
        Some(cleaned.to_string())
    }
}

pub(crate) fn parse_ffmpeg_progress_end(line: &str) -> bool {
    line.trim() == "progress=end"
}

pub(crate) fn conversion_percent(processed_secs: f64, duration_secs: Option<f64>) -> Option<f64> {
    let duration = duration_secs.filter(|value| value.is_finite() && *value > 0.0)?;
    Some(((processed_secs / duration) * 100.0).clamp(0.0, 100.0))
}

pub(crate) fn interesting_log_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("warning")
        || lower.contains("error")
        || lower.contains("http error 403")
        || lower.contains("403:")
        || lower.contains("js runtime")
        || lower.contains("javascript")
        || lower.contains("private video")
        || lower.contains("sign in to confirm")
}

pub(crate) fn push_log_line(buffer: &mut VecDeque<String>, line: &str) {
    if !interesting_log_line(line) {
        return;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    if buffer.len() >= LOG_BUFFER_CAPACITY {
        buffer.pop_front();
    }
    buffer.push_back(trimmed.to_string());
}

pub(crate) fn yt_dlp_progress_args() -> Vec<String> {
    vec![
        "--newline".into(),
        "--progress".into(),
        "--progress-delta".into(),
        "0.5".into(),
        "--progress-template".into(),
        format!(
            "download:{PF_PROGRESS_PREFIX}%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s|%(progress._downloaded_bytes_str)s|%(progress._total_bytes_str)s"
        ),
    ]
}

pub(crate) fn truncate_title(title: &str, max_chars: usize) -> String {
    let count = title.chars().count();
    if count <= max_chars {
        title.to_string()
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let truncated: String = title.chars().take(max_chars - 1).collect();
        format!("{truncated}…")
    }
}

pub(crate) fn format_active_line(index: usize, total: usize, entry: &ActiveEntry) -> String {
    let title = truncate_title(&entry.title, 42);
    match entry.phase {
        ActivePhase::Downloading => {
            let percent = entry
                .download
                .as_ref()
                .and_then(|progress| progress.percent)
                .map(|value| format!("{value:>5.1}%"))
                .unwrap_or_else(|| "  …  ".into());
            let speed = entry
                .download
                .as_ref()
                .and_then(|progress| progress.speed.clone())
                .unwrap_or_else(|| "-".into());
            let eta = entry
                .download
                .as_ref()
                .and_then(|progress| progress.eta.clone())
                .unwrap_or_else(|| "-".into());
            format!("[{index}/{total}] ↓ {percent} {speed} ETA {eta}  {title}")
        }
        ActivePhase::Converting => {
            if let Some(percent) = entry.conversion_percent {
                let speed = entry.conversion_speed.clone().unwrap_or_else(|| "-".into());
                format!("[{index}/{total}] ✎ {percent:>5.1}% {speed}  {title}")
            } else if let Some(secs) = entry.conversion_processed_secs {
                let speed = entry.conversion_speed.clone().unwrap_or_else(|| "-".into());
                format!("[{index}/{total}] ✎ {secs:>6.1}s {speed}  {title}")
            } else {
                format!("[{index}/{total}] ✎ conversion…  {title}")
            }
        }
        ActivePhase::Retrying => {
            let attempt = entry.retry_attempt.unwrap_or(0);
            let max = entry.retry_max.unwrap_or(0);
            let reason = entry
                .retry_reason
                .as_deref()
                .map(|value| truncate_title(value, 40))
                .unwrap_or_default();
            format!("[{index}/{total}] ↻ retry {attempt}/{max}  {reason}")
        }
    }
}

pub(crate) fn format_global_progress_line(state: &ProgressState, ascii: bool) -> String {
    let bar = render_progress_bar(state.completed(), state.total, PROGRESS_BAR_WIDTH, ascii);
    let elapsed = state.started_at.elapsed().as_secs();
    format!(
        "[{bar}] {:>5.1}%  {}/{}  ✓{}  ↷{}  ✗{}  {}s",
        state.percent(),
        state.completed(),
        state.total,
        state.downloaded,
        state.skipped,
        state.failed,
        elapsed
    )
}

pub(crate) fn format_final_summary(
    downloaded: usize,
    skipped: usize,
    failed: usize,
    total: usize,
    output_dir: &Path,
    wall_secs: &str,
    failures: &[(usize, String)],
) -> String {
    let mut lines = Vec::new();
    lines.push("========== Résumé ==========".to_string());
    lines.push(format!("Téléchargés    : {downloaded}"));
    lines.push(format!("Déjà présents  : {skipped}"));
    lines.push(format!("Échecs         : {failed}"));
    lines.push(format!("Total          : {total}"));
    lines.push(format!("Dossier        : {}", output_dir.display()));
    lines.push(format!("Temps mur      : {wall_secs}s"));
    if !failures.is_empty() {
        lines.push(String::new());
        lines.push("Détail des échecs :".to_string());
        let mut sorted = failures.to_vec();
        sorted.sort_by_key(|(index, _)| *index);
        for (index, error) in sorted {
            lines.push(format!("- [{index}] {error}"));
        }
    }
    lines.join("\n")
}

pub(crate) fn open_output_command_for(
    os: TargetOs,
    path: &Path,
) -> Result<(String, Vec<String>), String> {
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("invalid path (non-UTF8): {}", path.display()))?
        .to_string();
    match os {
        TargetOs::Windows => Ok(("explorer.exe".into(), vec![path_str])),
        TargetOs::MacOs => Ok(("open".into(), vec![path_str])),
        TargetOs::Linux => Ok(("xdg-open".into(), vec![path_str])),
        TargetOs::Other => Err(format!(
            "opening folders is not supported on this platform ({})",
            path.display()
        )),
    }
}

pub(crate) fn clear_progress_area(lines: usize) {
    if lines == 0 {
        return;
    }
    let mut out = io::stdout();
    for _ in 0..lines {
        let _ = write!(out, "\x1b[1A\x1b[2K");
    }
    let _ = out.flush();
}

pub(crate) fn draw_compact_frame(state: &ProgressState, options: &UiRenderOptions) -> usize {
    let mut lines = Vec::new();
    lines.push(format_global_progress_line(state, options.ascii));
    for (index, entry) in &state.active {
        lines.push(format_active_line(*index, state.total, entry));
    }
    let mut out = io::stdout();
    for line in &lines {
        let _ = writeln!(out, "{line}");
    }
    let _ = out.flush();
    lines.len()
}

pub(crate) fn print_event_line(event: &UiEvent, fallback_total: usize) {
    match event {
        UiEvent::Started {
            index,
            total,
            title,
        } => {
            println!("[{index}/{total}] démarrage — {title}");
        }
        UiEvent::DownloadProgress { index, progress } => {
            let percent = progress
                .percent
                .map(|value| format!("{value:.1}%"))
                .unwrap_or_else(|| "…".into());
            let speed = progress.speed.clone().unwrap_or_else(|| "-".into());
            println!("[{index}/{fallback_total}] téléchargement {percent} {speed}");
        }
        UiEvent::Converting { index } => {
            println!("[{index}/{fallback_total}] conversion…");
        }
        UiEvent::ConversionProgress {
            index,
            percent,
            processed_secs,
            speed,
        } => {
            let speed = speed.clone().unwrap_or_else(|| "-".into());
            if let Some(percent) = percent {
                println!("[{index}/{fallback_total}] conversion {percent:.1}% {speed}");
            } else if let Some(secs) = processed_secs {
                println!("[{index}/{fallback_total}] conversion {secs:.1}s {speed}");
            }
        }
        UiEvent::Retry {
            index,
            attempt,
            max_attempts,
            reason,
        } => {
            println!(
                "[{index}/{fallback_total}] nouvelle tentative {attempt}/{max_attempts} — {reason}"
            );
        }
        UiEvent::Downloaded { index, path } => {
            println!("[{index}/{fallback_total}] téléchargé : {}", path.display());
        }
        UiEvent::Skipped { index, path } => {
            println!(
                "[{index}/{fallback_total}] déjà présent : {}",
                path.display()
            );
        }
        UiEvent::Failed { index, error } => {
            println!("[{index}/{fallback_total}] échec : {error}");
        }
        UiEvent::LogLine { message } => {
            println!("{message}");
        }
    }
}
