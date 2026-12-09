//! Lands a staged update (spec steps 1 to 4: stop the supervisor, swap the staged parts and then `streamloop.exe`
//! by renames, start the supervisor from the new files), and on the next start confirms the update or rolls it back.
//! A landing or a rollback never changes whether the stream is held.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use streamloop_common::api::SupervisorStatus;
use streamloop_common::manifest::Manifest;
use streamloop_common::parts;
use streamloop_common::paths::Layout;
use streamloop_common::time::iso;
pub use streamloop_common::update_files::LandedRecord;
use streamloop_common::update_files::{self, Fs, RealFs, StagedRecord, SwapError};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::clock::Clock;
use crate::discord::{Level, Notifier};
use crate::events::{Alert, DiscordKind};
use crate::launcher::{LaunchOutcome, Launcher, LAUNCH_EXIT_WAIT};
use crate::runner::{RunErrorKind, RunSpec, Runner};
use crate::supervisor_client::SupervisorApi;
use crate::timeline::EventLog;
use crate::repair::STILL_DOWNLOADING;
use crate::updater::{Updater, OUT_OF_PLACE};

/// How long the new version has to come up before it is rolled back.
pub const CONFIRM_WITHIN: Duration = Duration::from_secs(180);
const SUPERVISOR_PORT: u16 = 4417;
/// The token server port of `streamloop.exe check`.
const CHECK_TOKEN_PORT: u16 = 4418;
const SHUTDOWN_WAIT: Duration = Duration::from_secs(20);
/// After the tree kill, so the new supervisor does not find the port still taken.
const AFTER_KILL_WAIT: Duration = Duration::from_secs(5);
const GONE_POLL: Duration = Duration::from_millis(500);
const CONFIRM_POLL: Duration = Duration::from_secs(2);
/// The guard's test encode and the `launch` helper's port wait both fit well inside this.
const LAUNCH_WAIT: Duration = Duration::from_secs(60);
/// How long an exit waits for a landing under way: the supervisor's stop, with its wait for a launch helper,
/// the swap and the launch.
pub const FINISH_BEFORE_EXIT: Duration =
    Duration::from_secs(LAUNCH_EXIT_WAIT.as_secs() + SHUTDOWN_WAIT.as_secs() + AFTER_KILL_WAIT.as_secs() + LAUNCH_WAIT.as_secs() + 5);
/// Master's bound on one run of the check, well above its own worst case.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// The wait before a failed check of a held landing runs again, until the confirmation window ends.
const CHECK_RETRY: Duration = Duration::from_secs(5);
const PERCENT_POLL: Duration = Duration::from_secs(1);
/// After a confirmation, a file the update replaced (`streamloop.exe.old`, a part's `.old`) is tried again this
/// often while Windows refuses to remove it,
const OLD_FILE_RETRY: Duration = Duration::from_secs(5);
/// for this long.
const OLD_FILE_TRIES_FOR: Duration = Duration::from_secs(120);
const CHECK_PREFIX: &str = "streamloop-supervisor check:";
/// Master's text for an update that a restart cut off.
const RESTARTED: &str = "StreamLoop was restarted during the update.";
/// START.bat's crash-branch rollback, in the words it prints.
const STOPPED_UNCONFIRMED: &str = "The updated StreamLoop stopped before it was confirmed.";
const CLOSED: &str = "StreamLoop was closed before the update could start.";

pub type KillTree = Arc<dyn Fn(u32) + Send + Sync>;
pub type PidOnPort = Arc<dyn Fn(u16) -> Option<u32> + Send + Sync>;

/// After `RolledBack` the caller exits 75.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirmation {
    Confirmed,
    RolledBack,
}

type Outcome = Option<Result<(), String>>;

/// One landing at a time, and neither a landing nor the hand-over to the keeper beside the app's Quit. Build it with
/// `LandingGate::default()`; clones share one gate, so the read-back and the playlist fetches see the landing's own.
#[derive(Clone, Default)]
pub struct LandingGate(Arc<Gate>);

#[derive(Default)]
struct Gate {
    /// The landing that runs, or the one that went through. A failed one is cleared, so Update Now can try again.
    current: Mutex<Option<watch::Receiver<Outcome>>>,
    in_progress: AtomicBool,
    /// The process is exiting: a landing that has not stopped the supervisor yet gives up instead.
    closing: AtomicBool,
    /// The app's Quit has begun, for the rest of the process.
    quitting: AtomicBool,
    /// A try to start the keeper runs, or one has worked and this process is about to exit.
    handing_over: AtomicBool,
    /// Held while a landing, a hand-over or a quit checks the others' flags and sets its own, so the first wins.
    begin: Mutex<()>,
}

impl LandingGate {
    /// Marks a landing as begun, unless a quit has begun. `land` calls it before it stops the supervisor.
    pub fn begin_landing(&self) -> bool {
        let _one = self.0.begin.lock().unwrap_or_else(|e| e.into_inner());
        if self.0.quitting.load(Ordering::SeqCst) {
            return false;
        }
        self.0.in_progress.store(true, Ordering::SeqCst);
        true
    }

    /// Marks a try to start the keeper as begun, unless a quit has begun. Until `end_handover`, no quit begins: the
    /// keeper starts the control process again once this one has gone, so a Quit would be lost.
    pub fn begin_handover(&self) -> bool {
        let _one = self.0.begin.lock().unwrap_or_else(|e| e.into_inner());
        if self.0.quitting.load(Ordering::SeqCst) {
            return false;
        }
        self.0.handing_over.store(true, Ordering::SeqCst);
        true
    }

    /// A try that did not start the keeper: a quit may begin again.
    pub fn end_handover(&self) {
        self.0.handing_over.store(false, Ordering::SeqCst);
    }

    pub fn handing_over(&self) -> bool {
        self.0.handing_over.load(Ordering::SeqCst)
    }

    /// Marks the quit as begun, unless a landing or a hand-over has begun.
    pub(crate) fn begin_quit(&self) -> bool {
        let _one = self.0.begin.lock().unwrap_or_else(|e| e.into_inner());
        if self.0.in_progress.load(Ordering::SeqCst) || self.0.handing_over.load(Ordering::SeqCst) {
            return false;
        }
        self.0.quitting.store(true, Ordering::SeqCst);
        true
    }

    /// True from a landing's first step until the process exits, or until the landing fails. The read-back and the
    /// playlist fetches start no run of a part's exe while it is true.
    pub fn landing_in_progress(&self) -> bool {
        self.0.in_progress.load(Ordering::SeqCst)
    }
}

pub struct LandingDeps {
    pub layout: Layout,
    pub updater: Updater,
    pub launcher: Launcher,
    pub client: Arc<dyn SupervisorApi>,
    pub notifier: Arc<dyn Notifier>,
    pub timeline: Arc<EventLog>,
    pub clock: Arc<dyn Clock>,
    /// Runs `streamloop.exe check` for a held landing.
    pub runner: Arc<dyn Runner>,
    pub kill_tree: KillTree,
    pub pid_on_port: PidOnPort,
    /// A first run (no playlist saved yet) counts as held: nothing is launched, and the check confirms the update.
    pub first_run: Arc<dyn Fn() -> bool + Send + Sync>,
    /// The renames and removals of the swap, its rollback and the clean-up after a confirmation.
    pub fs: Arc<dyn Fs>,
    pub gate: LandingGate,
}

impl LandingDeps {
    /// True from the landing's first step until the process exits, or until the landing fails.
    pub fn landing_in_progress(&self) -> bool {
        self.gate.landing_in_progress()
    }

    /// The app's Quit. False when a landing or a hand-over to the keeper has begun; otherwise, from now until the
    /// process exits, neither begins and nothing is launched, Start included. Asked again, it answers true again.
    pub fn begin_quit(&self) -> bool {
        if !self.gate.begin_quit() {
            return false;
        }
        self.launcher.hold_for_quit();
        true
    }

    pub fn quitting(&self) -> bool {
        self.gate.0.quitting.load(Ordering::SeqCst)
    }

