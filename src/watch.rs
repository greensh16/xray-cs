//! File-watch mode for `xray --watch`.
//!
//! On startup, lints all selected files. Then it re-lints selected Python
//! files and notebooks when the file system reports changes.
//!
//! Uses the `notify` crate which selects the best OS-level watcher available
//! (inotify on Linux, kqueue on macOS, FSEvents on macOS 10.7+,
//! ReadDirectoryChangesW on Windows) and falls back gracefully when those
//! mechanisms are unavailable (e.g. over NFS/Lustre on HPC nodes).
//!
//! Usage:
//!   xray --watch                # watch all Python files recursively
//!   xray --watch src/           # watch a specific directory
//!   xray --watch analysis.py    # watch a single file

use anyhow::Result;
use notify::{
    Config as NotifyConfig, Event, EventKind, PollWatcher, RecommendedWatcher, RecursiveMode,
    Watcher,
};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use crate::{cli::Cli, config::Config, runner};

/// Run the watch loop.  Lints all matching files on start, then re-lints on
/// saves. Blocks until the user presses Ctrl-C.
pub fn run_watch(cli: &Cli, config: &Config) -> Result<()> {
    eprintln!("xray: starting watch mode (Ctrl-C to stop)");
    let mut watch_cli = cli.clone();
    watch_cli.stats = false;

    // ── Set up file watcher ───────────────────────────────────────────────────
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    // Native event streams are best on local filesystems. Polling is an
    // explicit escape hatch for NFS/Lustre and restricted macOS environments
    // where registration succeeds but the OS delivers no events.
    let mut watcher: Box<dyn Watcher> = if std::env::var_os("XRAY_WATCH_POLL").is_some() {
        Box::new(PollWatcher::new(
            tx.clone(),
            NotifyConfig::default()
                .with_poll_interval(Duration::from_millis(100))
                .with_compare_contents(true),
        )?)
    } else {
        Box::new(RecommendedWatcher::new(tx, NotifyConfig::default())?)
    };

    let mut registered = 0usize;
    for (root, recursive) in watch_roots(cli, config) {
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        if let Err(e) = watcher.watch(&root, mode) {
            eprintln!("xray: cannot watch {}: {e}", root.display());
        } else {
            registered += 1;
        }
    }
    if registered == 0 {
        anyhow::bail!("could not register any watch roots");
    }

    // Start watching before the initial lint so saves during that run arrive
    // as events instead of being lost between linting and registration.
    let initial = runner::resolve_paths(cli, config, &cli.paths)?;
    if initial.is_empty() {
        eprintln!("  no files to lint");
    } else {
        lint_and_print_paths(&watch_cli, config, initial);
    }
    eprintln!(
        "xray: watching {registered} root{}",
        if registered == 1 { "" } else { "s" }
    );

    // ── Event loop ─────────────────────────────────────────────────────────
    // Debounce: collect events for up to 50 ms so that editors that write
    // in multiple steps (write temp, rename) trigger only one lint cycle.
    let debounce = Duration::from_millis(50);
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut last_event = Instant::now();

    loop {
        // Try to drain events with a timeout
        match rx.recv_timeout(debounce) {
            Ok(Ok(event)) => {
                if is_modify_event(&event) {
                    for path in event.paths {
                        if path.to_str().is_some_and(runner::is_lintable_path) {
                            pending.insert(path);
                            last_event = Instant::now();
                        }
                    }
                }
            }
            Ok(Err(e)) => eprintln!("xray: watch error: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        // Flush pending paths once the debounce window has passed
        if !pending.is_empty() && last_event.elapsed() >= debounce {
            let changed: HashSet<PathBuf> = pending
                .drain()
                .filter_map(|path| std::fs::canonicalize(path).ok())
                .collect();
            let paths = match changed_selection(cli, config, &changed) {
                Ok(paths) if !paths.is_empty() => paths,
                Ok(_) => continue,
                Err(e) => {
                    eprintln!("xray: {e}");
                    continue;
                }
            };

            eprintln!();
            eprintln!(
                "xray: {} file{} changed — re-linting...",
                paths.len(),
                if paths.len() == 1 { "" } else { "s" }
            );
            lint_and_print_paths(&watch_cli, config, paths);
        }
    }

    Ok(())
}

// ── internal helpers ──────────────────────────────────────────────────────────

fn watch_roots(cli: &Cli, config: &Config) -> BTreeMap<PathBuf, bool> {
    let mut roots = BTreeMap::new();
    let patterns = if cli.paths.is_empty() {
        &config.paths.include
    } else {
        &cli.paths
    };
    for pattern in patterns {
        let path = Path::new(pattern);
        let (prefix, recursive) = if path.is_dir() {
            (path.to_path_buf(), true)
        } else if path.is_file() || !has_glob(pattern) {
            // Watch the parent so replacing a file on save keeps it watched.
            (path.parent().unwrap_or(Path::new(".")).to_path_buf(), false)
        } else {
            // A glob can match files that do not exist yet. Watch from its
            // literal directory prefix, or the closest existing ancestor.
            let prefix = path
                .components()
                .take_while(|component| !has_glob(&component.as_os_str().to_string_lossy()))
                .collect::<PathBuf>();
            (prefix, true)
        };
        register_root(&mut roots, &prefix, recursive);
    }
    if cli.diff.is_some() || patterns.is_empty() {
        register_root(&mut roots, Path::new("."), true);
    }
    roots
}

fn register_root(roots: &mut BTreeMap<PathBuf, bool>, prefix: &Path, mut recursive: bool) {
    for candidate in prefix.ancestors() {
        let candidate = if candidate.as_os_str().is_empty() {
            Path::new(".")
        } else {
            candidate
        };
        if candidate.is_dir() {
            // FSEvents needs an absolute path to reliably deliver events.
            if let Ok(root) = std::fs::canonicalize(candidate) {
                *roots.entry(root).or_default() |= recursive;
            }
            return;
        }
        recursive = true;
    }
}

fn has_glob(path: &str) -> bool {
    path.contains(['*', '?', '['])
}

fn changed_selection(
    cli: &Cli,
    config: &Config,
    changed: &HashSet<PathBuf>,
) -> Result<Vec<String>> {
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    // A selected literal may be briefly absent during an editor save. Its
    // parent remains watched, so include it again when it reappears.
    let explicit: Vec<String> = cli
        .paths
        .iter()
        .filter(|path| has_glob(path) || Path::new(path).exists())
        .cloned()
        .collect();
    if cli.diff.is_none() && !cli.paths.is_empty() && explicit.is_empty() {
        return Ok(Vec::new());
    }
    let mut selected = runner::resolve_paths(cli, config, &explicit)?;
    selected.retain(|path| std::fs::canonicalize(path).is_ok_and(|path| changed.contains(&path)));
    Ok(selected)
}

fn lint_and_print_paths(cli: &Cli, config: &Config, paths: Vec<String>) {
    eprintln!("{}", "─".repeat(72));
    if let Err(e) = runner::run_paths(cli, config, paths) {
        eprintln!("xray: {e}");
    }
    eprintln!("{}", "─".repeat(72));
}

fn is_modify_event(event: &Event) -> bool {
    // `Remove` is deliberately absent: a deleted file cannot be linted, and
    // treating deletions as changes produced a "could not parse" error for
    // every file the user removed.
    matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
}
