//! The transfer queue shown at the bottom of the window. Uploads, downloads
//! and deletions wait here and run a few at a time, like in classic FTP
//! clients.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use adw::prelude::*;
use aws_sdk_s3::Client;
use gtk::glib;

use crate::details::{self, Facts};
use crate::s3;

type FinishedHandler = Box<dyn Fn(&Target)>;

/// How many operations run at the same time.
const MAX_RUNNING: usize = 2;

/// How far back the transfer speed looks. Long enough to smooth over
/// multipart uploads, which report a whole part at a time.
const SPEED_WINDOW: Duration = Duration::from_secs(10);
/// How long a transfer runs before its speed and time left are shown.
const SPEED_WARMUP: Duration = Duration::from_secs(1);
/// How long closing waits for each step of cleaning up.
const SHUT_DOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Recent progress readings of a running operation, to tell its speed.
#[derive(Default)]
struct SpeedMeter {
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedMeter {
    fn reset(&mut self) {
        self.samples.clear();
    }

    /// Records how much is done now and returns units per second, once
    /// there is enough to go by.
    fn sample(&mut self, done: u64) -> Option<f64> {
        let now = Instant::now();
        self.samples.push_back((now, done));
        // Old readings go, but never the last one before progress was made,
        // so a slow part upload slows the speed down rather than zeroing it.
        while self.samples.len() > 2
            && now.duration_since(self.samples[1].0) >= SPEED_WINDOW
            && self.samples[1].1 < done
        {
            self.samples.pop_front();
        }
        let (start, start_done) = *self.samples.front()?;
        let elapsed = now.duration_since(start);
        if elapsed < SPEED_WARMUP {
            return None;
        }
        Some(done.saturating_sub(start_done) as f64 / elapsed.as_secs_f64())
    }
}

/// "45 s", "3:05" or "1:02:09".
fn format_duration(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else if m > 0 {
        format!("{m}:{s:02}")
    } else {
        format!("{s} s")
    }
}

/// "0.4 s" for short runs, as format_duration otherwise.
fn format_elapsed(elapsed: Duration) -> String {
    if elapsed < Duration::from_secs(10) {
        format!("{:.1} s", elapsed.as_secs_f64())
    } else {
        format_duration(elapsed.as_secs())
    }
}

#[derive(Clone)]
pub enum Operation {
    Upload {
        path: PathBuf,
        bucket: String,
        key: String,
        options: s3::UploadOptions,
    },
    Download {
        bucket: String,
        key: String,
        dest: PathBuf,
        /// Append what is missing to an existing shorter file.
        resume: bool,
    },
    Delete {
        bucket: String,
        keys: Vec<String>,
    },
    /// Copies each key to its new name, then deletes the old ones.
    Rename {
        bucket: String,
        pairs: Vec<(String, String)>,
    },
    /// Empties a bucket and deletes it.
    DeleteBucket {
        bucket: String,
    },
}

/// The folder an operation changes, so the window can reload it when it is
/// the one on screen.
#[derive(Clone, PartialEq)]
pub enum Target {
    Local(PathBuf),
    Remote {
        connection: String,
        bucket: String,
        prefix: String,
    },
    /// The list of buckets of a connection.
    Buckets {
        connection: String,
    },
}

pub struct JobSpec {
    pub client: Client,
    pub operation: Operation,
    /// The file or folder name.
    pub name: String,
    /// Where from and where to, for people.
    pub detail: String,
    pub target: Target,
}

#[derive(Clone, PartialEq)]
enum State {
    Queued,
    Running,
    Done,
    Failed(String),
    Cancelled,
}

struct Job {
    client: Client,
    operation: Operation,
    target: Target,
    name: String,
    detail: String,
    /// Kept across retries, unlike the progress.
    log: s3::Log,
    queued_at: SystemTime,
    started_at: Cell<Option<SystemTime>>,
    started: Cell<Option<Instant>>,
    finished_at: Cell<Option<SystemTime>>,
    /// How long the last run took.
    elapsed: Cell<Option<Duration>>,
    attempts: Cell<u32>,
    state: RefCell<State>,
    progress: RefCell<s3::Progress>,
    /// What a failed or cancelled run left, for Retry to go on from.
    partial: s3::Partial,
    speed: RefCell<SpeedMeter>,
    row: gtk::ListBoxRow,
    bar: gtk::ProgressBar,
    status: gtk::Label,
    /// Speed and time left, while running.
    rate: gtk::Label,
    retry_button: gtk::Button,
    close_button: gtk::Button,
}

impl Job {
    fn is_active(&self) -> bool {
        matches!(*self.state.borrow(), State::Queued | State::Running)
    }