    /// The process is exiting. A landing that has not stopped the supervisor gives up before it does, and one
    /// that has gets up to `limit` to launch the new supervisor, so the exit does not leave the stream stopped.
    pub async fn finish_before_exit(&self, limit: Duration) {
        // Set before `in_progress` is read, as the landing sets `in_progress` before it reads this.
        self.gate.0.closing.store(true, Ordering::SeqCst);
        if !self.gate.landing_in_progress() {
            return;
        }
        let current = self.gate.0.current.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(mut outcome) = current.filter(|rx| rx.borrow().is_none()) else { return };
        tracing::info!("Waiting for the update to finish landing before exiting");
        if tokio::time::timeout(limit, outcome.wait_for(Option::is_some)).await.is_err() {
            tracing::warn!(limit_s = limit.as_secs(), "The update was still landing; exiting anyway");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateStep {
    Download,
    Stop,
    Swap,
    Check,
    Start,
    Done,
}

impl UpdateStep {
    /// The dashboard's step label (`update-text.js`), in lower case as its failure text uses it.
    fn label(self) -> &'static str {
        match self {
            UpdateStep::Download => "downloading",
            UpdateStep::Stop => "stopping the stream",
            UpdateStep::Swap => "replacing files",
            UpdateStep::Check => "checking the new version",
            UpdateStep::Start => "starting the stream",
            UpdateStep::Done => "back on air",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateResult {
    Running,
    Ok,
    Failed,
    RolledBack,
}

/// `data\update-state.json` in master's shape and key order, which the dashboard reads unchanged. `parts` and
/// `folders` stay empty and `baseline` null: the parts a landing replaces are in `_update\landed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub from: String,
    pub to: String,
    pub parts: Vec<String>,
    pub folders: Vec<String>,
    pub step: UpdateStep,
    pub result: UpdateResult,
    pub reason: Option<String>,
    pub started_at: String,
    pub step_started_at: String,
    pub baseline: Option<Value>,
    /// Written while Update Now downloads the exe, and kept after, as master does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_percent: Option<u8>,
}

/// `None` when the file is missing or is not an update state.
pub fn read_update_state(path: &Path) -> Option<UpdateState> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Through a `.tmp` and a rename, so the dashboard never reads half a file. Blocking, as master's is,
/// so a landing dropped half way can still record how it ended.
fn write_update_state(path: &Path, state: &UpdateState) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(state).map_err(io::Error::other)?)?;
    RealFs.rename(&tmp, path)
}

/// Master's `failureText`: "The update to X failed at replacing files: reason. Still on Y."
fn failure_text(s: &UpdateState) -> String {
    let reason = s.reason.as_deref().filter(|r| !r.is_empty()).unwrap_or("no reason was recorded").trim_end_matches('.');
    format!("The update to {} failed at {}: {reason}. Still on {}.", s.to, s.step.label(), s.from)
}

fn now_iso(clock: &dyn Clock) -> String {
    iso(clock.now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64))
}

/// The landing's progress file. A write that fails is logged and the update goes on without it.
struct Progress<'a> {
    path: &'a Path,
    clock: &'a dyn Clock,
    state: UpdateState,
}

impl<'a> Progress<'a> {
    fn start(layout: &'a Layout, clock: &'a dyn Clock, from: &str, to: &str, step: UpdateStep) -> Progress<'a> {
        let at = now_iso(clock);
        let state = UpdateState {
            from: from.into(),
            to: to.into(),
            parts: Vec::new(),
            folders: Vec::new(),
            step,
            result: UpdateResult::Running,
            reason: None,
            started_at: at.clone(),
            step_started_at: at,
            baseline: None,
            download_percent: None,
        };
        let p = Progress { path: &layout.update_state, clock, state };
        p.write();
        p
    }

    /// The landing's own progress, when one for this update still runs.
    fn resume(layout: &'a Layout, clock: &'a dyn Clock, to: &str) -> Option<Progress<'a>> {
        let state = read_update_state(&layout.update_state)?;
        (state.result == UpdateResult::Running && state.to == to).then_some(Progress { path: &layout.update_state, clock, state })
    }

    fn write(&self) {
        if let Err(err) = write_update_state(self.path, &self.state) {
            tracing::warn!(%err, "Could not record the update's progress");
        }
    }

    fn step(&mut self, step: UpdateStep) {
        self.state.step = step;
        self.state.step_started_at = now_iso(self.clock);
        self.write();
    }

    fn percent(&mut self, percent: Option<u8>) {
        if percent.is_some() && percent != self.state.download_percent {
            self.state.download_percent = percent;
            self.write();
        }
    }

    fn finish(&mut self, step: UpdateStep, result: UpdateResult, reason: Option<String>) {
        if step != self.state.step {
            self.state.step = step;
            self.state.step_started_at = now_iso(self.clock);
        }
        self.state.result = result;
        self.state.reason = reason;
        self.write();
    }
}

/// Info under the `recovery` toggle, whose template reads "Recovery action: {step}".
pub(crate) fn recovery(text: &str) -> Alert {
    Alert { kind: DiscordKind::Recovery, vars: vec![("step".into(), Value::String(text.into()))], level: Level::Info }
}

fn encoder_alive(status: Option<&SupervisorStatus>) -> bool {
    status.and_then(|s| s.encoder.as_ref()).and_then(|e| e.alive) == Some(true)
}

/// Launches the supervisor through the launcher's guarded poll, also during the landing hold, and
/// waits for that launch to end. `start` covers a confirmation that runs before the launcher does.
async fn launch_and_wait(launcher: &Launcher) {
    launcher.start();
    match launcher.launch_now_and_wait(LAUNCH_WAIT).await {
        Some(LaunchOutcome::Exited(Some(0))) => {}
        Some(outcome) => tracing::warn!(?outcome, "The supervisor launch did not hand off"),
        None => tracing::warn!("The supervisor launch did not end within 60 s"),
    }
}

/// Clears the gate when a landing fails or is dropped half way. One that went through keeps it,
/// so nothing lands again before the exit.
struct Running<'a> {
    gate: &'a LandingGate,
    went_through: bool,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if !self.went_through {
            self.gate.0.in_progress.store(false, Ordering::SeqCst);
            *self.gate.0.current.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

/// Steps 1 to 4 of the spec's landing, staging first when nothing is staged (Update Now). A second
/// call while one runs waits for it and returns its result. On `Ok` the caller exits 75, also after a swap whose
/// undo failed, so the start after it puts the old files back.
pub async fn land(deps: &LandingDeps) -> Result<(), String> {
    let joined = {
        let mut current = deps.gate.0.current.lock().unwrap_or_else(|e| e.into_inner());
        match current.as_ref() {
            Some(rx) => Err(rx.clone()),
            None => {
                let (tx, rx) = watch::channel(None);
                *current = Some(rx);
                Ok(tx)
            }
        }
    };
    let tx = match joined {
        Ok(tx) => tx,
        Err(mut rx) => {
            return match rx.wait_for(Option::is_some).await {
                Ok(outcome) => outcome.clone().unwrap_or(Ok(())),
                Err(_) => Err("The update that was already running was cut off.".into()),
            };
        }
    };
    let mut running = Running { gate: &deps.gate, went_through: false };
    let mut landing = Landing { deps, progress: None, held: false, suspended: false, landed_written: false, swapped: false, swap: SwapState::new(), ended: false };
    let result = landing.run().await;
    landing.ended = true;
    running.went_through = result.is_ok();
    let _ = tx.send(Some(result.clone()));
    result
}

/// One landing, with what it has changed so far, so one dropped half way puts things back.
struct Landing<'a> {
    deps: &'a LandingDeps,
    progress: Option<Progress<'a>>,
    held: bool,
    suspended: bool,
    landed_written: bool,
    swapped: bool,
    /// What the blocking swap did, which it keeps doing after this landing is dropped.
    swap: Arc<SwapState>,
    ended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwapPhase {
    Idle,
    InFlight,
    Swapped,
    Failed,
    /// Failed, and an undo rename failed too.
    NotUndone,
}

/// The swap's own outcome, set by its blocking thread before it returns, so a dropped landing acts on what
/// happened and not on what its future got to see.
struct SwapState {
    phase: Mutex<SwapPhase>,
    changed: Condvar,
}

impl SwapState {
    fn new() -> Arc<Self> {
        Arc::new(SwapState { phase: Mutex::new(SwapPhase::Idle), changed: Condvar::new() })
    }

    fn set(&self, phase: SwapPhase) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = phase;
        self.changed.notify_all();
    }

    /// The outcome once a running swap ends. After `limit` it counts as swapped: the renames retry for a few
    /// seconds at most, so a swap still running is left for the next start to confirm or roll back.
    fn settle(&self, limit: Duration) -> SwapPhase {
        let phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        let (phase, waited) = self.changed.wait_timeout_while(phase, limit, |p| *p == SwapPhase::InFlight).unwrap_or_else(|e| e.into_inner());
        if waited.timed_out() { SwapPhase::Swapped } else { *phase }
    }
}

