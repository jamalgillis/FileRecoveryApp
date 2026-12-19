use std::{
    fs::{self, OpenOptions},
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use clap::{Parser, Subcommand, ValueEnum};
use recovery_core::{
    BlockSource, CancelToken, Confidence, Control, Error, FileSource, FoundFile, Progress,
    create_image, default_signatures, ensure_destination_allowed, recover, scan,
};

/// Find and recover deleted files. Sources are only ever read.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Copy a disk to an image file, skipping sectors that cannot be read
    Image {
        /// Disk (/dev/diskN) or image to copy
        source: PathBuf,
        /// New image file, on another volume
        output: PathBuf,
    },
    /// List the files found in a disk or image
    Scan {
        /// Disk (/dev/diskN) or image to scan
        source: PathBuf,
        #[command(flatten)]
        filter: Filter,
        /// Print JSON, which `recover --results` accepts
        #[arg(long)]
        json: bool,
    },
    /// Copy found files into a folder
    Recover {
        /// Disk (/dev/diskN) or image to recover from
        source: PathBuf,
        /// Folder for the recovered files, on another volume
        #[arg(long)]
        to: PathBuf,
        /// Use a list saved from `scan --json` instead of scanning again
        #[arg(long)]
        results: Option<PathBuf>,
        #[command(flatten)]
        filter: Filter,
    },
}