    /// Whether progress counts files rather than bytes.
    fn counts_files(&self) -> bool {
        matches!(
            self.operation,
            Operation::Delete { .. } | Operation::Rename { .. } | Operation::DeleteBucket { .. }
        )
    }

    fn kind(&self) -> &'static str {
        match self.operation {
            Operation::Upload { .. } => "Upload",
            Operation::Download { .. } => "Download",
            Operation::Delete { .. } => "Delete",
            Operation::Rename { .. } => "Rename",
            Operation::DeleteBucket { .. } => "Delete Bucket",
        }
    }

    /// What the details window shows about the job.
    fn facts(&self) -> Facts {
        let mut facts: Facts = vec![("Operation", self.kind().to_string())];
        let count = |n: usize| format!("{n} object(s)");
        match &self.operation {
            Operation::Upload {
                path,
                bucket,
                key,
                options,
            } => {
                facts.push(("From", path.display().to_string()));
                facts.push(("To", format!("s3://{bucket}/{key}")));
                facts.push((
                    "Options",
                    options
                        .describe()
                        .unwrap_or_else(|| "Bucket defaults".to_string()),
                ));
            }
            Operation::Download {
                bucket,
                key,
                dest,
                resume,
            } => {
                facts.push(("From", format!("s3://{bucket}/{key}")));
                facts.push(("To", dest.display().to_string()));
                if *resume {
                    facts.push(("Mode", "Append to the existing file".to_string()));
                }
            }
            Operation::Delete { bucket, keys } => {
                facts.push(("Location", self.detail.clone()));
                facts.push(("Bucket", bucket.clone()));
                facts.push(("Objects", count(keys.len())));
            }
            Operation::Rename { bucket, pairs } => {
                facts.push(("Location", self.detail.clone()));
                facts.push(("Bucket", bucket.clone()));
                facts.push(("Objects", count(pairs.len())));
            }
            Operation::DeleteBucket { bucket } => {
                facts.push(("Bucket", bucket.clone()));
            }
        }

        let state = self.state.borrow().clone();
        let progress = self.progress.borrow();
        let (done, total) = (progress.done(), progress.total());
        facts.push((
            "Status",
            match &state {
                State::Queued => "Queued".to_string(),
                State::Running if progress.is_cancelled() => "Cancelling".to_string(),
                State::Running => "Running".to_string(),
                State::Done => "Done".to_string(),
                State::Failed(_) => "Failed".to_string(),
                State::Cancelled => "Cancelled".to_string(),
            },
        ));
        if let State::Failed(error) = &state {
            facts.push(("Error", error.clone()));
        }
        if total > 0 {
            let percent = done as f64 * 100.0 / total as f64;
            let amount = if self.counts_files() {
                format!("{done} of {total} files")
            } else {
                format!(
                    "{} of {}",
                    glib::format_size(done),
                    glib::format_size(total)
                )
            };
            facts.push(("Progress", format!("{amount} ({percent:.0}%)")));
        }
        if state == State::Running && !self.rate.label().is_empty() {
            facts.push(("Speed", self.rate.label().to_string()));
        }

        facts.push(("Queued", details::format_time(self.queued_at)));
        if let Some(started) = self.started_at.get() {
            facts.push(("Started", details::format_time(started)));
        }
        if let Some(finished) = self.finished_at.get() {
            facts.push(("Finished", details::format_time(finished)));
        }
        let elapsed = match (&state, self.started.get()) {
            (State::Running, Some(started)) => Some(started.elapsed()),
            _ => self.elapsed.get(),
        };
        if let Some(elapsed) = elapsed {
            facts.push(("Duration", format_elapsed(elapsed)));
            if state == State::Done && !self.counts_files() && elapsed.as_secs_f64() > 0.0 {
                let speed = done as f64 / elapsed.as_secs_f64();
                facts.push((
                    "Average Speed",
                    format!("{}/s", glib::format_size(speed as u64)),
                ));
            }
        }
        if self.attempts.get() > 1 {
            facts.push(("Attempts", self.attempts.get().to_string()));
        }
        facts
    }

