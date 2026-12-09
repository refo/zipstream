use std::io::{self, IsTerminal, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;

const TTY_TICK: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    Human,
    Json,
}

#[derive(Serialize)]
struct JsonProgressEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'a str,
    file: &'a str,
    bytes_downloaded: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    percent: Option<u64>,
}

#[derive(Serialize)]
struct JsonMessageEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'a str,
    message: &'a str,
}

#[derive(Serialize)]
struct JsonDoneEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'a str,
    files_extracted: u64,
    bytes_downloaded: u64,
    output: &'a str,
    mode: &'a str,
}

struct RenderState {
    last_tty_draw: Instant,
    has_active_line: bool,
    last_json_bytes: u64,
    current_file: String,
    mode_label: String,
}

pub struct Progress {
    output_mode: OutputMode,
    is_tty: bool,
    total_bytes: Option<u64>,
    bytes_downloaded: AtomicU64,
    files_extracted: AtomicU64,
    started_at: Instant,
    state: Mutex<RenderState>,
}

impl Progress {
    pub fn new(total_bytes: Option<u64>, output_mode: OutputMode, mode_label: impl Into<String>) -> Self {
        let is_tty = io::stderr().is_terminal();
        Self {
            output_mode,
            is_tty,
            total_bytes,
            bytes_downloaded: AtomicU64::new(0),
            files_extracted: AtomicU64::new(0),
            started_at: Instant::now(),
            state: Mutex::new(RenderState {
                last_tty_draw: Instant::now() - TTY_TICK,
                has_active_line: false,
                last_json_bytes: 0,
                current_file: String::new(),
                mode_label: mode_label.into(),
            }),
        }
    }

    pub fn set_current_file(&self, name: &str) {
        let downloaded = self.bytes_downloaded.load(Ordering::Relaxed);
        if let Ok(mut st) = self.state.lock() {
            st.current_file.clear();
            st.current_file.push_str(name);
            if self.output_mode == OutputMode::Human && self.is_tty {
                st.last_tty_draw = Instant::now();
                self.draw_tty_locked(&mut st, downloaded);
            }
        }
    }

    pub fn set_mode_label(&self, label: impl Into<String>) {
        if let Ok(mut st) = self.state.lock() {
            st.mode_label = label.into();
        }
    }

