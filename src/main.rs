//! savewatch: timestamped backups of DOS game save files.
//!
//! Watches a save directory and its subdirectories and, whenever a file
//! matching one of the given patterns is written, copies the *whole* set of
//! matching files into a new timestamped directory under the backup root,
//! keeping their directory structure. A DOS save state is often
//! spread across several files that must stay consistent with each other,
//! so they are always snapshotted together.
//!
//! Typical use from a launcher script:
//!
//! ```sh
//! savewatch "$GAME_DIR/drives/c" "$GAME_DIR/backups" -p '*.DBS' \
//!     -- dosbox -conf "$GAME_DIR/dosbox.conf"
//! ```

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use notify::event::{AccessKind, AccessMode, ModifyKind, RenameMode};
use notify::{Config, Event, EventKind, EventKindMask, RecursiveMode, Watcher};

/// How long the save directory has to be quiet before a snapshot is taken.
/// One save often produces several events across several files.
const DEBOUNCE: Duration = Duration::from_secs(2);

#[derive(Parser, Debug)]
#[command(version, about = "Timestamped backups of DOS game save files")]
struct Args {
    /// Directory containing the save files.
    save_dir: PathBuf,

    /// Directory that receives the timestamped snapshot directories.
    backup_root: PathBuf,

    /// Glob pattern of save files to back up (case-insensitive). Repeatable.
    #[arg(short, long = "pattern", required = true)]
    patterns: Vec<String>,

    /// Glob pattern of files to ignore (case-insensitive). Excluded files are
    /// neither backed up nor allowed to trigger a snapshot. Repeatable.
    #[arg(short = 'x', long = "exclude")]
    excludes: Vec<String>,

    /// Only look at files directly in the save directory, not in its
    /// subdirectories.
    #[arg(long, conflicts_with = "max_depth")]
    non_recursive: bool,

    /// Descend at most N levels of subdirectories below the save directory
    /// (0 is the same as --non-recursive). Unlimited by default.
    #[arg(long, value_name = "N")]
    max_depth: Option<usize>,

    /// Keep only the newest N snapshots (0 keeps everything).
    #[arg(short, long, env = "SAVEWATCH_KEEP", default_value_t = 0)]
    keep: usize,

    /// Command to run (e.g. dosbox). Watching stops when it exits. Without a
    /// command, savewatch watches until interrupted.
    #[arg(last = true)]
    command: Vec<OsString>,
}

/// Which files in the save directory belong to the save state.
struct Matcher {
    include: GlobSet,
    exclude: GlobSet,
}

impl Matcher {
    fn new(patterns: &[String], excludes: &[String]) -> Result<Self> {
        Ok(Self {
            include: build_globset(patterns)?,
            exclude: build_globset(excludes)?,
        })
    }

    /// Matches against the bare file name, like DOS would.
    fn is_match(&self, path: &Path) -> bool {
        match path.file_name() {
            Some(name) => self.include.is_match(name) && !self.exclude.is_match(name),
            None => false,
        }
    }
}

fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for p in patterns {
        let glob = GlobBuilder::new(p)
            .case_insensitive(true)
            .literal_separator(true)
            .build()
            .with_context(|| format!("invalid pattern: {p}"))?;
        builder.add(glob);
    }
    Ok(builder.build()?)
}

struct Snapshotter {
    /// Canonical path of the save directory.
    save_dir: PathBuf,
    /// Canonical path of the backup root. Never scanned, even when it lies
    /// inside the save directory.
    backup_root: PathBuf,
    matcher: Matcher,
    /// How many levels of subdirectories to descend; `None` is unlimited.
    max_depth: Option<usize>,
    keep: usize,
}