    /// Brings the row in line with the job's state and progress.
    fn update_row(&self) {
        let progress = self.progress.borrow();
        for class in ["success", "error", "dim-label"] {
            self.status.remove_css_class(class);
        }
        self.status.set_tooltip_text(None);
        self.rate.set_label("");

        let state = self.state.borrow().clone();
        match &state {
            State::Queued => {
                self.status.set_label("Queued");
                self.status.add_css_class("dim-label");
                self.bar.set_fraction(0.0);
            }
            State::Running if progress.is_cancelled() => {
                self.status.set_label("Cancelling…");
            }
            State::Running => {
                let (done, total) = (progress.done(), progress.total());
                if total == 0 {
                    self.status.set_label("Starting…");
                    self.bar.pulse();
                } else {
                    let text = if self.counts_files() {
                        format!("{done} of {total} files")
                    } else {
                        format!(
                            "{} of {}",
                            glib::format_size(done),
                            glib::format_size(total)
                        )
                    };
                    self.status.set_label(&text);
                    self.bar.set_fraction(done as f64 / total as f64);
                    self.update_rate(done, total);
                }
            }
            State::Done => {
                self.status.set_label("Done");
                self.status.add_css_class("success");
                self.bar.set_fraction(1.0);
            }
            State::Failed(error) => {
                self.status.set_label(&format!("Failed: {error}"));
                self.status.set_tooltip_text(Some(error));
                self.status.add_css_class("error");
            }
            State::Cancelled => {
                self.status.set_label("Cancelled");
                self.status.add_css_class("dim-label");
            }
        }

        let finished = !matches!(state, State::Queued | State::Running);
        self.rate.set_visible(!self.rate.label().is_empty());
        self.bar.set_visible(!finished || state == State::Done);
        self.retry_button
            .set_visible(matches!(state, State::Failed(_) | State::Cancelled));
        self.retry_button
            .set_tooltip_text(Some(if self.partial.is_resumable() {
                "Resume"
            } else {
                "Retry"
            }));
        self.close_button.set_tooltip_text(Some(if finished {
            "Remove From List"
        } else {
            "Cancel"
        }));
    }

    /// Shows how fast the operation goes and how long it has left.
    fn update_rate(&self, done: u64, total: u64) {
        let Some(speed) = self.speed.borrow_mut().sample(done) else {
            return;
        };
        let left = if speed > 0.0 {
            let seconds = (total.saturating_sub(done) as f64 / speed).ceil() as u64;
            format!("{} left", format_duration(seconds))
        } else {
            "Stalled".to_string()
        };
        let text = if self.counts_files() {
            left
        } else {
            format!("{}/s · {left}", glib::format_size(speed as u64))
        };
        self.rate.set_label(&text);
    }
}

pub struct TransferQueue {
    pub root: gtk::Box,
    list: gtk::ListBox,
    summary: gtk::Label,
    clear_button: gtk::Button,
    jobs: RefCell<Vec<Rc<Job>>>,
    running: Cell<usize>,
    ticking: Cell<bool>,
    on_finished: RefCell<Option<FinishedHandler>>,
}

