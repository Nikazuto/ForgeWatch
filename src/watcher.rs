//! Bridges `notify` to the per-task workers.
//!
//! One recursive watch on the project root. Every event path is made relative
//! to the root and offered to each task's globs; matching tasks get a
//! `Trigger::Changed`. Debouncing and cancellation live in the worker.

use crate::config::Task;
use crate::runner::Trigger;
use notify::{recommended_watcher, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

pub type Route = (Arc<Task>, UnboundedSender<Trigger>);

/// Start watching `root`. The returned watcher must be kept alive.
pub fn spawn(root: &Path, routes: Vec<Route>) -> notify::Result<RecommendedWatcher> {
    let base = root.to_path_buf();
    let mut watcher = recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else { return };
        // Reads and opens are not changes.
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        for path in &event.paths {
            dispatch(&base, path, &routes);
        }
    })?;
    watcher.watch(root, RecursiveMode::Recursive)?;
    Ok(watcher)
}

fn dispatch(root: &Path, path: &Path, routes: &[Route]) {
    let Ok(rel) = path.strip_prefix(root) else {
        return;
    };
    if rel.as_os_str().is_empty() {
        return;
    }
    let label = rel.to_string_lossy().into_owned();
    for (task, tx) in routes {
        if task.matches(rel) {
            let _ = tx.send(Trigger::Changed(label.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn routes_only_to_matching_tasks() {
        let cfg = Config::parse(
            "[[task]]\nname = \"rs\"\nwatch = [\"**/*.rs\"]\nsteps = [\"true\"]\n\
             [[task]]\nname = \"md\"\nwatch = [\"**/*.md\"]\nsteps = [\"true\"]\n",
            Path::new("/proj"),
        )
        .unwrap();

        let mut routes = Vec::new();
        let mut rxs = Vec::new();
        for t in cfg.tasks {
            let (tx, rx) = unbounded_channel();
            routes.push((Arc::new(t), tx));
            rxs.push(rx);
        }

        let root = Path::new("/proj");
        dispatch(root, Path::new("/proj/src/a.rs"), &routes);
        assert!(matches!(
            rxs[0].try_recv(),
            Ok(Trigger::Changed(p)) if p == "src/a.rs"
        ));
        assert!(rxs[1].try_recv().is_err());

        // Outside the root, the root itself, and default-ignored paths: nothing.
        dispatch(root, Path::new("/elsewhere/a.rs"), &routes);
        dispatch(root, Path::new("/proj"), &routes);
        dispatch(root, Path::new("/proj/target/x.rs"), &routes);
        assert!(rxs[0].try_recv().is_err());
        assert!(rxs[1].try_recv().is_err());
    }
}
