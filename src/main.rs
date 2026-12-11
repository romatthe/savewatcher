//! savewatch: timestamped backups of DOS game save files.
//!
//! Watches a save directory and, whenever a file matching one of the given
//! patterns is written, copies the *whole* set of matching files into a new
//! timestamped directory under the backup root. A DOS save state is often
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
    save_dir: PathBuf,
    backup_root: PathBuf,
    matcher: Matcher,
    keep: usize,
}

impl Snapshotter {
    /// All regular files in the save directory that belong to the save state,
    /// sorted by name.
    fn save_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.save_dir)
            .with_context(|| format!("reading {}", self.save_dir.display()))?
        {
            let entry = entry?;
            if entry.file_type()?.is_file() && self.matcher.is_match(&entry.path()) {
                files.push(entry.path());
            }
        }
        files.sort();
        Ok(files)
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
            && !differs_from(&files, last)?
        {
            return Ok(());
        }

        let stamp = jiff::ZonedDateTime::now()
            .strftime("%Y%m%d-%H%M%S")
            .to_string();
        let dest = self.backup_root.join(stamp);
        fs::create_dir_all(&dest).with_context(|| format!("creating {}", dest.display()))?;
        for f in &files {
            copy_preserving_mtime(f, &dest.join(f.file_name().unwrap()))?;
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
}

/// True if any of `files` is missing from `snapshot` or has different contents.
fn differs_from(files: &[PathBuf], snapshot: &Path) -> Result<bool> {
    for f in files {
        let backup = snapshot.join(f.file_name().unwrap());
        let Ok(old) = fs::read(&backup) else {
            return Ok(true);
        };
        // Save files are tiny, so reading them whole is fine.
        if fs::read(f).with_context(|| format!("reading {}", f.display()))? != old {
            return Ok(true);
        }
    }
    Ok(false)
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
fn is_save_event(event: &Event, matcher: &Matcher) -> bool {
    let relevant = matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Access(AccessKind::Close(AccessMode::Write))
            | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
    );
    // For a rename the destination is the last path.
    relevant && event.paths.last().is_some_and(|p| matcher.is_match(p))
}

/// Waits for save events and snapshots after each burst of activity. Returns
/// when the event channel closes.
fn watch_loop(snap: &Snapshotter, events: Receiver<notify::Result<Event>>) {
    while let Ok(event) = events.recv() {
        match event {
            Ok(event) if is_save_event(&event, &snap.matcher) => {}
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

    let snap = Snapshotter {
        matcher: Matcher::new(&args.patterns, &args.excludes)?,
        save_dir: args.save_dir,
        backup_root: args.backup_root,
        keep: args.keep,
    };

    // Capture the pre-game state.
    snap.snapshot()?;

    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::RecommendedWatcher::new(
        tx,
        Config::default().with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE),
    )?;
    watcher
        .watch(&snap.save_dir, RecursiveMode::NonRecursive)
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