impl TransferQueue {
    pub fn new() -> Rc<Self> {
        let title = gtk::Label::builder()
            .label("Transfers")
            .css_classes(["heading"])
            .build();
        let summary = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .css_classes(["dim-label"])
            .build();
        let clear_button = gtk::Button::builder()
            .icon_name("edit-clear-all-symbolic")
            .tooltip_text("Clear Finished")
            .css_classes(["flat"])
            .sensitive(false)
            .build();
        let bar = gtk::Box::builder()
            .spacing(6)
            .css_classes(["toolbar"])
            .build();
        bar.append(&gtk::Image::from_icon_name("view-list-symbolic"));
        bar.append(&title);
        bar.append(&summary);
        bar.append(&clear_button);

        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .show_separators(true)
            .activate_on_single_click(false)
            .build();
        list.set_placeholder(Some(
            &gtk::Label::builder()
                .label("Double-click a file to copy it to the other side")
                .css_classes(["dim-label"])
                .margin_top(18)
                .margin_bottom(18)
                .build(),
        ));
        let scrolled = gtk::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();

        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .height_request(120)
            .build();
        root.append(&bar);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        root.append(&scrolled);

        let queue = Rc::new(Self {
            root,
            list,
            summary,
            clear_button,
            jobs: RefCell::new(Vec::new()),
            running: Cell::new(0),
            ticking: Cell::new(false),
            on_finished: RefCell::new(None),
        });

        let this = queue.clone();
        queue
            .clear_button
            .connect_clicked(move |_| this.clear_finished());
        // Double-clicking a row shows its details.
        let this = Rc::downgrade(&queue);
        queue.list.connect_row_activated(move |_, row| {
            let Some(this) = this.upgrade() else { return };
            let job = this
                .jobs
                .borrow()
                .iter()
                .find(|job| job.row == *row)
                .cloned();
            if let Some(job) = job {
                show_details(&job);
            }
        });
        queue.update_summary();
        queue
    }

    /// Called after every operation that ran, whatever its outcome.
    pub fn connect_finished(&self, f: impl Fn(&Target) + 'static) {
        *self.on_finished.borrow_mut() = Some(Box::new(f));
    }

    /// Operations queued or running.
    pub fn active_count(&self) -> usize {
        self.jobs
            .borrow()
            .iter()
            .filter(|job| job.is_active())
            .count()
    }

    pub fn cancel_all(&self) {
        for job in self.jobs.borrow().iter() {
            self.cancel(job);
        }
    }

    /// Whether stopping now would leave anything to clean up: operations
    /// still going, or partial transfers kept for a retry.
    pub fn needs_shut_down(&self) -> bool {
        self.running.get() > 0
            || self
                .jobs
                .borrow()
                .iter()
                .any(|job| job.partial.is_resumable())
    }

