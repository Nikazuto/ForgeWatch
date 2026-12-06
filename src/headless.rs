//! Plain-text front end, used when stdout is not a terminal (or with `--plain`).
//! Every line is prefixed with `[task #run]` so interleaved tasks stay readable.

use crate::event::{fmt_dur, status_label, LineKind, UiEvent};
use std::collections::HashMap;
use std::io::{self, Write};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

pub async fn run(mut rx: UnboundedReceiver<UiEvent>, shutdown: CancellationToken) {
    let mut names: HashMap<u64, String> = HashMap::new();
    let stdout = io::stdout();

    while let Some(ev) = rx.recv().await {
        let mut out = stdout.lock();
        let res = match ev {
            UiEvent::RunStarted { id, task, .. } => {
                let r = writeln!(out, "[{task} #{id}] run started");
                names.insert(id, task);
                r
            }
            UiEvent::Line { id, kind, text } => {
                let name = names.get(&id).map(String::as_str).unwrap_or("?");
                match kind {
                    LineKind::Output => writeln!(out, "[{name} #{id}] | {text}"),
                    LineKind::Header | LineKind::Note => writeln!(out, "[{name} #{id}] {text}"),
                }
            }
            UiEvent::RunFinished {
                id,
                status,
                elapsed,
            } => {
                let name = names.remove(&id).unwrap_or_default();
                writeln!(
                    out,
                    "[{name} #{id}] {} in {}",
                    status_label(&status),
                    fmt_dur(elapsed)
                )
            }
        };
        // Broken pipe (e.g. `trip | head`): stop everything.
        if res.is_err() {
            shutdown.cancel();
            break;
        }
    }
}