/// Marks the swap failed and not undone when its thread ends without an outcome, a panic included.
struct EndSwap(Arc<SwapState>);

impl Drop for EndSwap {
    fn drop(&mut self) {
        let in_flight = *self.0.phase.lock().unwrap_or_else(|e| e.into_inner()) == SwapPhase::InFlight;
        if in_flight {
            self.0.set(SwapPhase::NotUndone);
        }
    }
}

/// How long a dropped landing waits for its swap to end.
const SWAP_SETTLE: Duration = Duration::from_secs(10);

/// Runs the swap on a blocking thread, `InFlight` from before it starts and `Swapped`, `Failed` or `NotUndone` before it
/// returns.
fn spawn_swap(fs: Arc<dyn Fs>, layout: Layout, parts: Vec<String>, swap: Arc<SwapState>) -> tokio::task::JoinHandle<Result<(), SwapError>> {
    swap.set(SwapPhase::InFlight);
    tokio::task::spawn_blocking(move || {
        let _end = EndSwap(swap.clone());
        let result = update_files::swap_in(fs.as_ref(), &layout, &parts);
        swap.set(match &result {
            Ok(()) => SwapPhase::Swapped,
            Err(e) if e.undone => SwapPhase::Failed,
            Err(_) => SwapPhase::NotUndone,
        });
        result
    })
}

/// For a landing dropped before it saw its swap end, and true when the next start takes over. A swap that went
/// through leaves the record and the `.old` files for it to confirm or roll back. One whose undo failed leaves the
/// record marked and its progress `running`, for the next start's put-back to finish and report. A swap that failed
/// has put the parts back itself; this puts a cut-off exe back, removes the record, and returns false.
fn undo_cut_off(fs: &dyn Fs, layout: &Layout, swap: &SwapState, limit: Duration) -> bool {
    let phase = swap.settle(limit);
    if phase == SwapPhase::Swapped {
        return true;
    }
    update_files::restore_cut_off_exe(fs, layout);
    match LandedRecord::read(&layout.landed) {
        Some(record) if phase == SwapPhase::NotUndone => {
            mark_undo_failed(layout, &record);
            true
        }
        _ => {
            let _ = std::fs::remove_file(&layout.landed);
            false
        }
    }
}

/// Keeps `_update\landed` marked `undo_failed`, so each start tries the put-back again and nothing is staged or
/// landed until one works.
fn mark_undo_failed(layout: &Layout, record: &LandedRecord) {
    let marked = LandedRecord { undo_failed: true, ..record.clone() };
    if let Err(e) = marked.write(&layout.landed) {
        tracing::error!(error = %e, "Could not mark _update\\landed");
    }
    remove_old_exe_beside_a_marked_record(layout);
}

/// A marked record's landing never swapped `streamloop.exe`, so a `streamloop.exe.old` beside it is stale, and
/// `START.bat`'s rollback after a crash would put that older exe back. Blocking file work.
fn remove_old_exe_beside_a_marked_record(layout: &Layout) {
    if !layout.exe.is_file() || !layout.exe_old.exists() || !update_files::undo_pending(layout) {
        return;
    }
    match remove_if_there(&layout.exe_old) {
        Ok(()) => tracing::info!(path = %layout.exe_old.display(), "Removed a stale old exe beside a landing that is to be put back"),
        Err(err) => tracing::warn!(path = %layout.exe_old.display(), %err, "Could not remove a stale old exe beside a landing that is to be put back"),
    }
}

impl Drop for Landing<'_> {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        // After the swap the next start confirms the update, so its progress stays `running` for that check.
        if !(self.swapped || self.landed_written && undo_cut_off(self.deps.fs.as_ref(), &self.deps.layout, &self.swap, SWAP_SETTLE)) {
            if let Some(p) = self.progress.as_mut() {
                let step = p.state.step;
                p.finish(step, UpdateResult::Failed, Some(RESTARTED.into()));
            }
            if self.suspended {
                self.deps.updater.landing_failed(RESTARTED);
            }
        }
        if self.suspended {
            self.deps.launcher.resume();
        }
    }
}

impl<'a> Landing<'a> {
    async fn run(&mut self) -> Result<(), String> {
        let deps = self.deps;
        // Saves a download for a process that is about to exit; `begin_landing` below is what decides.
        if deps.quitting() {
            return Err(self.fail_before_stop(CLOSED.into()));
        }
        if update_files::undo_pending(&deps.layout) {
            return Err(self.fail_before_stop(OUT_OF_PLACE.into()));
        }
        if deps.launcher.is_repairing() {
            return Err(self.fail_before_stop(STILL_DOWNLOADING.into()));
        }
        // A check or a stage in flight could replace `_update\streamloop.exe` under the swap.
        deps.updater.wait_for_check().await;
        if deps.updater.staged_version().is_none() {
            self.stage_first().await?;
        }
        self.held = deps.launcher.is_stopped_by_user() || deps.launcher.is_waiting_for_start() || (deps.first_run)();

        if !deps.gate.begin_landing() {
            return Err(self.fail_before_stop(CLOSED.into()));
        }
        // `ready` refuses new checks and stages; one that began before it is waited for.
        deps.updater.landing_started();
        // No relaunch and no outage alert until the process exits.
        deps.launcher.suspend();
        self.suspended = true;
        deps.updater.wait_for_stage().await;
        let Some(to) = deps.updater.staged_version() else {
            return Err(self.fail_before_stop("No update is staged.".into()));
        };
        // A staged part that went missing would fail the swap with the stream already stopped; the failure makes
        // the next check stage everything again.
        let Some(parts) = staged_parts(&deps.layout, &to) else {
            return Err(self.fail_before_stop("No update is staged.".into()));
        };
        let from = deps.updater.status().current_version;
        if deps.gate.0.closing.load(Ordering::SeqCst) {
            return Err(self.fail_before_stop(CLOSED.into()));
        }

        let installing = if self.held {
            format!("Installing StreamLoop {to}. The stream stays stopped.")
        } else {
            format!("Installing StreamLoop {to}. The stream restarts.")
        };
        deps.timeline.add(&installing);
        deps.notifier.notify_event(recovery(&installing)).await;
        match self.progress.as_mut() {
            Some(p) => {
                p.state.to = to.clone();
                p.step(UpdateStep::Stop);
            }
            None => self.progress = Some(Progress::start(&deps.layout, deps.clock.as_ref(), &from, &to, UpdateStep::Stop)),
        }
        tracing::info!(%from, %to, held = self.held, "Landing the update");

        let probe = deps.client.status().await.or_else(|| deps.launcher.last_status());
        let on_air = encoder_alive(probe.as_ref());
        stop_supervisor(deps).await;

        self.step(UpdateStep::Swap);
        let record = LandedRecord { from, to, on_air, held: self.held, parts, ..Default::default() };
        match self.swap_in(&record).await {
            Ok(()) => {}
            Err(failed) if failed.undone => return Err(self.fail_at_swap(failed.reason).await),
            Err(failed) => {
                // Files of both versions are in place: `Ok` makes the caller exit 75, and the start after it puts the
                // old files back before it launches anything.
                self.fail_with_files_out_of_place(failed.reason).await;
                return Ok(());
            }
        }
        self.swapped = true;

        // A held stream stays held, and the next start confirms the update with the check.
        if !self.held {
            self.step(UpdateStep::Start);
            launch_and_wait(&deps.launcher).await;
        }
        deps.notifier.flush().await;
        deps.timeline.flush().await;
        Ok(())
    }