#[derive(clap::Args)]
struct Filter {
    /// Only these file extensions, such as jpg,pdf
    #[arg(long = "type", value_delimiter = ',')]
    types: Vec<String>,
    /// Leave out results below this confidence
    #[arg(long, value_enum, default_value = "low")]
    min_confidence: MinConfidence,
    /// Also list files that were most likely never deleted
    #[arg(long)]
    existing: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum MinConfidence {
    Low,
    Medium,
    High,
}

impl Filter {
    fn accepts(&self, file: &FoundFile) -> bool {
        let min = match self.min_confidence {
            MinConfidence::Low => Confidence::Low,
            MinConfidence::Medium => Confidence::Medium,
            MinConfidence::High => Confidence::High,
        };
        file.confidence >= min
            && (self.types.is_empty()
                || self.types.iter().any(|t| {
                    let same = |t: &str| t.eq_ignore_ascii_case(&file.extension);
                    let is_jpeg = |t: &str| matches!(t, "jpg" | "jpeg");
                    same(t) || (is_jpeg(&t.to_lowercase()) && is_jpeg(&file.extension))
                }))
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cancel = CancelToken::default();
    let handler = cancel.clone();
    if let Err(e) = ctrlc::set_handler(move || handler.cancel()) {
        eprintln!("warning: Ctrl-C will not stop cleanly: {e}");
    }
    match run(cli.command, cancel) {
        Ok(()) => ExitCode::SUCCESS,
        // The reader of our output, such as `head`, has seen enough.
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            match e.downcast_ref() {
                Some(Error::Cancelled) => ExitCode::from(130),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

fn run(command: Command, cancel: CancelToken) -> anyhow::Result<()> {
    match command {
        Command::Image { source, output } => {
            let source = open(&source)?;
            let existed = output.symlink_metadata().is_ok();
            let report = with_progress("Copying", cancel, |control| {
                create_image(&source, &output, control)
            })
            .inspect_err(|_| {
                if !existed && output.exists() {
                    eprintln!("{} is incomplete", output.display());
                }
            })?;
            eprintln!("Copied {} to {}", size(report.bytes), output.display());
            if !report.bad.is_empty() {
                let mut name = output.into_os_string();
                name.push(".bad-sectors.txt");
                let log = PathBuf::from(name);
                let mut text = String::from("# offset length (bytes; zeros in the image)\n");
                for bad in &report.bad {
                    text += &format!("{} {}\n", bad.offset, bad.len);
                }
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&log)
                    .and_then(|mut f| f.write_all(text.as_bytes()))
                    .with_context(|| format!("cannot write {}", log.display()))?;
                eprintln!(
                    "{} could not be read; see {}",
                    size(report.bad.iter().map(|b| b.len).sum()),
                    log.display()
                );
            }
        }
        Command::Scan {
            source,
            filter,
            json,
        } => {
            let files = find(&open(&source)?, &filter, cancel)?;
            let mut out = io::stdout().lock();
            if json {
                serde_json::to_writer_pretty(&mut out, &files)?;
                writeln!(out)?;
            } else {
                writeln!(
                    out,
                    "{:>14}  {:<5} {:>10}  {:<10}  PATH",
                    "OFFSET", "TYPE", "SIZE", "CONFIDENCE"
                )?;
                for f in &files {
                    writeln!(
                        out,
                        "{:>14}  {:<5} {:>10}  {:<10}  {}",
                        f.offset,
                        f.extension,
                        size(f.size),
                        format!("{:?}", f.confidence).to_lowercase(),
                        f.path.as_deref().unwrap_or_default()
                    )?;
                }
            }
        }
        Command::Recover {
            source,
            to,
            results,
            filter,
        } => {
            let source = open(&source)?;
            // Fail now rather than after a long scan.
            ensure_destination_allowed(&source, &to)?;
            let files = match results {
                Some(path) => {
                    let text = fs::read(&path)
                        .with_context(|| format!("cannot read {}", path.display()))?;
                    let mut files: Vec<FoundFile> = serde_json::from_slice(&text)
                        .with_context(|| format!("{} is not a scan result", path.display()))?;
                    files.retain(|f| filter.accepts(f));
                    files
                }
                None => find(&source, &filter, cancel.clone())?,
            };
            if files.is_empty() {
                bail!("nothing to recover");
            }
            let report = with_progress("Recovering", cancel, |control| {
                recover(&source, &files, &to, control)
            })?;
            for file in report.files.iter().filter(|f| f.unreadable > 0) {
                eprintln!(
                    "{}: {} could not be read",
                    file.path.display(),
                    size(file.unreadable)
                );
            }
            eprintln!(
                "Recovered {} files ({}) to {}",
                report.files.len(),
                size(report.bytes),
                to.display()
            );
            let failures = report.failed.len();
            for failed in report.failed {
                let error = anyhow::Error::new(failed.error);
                eprintln!("{} was not saved: {error:#}", failed.name);
            }
            if let Some(error) = report.stopped {
                return Err(error.into());
            }
            if failures > 0 {
                bail!("{failures} files could not be saved");
            }
        }
    }
    Ok(())
}

fn open(path: &Path) -> anyhow::Result<FileSource> {
    FileSource::open(path).map_err(|e| {
        let denied = matches!(&e, Error::Io { source, .. }
            if source.kind() == io::ErrorKind::PermissionDenied);
        let e = anyhow::Error::new(e);
        if denied && path.starts_with("/dev") {
            e.context("reading a disk directly needs sudo")
        } else {
            e
        }
    })
}

fn find(
    source: &FileSource,
    filter: &Filter,
    cancel: CancelToken,
) -> anyhow::Result<Vec<FoundFile>> {
    let mut report = with_progress("Scanning", cancel, |control| {
        scan(source, &default_signatures(), &mut |_| {}, control)
    })?;
    if !report.bad.is_empty() {
        eprintln!(
            "{} could not be read and was skipped",
            size(report.bad.iter().map(|b| b.len).sum())
        );
    }
    report.files.retain(|f| filter.accepts(f));
    if !filter.existing {
        let all = report.files.len();
        report.files.retain(|f| !f.existing);
        let existing = all - report.files.len();
        if existing > 0 {
            eprintln!("Left out {existing} files that still exist; --existing lists them");
        }
    }
    eprintln!(
        "Found {} files in {}",
        report.files.len(),
        size(source.len())
    );
    Ok(report.files)
}

/// Runs `work` with a status line, shown only on a terminal.
fn with_progress<T>(
    label: &str,
    cancel: CancelToken,
    work: impl FnOnce(&mut Control) -> recovery_core::Result<T>,
) -> anyhow::Result<T> {
    let visible = io::stderr().is_terminal();
    let mut last: Option<Instant> = None;
    let result = work(&mut Control {
        cancel,
        on_progress: &mut |Progress { done, total }| {
            if visible && last.is_none_or(|t| t.elapsed() > Duration::from_millis(200)) {
                last = Some(Instant::now());
                let percent = 100.0 * done as f64 / total.max(1) as f64;
                eprint!(
                    "\r\x1b[K{label} {percent:.1}% ({} of {})",
                    size(done),
                    size(total)
                );
            }
        },
    });
    if last.is_some() {
        eprint!("\r\x1b[K");
    }
    Ok(result?)
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1000.0 {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}
