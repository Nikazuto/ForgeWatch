//! `trip`: a file-watching task runner.
//!
//! config (tripwire.toml) -> watcher (notify) -> one Worker per task
//! (debounce + cancel-on-change) -> UiEvents -> TUI or plain log.

#[cfg(not(unix))]
compile_error!("tripwire relies on process groups and currently supports Unix only");

mod config;
mod event;
mod headless;
mod runner;
mod tui;
mod watcher;

use anyhow::{bail, Context, Result};
use clap::Parser;
use config::Config;
use runner::Worker;
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(name = "trip", version, about = "File-watching task runner")]
struct Cli {
    /// Path to tripwire.toml (default: search the current directory and its parents)
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Plain log output instead of the TUI (automatic when stdout is not a terminal)
    #[arg(long)]
    plain: bool,

    /// Validate the configuration, list the tasks, and exit
    #[arg(long)]
    check: bool,

    /// Only run these tasks (default: all)
    #[arg(value_name = "TASK")]
    tasks: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let cwd = std::env::current_dir().context("cannot determine the current directory")?;
    let path = match &cli.config {
        Some(p) => p.clone(),
        None => Config::discover(&cwd)?,
    };
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot open {}", path.display()))?;
    let mut cfg = Config::load(&path)?;

    if !cli.tasks.is_empty() {
        for name in &cli.tasks {
            if !cfg.tasks.iter().any(|t| &t.name == name) {
                let known: Vec<&str> = cfg.tasks.iter().map(|t| t.name.as_str()).collect();
                bail!("unknown task {name:?} (defined: {})", known.join(", "));
            }
        }
        cfg.tasks.retain(|t| cli.tasks.contains(&t.name));
    }

    if cli.check {
        println!("{}: ok", path.display());
        for t in &cfg.tasks {
            println!(
                "  {:<14} {} step(s){}",
                t.name,
                t.steps.len(),
                if t.run_on_start { ", runs on start" } else { "" }
            );
        }
        return Ok(());
    }

    let Config {
        root,
        settings,
        tasks,
    } = cfg;

    let shutdown = CancellationToken::new();
    spawn_signal_handler(shutdown.clone());

    let ids = Arc::new(AtomicU64::new(0));
    let (ui_tx, ui_rx) = unbounded_channel();

    let mut routes = Vec::new();
    let mut triggers = BTreeMap::new();
    let mut workers = Vec::new();
    for task in tasks {
        let task = Arc::new(task);
        let (tx, rx) = unbounded_channel();
        routes.push((task.clone(), tx.clone()));
        triggers.insert(task.name.clone(), tx);
        let worker = Worker {
            task,
            settings,
            ids: ids.clone(),
            ui: ui_tx.clone(),
            shutdown: shutdown.clone(),
        };
        workers.push(tokio::spawn(worker.run(rx)));
    }
    // Only workers and jobs hold senders now; the channel closes when they finish.
    drop(ui_tx);

    let task_count = routes.len();
    let _watcher = watcher::spawn(&root, routes)
        .with_context(|| format!("cannot watch {}", root.display()))?;

    let tui_mode = !cli.plain && std::io::stdout().is_terminal();
    let result = if tui_mode {
        tui::run(ui_rx, triggers, settings.history, shutdown.clone()).await
    } else {
        eprintln!(
            "trip: watching {} ({task_count} task(s)); ctrl-c to quit",
            root.display()
        );
        headless::run(ui_rx, shutdown.clone()).await;
        Ok(())
    };

    // Cancel any in-flight runs and give their process groups time to exit.
    shutdown.cancel();
    let wait = settings.grace + Duration::from_secs(2);
    for w in workers {
        let _ = tokio::time::timeout(wait, w).await;
    }
    result
}

/// SIGINT or SIGTERM -> graceful shutdown.
fn spawn_signal_handler(shutdown: CancellationToken) {
    use tokio::signal::unix::{signal, SignalKind};
    tokio::spawn(async move {
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => return,
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        shutdown.cancel();
    });
}