    pub fn log_verbose(&self, message: &str) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if self.output_mode == OutputMode::Human && self.is_tty {
            clear_tty_line(&mut st);
        }
        let elapsed = self.started_at.elapsed().as_secs_f64();
        let _ = writeln!(io::stderr(), "[+{elapsed:6.2}s] {message}");
    }

    pub fn add_bytes(&self, delta: u64) {
        if delta == 0 {
            return;
        }
        let downloaded = self.bytes_downloaded.fetch_add(delta, Ordering::Relaxed) + delta;
        self.maybe_render_progress(downloaded);
    }

    pub fn bytes_downloaded(&self) -> u64 {
        self.bytes_downloaded.load(Ordering::Relaxed)
    }

    pub fn files_extracted(&self) -> u64 {
        self.files_extracted.load(Ordering::Relaxed)
    }

    fn maybe_render_progress(&self, downloaded: u64) {
        match self.output_mode {
            OutputMode::Human => {
                if !self.is_tty {
                    return;
                }
                let Ok(mut st) = self.state.lock() else {
                    return;
                };
                if st.last_tty_draw.elapsed() < TTY_TICK {
                    return;
                }
                st.last_tty_draw = Instant::now();
                self.draw_tty_locked(&mut st, downloaded);
            }
            OutputMode::Json => {
                let Ok(mut st) = self.state.lock() else {
                    return;
                };
                let threshold = match self.total_bytes {
                    Some(total) => (total / 100).max(1),
                    None => 65_536,
                };
                if downloaded.saturating_sub(st.last_json_bytes) >= threshold {
                    st.last_json_bytes = downloaded;
                    self.emit_json_progress(&st.current_file, "progress", downloaded);
                }
            }
        }
    }

    pub fn on_file_extracted(&self, name: &str) {
        self.files_extracted.fetch_add(1, Ordering::Relaxed);
        let downloaded = self.bytes_downloaded.load(Ordering::Relaxed);
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        st.current_file.clear();
        st.current_file.push_str(name);

        match self.output_mode {
            OutputMode::Human => {
                if self.is_tty {
                    clear_tty_line(&mut st);
                }
                let _ = writeln!(io::stderr(), "  {name}");
                if self.is_tty {
                    st.last_tty_draw = Instant::now();
                    self.draw_tty_locked(&mut st, downloaded);
                }
            }
            OutputMode::Json => {
                st.last_json_bytes = downloaded;
                self.emit_json_progress(name, "extract", downloaded);
            }
        }
    }

    pub fn print_warning(&self, message: &str) {
        let trimmed = message.trim_end_matches('\n');
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        match self.output_mode {
            OutputMode::Human => {
                if self.is_tty {
                    clear_tty_line(&mut st);
                }
                let _ = writeln!(io::stderr(), "warning: {trimmed}");
            }
            OutputMode::Json => {
                let ev = JsonMessageEvent {
                    event_type: "warning",
                    message: trimmed,
                };
                if let Ok(line) = serde_json::to_string(&ev) {
                    let _ = writeln!(io::stderr(), "{line}");
                }
            }
        }
    }

    pub fn emit_error(&self, message: &str) {
        let trimmed = message.trim_end_matches('\n');
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        match self.output_mode {
            OutputMode::Human => {
                if self.is_tty {
                    clear_tty_line(&mut st);
                }
                let _ = writeln!(io::stderr(), "error: {trimmed}");
            }
            OutputMode::Json => {
                let ev = JsonMessageEvent {
                    event_type: "error",
                    message: trimmed,
                };
                if let Ok(line) = serde_json::to_string(&ev) {
                    let _ = writeln!(io::stderr(), "{line}");
                }
            }
        }
    }

    pub fn finish(&self, output_dir: &str) {
        let files = self.files_extracted.load(Ordering::Relaxed);
        let downloaded = self.bytes_downloaded.load(Ordering::Relaxed);
        let elapsed = self.started_at.elapsed().as_secs_f64().max(0.001);
        let speed = downloaded as f64 / elapsed;

        let Ok(mut st) = self.state.lock() else {
            return;
        };
        match self.output_mode {
            OutputMode::Human => {
                if self.is_tty {
                    clear_tty_line(&mut st);
                }
                let _ = writeln!(
                    io::stderr(),
                    "Extracted {files} files to {output_dir} ({}, {}/s, {})",
                    format_bytes(downloaded),
                    format_bytes(speed as u64),
                    st.mode_label,
                );
            }
            OutputMode::Json => {
                let ev = JsonDoneEvent {
                    event_type: "done",
                    files_extracted: files,
                    bytes_downloaded: downloaded,
                    output: output_dir,
                    mode: &st.mode_label,
                };
                if let Ok(line) = serde_json::to_string(&ev) {
                    let _ = writeln!(io::stderr(), "{line}");
                }
            }
        }
    }

    fn emit_json_progress(&self, file: &str, event_type: &str, downloaded: u64) {
        let percent = self
            .total_bytes
            .map(|t| downloaded.saturating_mul(100).checked_div(t).unwrap_or(0).min(100));
        let ev = JsonProgressEvent {
            event_type,
            file,
            bytes_downloaded: downloaded,
            bytes_total: self.total_bytes,
            percent,
        };
        if let Ok(line) = serde_json::to_string(&ev) {
            let _ = writeln!(io::stderr(), "{line}");
        }
    }

    fn draw_tty_locked(&self, st: &mut RenderState, downloaded: u64) {
        let elapsed = self.started_at.elapsed().as_secs_f64().max(0.05);
        let speed = downloaded as f64 / elapsed;
        let max_width = terminal_width();

        let prefix = match self.total_bytes {
            Some(total) if total > 0 => {
                let pct = (downloaded.saturating_mul(100) / total).min(100);
                let eta = if speed > 1.0 && downloaded < total {
                    let rem_secs = ((total - downloaded) as f64 / speed) as u64;
                    format!(" {}", format_duration(rem_secs))
                } else {
                    String::new()
                };
                format!(
                    "  [{}] {pct}% {}/{} {}/s{eta} | ",
                    short_mode(&st.mode_label),
                    format_bytes(downloaded),
                    format_bytes(total),
                    format_bytes(speed as u64),
                )
            }
            _ => format!(
                "  [{}] {} {}/s | ",
                short_mode(&st.mode_label),
                format_bytes(downloaded),
                format_bytes(speed as u64),
            ),
        };

        let remaining = max_width.saturating_sub(prefix.chars().count());
        let line = if remaining >= 8 && !st.current_file.is_empty() {
            format!("{prefix}{}", truncate_middle(&st.current_file, remaining))
        } else {
            prefix.trim_end_matches(" | ").to_string()
        };

        let mut stderr = io::stderr();
        let _ = write!(stderr, "\r\x1b[2K{line}");
        let _ = stderr.flush();
        st.has_active_line = true;
    }
}

fn clear_tty_line(st: &mut RenderState) {
    if st.has_active_line {
        let mut stderr = io::stderr();
        let _ = write!(stderr, "\r\x1b[2K");
        let _ = stderr.flush();
        st.has_active_line = false;
    }
}

fn terminal_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&w| w >= 40)
        .map(|w| w.saturating_sub(2))
        .unwrap_or(78)
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_duration(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn short_mode(label: &str) -> &str {
    label.strip_prefix("parallel ").unwrap_or(label)
}

/// Truncate a filename in the middle with `...` so both the start and extension stay visible
/// (e.g. `Night Visions...Renovation.mkv` instead of `ovation.mkv`).
fn truncate_middle(name: &str, max_chars: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max_chars {
        return name.to_string();
    }
    if max_chars <= 5 {
        return chars[..max_chars].iter().collect();
    }
    let keep = max_chars - 3;
    let tail_len = (keep * 2 / 5).max(4).min(keep - 1);
    let head_len = keep - tail_len;
    let mut out = String::with_capacity(name.len().min(max_chars * 4));
    out.extend(&chars[..head_len]);
    out.push_str("...");
    out.extend(&chars[chars.len() - tail_len..]);
    out
}
