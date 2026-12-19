//! The conversion queue: books wait their turn, one converts at a time
//! (it already uses every core), with pause, cancel and live progress.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::window::{ProgressBarState, ProgressBarStatus};
use tauri::{AppHandle, Emitter, Manager};

use crate::convert::{self, Book, Control};
use crate::probe::Probe;

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Waiting,
    Running,
    Done,
    Error,
    Cancelled,
}

struct Job {
    id: u64,
    book: Book,
    files: Vec<Arc<Probe>>,
    duration: f64,
    status: Status,
    paused: bool,
    error: Option<String>,
    outputs: Vec<String>,
    ctl: Arc<Control>,
    /// Encoding time so far, without pauses.
    active: Duration,
    since: Option<Instant>,
    rate: u32,
}

#[derive(Serialize, Clone)]
pub struct JobView {
    id: u64,
    title: String,
    author: String,
    cover: Option<String>,
    duration: f64,
    status: Status,
    paused: bool,
    error: Option<String>,
    outputs: Vec<String>,
    progress: f64,
    /// Times faster than real time.
    speed: f64,
    /// Seconds left.
    eta: Option<f64>,
    elapsed: f64,
    size: u64,
}

impl Job {
    fn active(&self) -> Duration {
        self.active + self.since.map(|s| s.elapsed()).unwrap_or_default()
    }

    fn view(&self) -> JobView {
        let total = self.ctl.total.load(Ordering::Relaxed);
        let done = self.ctl.done.load(Ordering::Relaxed);
        let progress = match self.status {
            Status::Done => 1.0,
            Status::Running if total > 0 => (done as f64 / total as f64).min(1.0),
            _ => 0.0,
        };
        let secs = self.active().as_secs_f64();
        let audio = done as f64 / self.rate.max(1) as f64;
        let speed = if secs > 0.5 && self.status != Status::Waiting { audio / secs } else { 0.0 };
        let eta = (self.status == Status::Running && done > 0 && secs > 1.0)
            .then(|| secs * (total.saturating_sub(done)) as f64 / done as f64);
        JobView {
            id: self.id,
            title: self.book.meta.title.clone(),
            author: self.book.meta.author.clone(),
            cover: self.book.cover.clone(),
            duration: self.duration,
            status: self.status,
            paused: self.paused,
            error: self.error.clone(),
            outputs: self.outputs.clone(),
            progress,
            speed: if self.status == Status::Done { self.duration / secs.max(0.001) } else { speed },
            eta,
            elapsed: secs,
            size: self.outputs.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum(),
        }
    }
}

#[derive(Default)]
pub struct Queue {
    jobs: Mutex<Vec<Job>>,
    cv: Condvar,
    next: Mutex<u64>,
}

impl Queue {
    pub fn views(&self) -> Vec<JobView> {
        self.jobs.lock().unwrap().iter().map(Job::view).collect()
    }

    pub fn add(&self, book: Book, files: Vec<Arc<Probe>>) -> u64 {
        let id = {
            let mut n = self.next.lock().unwrap();
            *n += 1;
            *n
        };
        let duration = files.iter().map(|f| f.duration).sum();
        let rate = convert::target(&files, &book.quality).0;
        self.jobs.lock().unwrap().push(Job {
            id,
            book,
            files,
            duration,
            status: Status::Waiting,
            paused: false,
            error: None,
            outputs: Vec::new(),
            ctl: Arc::new(Control::default()),
            active: Duration::ZERO,
            since: None,
            rate,
        });
        self.cv.notify_all();
        id
    }

    fn with<R>(&self, id: u64, f: impl FnOnce(&mut Job) -> R) -> Option<R> {
        let mut jobs = self.jobs.lock().unwrap();
        let r = jobs.iter_mut().find(|j| j.id == id).map(f);
        self.cv.notify_all();
        r
    }

    pub fn set_paused(&self, id: u64, paused: bool) {
        self.with(id, |j| pause(j, paused));
    }

    pub fn pause_all(&self, paused: bool) {
        for j in self.jobs.lock().unwrap().iter_mut() {
            if matches!(j.status, Status::Waiting | Status::Running) {
                pause(j, paused);
            }
        }
        self.cv.notify_all();
    }

