//! Events flowing from the runner to whichever front end (TUI or headless) is active.

use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Passed,
    /// `None` means the process was killed by a signal.
    Failed(Option<i32>),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// A step banner, e.g. `▸ [1/2] cargo clippy`.
    Header,
    /// A line of stdout/stderr from the command.
    Output,
    /// Something tripwire itself wants to say (changed files, exit status).
    Note,
}

#[derive(Debug, Clone)]
pub enum UiEvent {
    RunStarted {
        id: u64,
        task: String,
        changed: Vec<String>,
    },
    Line {
        id: u64,
        kind: LineKind,
        text: String,
    },
    RunFinished {
        id: u64,
        status: RunStatus,
        elapsed: Duration,
    },
}

pub fn status_label(status: &RunStatus) -> String {
    match status {
        RunStatus::Running => "running".into(),
        RunStatus::Passed => "passed".into(),
        RunStatus::Failed(Some(code)) => format!("failed (exit {code})"),
        RunStatus::Failed(None) => "failed (killed by signal)".into(),
        RunStatus::Cancelled => "cancelled".into(),
    }
}

pub fn fmt_dur(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        format!("{}ms", d.as_millis())
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

/// Make a captured output line safe to draw inside a TUI: drop ANSI escape
/// sequences and control characters, keep only the last `\r`-overwritten
/// segment (progress bars), and expand tabs.
pub fn sanitize(raw: &str) -> String {
    let raw = raw.trim_end_matches(|c| c == '\n' || c == '\r');
    let raw = raw.rsplit('\r').next().unwrap_or(raw);

    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek().copied() {
                // CSI: parameters until a final byte in 0x40..=0x7e.
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                // OSC: until BEL or ESC \.
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\u{7}' {
                            break;
                        }
                        if n == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_and_progress_overwrites() {
        assert_eq!(sanitize("\x1b[31mred\x1b[0m text"), "red text");
        assert_eq!(sanitize("10%\r55%\r100%\n"), "100%");
        assert_eq!(sanitize("a\tb"), "a    b");
        assert_eq!(sanitize("\x1b]0;title\x07hi"), "hi");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(fmt_dur(Duration::from_millis(250)), "250ms");
        assert_eq!(fmt_dur(Duration::from_millis(1500)), "1.5s");
    }
}
