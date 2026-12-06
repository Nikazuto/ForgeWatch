//! The heart of tripwire: one `Worker` per task, one `Job` per run.
//!
//! A worker owns the run lifecycle. The moment a trigger arrives it cancels the
//! in-flight job (SIGTERM to the whole process group, SIGKILL after the grace
//! period), then debounces so a burst of saves collapses into one fresh run.

use crate::config::{Settings, Task};
use crate::event::{sanitize, status_label, LineKind, RunStatus, UiEvent};
use std::collections::BTreeSet;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub enum Trigger {
    /// A watched file changed (path relative to the project root).
    Changed(String),
    /// Re-run requested by the user.
    Manual,
}

pub struct Worker {
    pub task: Arc<Task>,
    pub settings: Settings,
    pub ids: Arc<AtomicU64>,
    pub ui: UnboundedSender<UiEvent>,
    pub shutdown: CancellationToken,
}

impl Worker {
    pub async fn run(self, mut rx: UnboundedReceiver<Trigger>) {
        let mut current: Option<(CancellationToken, JoinHandle<()>)> = None;
        if self.task.run_on_start {
            current = Some(self.launch(Vec::new()));
        }

        'outer: loop {
            let first = tokio::select! {
                _ = self.shutdown.cancelled() => break,
                t = rx.recv() => match t {
                    Some(t) => t,
                    None => break,
                },
            };

            // Kill the in-flight run right away; don't wait for the debounce.
            if let Some((token, handle)) = current.take() {
                token.cancel();
                let _ = handle.await;
            }

            // Debounce: gather everything that arrives in the quiet window.
            let mut changed = BTreeSet::new();
            note(&mut changed, first);
            let window = sleep(self.settings.debounce);
            tokio::pin!(window);
            loop {
                tokio::select! {
                    _ = &mut window => break,
                    _ = self.shutdown.cancelled() => break 'outer,
                    t = rx.recv() => match t {
                        Some(t) => note(&mut changed, t),
                        None => break 'outer,
                    },
                }
            }

            current = Some(self.launch(changed.into_iter().collect()));
        }

        if let Some((token, handle)) = current.take() {
            token.cancel();
            let _ = handle.await;
        }
    }

    fn launch(&self, changed: Vec<String>) -> (CancellationToken, JoinHandle<()>) {
        let token = self.shutdown.child_token();
        let job = Job {
            id: self.ids.fetch_add(1, Ordering::Relaxed) + 1,
            task: self.task.clone(),
            grace: self.settings.grace,
            changed,
            token: token.clone(),
            ui: self.ui.clone(),
        };
        (token, tokio::spawn(job.run()))
    }
}

fn note(set: &mut BTreeSet<String>, t: Trigger) {
    if let Trigger::Changed(p) = t {
        set.insert(p);
    }
}

enum Outcome {
    Success,
    Failed(Option<i32>),
    Cancelled,
}

struct Job {
    id: u64,
    task: Arc<Task>,
    grace: Duration,
    changed: Vec<String>,
    token: CancellationToken,
    ui: UnboundedSender<UiEvent>,
}

impl Job {
    async fn run(self) {
        let started = Instant::now();
        let _ = self.ui.send(UiEvent::RunStarted {
            id: self.id,
            task: self.task.name.clone(),
            changed: self.changed.clone(),
        });
        if !self.changed.is_empty() {
            self.line(
                LineKind::Note,
                &format!("changed: {}", summarize(&self.changed)),
            );
        }

        let total = self.task.steps.len();
        let mut status = RunStatus::Passed;
        for (i, cmd) in self.task.steps.iter().enumerate() {
            if self.token.is_cancelled() {
                status = RunStatus::Cancelled;
                break;
            }
            self.line(LineKind::Header, &format!("▸ [{}/{}] {}", i + 1, total, cmd));
            match self.exec(cmd).await {
                Ok(Outcome::Success) => {}
                Ok(Outcome::Failed(code)) => {
                    status = RunStatus::Failed(code);
                    break;
                }
                Ok(Outcome::Cancelled) => {
                    status = RunStatus::Cancelled;
                    break;
                }
                Err(e) => {
                    self.line(LineKind::Note, &format!("failed to start: {e}"));
                    status = RunStatus::Failed(None);
                    break;
                }
            }
        }

        if status != RunStatus::Passed {
            self.line(LineKind::Note, &status_label(&status));
        }
        let _ = self.ui.send(UiEvent::RunFinished {
            id: self.id,
            status,
            elapsed: started.elapsed(),
        });
    }

