//! `tripwire.toml` loading and validation.

use anyhow::{bail, Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CONFIG_NAME: &str = "tripwire.toml";

const DEFAULT_IGNORE: &[&str] = &[
    "**/.git/**",
    "**/target/**",
    "**/node_modules/**",
    "**/*.swp",
    "**/*~",
];

// ---- raw (as written in the file) ------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    settings: RawSettings,
    #[serde(default, rename = "task")]
    tasks: Vec<RawTask>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawSettings {
    debounce_ms: Option<u64>,
    grace_ms: Option<u64>,
    history: Option<usize>,
    ignore: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTask {
    name: String,
    watch: Vec<String>,
    #[serde(default)]
    ignore: Vec<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    steps: Vec<String>,
    #[serde(default)]
    run_on_start: bool,
}

// ---- resolved --------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// Quiet period after the last change before a run starts.
    pub debounce: Duration,
    /// How long a cancelled process gets between SIGTERM and SIGKILL.
    pub grace: Duration,
    /// Runs kept in the TUI history.
    pub history: usize,
}

#[derive(Debug)]
pub struct Task {
    pub name: String,
    watch: GlobSet,
    ignore: GlobSet,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub steps: Vec<String>,
    pub run_on_start: bool,
}

impl Task {
    /// `rel` is a path relative to the project root.
    pub fn matches(&self, rel: &Path) -> bool {
        self.watch.is_match(rel) && !self.ignore.is_match(rel)
    }
}

#[derive(Debug)]
pub struct Config {
    pub root: PathBuf,
    pub settings: Settings,
    pub tasks: Vec<Task>,
}

fn build_set(patterns: &[String]) -> Result<GlobSet> {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        // literal_separator: `*` stays inside one path component, `**` crosses them.
        let g = GlobBuilder::new(p)
            .literal_separator(true)
            .build()
            .with_context(|| format!("invalid glob {p:?}"))?;
        b.add(g);
    }
    Ok(b.build()?)
}

impl Config {
    /// Search `start` and its ancestors for `tripwire.toml`.
    pub fn discover(start: &Path) -> Result<PathBuf> {
        for dir in start.ancestors() {
            let candidate = dir.join(CONFIG_NAME);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        bail!(
            "no {CONFIG_NAME} found in {} or any parent directory",
            start.display()
        )
    }

    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let root = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let cfg = Self::parse(&text, &root).with_context(|| format!("in {}", path.display()))?;
        for t in &cfg.tasks {
            if !t.cwd.is_dir() {
                bail!(
                    "task {:?}: cwd {} is not a directory",
                    t.name,
                    t.cwd.display()
                );
            }
        }
        Ok(cfg)
    }

    pub fn parse(text: &str, root: &Path) -> Result<Config> {
        let raw: RawConfig = toml::from_str(text).context("invalid configuration")?;

        let s = raw.settings;
        let settings = Settings {
            debounce: Duration::from_millis(s.debounce_ms.unwrap_or(150)),
            grace: Duration::from_millis(s.grace_ms.unwrap_or(2000)),
            history: s.history.unwrap_or(50).max(1),
        };
        let global_ignore: Vec<String> = s
            .ignore
            .unwrap_or_else(|| DEFAULT_IGNORE.iter().map(|p| p.to_string()).collect());

        if raw.tasks.is_empty() {
            bail!("no [[task]] entries defined");
        }

        let mut seen = HashSet::new();
        let mut tasks = Vec::new();
        for t in raw.tasks {
            if t.name.trim().is_empty() {
                bail!("a task has an empty name");
            }
            if !seen.insert(t.name.clone()) {
                bail!("duplicate task name {:?}", t.name);
            }
            if t.watch.is_empty() {
                bail!("task {:?}: `watch` needs at least one glob", t.name);
            }
            if t.steps.is_empty() {
                bail!("task {:?}: `steps` needs at least one command", t.name);
            }

            let watch = build_set(&t.watch)
                .with_context(|| format!("task {:?}: bad `watch` glob", t.name))?;
            let ignore_patterns: Vec<String> = global_ignore
                .iter()
                .chain(t.ignore.iter())
                .cloned()
                .collect();
            let ignore = build_set(&ignore_patterns)
                .with_context(|| format!("task {:?}: bad `ignore` glob", t.name))?;

            tasks.push(Task {
                name: t.name,
                watch,
                ignore,
                cwd: root.join(t.cwd.as_deref().unwrap_or(".")),
                env: t.env,
                steps: t.steps,
                run_on_start: t.run_on_start,
            });
        }

        Ok(Config {
            root: root.to_path_buf(),
            settings,
            tasks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Config> {
        Config::parse(text, Path::new("/tmp"))
    }

    #[test]
    fn globs_match_by_path_and_respect_ignores() {
        let cfg = parse(
            r#"
            [[task]]
            name  = "t"
            watch = ["src/**/*.rs", "Cargo.toml", "**/*.md"]
            ignore = ["CHANGELOG.md"]
            steps = ["true"]
            "#,
        )
        .unwrap();
        let t = &cfg.tasks[0];
        assert!(t.matches(Path::new("src/main.rs")));
        assert!(t.matches(Path::new("src/a/b/c.rs")));
        assert!(t.matches(Path::new("Cargo.toml")));
        assert!(t.matches(Path::new("docs/guide.md")));
        assert!(!t.matches(Path::new("build.rs")));
        assert!(!t.matches(Path::new("src/main.txt")));
        assert!(!t.matches(Path::new("CHANGELOG.md")));
        // default ignores
        assert!(!t.matches(Path::new("target/doc/index.md")));
        assert!(!t.matches(Path::new("node_modules/x/README.md")));
    }

    #[test]
    fn rejects_bad_configs() {
        assert!(parse("").is_err(), "no tasks");
        assert!(parse("[[task]]\nname='a'\nwatch=['*']\nsteps=[]").is_err());
        assert!(parse("[[task]]\nname='a'\nwatch=[]\nsteps=['x']").is_err());
        assert!(parse("[[task]]\nname='a'\nwatch=['['] \nsteps=['x']").is_err());
        assert!(parse("[[task]]\nname='a'\nwatch=['*']\nsteps=['x']\nbogus=1").is_err());
        let dup = "[[task]]\nname='a'\nwatch=['*']\nsteps=['x']\n[[task]]\nname='a'\nwatch=['*']\nsteps=['x']";
        assert!(parse(dup).is_err());
    }

    #[test]
    fn applies_defaults() {
        let cfg = parse("[[task]]\nname='a'\nwatch=['*']\nsteps=['x']").unwrap();
        assert_eq!(cfg.settings.debounce, Duration::from_millis(150));
        assert_eq!(cfg.settings.grace, Duration::from_millis(2000));
        assert_eq!(cfg.settings.history, 50);
    }
}