    pub fn cancel(&self, id: u64) {
        self.with(id, cancel);
    }

    pub fn cancel_all(&self) {
        for j in self.jobs.lock().unwrap().iter_mut() {
            cancel(j);
        }
    }

    /// Remove a job that isn't running (a running one is cancelled first).
    pub fn remove(&self, id: u64) {
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
            if j.status == Status::Running {
                cancel(j);
                return;
            }
        }
        jobs.retain(|j| j.id != id);
    }

    /// A book is converting or waiting.
    pub fn busy(&self) -> bool {
        self.jobs.lock().unwrap().iter().any(|j| matches!(j.status, Status::Waiting | Status::Running))
    }

    pub fn clear_finished(&self) {
        self.jobs.lock().unwrap().retain(|j| matches!(j.status, Status::Waiting | Status::Running));
    }

    /// The next job to run, marked running.
    fn take(&self) -> (u64, Book, Vec<Arc<Probe>>, Arc<Control>) {
        let mut jobs = self.jobs.lock().unwrap();
        loop {
            if let Some(j) = jobs.iter_mut().find(|j| j.status == Status::Waiting && !j.paused) {
                j.status = Status::Running;
                j.since = Some(Instant::now());
                return (j.id, j.book.clone(), j.files.clone(), j.ctl.clone());
            }
            jobs = self.cv.wait(jobs).unwrap();
        }
    }

    fn finish(&self, id: u64, res: Result<Vec<PathBuf>, String>) {
        self.with(id, |j| {
            j.active = j.active();
            j.since = None;
            j.paused = false;
            match res {
                Ok(out) => {
                    j.status = Status::Done;
                    j.outputs = out.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                }
                Err(e) if e == convert::CANCELLED => j.status = Status::Cancelled,
                Err(e) => {
                    j.status = Status::Error;
                    j.error = Some(e);
                }
            }
        });
    }

    fn running_progress(&self) -> Option<(f64, bool)> {
        let jobs = self.jobs.lock().unwrap();
        let j = jobs.iter().find(|j| j.status == Status::Running)?;
        let v = j.view();
        Some((v.progress, j.paused))
    }
}

fn pause(j: &mut Job, paused: bool) {
    if j.paused == paused || !matches!(j.status, Status::Waiting | Status::Running) {
        return;
    }
    j.paused = paused;
    j.ctl.set_paused(paused);
    if j.status == Status::Running {
        if paused {
            j.active = j.active();
            j.since = None;
        } else {
            j.since = Some(Instant::now());
        }
    }
}

fn cancel(j: &mut Job) {
    match j.status {
        Status::Running => j.ctl.cancel(),
        Status::Waiting => j.status = Status::Cancelled,
        _ => {}
    }
}

/// Start the worker and the progress ticker.
pub fn start(app: AppHandle) {
    let a = app.clone();
    std::thread::spawn(move || loop {
        let q = a.state::<Arc<Queue>>().inner().clone();
        let (id, book, files, ctl) = q.take();
        emit(&a);
        let res = convert::run(&book, files, &ctl);
        q.finish(id, res);
        emit(&a);
    });
    std::thread::spawn(move || {
        let mut was_running = false;
        loop {
            std::thread::sleep(Duration::from_millis(300));
            let q = app.state::<Arc<Queue>>().inner().clone();
            let p = q.running_progress();
            if p.is_some() {
                emit(&app);
            }
            if let Some(w) = app.get_webview_window("main") {
                let state = match p {
                    Some((pct, paused)) => ProgressBarState {
                        status: Some(if paused { ProgressBarStatus::Paused } else { ProgressBarStatus::Normal }),
                        progress: Some((pct * 100.0) as u64),
                    },
                    None if was_running => ProgressBarState { status: Some(ProgressBarStatus::None), progress: None },
                    None => continue,
                };
                let _ = w.set_progress_bar(state);
            }
            was_running = p.is_some();
        }
    });
}

pub fn emit(app: &AppHandle) {
    let q = app.state::<Arc<Queue>>();
    let _ = app.emit("queue", q.views());
}