    fn step(&mut self, step: UpdateStep) {
        if let Some(p) = self.progress.as_mut() {
            p.step(step);
        }
    }

    /// Update Now with nothing staged: stages the exe with the `download` step in the progress file,
    /// which leaves the stream alone if it fails.
    async fn stage_first(&mut self) -> Result<(), String> {
        let deps = self.deps;
        let info = deps.updater.status();
        if let (true, Some(to)) = (info.update_available, info.latest_version.as_deref()) {
            self.progress = Some(Progress::start(&deps.layout, deps.clock.as_ref(), &info.current_version, to, UpdateStep::Download));
        }
        let stage = deps.updater.stage();
        tokio::pin!(stage);
        let mut tick = tokio::time::interval(PERCENT_POLL);
        let result = loop {
            tokio::select! {
                result = &mut stage => break result,
                _ = tick.tick() => {
                    if let Some(p) = self.progress.as_mut() {
                        p.percent(deps.updater.status().download_percent);
                    }
                }
            }
        };
        if let (Err(reason), Some(p)) = (&result, self.progress.as_mut()) {
            p.finish(UpdateStep::Download, UpdateResult::Failed, Some(reason.clone()));
        }
        result
    }

    /// The record first, then the renames, the exe's last: Windows lets a running exe be renamed, not overwritten.
    /// When one fails the ones before it are undone and the record goes, so nothing is left to confirm; when an undo
    /// fails too, the record stays for the next start's put-back.
    async fn swap_in(&mut self, record: &LandedRecord) -> Result<(), SwapError> {
        let layout = &self.deps.layout;
        let unwritten = |e| SwapError { reason: format!("_update\\landed could not be written ({e})."), undone: true };
        record.write(&layout.landed).map_err(unwritten)?;
        self.landed_written = true;
        let (swap_layout, parts) = (layout.clone(), record.parts.clone());
        let swapped = spawn_swap(self.deps.fs.clone(), swap_layout, parts, self.swap.clone()).await;
        let stopped = |e: tokio::task::JoinError| SwapError { reason: format!("The file swap stopped ({e})."), undone: false };
        let Err(failed) = swapped.unwrap_or_else(|e| Err(stopped(e))) else { return Ok(()) };
        if failed.undone {
            if let Err(e) = std::fs::remove_file(&layout.landed) {
                tracing::error!(error = %e, "Could not remove _update\\landed after a landing that failed");
            }
        } else {
            mark_undo_failed(layout, record);
        }
        self.landed_written = false;
        Err(failed)
    }

    /// Nothing was stopped yet: the status says why, and the launcher carries on.
    fn fail_before_stop(&mut self, reason: String) -> String {
        tracing::error!(%reason, "The update could not be landed");
        if let Some(p) = self.progress.as_mut() {
            let step = p.state.step;
            p.finish(step, UpdateResult::Failed, Some(reason.clone()));
        }
        self.deps.updater.landing_failed(&reason);
        self.deps.launcher.resume();
        self.suspended = false;
        reason
    }

    async fn fail_at_swap(&mut self, reason: String) -> String {
        let deps = self.deps;
        tracing::error!(%reason, "The update could not be landed; the old exe stays");
        deps.updater.landing_failed(&reason);
        if let Some(p) = self.progress.as_mut() {
            p.finish(UpdateStep::Swap, UpdateResult::Failed, Some(reason.clone()));
            let text = failure_text(&p.state);
            deps.timeline.add(&text);
            deps.notifier.send(&text, Level::Warn, None).await;
        }
        deps.launcher.resume();
        self.suspended = false;
        if !self.held {
            deps.launcher.start();
            deps.launcher.launch_now();
        }
        reason
    }

    /// An undo rename failed too, and the record is marked. The launcher stays held, so no supervisor starts on the
    /// mixed files before the caller's exit 75; the failure goes out as a critical.
    async fn fail_with_files_out_of_place(&mut self, reason: String) {
        let deps = self.deps;
        tracing::error!(%reason, "The update could not be landed or undone; restarting to put the old files back");
        deps.updater.landing_failed(&reason);
        let text = match self.progress.as_mut() {
            Some(p) => {
                p.finish(UpdateStep::Swap, UpdateResult::Failed, Some(reason.clone()));
                failure_text(&p.state)
            }
            None => reason,
        };
        let text = format!("{text} StreamLoop restarts to put the old files back.");
        deps.timeline.add(&text);
        deps.notifier.notify_critical(&text).await;
        deps.notifier.flush().await;
        deps.timeline.flush().await;
    }
}

/// The parts staged with `version`: those its `_update\staged.json` lists, when it names that version and each of
/// them is in `_update\parts\`.
fn staged_parts(layout: &Layout, version: &str) -> Option<Vec<String>> {
    let staged = StagedRecord::read(&layout.staged_record).filter(|s| s.version == version)?;
    staged.parts.iter().all(|rel| layout.staged_part(rel).is_file()).then_some(staged.parts)
}

/// Waits up to 10 s for a `launch` helper that is still running, then asks the supervisor to shut down and gives
/// it 20 s to stop answering and let go of port 4417, then ends its tree. The caller holds the launcher first.
pub(crate) async fn stop_supervisor(deps: &LandingDeps) {
    // A supervisor launched just before the hold may not hold its port yet, and the stop would miss it.
    if !deps.launcher.wait_for_launch_helpers(LAUNCH_EXIT_WAIT).await {
        tracing::warn!(limit_s = LAUNCH_EXIT_WAIT.as_secs(), "A supervisor launch was still running; stopping the supervisor anyway");
    }
    let first_pid = (deps.pid_on_port)(SUPERVISOR_PORT);
    deps.client.shutdown().await;
    if wait_until_gone(deps, SHUTDOWN_WAIT).await {
        return;
    }
    let Some(pid) = (deps.pid_on_port)(SUPERVISOR_PORT).or(first_pid) else {
        tracing::warn!("The supervisor still answers after 20 s and no process holds port 4417");
        return;
    };
    tracing::warn!(pid, "The supervisor did not stop within 20 s; ending its process tree");
    (deps.kill_tree)(pid);
    if !wait_until_gone(deps, AFTER_KILL_WAIT).await {
        tracing::warn!(pid, "The supervisor still answers after its process tree was ended");
    }
}

async fn wait_until_gone(deps: &LandingDeps, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if deps.client.status().await.is_none() && (deps.pid_on_port)(SUPERVISOR_PORT).is_none() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep(GONE_POLL.min(deadline - now)).await;
    }
}

/// For a start with no `_update\landed` to confirm: a progress still `running` belongs to a landing
/// or a check that was cut off, and is ended here so neither the dashboard nor the 409 gate waits on it.
/// Returns the failure text when it records `failed` or `rolled-back`, which the caller reports.
pub fn settle_unfinished_update(layout: &Layout, clock: &dyn Clock, running_version: &str) -> Option<String> {
    if layout.landed.exists() {
        return None;
    }
    let state = read_update_state(&layout.update_state).filter(|s| s.result == UpdateResult::Running)?;
    let (result, reason) = if state.to == running_version {
        (UpdateResult::Ok, None)
    } else if matches!(state.step, UpdateStep::Download | UpdateStep::Stop | UpdateStep::Swap) {
        (UpdateResult::Failed, Some(RESTARTED.to_string()))
    } else {
        (UpdateResult::RolledBack, Some(STOPPED_UNCONFIRMED.to_string()))
    };
    tracing::warn!(to = %state.to, ?result, "Recording how an earlier update ended");
    // A rollback after the swap means the new version never confirmed itself, even when the landing had already
    // started its stream: the check is the step that failed.
    let step = if result == UpdateResult::RolledBack { UpdateStep::Check } else { state.step };
    let mut progress = Progress { path: &layout.update_state, clock, state };
    progress.finish(step, result, reason);
    (result != UpdateResult::Ok).then(|| failure_text(&progress.state))
}