    async fn exec(&self, cmd: &str) -> std::io::Result<Outcome> {
        let mut c = Command::new("sh");
        c.arg("-c")
            .arg(cmd)
            .current_dir(&self.task.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // Changed files travel as data, never spliced into the command string.
            .env("TRIPWIRE_TASK", &self.task.name)
            .env(
                "TRIPWIRE_FILE",
                self.changed.first().map(String::as_str).unwrap_or(""),
            )
            .env("TRIPWIRE_FILES", self.changed.join("\n"))
            .envs(&self.task.env);

        // New session => the shell and everything it spawns form one process
        // group (pgid == pid) that we can signal as a unit. It also detaches the
        // child from the terminal, so it can't scribble over the TUI.
        unsafe {
            c.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }

        let mut child = c.spawn()?;
        let mut out = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let mut err = BufReader::new(child.stderr.take().expect("stderr is piped"));
        let (mut out_buf, mut err_buf) = (Vec::new(), Vec::new());
        let (mut out_open, mut err_open) = (true, true);

        // Drain both pipes concurrently so a chatty child never blocks on a
        // full pipe. read_until + lossy decoding means invalid UTF-8 can't
        // stop us from draining.
        while out_open || err_open {
            tokio::select! {
                n = out.read_until(b'\n', &mut out_buf), if out_open => match n {
                    Ok(0) | Err(_) => out_open = false,
                    Ok(_) => self.flush(&mut out_buf),
                },
                n = err.read_until(b'\n', &mut err_buf), if err_open => match n {
                    Ok(0) | Err(_) => err_open = false,
                    Ok(_) => self.flush(&mut err_buf),
                },
                _ = self.token.cancelled() => {
                    terminate(&mut child, self.grace).await;
                    return Ok(Outcome::Cancelled);
                }
            }
        }

        tokio::select! {
            status = child.wait() => {
                let status = status?;
                Ok(if status.success() {
                    Outcome::Success
                } else {
                    Outcome::Failed(status.code())
                })
            }
            _ = self.token.cancelled() => {
                terminate(&mut child, self.grace).await;
                Ok(Outcome::Cancelled)
            }
        }
    }

    fn flush(&self, buf: &mut Vec<u8>) {
        let text = String::from_utf8_lossy(buf).into_owned();
        buf.clear();
        self.line(LineKind::Output, &text);
    }

    fn line(&self, kind: LineKind, text: &str) {
        let _ = self.ui.send(UiEvent::Line {
            id: self.id,
            kind,
            text: sanitize(text),
        });
    }
}

fn summarize(files: &[String]) -> String {
    const SHOWN: usize = 3;
    let head = files
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > SHOWN {
        format!("{head} (+{} more)", files.len() - SHOWN)
    } else {
        head
    }
}

/// SIGTERM the whole process group, escalate to SIGKILL after `grace`.
async fn terminate(child: &mut Child, grace: Duration) {
    signal_group(child, libc::SIGTERM);
    if timeout(grace, child.wait()).await.is_err() {
        signal_group(child, libc::SIGKILL);
        let _ = child.wait().await;
    }
}

fn signal_group(child: &Child, sig: i32) {
    if let Some(pid) = child.id() {
        // setsid() made the child a group leader, so pgid == pid.
        unsafe {
            libc::killpg(pid as i32, sig);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use tokio::sync::mpsc::unbounded_channel;

    async fn next(rx: &mut UnboundedReceiver<UiEvent>) -> UiEvent {
        timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for an event")
            .expect("event channel closed")
    }

    #[tokio::test]
    async fn new_change_cancels_the_inflight_run() {
        let cfg = Config::parse(
            r#"
            [settings]
            debounce_ms = 10
            grace_ms = 500

            [[task]]
            name  = "slow"
            watch = ["**/*.txt"]
            steps = ["sleep 30"]
            "#,
            &std::env::temp_dir(),
        )
        .unwrap();

        let (ui_tx, mut ui_rx) = unbounded_channel();
        let (tx, rx) = unbounded_channel();
        let shutdown = CancellationToken::new();
        let worker = Worker {
            task: Arc::new(cfg.tasks.into_iter().next().unwrap()),
            settings: cfg.settings,
            ids: Arc::new(AtomicU64::new(0)),
            ui: ui_tx,
            shutdown: shutdown.clone(),
        };
        let handle = tokio::spawn(worker.run(rx));

        tx.send(Trigger::Changed("a.txt".into())).unwrap();
        assert!(matches!(
            next(&mut ui_rx).await,
            UiEvent::RunStarted { id: 1, .. }
        ));

        // A second change must kill run #1 (a `sleep 30`) promptly.
        tx.send(Trigger::Changed("b.txt".into())).unwrap();
        loop {
            if let UiEvent::RunFinished { id: 1, status, .. } = next(&mut ui_rx).await {
                assert_eq!(status, RunStatus::Cancelled);
                break;
            }
        }

        // ...and run #2 starts afterwards.
        loop {
            if let UiEvent::RunStarted { id, changed, .. } = next(&mut ui_rx).await {
                assert_eq!(id, 2);
                assert_eq!(changed, vec!["b.txt".to_string()]);
                break;
            }
        }

        shutdown.cancel();
        timeout(Duration::from_secs(5), handle)
            .await
            .expect("worker did not shut down")
            .unwrap();
    }

    #[tokio::test]
    async fn failing_step_stops_the_pipeline() {
        let cfg = Config::parse(
            r#"
            [[task]]
            name  = "t"
            watch = ["*"]
            steps = ["echo one", "exit 3", "echo never"]
            run_on_start = true
            "#,
            &std::env::temp_dir(),
        )
        .unwrap();

        let (ui_tx, mut ui_rx) = unbounded_channel();
        let (_tx, rx) = unbounded_channel();
        let shutdown = CancellationToken::new();
        let worker = Worker {
            task: Arc::new(cfg.tasks.into_iter().next().unwrap()),
            settings: cfg.settings,
            ids: Arc::new(AtomicU64::new(0)),
            ui: ui_tx,
            shutdown: shutdown.clone(),
        };
        let handle = tokio::spawn(worker.run(rx));

        let mut output = Vec::new();
        let status = loop {
            match next(&mut ui_rx).await {
                UiEvent::Line {
                    kind: LineKind::Output,
                    text,
                    ..
                } => output.push(text),
                UiEvent::RunFinished { status, .. } => break status,
                _ => {}
            }
        };
        assert_eq!(status, RunStatus::Failed(Some(3)));
        assert_eq!(output, vec!["one".to_string()]);

        shutdown.cancel();
        let _ = handle.await;
    }
}
