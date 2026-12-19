//! Scanning and recovering, on threads that report back through a channel.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{Receiver, channel},
    },
    thread,
};

use recovery_core::{
    CancelToken, Control, Error, FileSource, FoundFile, Progress, RecoverReport,
    default_signatures, recover, scan,
};

pub enum Event {
    /// The source was opened; scanning starts now.
    Opened(Arc<FileSource>),
    Found(FoundFile),
    Progress(Progress),
    Scanned {
        unreadable: u64,
    },
    Recovered {
        report: RecoverReport,
        folder: PathBuf,
    },
    Cancelled,
    Failed(String),
}

/// A running job. Dropping it stops the work.
pub struct Job {
    pub events: Receiver<Event>,
    cancel: CancelToken,
}

impl Job {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    fn start(
        work: impl FnOnce(&CancelToken, &dyn Fn(Event)) -> recovery_core::Result<Event> + Send + 'static,
    ) -> Self {
        let (sender, events) = channel();
        let cancel = CancelToken::default();
        let token = cancel.clone();
        thread::spawn(move || {
            // Sending only fails once the window is gone.
            let send = |event| drop(sender.send(event));
            send(match work(&token, &send) {
                Ok(event) => event,
                Err(Error::Cancelled) => Event::Cancelled,
                Err(e) => Event::Failed(describe(&e)),
            });
        });
        Self { events, cancel }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn start_scan(path: &Path) -> Job {
    let path = path.to_owned();
    Job::start(move |cancel, send| {
        let source = Arc::new(FileSource::open_with_permission(&path, cancel)?);
        send(Event::Opened(source.clone()));
        let mut control = Control {
            cancel: cancel.clone(),
            on_progress: &mut |p| send(Event::Progress(p)),
        };
        let report = scan(
            &*source,
            &default_signatures(),
            &mut |file| send(Event::Found(file.clone())),
            &mut control,
        )?;
        Ok(Event::Scanned {
            unreadable: report.bad.iter().map(|b| b.len).sum(),
        })
    })
}

pub fn start_recovery(source: Arc<FileSource>, files: Vec<FoundFile>, folder: PathBuf) -> Job {
    Job::start(move |cancel, send| {
        let mut control = Control {
            cancel: cancel.clone(),
            on_progress: &mut |p| send(Event::Progress(p)),
        };
        let report = recover(&source, &files, &folder, &mut control)?;
        Ok(Event::Recovered { report, folder })
    })
}

/// The error and what caused it, as one sentence.
pub fn describe(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(e) = cause {
        text += &format!(": {e}");
        cause = e.source();
    }
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => text,
    }
}