/// Confirms when, within `within`, the new version answers with a live encoder (any encoder after an
/// off-air landing); a held landing, or a Stop during the window, is confirmed by `streamloop.exe check`,
/// tried again every `CHECK_RETRY` until it passes or the window ends.
/// Otherwise rolls back, and the caller exits 75. A record this exe did not land, or whose rollback failed, gives `Confirmed`.
pub async fn confirm_or_roll_back(deps: &LandingDeps, record: LandedRecord, within: Duration) -> Confirmation {
    let running = deps.updater.status().current_version;
    if running != record.to {
        // The landing stopped before it swapped the exe, so the old exe runs. Parts it had swapped go back before
        // the launcher can start a supervisor on them.
        if !record.parts.is_empty() {
            deps.launcher.suspend();
            let put_back = put_back_cut_off_parts(deps, &record).await;
            deps.launcher.resume();
            if let Err(reason) = put_back {
                keep_for_put_back(deps, &record, &reason).await;
                return Confirmation::Confirmed;
            }
        }
        tracing::warn!(to = %record.to, %running, "Dropping the record of a landing that did not swap");
        if let Err(e) = std::fs::remove_file(&deps.layout.landed) {
            tracing::error!(error = %e, "Could not remove _update\\landed");
        }
        // A rollback by START.bat, or a landing cut off, is reported here as this process reports its own rollback.
        if let Some(text) = settle_unfinished_update(&deps.layout, deps.clock.as_ref(), &running) {
            deps.timeline.add(&text);
            deps.notifier.notify_critical(&text).await;
        }
        return Confirmation::Confirmed;
    }
    if record.rollback_failed {
        tracing::warn!(to = %record.to, "Keeping this exe: its rollback could not put the old one back");
        return Confirmation::Confirmed;
    }
    let mut progress = Progress::resume(&deps.layout, deps.clock.as_ref(), &record.to);
    if let Some(p) = progress.as_mut() {
        p.step(UpdateStep::Check);
    }
    tracing::info!(from = %record.from, to = %record.to, on_air = record.on_air, held = record.held, "Checking the landed update");
    let deadline = Instant::now() + within;
    loop {
        if record.held || deps.launcher.is_stopped_by_user() {
            // Off air already, so retrying costs nothing; a cold token server can outlast one check's grace.
            loop {
                match run_check(deps).await {
                    Ok(()) => {
                        confirm(deps, &record, progress, false).await;
                        return Confirmation::Confirmed;
                    }
                    Err(reason) => {
                        let now = Instant::now();
                        if now >= deadline {
                            return roll_back(deps, &record, progress, reason).await;
                        }
                        tracing::info!(%reason, "The landed update's check failed; trying it again");
                        tokio::time::sleep(CHECK_RETRY.min(deadline - now)).await;
                    }
                }
            }
        }
        let status = deps.client.status().await;
        let version = status.as_ref().and_then(|s| s.version.as_deref());
        let alive = encoder_alive(status.as_ref());
        if version == Some(record.to.as_str()) && (alive || !record.on_air) {
            confirm(deps, &record, progress, alive).await;
            return Confirmation::Confirmed;
        }
        let now = Instant::now();
        if now >= deadline {
            let reason = if version == Some(record.to.as_str()) {
                format!("The stream did not come back on air within {} s.", within.as_secs())
            } else {
                format!("The new supervisor did not answer within {} s.", within.as_secs())
            };
            return roll_back(deps, &record, progress, reason).await;
        }
        tokio::time::sleep(CONFIRM_POLL.min(deadline - now)).await;
    }
}

/// `streamloop.exe check --root ROOT` from the new exe. A run that outlives its bound leaves its
/// token server on 4418, so that is ended too.
async fn run_check(deps: &LandingDeps) -> Result<(), String> {
    let exe = deps.layout.exe.to_string_lossy();
    let root = deps.layout.root.to_string_lossy();
    let failed = |why: String| format!("The new supervisor failed its check: {why}");
    match deps.runner.run(RunSpec::new(&exe, &["check", "--root", &root], CHECK_TIMEOUT)).await {
        Ok(out) if out.code == Some(0) => Ok(()),
        Ok(out) => {
            let stderr = out.stderr_text();
            let said = stderr.trim().lines().last().map(|l| l.trim().trim_start_matches(CHECK_PREFIX).trim()).filter(|l| !l.is_empty());
            Err(failed(match (said, out.code) {
                (Some(said), _) => said.to_string(),
                (None, Some(code)) => format!("it exited with code {code}"),
                (None, None) => "it ended without an exit code".to_string(),
            }))
        }
        Err(e) if e.kind == RunErrorKind::Timeout => {
            if let Some(pid) = (deps.pid_on_port)(CHECK_TOKEN_PORT) {
                (deps.kill_tree)(pid);
            }
            Err(failed(format!("it did not finish within {} s", CHECK_TIMEOUT.as_secs())))
        }
        Err(e) => Err(failed(e.message)),
    }
}

async fn confirm(deps: &LandingDeps, record: &LandedRecord, progress: Option<Progress<'_>>, on_air_now: bool) {
    let layout = &deps.layout;
    // The manifest first: a crash before `landed` goes leaves the update to be checked again, never confirmed with
    // the previous manifest.
    keep_manifest(layout, &record.to);
    if let Err(e) = remove_with(deps.fs.as_ref(), &layout.landed) {
        tracing::warn!(path = %layout.landed.display(), error = %e, "Could not remove a file the update left");
    }
    remove_old_files(deps, record);
    if let Err(e) = std::fs::remove_dir_all(&layout.update_dir) {
        if e.kind() != io::ErrorKind::NotFound {
            tracing::warn!(error = %e, "Could not remove _update");
        }
    }
    let text = format!("Updated to StreamLoop {}.", record.to);
    tracing::info!(version = %record.to, "The update came up");
    deps.timeline.add(&text);
    deps.notifier.notify_event(recovery(&text)).await;
    if let Some(mut p) = progress {
        let step = if on_air_now { UpdateStep::Done } else { UpdateStep::Start };
        p.finish(step, UpdateResult::Ok, None);
    }
}

/// Saves the staged manifest as `data\manifest.json` through a temp file, so it is never half written. Without one
/// (a landing staged by 3.2.x), or with another version's, the saved one stays.
fn keep_manifest(layout: &Layout, version: &str) {
    let bytes = match std::fs::read(&layout.staged_manifest) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(error = %e, "Could not read the manifest the update came with");
            return;
        }
    };
    if !serde_json::from_slice::<Manifest>(&bytes).is_ok_and(|m| m.version == version) {
        tracing::warn!(%version, "The manifest in _update is not this version's; keeping the saved one");
        return;
    }
    if let Err(e) = parts::save_manifest(layout, &bytes) {
        tracing::warn!(error = %e, "Could not save the manifest the update came with");
    }
}

/// Removes `streamloop.exe.old` and each replaced part's `.old`. One Windows still refuses (the old app, a read-back's
/// ffmpeg) is tried again every 5 s for 2 minutes by a task the caller does not wait for, then left with a warning.
fn remove_old_files(deps: &LandingDeps, record: &LandedRecord) {
    let held = update_files::remove_old_files(deps.fs.as_ref(), &deps.layout, record);
    if held.is_empty() {
        return;
    }
    tracing::info!(files = ?held, "Files the update replaced are still in use; trying again every 5 s for 2 minutes");
    retry_removal(deps.fs.clone(), deps.gate.clone(), deps.layout.landed.clone(), held, "the update replaced");
}

/// The `.bad` files the start could not remove: the app that had followed the rolled-back version runs from the exe's
/// until it follows back, which it does once this control process answers. Tried again every 5 s for 2 minutes by a
/// task the caller does not wait for, then left for the next start with a warning.
pub(crate) fn retry_set_aside(fs: Arc<dyn Fs>, gate: LandingGate, landed: PathBuf, held: Vec<PathBuf>) {
    if held.is_empty() {
        return;
    }
    tracing::info!(files = ?held, "Files a rollback set aside are still in use; trying again every 5 s for 2 minutes");
    retry_removal(fs, gate, landed, held, "a rollback set aside");
}

/// The stale `.old` files the start could not remove, such as the exe's while the old app still runs from it after a
/// move from `START.bat`; tried again as `retry_set_aside` does.
pub(crate) fn retry_replaced(fs: Arc<dyn Fs>, gate: LandingGate, landed: PathBuf, held: Vec<PathBuf>) {
    if held.is_empty() {
        return;
    }
    tracing::info!(files = ?held, "Files an earlier update replaced are still in use; trying again every 5 s for 2 minutes");
    retry_removal(fs, gate, landed, held, "an earlier update replaced");
}