    /// Cancels everything, waits for running operations to stop and throws
    /// away what partial transfers left behind (temporary files and unfinished
    /// multipart uploads, which S3 would otherwise keep and bill). Calls
    /// `done` when finished, or after a while if the server does not answer.
    pub fn shut_down(self: &Rc<Self>, done: impl FnOnce() + 'static) {
        self.cancel_all();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let stopped = async {
                while this.running.get() > 0 {
                    glib::timeout_future(Duration::from_millis(100)).await;
                }
            };
            let _ = glib::future_with_timeout(SHUT_DOWN_TIMEOUT, stopped).await;
            let leftovers: Vec<_> = this
                .jobs
                .borrow()
                .iter()
                .map(|job| (job.client.clone(), job.partial.clone()))
                .collect();
            let cleanup = s3::runtime().spawn(async move {
                for (client, partial) in leftovers {
                    partial.discard(client).await;
                }
            });
            let _ = glib::future_with_timeout(SHUT_DOWN_TIMEOUT, cleanup).await;
            done();
        });
    }

    pub fn add(self: &Rc<Self>, spec: JobSpec) {
        let icon = match spec.operation {
            Operation::Upload { .. } => ("go-up-symbolic", "Upload"),
            Operation::Download { .. } => ("go-down-symbolic", "Download"),
            Operation::Delete { .. } => ("user-trash-symbolic", "Delete"),
            Operation::Rename { .. } => ("document-edit-symbolic", "Rename"),
            Operation::DeleteBucket { .. } => ("user-trash-symbolic", "Delete Bucket"),
        };
        let image = gtk::Image::builder()
            .icon_name(icon.0)
            .tooltip_text(icon.1)
            .build();
        let name = gtk::Label::builder()
            .label(&spec.name)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let detail = gtk::Label::builder()
            .label(&spec.detail)
            .tooltip_text(&spec.detail)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .css_classes(["caption", "dim-label"])
            .build();
        let names = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        names.append(&name);
        names.append(&detail);

        let status = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["caption", "numeric"])
            .build();
        let rate = gtk::Label::builder()
            .xalign(1.0)
            .visible(false)
            .css_classes(["caption", "numeric", "dim-label"])
            .build();
        let status_line = gtk::Box::builder().spacing(6).build();
        status_line.append(&status);
        status_line.append(&rate);
        let bar = gtk::ProgressBar::builder().pulse_step(0.2).build();
        let progress_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .valign(gtk::Align::Center)
            .width_request(300)
            .build();
        progress_box.append(&status_line);
        progress_box.append(&bar);

        let details_button = gtk::Button::builder()
            .icon_name("dialog-information-symbolic")
            .tooltip_text("Details")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        let retry_button = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text("Retry")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        let close_button = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();

        let content = gtk::Box::builder()
            .spacing(12)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(12)
            .margin_end(6)
            .build();
        content.append(&image);
        content.append(&names);
        content.append(&progress_box);
        content.append(&details_button);
        content.append(&retry_button);
        content.append(&close_button);
        let row = gtk::ListBoxRow::builder().child(&content).build();

        let log = s3::Log::default();
        log.info(format!("Queued: {}", spec.detail));
        let job = Rc::new(Job {
            client: spec.client,
            operation: spec.operation,
            target: spec.target,
            name: spec.name,
            detail: spec.detail,
            progress: RefCell::new(s3::Progress::with_log(log.clone())),
            log,
            queued_at: SystemTime::now(),
            started_at: Cell::new(None),
            started: Cell::new(None),
            finished_at: Cell::new(None),
            elapsed: Cell::new(None),
            attempts: Cell::new(0),
            state: RefCell::new(State::Queued),
            partial: s3::Partial::default(),
            speed: RefCell::new(SpeedMeter::default()),
            row,
            bar,
            status,
            rate,
            retry_button,
            close_button,
        });

        let this = self.clone();
        let weak = Rc::downgrade(&job);
        job.close_button.connect_clicked(move |_| {
            if let Some(job) = weak.upgrade() {
                if job.is_active() {
                    this.cancel(&job);
                } else {
                    this.remove(&job);
                }
            }
        });
        let this = self.clone();
        let weak = Rc::downgrade(&job);
        job.retry_button.connect_clicked(move |_| {
            if let Some(job) = weak.upgrade() {
                job.log.info("Queued again");
                *job.progress.borrow_mut() = s3::Progress::with_log(job.log.clone());
                *job.state.borrow_mut() = State::Queued;
                job.update_row();
                this.pump();
            }
        });

        let weak = Rc::downgrade(&job);
        details_button.connect_clicked(move |_| {
            if let Some(job) = weak.upgrade() {
                show_details(&job);
            }
        });

        job.update_row();
        self.list.append(&job.row);
        self.jobs.borrow_mut().push(job);
        self.pump();
    }

    fn cancel(&self, job: &Rc<Job>) {
        let state = job.state.borrow().clone();
        match state {
            State::Queued => {
                job.log.info("Cancelled before it started");
                *job.state.borrow_mut() = State::Cancelled;
                job.update_row();
                self.update_summary();
            }
            // The operation stops at its next chunk and reports back.
            State::Running => {
                job.log.info("Cancelling…");
                job.progress.borrow().cancel();
                job.update_row();
            }
            _ => {}
        }
    }

    fn remove(&self, job: &Rc<Job>) {
        // It will not be retried, so what it left goes.
        if job.partial.is_resumable() {
            let (client, partial) = (job.client.clone(), job.partial.clone());
            s3::runtime().spawn(async move { partial.discard(client).await });
        }
        self.list.remove(&job.row);
        self.jobs.borrow_mut().retain(|j| !Rc::ptr_eq(j, job));
        self.update_summary();
    }

    fn clear_finished(&self) {
        let finished: Vec<Rc<Job>> = self
            .jobs
            .borrow()
            .iter()
            .filter(|job| matches!(*job.state.borrow(), State::Done | State::Cancelled))
            .cloned()
            .collect();
        for job in finished {
            self.remove(&job);
        }
    }

    /// Starts queued operations, oldest first, up to MAX_RUNNING.
    fn pump(self: &Rc<Self>) {
        while self.running.get() < MAX_RUNNING {
            let next = self
                .jobs
                .borrow()
                .iter()
                .find(|job| *job.state.borrow() == State::Queued)
                .cloned();
            let Some(job) = next else { break };
            self.start(job);
        }
        self.update_summary();
    }

    fn start(self: &Rc<Self>, job: Rc<Job>) {
        let attempt = job.attempts.get() + 1;
        job.attempts.set(attempt);
        job.log.info(match attempt {
            1 => "Started".to_string(),
            n if job.partial.is_resumable() => format!("Resuming (attempt {n})"),
            n => format!("Retrying (attempt {n})"),
        });
        job.started_at.set(Some(SystemTime::now()));
        job.started.set(Some(Instant::now()));
        job.finished_at.set(None);
        job.elapsed.set(None);
        *job.state.borrow_mut() = State::Running;
        job.speed.borrow_mut().reset();
        self.running.set(self.running.get() + 1);
        job.update_row();
        self.start_ticking();

        let client = job.client.clone();
        let progress = job.progress.borrow().clone();
        let partial = job.partial.clone();
        let task = match job.operation.clone() {
            Operation::Upload {
                path,
                bucket,
                key,
                options,
            } => s3::runtime().spawn(s3::upload(
                client,
                bucket,
                key,
                path,
                options,
                progress.clone(),
                partial,
            )),
            Operation::Download {
                bucket,
                key,
                dest,
                resume,
            } => s3::runtime().spawn(s3::download(
                client,
                bucket,
                key,
                dest,
                resume,
                progress.clone(),
                partial,
            )),
            Operation::Delete { bucket, keys } => {
                s3::runtime().spawn(s3::delete_keys(client, bucket, keys, progress.clone()))
            }
            Operation::Rename { bucket, pairs } => {
                s3::runtime().spawn(s3::rename_keys(client, bucket, pairs, progress.clone()))
            }
            Operation::DeleteBucket { bucket } => {
                s3::runtime().spawn(s3::delete_bucket(client, bucket, progress.clone()))
            }
        };

        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = task.await.unwrap_or_else(|e| Err(e.to_string()));
            this.running.set(this.running.get() - 1);
            *job.state.borrow_mut() = match result {
                Ok(()) => State::Done,
                Err(_) if progress.is_cancelled() => State::Cancelled,
                Err(error) => State::Failed(error),
            };
            let elapsed = job.started.get().map(|s| s.elapsed()).unwrap_or_default();
            job.elapsed.set(Some(elapsed));
            job.finished_at.set(Some(SystemTime::now()));
            match &*job.state.borrow() {
                State::Done => job.log.info(format!("Done in {}", format_elapsed(elapsed))),
                State::Cancelled => job.log.info("Cancelled"),
                State::Failed(error) => job.log.error(format!("Failed: {error}")),
                _ => {}
            }
            job.update_row();
            if let Some(on_finished) = this.on_finished.borrow().as_ref() {
                on_finished(&job.target);
            }
            this.pump();
        });
    }

    /// Refreshes the progress of running rows while anything runs.
    fn start_ticking(self: &Rc<Self>) {
        if self.ticking.replace(true) {
            return;
        }
        let this = self.clone();
        glib::timeout_add_local(Duration::from_millis(200), move || {
            for job in this.jobs.borrow().iter() {
                if *job.state.borrow() == State::Running {
                    job.update_row();
                }
            }
            if this.running.get() == 0 {
                this.ticking.set(false);
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    fn update_summary(&self) {
        let jobs = self.jobs.borrow();
        let count =
            |f: fn(&State) -> bool| jobs.iter().filter(|job| f(&job.state.borrow())).count();
        let running = count(|s| *s == State::Running);
        let queued = count(|s| *s == State::Queued);
        let failed = count(|s| matches!(s, State::Failed(_)));
        let cleanable = count(|s| matches!(s, State::Done | State::Cancelled));

        let mut parts = Vec::new();
        if running > 0 {
            parts.push(format!("{running} running"));
        }
        if queued > 0 {
            parts.push(format!("{queued} queued"));
        }
        if failed > 0 {
            parts.push(format!("{failed} failed"));
        }
        self.summary.set_label(&parts.join(" · "));
        self.clear_button.set_sensitive(cleanable > 0);
    }
}

/// Opens the details window of a job. It follows the job while the job is in
/// the queue.
fn show_details(job: &Rc<Job>) {
    let weak = Rc::downgrade(job);
    details::present(
        &job.row,
        &job.name,
        &job.detail,
        move || weak.upgrade().map(|job| job.facts()),
        job.log.clone(),
    );
}