impl Snapshotter {
    /// All regular files under the save directory that belong to the save
    /// state, as paths relative to the save directory, sorted.
    fn save_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        self.collect(&self.save_dir, 0, &mut files)
            .with_context(|| format!("reading {}", self.save_dir.display()))?;
        files.sort();
        Ok(files)
    }

    /// Adds the matching files in `dir`, which is `depth` levels below the
    /// save directory, and recurses into its subdirectories. Symlinks are not
    /// followed, so there can be no loops.
    fn collect(&self, dir: &Path, depth: usize, files: &mut Vec<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_file() && self.matcher.is_match(&path) {
                let relative = path.strip_prefix(&self.save_dir)?;
                files.push(relative.to_path_buf());
            } else if file_type.is_dir()
                && path != self.backup_root
                && self.max_depth.is_none_or(|max| depth < max)
            {
                // One unreadable subdirectory shouldn't stop all backups.
                if let Err(e) = self.collect(&path, depth + 1, files) {
                    eprintln!("savewatch: skipping {}: {e:#}", path.display());
                }
            }
        }
        Ok(())
    }

    /// True if `path` is a file that `save_files` would pick up.
    fn is_save_file(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.save_dir) else {
            return false;
        };
        // A file directly in the save directory is at depth 0.
        let depth = relative.components().count().saturating_sub(1);
        self.matcher.is_match(path)
            && !path.starts_with(&self.backup_root)
            && self.max_depth.is_none_or(|max| depth <= max)
    }

    /// Existing snapshot directories, oldest first. The timestamped names
    /// sort chronologically.
    fn snapshots(&self) -> Result<Vec<PathBuf>> {
        let mut dirs = Vec::new();
        for entry in fs::read_dir(&self.backup_root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            }
        }
        dirs.sort();
        Ok(dirs)
    }

    /// Copies the current save state into a new snapshot directory, unless
    /// it is identical to the most recent snapshot.
    fn snapshot(&self) -> Result<()> {
        let files = self.save_files()?;
        if files.is_empty() {
            return Ok(());
        }

        if let Some(last) = self.snapshots()?.last()
            && !self.differs_from(&files, last)?
        {
            return Ok(());
        }

        let stamp = jiff::ZonedDateTime::now()
            .strftime("%Y%m%d-%H%M%S")
            .to_string();
        let dest = self.backup_root.join(stamp);
        fs::create_dir_all(&dest).with_context(|| format!("creating {}", dest.display()))?;
        for f in &files {
            let target = dest.join(f);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            copy_preserving_mtime(&self.save_dir.join(f), &target)?;
        }
        eprintln!("savewatch: {} file(s) -> {}", files.len(), dest.display());

        self.prune()
    }

    /// Removes all but the newest `keep` snapshots.
    fn prune(&self) -> Result<()> {
        if self.keep == 0 {
            return Ok(());
        }
        let snapshots = self.snapshots()?;
        let excess = snapshots.len().saturating_sub(self.keep);
        for old in &snapshots[..excess] {
            fs::remove_dir_all(old).with_context(|| format!("removing {}", old.display()))?;
        }
        Ok(())
    }

    /// True if any of `files` (relative to the save directory) is missing
    /// from `snapshot` or has different contents.
    fn differs_from(&self, files: &[PathBuf], snapshot: &Path) -> Result<bool> {
        for f in files {
            let Ok(old) = fs::read(snapshot.join(f)) else {
                return Ok(true);
            };
            // Save files are tiny, so reading them whole is fine.
            let current = self.save_dir.join(f);
            let new =
                fs::read(&current).with_context(|| format!("reading {}", current.display()))?;
            if new != old {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Like `cp -p`: copies contents and permissions, and keeps the modification
/// time so a snapshot shows when the game actually wrote the file.
fn copy_preserving_mtime(src: &Path, dst: &Path) -> Result<()> {
    fs::copy(src, dst).with_context(|| format!("copying {}", src.display()))?;
    let mtime = fs::metadata(src)?.modified()?;
    fs::File::options()
        .write(true)
        .open(dst)?
        .set_modified(mtime)?;
    Ok(())
}

/// True if the event means a save file may have just been written.
///
/// We watch the directory, not individual files: many games save by writing a
/// temp file and renaming it over the original, which would destroy the inode
/// of a watched file.
fn is_save_event(event: &Event, snap: &Snapshotter) -> bool {
    let relevant = matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Access(AccessKind::Close(AccessMode::Write))
            | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
    );
    // For a rename the destination is the last path.
    relevant && event.paths.last().is_some_and(|p| snap.is_save_file(p))
}

/// Waits for save events and snapshots after each burst of activity. Returns
/// when the event channel closes.
fn watch_loop(snap: &Snapshotter, events: Receiver<notify::Result<Event>>) {
    while let Ok(event) = events.recv() {
        match event {
            Ok(event) if is_save_event(&event, snap) => {}
            Ok(_) => continue,
            Err(e) => {
                eprintln!("savewatch: watch error: {e}");
                continue;
            }
        }

        // Debounce: wait for a quiet period before taking the snapshot.
        loop {
            match events.recv_timeout(DEBOUNCE) {
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        if let Err(e) = snap.snapshot() {
            eprintln!("savewatch: snapshot failed: {e:#}");
        }
    }
}

fn run(args: Args) -> Result<ExitCode> {
    if !args.save_dir.is_dir() {
        bail!("no such directory: {}", args.save_dir.display());
    }
    fs::create_dir_all(&args.backup_root)
        .with_context(|| format!("creating {}", args.backup_root.display()))?;

    // Canonical paths, so the backup root is recognised inside the save
    // directory however either was spelled.
    let save_dir = fs::canonicalize(&args.save_dir)
        .with_context(|| format!("resolving {}", args.save_dir.display()))?;
    let backup_root = fs::canonicalize(&args.backup_root)
        .with_context(|| format!("resolving {}", args.backup_root.display()))?;
    if save_dir.starts_with(&backup_root) {
        // Pruning would treat the save directory as an old snapshot.
        bail!(
            "the backup directory {} must not be or contain the save directory",
            backup_root.display()
        );
    }

    let max_depth = if args.non_recursive {
        Some(0)
    } else {
        args.max_depth
    };
    let snap = Snapshotter {
        matcher: Matcher::new(&args.patterns, &args.excludes)?,
        save_dir,
        backup_root,
        max_depth,
        keep: args.keep,
    };

    // Capture the pre-game state.
    snap.snapshot()?;

    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::RecommendedWatcher::new(
        tx,
        Config::default().with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE),
    )?;
    let mode = if snap.max_depth == Some(0) {
        RecursiveMode::NonRecursive
    } else {
        RecursiveMode::Recursive
    };
    watcher
        .watch(&snap.save_dir, mode)
        .with_context(|| format!("watching {}", snap.save_dir.display()))?;
    eprintln!("savewatch: watching {}", snap.save_dir.display());

    let Some((program, program_args)) = args.command.split_first() else {
        // No command: watch until interrupted.
        watch_loop(&snap, rx);
        return Ok(ExitCode::SUCCESS);
    };

    let status = thread::scope(|s| -> Result<_> {
        let snap = &snap;
        let watching = s.spawn(move || watch_loop(snap, rx));

        let status = Command::new(program)
            .args(program_args)
            .status()
            .with_context(|| format!("running {}", program.to_string_lossy()));

        // Dropping the watcher closes the channel, which ends the loop once
        // any pending debounce has finished.
        drop(watcher);
        watching.join().expect("watch thread panicked");
        status
    })?;

    // Catch a save made right before quitting that the loop didn't see.
    snap.snapshot()?;

    Ok(match status.code() {
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("savewatch: {e:#}");
            ExitCode::FAILURE
        }
    }
}