/// Removes each of `held` every 5 s for 2 minutes until it is gone, in a task of its own. `what` ends "a file ..." in
/// the log.
fn retry_removal(fs: Arc<dyn Fs>, gate: LandingGate, landed: PathBuf, mut held: Vec<PathBuf>, what: &'static str) {
    tokio::spawn(async move {
        let until = Instant::now() + OLD_FILE_TRIES_FOR;
        loop {
            tokio::time::sleep(OLD_FILE_RETRY).await;
            // A new landing renames its live files to `.old`, and its rollback to `.bad`: a try from here on could
            // remove one of those.
            if gate.landing_in_progress() || landed.exists() {
                tracing::info!(files = ?held, "An update is landing; leaving the files {what}");
                return;
            }
            let last = Instant::now() >= until;
            held.retain(|path| match remove_with(fs.as_ref(), path) {
                Ok(()) => {
                    tracing::info!(path = %path.display(), "Removed a file {what}");
                    false
                }
                Err(e) => {
                    if last {
                        tracing::warn!(path = %path.display(), error = %e, "Could not remove a file {what}; leaving it");
                    }
                    true
                }
            });
            if held.is_empty() || last {
                return;
            }
        }
    });
}

/// The files the start's cleanup found and Windows would not remove: stale `.old` files for `retry_replaced`, and
/// `.bad` files for `retry_set_aside`.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct HeldAtStart {
    pub old: Vec<PathBuf>,
    pub bad: Vec<PathBuf>,
}

/// At every start: the stale `.old` files (see `remove_stale_old` and `remove_old_exe_beside_a_marked_record`) and
/// the `.bad` files a rollback set aside, for the
/// saved manifest's parts and the rolled-back update's, which may name a part new in it. A part `_update\landed`
/// names keeps its `.bad`, which a put-back still to finish may need. Blocking file work.
pub(crate) fn remove_stale_update_files(layout: &Layout) -> HeldAtStart {
    let saved: Vec<String> = parts::saved_manifest(layout).map(|m| m.parts.into_iter().map(|p| p.path).collect()).unwrap_or_default();
    let mut old: Vec<PathBuf> = remove_stale_old(layout, &layout.exe).into_iter().collect();
    remove_set_aside(&layout.exe);
    remove_old_exe_beside_a_marked_record(layout);
    for rel in &saved {
        old.extend(remove_stale_old(layout, &layout.part(rel)));
        remove_set_aside(&layout.part(rel));
    }
    let landed = LandedRecord::read(&layout.landed).map(|r| r.parts).unwrap_or_default();
    let rolled_back = LandedRecord::read(&layout.rolled_back).map(|r| r.parts).unwrap_or_default();
    let mut set_aside: Vec<String> = Vec::new();
    for rel in saved.into_iter().chain(rolled_back) {
        if !set_aside.contains(&rel) && !landed.contains(&rel) {
            set_aside.push(rel);
        }
    }
    update_files::remove_bad_files(&RealFs, layout, &set_aside);
    let bad = std::iter::once(layout.exe.clone())
        .chain(set_aside.iter().map(|rel| layout.part(rel)))
        .map(|live| Layout::bad_of(&live))
        .filter(|bad| bad.exists())
        .collect();
    HeldAtStart { old, bad }
}

/// Removes `live`'s `.old` once no rollback can need it and it is no longer the only copy (`live` there, no
/// `_update\landed`); answers the `.old` when Windows would not remove it.
fn remove_stale_old(layout: &Layout, live: &Path) -> Option<PathBuf> {
    let old = Layout::old_of(live);
    if !live.is_file() || layout.landed.exists() || !old.exists() {
        return None;
    }
    match remove_if_there(&old) {
        Ok(()) => {
            tracing::info!(path = %old.display(), "Removed a file an earlier update replaced");
            None
        }
        Err(err) => {
            tracing::warn!(path = %old.display(), %err, "Could not remove a file an earlier update replaced");
            Some(old)
        }
    }
}

/// Removes the `.old-N` files an install set aside beside `live`; no update or rollback needs them. One still held
/// stays for a later start.
fn remove_set_aside(live: &Path) {
    for aside in Layout::asides_of(live) {
        match remove_if_there(&aside) {
            Ok(()) => tracing::info!(path = %aside.display(), "Removed a file an install set aside"),
            Err(err) => tracing::warn!(path = %aside.display(), %err, "Could not remove a file an install set aside"),
        }
    }
}

/// A file that is not there counts as removed.
fn remove_if_there(path: &Path) -> io::Result<()> {
    remove_with(&RealFs, path)
}

fn remove_with(fs: &dyn Fs, path: &Path) -> io::Result<()> {
    match fs.remove(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

async fn roll_back(deps: &LandingDeps, record: &LandedRecord, progress: Option<Progress<'_>>, reason: String) -> Confirmation {
    tracing::error!(to = %record.to, from = %record.from, %reason, "The update did not come up; rolling back");
    deps.launcher.suspend();
    // Windows refuses to rename a file a process holds open, and the new supervisor's feeder holds the slate it airs.
    stop_supervisor(deps).await;
    if let Err(e) = swap_back(deps, record).await {
        keep_after_failed_rollback(deps, record, progress, &e).await;
        return Confirmation::Confirmed;
    }
    keep_rolled_back(deps, record).await;
    // A held stream stays held; anything else goes back on air on the old exe.
    if !record.held && !deps.launcher.is_stopped_by_user() {
        launch_and_wait(&deps.launcher).await;
    }
    let text = format!("The update to {} did not come up, so StreamLoop went back to {}.", record.to, record.from);
    deps.timeline.add(&text);
    deps.notifier.notify_critical(&text).await;
    if let Some(mut p) = progress {
        p.finish(UpdateStep::Check, UpdateResult::RolledBack, Some(reason));
    }
    deps.notifier.flush().await;
    deps.timeline.flush().await;
    Confirmation::RolledBack
}

/// The old exe could not be put back: this exe stays, the critical goes out once, and the record
/// is marked so a later start neither tries again nor exits 75 for it.
async fn keep_after_failed_rollback(deps: &LandingDeps, record: &LandedRecord, progress: Option<Progress<'_>>, error: &str) {
    tracing::error!(%error, "The previous exe could not be put back; keeping this one");
    let text = format!("The update to {} did not come up, and the previous version could not be put back: {error}", record.to);
    deps.timeline.add(&text);
    deps.notifier.notify_critical(&text).await;
    let marked = LandedRecord { rollback_failed: true, ..record.clone() };
    if let Err(e) = marked.write(&deps.layout.landed) {
        tracing::error!(error = %e, "Could not mark _update\\landed");
    }
    if let Some(mut p) = progress {
        p.finish(UpdateStep::Check, UpdateResult::Failed, Some(format!("The previous version could not be put back: {error}")));
    }
    deps.launcher.resume();
    deps.notifier.flush().await;
    deps.timeline.flush().await;
}

async fn swap_back(deps: &LandingDeps, record: &LandedRecord) -> Result<(), String> {
    let (fs, layout, record) = (deps.fs.clone(), deps.layout.clone(), record.clone());
    tokio::task::spawn_blocking(move || update_files::swap_back(fs.as_ref(), &layout, &record)).await.unwrap_or_else(|e| Err(format!("The file swap stopped ({e}).")))
}

/// A put-back that failed keeps the record, marked, for the next start. A progress the cut-off landing left
/// `running` is ended, or every changing route would answer 409 for it. The critical goes out once per failure: a
/// record already marked with no progress left running was reported by the start or the landing that marked it.
async fn keep_for_put_back(deps: &LandingDeps, record: &LandedRecord, reason: &str) {
    tracing::error!(%reason, "A file the cut-off update had replaced could not be put back; keeping its record");
    let ended_running = match Progress::resume(&deps.layout, deps.clock.as_ref(), &record.to) {
        Some(mut p) => {
            let step = p.state.step;
            p.finish(step, UpdateResult::Failed, Some(RESTARTED.into()));
            true
        }
        None => false,
    };
    mark_undo_failed(&deps.layout, record);
    let text = format!("StreamLoop could not undo the update to {}: {reason} Restart StreamLoop to try again.", record.to);
    deps.timeline.add(&text);
    if !record.undo_failed || ended_running {
        deps.notifier.notify_critical(&text).await;
    }
}

async fn put_back_cut_off_parts(deps: &LandingDeps, record: &LandedRecord) -> Result<(), String> {
    let (fs, layout, parts) = (deps.fs.clone(), deps.layout.clone(), record.parts.clone());
    tokio::task::spawn_blocking(move || update_files::put_back_cut_off_parts(fs.as_ref(), &layout, &parts))
        .await
        .unwrap_or_else(|e| Err(format!("The file swap stopped ({e}).")))
}

/// Moves `_update\landed` to `data\update-rolled-back`, which keeps the version from landing by itself again.
async fn keep_rolled_back(deps: &LandingDeps, record: &LandedRecord) {
    let (fs, layout, record) = (deps.fs.clone(), deps.layout.clone(), record.clone());
    let problems = tokio::task::spawn_blocking(move || update_files::keep_rolled_back(fs.as_ref(), &layout, &record))
        .await
        .unwrap_or_else(|e| vec![format!("Could not record the rollback ({e}).")]);
    for problem in problems {
        tracing::warn!("{problem}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Blocks every rename until the test sends a go-ahead, then answers `ok`.
    struct BlockedFs(Mutex<mpsc::Receiver<()>>, bool);

    impl Fs for BlockedFs {
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.0.lock().unwrap().recv().unwrap();
            if self.1 { Ok(()) } else { Err(io::Error::from_raw_os_error(5)) }
        }

        fn exists(&self, _: &Path) -> bool {
            true
        }

        fn remove(&self, _: &Path) -> io::Result<()> {
            Ok(())
        }
    }

    fn blocked_swap(layout: &Layout, ok: bool) -> (mpsc::Sender<()>, Arc<SwapState>, tokio::task::JoinHandle<Result<(), SwapError>>) {
        let (go, wait) = mpsc::channel();
        let swap = SwapState::new();
        let handle = spawn_swap(Arc::new(BlockedFs(Mutex::new(wait), ok)), layout.clone(), Vec::new(), swap.clone());
        (go, swap, handle)
    }

    #[tokio::test]
    async fn a_swap_that_completed_before_the_drop_leaves_the_record_for_the_next_start() {
        // Arrange: the swap is done, but the landing never saw it end
        let (_dir, layout) = install_with(&["streamloop.exe", "_update/landed"]);
        let (go, swap, handle) = blocked_swap(&layout, true);
        go.send(()).unwrap();
        go.send(()).unwrap();
        handle.await.unwrap().unwrap();
        // Act
        let left_for_next_start = undo_cut_off(&RealFs, &layout, &swap, Duration::from_secs(10));
        // Assert
        assert!(left_for_next_start);
        assert!(layout.landed.exists());
    }

    #[tokio::test]
    async fn a_swap_that_fails_while_the_drop_waits_removes_the_record_and_keeps_the_old_exe() {
        // Arrange: the swap is blocked in its first rename, which the disk then refuses
        let (_dir, layout) = install_with(&["streamloop.exe", "_update/landed"]);
        let (go, swap, _handle) = blocked_swap(&layout, false);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            go.send(()).unwrap();
        });
        // Act: the drop waits for the outcome
        let left_for_next_start = undo_cut_off(&RealFs, &layout, &swap, Duration::from_secs(10));
        // Assert
        assert!(!left_for_next_start);
        assert!(!layout.landed.exists());
        assert!(layout.exe.exists());
    }

    #[tokio::test]
    async fn a_swap_still_running_after_the_wait_is_left_for_the_next_start() {
        // Arrange: a swap blocked for good
        let (_dir, layout) = install_with(&["streamloop.exe", "_update/landed"]);
        let (go, swap, handle) = blocked_swap(&layout, true);
        // Act
        let left_for_next_start = undo_cut_off(&RealFs, &layout, &swap, Duration::from_millis(50));
        // Assert
        assert!(left_for_next_start);
        assert!(layout.landed.exists());
        go.send(()).unwrap();
        go.send(()).unwrap();
        handle.await.unwrap().unwrap();
    }

    /// Lets the first rename through and refuses every later one, the undo's included.
    struct UndoFailsFs(std::sync::atomic::AtomicUsize);

    impl Fs for UndoFailsFs {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 { RealFs.rename(from, to) } else { Err(io::Error::from_raw_os_error(5)) }
        }

        fn exists(&self, p: &Path) -> bool {
            p.exists()
        }

        fn remove(&self, p: &Path) -> io::Result<()> {
            std::fs::remove_file(p)
        }
    }

    #[tokio::test]
    async fn a_swap_whose_undo_fails_while_the_drop_waits_keeps_the_record_marked() {
        // Arrange: the exe went to `.old`, the new one was refused, and so was the exe's way back
        let (_dir, layout) = install_with(&["streamloop.exe", "_update/streamloop.exe"]);
        let record = LandedRecord { from: "3.3.0".into(), to: "3.3.1".into(), ..Default::default() };
        record.write(&layout.landed).unwrap();
        let swap = SwapState::new();
        let failed = spawn_swap(Arc::new(UndoFailsFs(Default::default())), layout.clone(), Vec::new(), swap.clone()).await.unwrap();
        // Act
        let left_for_next_start = undo_cut_off(&RealFs, &layout, &swap, Duration::from_secs(10));
        // Assert
        assert!(!failed.unwrap_err().undone);
        assert!(left_for_next_start, "the next start finishes the put-back and reports it");
        assert_eq!(LandedRecord::read(&layout.landed), Some(LandedRecord { undo_failed: true, ..record }));
        assert!(layout.exe.exists() && !layout.exe_old.exists(), "the cut-off exe was put back");
    }

    /// An install in a temp folder holding `files`, each a path below the root with `/` between its parts.
    fn install_with(files: &[&str]) -> (tempfile::TempDir, Layout) {
        let dir = tempfile::Builder::new().prefix("sl3 Ö landing").tempdir().unwrap();
        let layout = Layout::new(&dir.path().join("root"));
        for rel in files {
            let path = rel.split('/').fold(layout.root.clone(), |p, part| p.join(part));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x").unwrap();
        }
        (dir, layout)
    }

    /// Holds `path` open without delete sharing, so Windows refuses to remove it, as it refuses while an app runs from it.
    #[cfg(windows)]
    fn hold(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn a_bad_exe_the_app_still_runs_from_is_named_at_start() {
        // Arrange: a rollback set the failed exe aside while the app that had followed it still ran from it
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.bad"]);
        let bad = Layout::bad_of(&layout.exe);
        let held = hold(&bad);

        // Act
        let left = remove_stale_update_files(&layout);

        // Assert
        drop(held);
        assert_eq!(left, HeldAtStart { old: vec![], bad: vec![bad.clone()] });
        assert!(bad.exists());
    }

    #[cfg(windows)]
    #[test]
    fn an_old_exe_the_old_app_still_runs_from_is_named_at_start() {
        // Arrange: the process that confirmed the update handed over to the keeper while the old app still ran from it
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.old"]);
        let held = hold(&layout.exe_old);

        // Act
        let left = remove_stale_update_files(&layout);

        // Assert
        drop(held);
        assert_eq!(left, HeldAtStart { old: vec![layout.exe_old.clone()], bad: vec![] });
        assert!(layout.exe_old.exists());
    }

    #[cfg(windows)]
    #[tokio::test(start_paused = true)]
    async fn a_held_old_file_is_removed_once_the_old_app_lets_it_go() {
        // Arrange: the old app follows the new version 3 s after the start
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.old"]);
        let old = layout.exe_old.clone();
        let held = hold(&old);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            drop(held);
        });

        // Act
        retry_replaced(Arc::new(RealFs), LandingGate::default(), layout.landed.clone(), vec![old.clone()]);
        tokio::time::sleep(Duration::from_secs(4)).await;
        let at_4_s = old.exists();
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Assert
        assert!(at_4_s, "refused while the old app held it");
        assert!(!old.exists(), "removed by the try at 5 s");
    }

    #[cfg(windows)]
    #[tokio::test(start_paused = true)]
    async fn the_retry_of_an_old_file_stops_once_an_update_lands() {
        // Arrange: the file is held until a new landing has written its record
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.old"]);
        let old = layout.exe_old.clone();
        let held = hold(&old);

        // Act
        retry_replaced(Arc::new(RealFs), LandingGate::default(), layout.landed.clone(), vec![old.clone()]);
        std::fs::create_dir_all(layout.landed.parent().unwrap()).unwrap();
        std::fs::write(&layout.landed, "{}").unwrap();
        drop(held);
        tokio::time::sleep(Duration::from_secs(30)).await;

        // Assert
        assert!(old.exists(), "left to the landing, whose rollback may need it");
    }

    #[cfg(windows)]
    #[tokio::test(start_paused = true)]
    async fn a_held_bad_file_is_removed_once_the_app_lets_it_go() {
        // Arrange: the app follows back to the old version 7 s after the start
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.bad"]);
        let bad = Layout::bad_of(&layout.exe);
        let held = hold(&bad);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(7)).await;
            drop(held);
        });

        // Act
        retry_set_aside(Arc::new(RealFs), LandingGate::default(), layout.landed.clone(), vec![bad.clone()]);
        tokio::time::sleep(Duration::from_secs(9)).await;
        let at_9_s = bad.exists();
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Assert
        assert!(at_9_s, "refused while the app held it");
        assert!(!bad.exists(), "removed by the try at 10 s");
    }

    #[cfg(windows)]
    #[tokio::test(start_paused = true)]
    async fn the_retry_of_a_bad_file_stops_once_an_update_lands() {
        // Arrange: the file is held until a new landing has written its record
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.bad"]);
        let bad = Layout::bad_of(&layout.exe);
        let held = hold(&bad);

        // Act
        retry_set_aside(Arc::new(RealFs), LandingGate::default(), layout.landed.clone(), vec![bad.clone()]);
        std::fs::create_dir_all(layout.landed.parent().unwrap()).unwrap();
        std::fs::write(&layout.landed, "{}").unwrap();
        drop(held);
        tokio::time::sleep(Duration::from_secs(30)).await;

        // Assert
        assert!(bad.exists(), "left to the landing, whose rollback names files the same way");
    }

    #[test]
    fn a_stale_old_exe_is_removed_at_start() {
        // Arrange: a confirmed update whose old exe outlived the confirmation's tries
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.old"]);

        // Act
        remove_stale_update_files(&layout);

        // Assert
        assert!(!layout.exe_old.exists());
        assert!(layout.exe.exists());
    }

    #[test]
    fn the_old_files_an_install_set_aside_are_removed_at_start_even_while_an_update_is_landed() {
        // Arrange: an install set aside an old exe and an old ffmpeg an app and a read-back still ran from
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.old-1", "streamloop.exe.old-2", "ffmpeg/ffmpeg.exe", "ffmpeg/ffmpeg.exe.old-1", "_update/landed"]);
        parts::save_manifest(&layout, &manifest_naming(&["ffmpeg/ffmpeg.exe".to_string()])).unwrap();

        // Act
        remove_stale_update_files(&layout);

        // Assert
        assert!(Layout::asides_of(&layout.exe).is_empty());
        assert!(Layout::asides_of(&layout.ffmpeg).is_empty());
        assert!(layout.exe.exists() && layout.ffmpeg.exists() && layout.landed.exists());
    }

    #[test]
    fn old_stays_while_an_update_is_landed() {
        // Arrange: the update still waits for its confirmation, or for START.bat's rollback
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.old", "_update/landed"]);

        // Act
        remove_stale_update_files(&layout);

        // Assert
        assert!(layout.exe_old.exists());
        assert!(layout.landed.exists());
    }

    /// The bytes of a saved manifest naming `paths`.
    fn manifest_naming(paths: &[String]) -> Vec<u8> {
        let part = |path: &String| streamloop_common::manifest::Part { path: path.clone(), version: "1".into(), url: String::new(), sha256: String::new(), size: 0, update: true };
        let exe = streamloop_common::manifest::ExeEntry { name: "streamloop.exe".into(), sha256: String::new(), size: 0 };
        serde_json::to_vec(&Manifest { version: "3.3.0".into(), exe, parts: paths.iter().map(part).collect() }).unwrap()
    }

    #[test]
    fn the_old_and_bad_files_of_parts_a_kept_record_names_stay_at_start() {
        // Arrange: ffmpeg's put-back failed and its record was kept; deno's `.bad` is from an earlier rollback
        let (_dir, layout) = install_with(&["streamloop.exe", "ffmpeg/ffmpeg.exe", "ffmpeg/ffmpeg.exe.old", "ffmpeg/ffmpeg.exe.bad", "yt-dlp/deno.exe.bad"]);
        let both = vec!["ffmpeg/ffmpeg.exe".to_string(), "yt-dlp/deno.exe".to_string()];
        let manifest = manifest_naming(&both);
        parts::save_manifest(&layout, &manifest).unwrap();
        std::fs::create_dir_all(&layout.update_dir).unwrap();
        LandedRecord { to: "3.3.1".into(), undo_failed: true, parts: vec![both[0].clone()], ..Default::default() }.write(&layout.landed).unwrap();

        // Act
        remove_stale_update_files(&layout);

        // Assert
        let ffmpeg = layout.part(&both[0]);
        assert!(Layout::old_of(&ffmpeg).exists());
        assert!(Layout::bad_of(&ffmpeg).exists());
        assert!(!Layout::bad_of(&layout.part(&both[1])).exists());
    }

    #[test]
    fn marking_a_record_removes_a_stale_old_exe_beside_it() {
        // Arrange: an old exe that outlived an earlier update's tries
        let (_dir, layout) = install_with(&["streamloop.exe", "streamloop.exe.old", "_update/staged.json"]);
        let record = LandedRecord { to: "3.3.1".into(), ..Default::default() };

        // Act
        mark_undo_failed(&layout, &record);

        // Assert
        assert!(!layout.exe_old.exists());
        assert!(layout.exe.exists());
        assert!(update_files::undo_pending(&layout));
    }

    #[test]
    fn a_start_removes_the_old_exe_beside_a_marked_record_only_while_the_exe_is_there() {
        // Arrange: two installs with a marked record, one of them with its exe cut off
        let (_a, whole) = install_with(&["streamloop.exe", "streamloop.exe.old", "_update/staged.json"]);
        let (_b, cut_off) = install_with(&["streamloop.exe.old", "_update/staged.json"]);
        let marked = LandedRecord { to: "3.3.1".into(), undo_failed: true, ..Default::default() };
        marked.write(&whole.landed).unwrap();
        marked.write(&cut_off.landed).unwrap();

        // Act
        remove_stale_update_files(&whole);
        remove_stale_update_files(&cut_off);

        // Assert
        assert!(!whole.exe_old.exists());
        assert!(cut_off.exe_old.exists(), "the only copy of the exe stays");
    }

    #[test]
    fn a_quit_is_refused_while_a_hand_over_runs_and_begins_once_a_try_has_failed() {
        // Arrange
        let gate = LandingGate::default();
        assert!(gate.begin_handover());

        // Act
        let during = gate.begin_quit();
        gate.end_handover();
        let after = gate.begin_quit();

        // Assert
        assert!(!during);
        assert!(after);
    }

    #[test]
    fn no_hand_over_begins_once_a_quit_has_begun() {
        // Arrange
        let gate = LandingGate::default();
        assert!(gate.begin_quit());

        // Act
        let begun = gate.begin_handover();

        // Assert
        assert!(!begun);
        assert!(!gate.handing_over());
    }

    #[test]
    fn old_stays_when_streamloop_exe_is_missing() {
        // Arrange: an update cut off between its two renames, which START.bat puts back
        let (_dir, layout) = install_with(&["streamloop.exe.old"]);

        // Act
        remove_stale_update_files(&layout);

        // Assert
        assert!(layout.exe_old.exists());
    }
}
