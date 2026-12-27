//! The window of a `streamloop.exe` started outside an install: where to install, the install's progress, and what
//! went wrong. `Model` holds what the window decides; `InstallView` draws it and runs the install on a background
//! thread through the `Installer`.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use gpui::{
    App, AppContext, Bounds, Context, FontWeight, IntoElement, PathPromptOptions, Render, Window,
    WindowBounds, WindowOptions, div, prelude::*, px, relative, rgb, size,
};
use gpui_kit::component::{button::{Button, ButtonVariants}, label::Label, switch::Switch};
use streamloop_common::{paths::Layout, procs};
use streamloop_install::{
    cli::progress_line,
    install::{InstallError, InstallRequest, Installed, Step},
};

use crate::{
    start::system_tool,
    theme::{self, BG, ERROR_TEXT, FONT, MUTED, TEXT},
    widgets::{FocusHome, PAGE_LINE_HEIGHT, btn},
};

pub const TITLE: &str = "Install StreamLoop";
pub const BLURB: &str = "StreamLoop streams a YouTube playlist to your Twitch channel, day and night.";
pub const INSTALL_IN: &str = "Install in";
pub const CHANGE: &str = "Change...";
pub const AUTOSTART_LABEL: &str = "Start StreamLoop when I sign in to Windows";
pub const INSTALL: &str = "Install";
pub const CANCEL: &str = "Cancel";
pub const INSTALL_OVER: &str = "Install over it";
pub const OPEN_STREAMLOOP: &str = "Open StreamLoop";
pub const STOPS_WHILE_INSTALLING: &str = "StreamLoop stops while it installs and starts again after.";
pub const INSTALLING: &str = "Installing StreamLoop...";
pub const TRY_AGAIN: &str = "Try again";
pub const SHOW_DETAILS: &str = "Show details";
pub const CLOSE: &str = "Close";
pub const NOT_STARTED: &str = "StreamLoop is installed, but it did not start. Start it from the Start menu.";
pub const PICK_A_FOLDER: &str = "Pick a folder to install in.";
pub const CLOSE_REFUSED: &str = "StreamLoop is installing. It closes by itself when it is done.";

/// "StreamLoop OLD is installed on this PC. Install NEW over it? ..." with `installed` empty when nothing could
/// tell the version.
pub fn over_text(installed: &str, new: &str) -> String {
    let which = if installed.is_empty() { "An older StreamLoop".to_string() } else { format!("StreamLoop {installed}") };
    format!("{which} is installed on this PC. Install {new} over it? Your settings, sign-ins and videos stay.")
}

/// What the window needs from the machine, so tests answer instead.
pub trait Installer: Send + Sync {
    /// Runs the install, telling `progress` each step as it goes.
    fn install(&self, req: InstallRequest, progress: Box<dyn FnMut(Step) + Send>) -> Result<Installed, InstallError>;
    /// What an install would do with `dir`; see `streamloop_install::install::check_folder`.
    fn check_folder(&self, dir: &Path) -> Result<bool, InstallError>;
    /// Whether the StreamLoop installed in `root` runs.
    fn running(&self, root: &Path) -> bool;
    /// Starts the installed StreamLoop, as a double-click on its exe would.
    fn open_installed(&self, root: &Path);
    /// Opens the install's log.
    fn show_details(&self);
}

/// `streamloop.exe ui` outside an install: what the entry found and what to install with.
#[derive(Clone)]
pub struct InstallerOptions {
    pub own_version: String,
    pub self_exe: PathBuf,
    /// `%LOCALAPPDATA%\Programs\StreamLoop`; none when Windows does not say where.
    pub default_dir: Option<PathBuf>,
    /// An older install: its version (empty when unknown) and root.
    pub over: Option<(String, PathBuf)>,
    pub installer: Arc<dyn Installer>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Choosing,
    Installing,
    Failed(InstallError),
    /// Installed, and StreamLoop did not start.
    NotStarted,
    /// The window has done its work.
    Closed,
}

/// What the window decides, apart from how it looks.
pub struct Model {
    own_version: String,
    self_exe: PathBuf,
    over: Option<(String, PathBuf)>,
    folder: Option<PathBuf>,
    autostart: bool,
    /// A problem with the folder, shown next to it.
    folder_note: Option<String>,
    /// The StreamLoop in the folder runs, so the install quits it first.
    stops: bool,
    phase: Phase,
    progress_text: Option<String>,
    request: Option<InstallRequest>,
    /// A close was refused while installing.
    close_refused: bool,
}

impl Model {
    pub fn new(opts: &InstallerOptions) -> Model {
        let folder = opts.over.as_ref().map(|(_, root)| root.clone()).or_else(|| opts.default_dir.clone());
        let model = Model {
            own_version: opts.own_version.clone(),
            self_exe: opts.self_exe.clone(),
            over: opts.over.clone(),
            folder,
            autostart: true,
            folder_note: None,
            stops: false,
            phase: Phase::Choosing,
            progress_text: None,
            request: None,
            close_refused: false,
        };
        model
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    pub fn autostart(&self) -> bool {
        self.autostart
    }

    pub fn set_autostart(&mut self, on: bool) {
        self.autostart = on;
    }

    pub fn is_over(&self) -> bool {
        self.over.is_some()
    }

    pub fn folder_note(&self) -> Option<&str> {
        self.folder_note.as_deref()
    }

    pub fn stops(&self) -> bool {
        self.stops
    }

    /// The line of the Installing screen.
    pub fn installing_text(&self) -> &str {
        if self.stops && self.progress_text.is_none() { STOPS_WHILE_INSTALLING } else { self.progress_text.as_deref().unwrap_or(INSTALLING) }
    }

    /// Forgets whether the folder's StreamLoop runs; the folder to ask `running` about, when it holds an install.
    /// Asking can take a moment, so the window does it off its thread and answers with `stops_answer`.
    pub fn look_at_folder(&mut self, installer: &dyn Installer) -> Option<PathBuf> {
        self.stops = false;
        self.folder.clone().filter(|dir| installer.check_folder(dir) == Ok(true))
    }

    /// What `running` said of `dir`; ignored when the person has moved on to another folder meanwhile.
    pub fn stops_answer(&mut self, dir: &Path, running: bool) {
        if self.folder.as_deref() == Some(dir) {
            self.stops = running;
        }
    }

    /// The folder the person picked, to ask `running` about; none (the picker was cancelled) keeps the folder as
    /// it was.
    pub fn picked(&mut self, paths: Option<Vec<PathBuf>>, installer: &dyn Installer) -> Option<PathBuf> {
        let dir = paths.and_then(|p| p.into_iter().next())?;
        self.folder = Some(dir);
        self.folder_note = None;
        self.look_at_folder(installer)
    }

    /// The window's close button and Alt+F4: refused while the install runs, since ending the process then would
    /// leave the files half moved; the window says so instead.
    pub fn refuse_close(&mut self) -> bool {
        let installing = self.phase == Phase::Installing;
        self.close_refused = installing;
        installing
    }

    pub fn close_refused(&self) -> bool {
        self.close_refused
    }

    /// Install or Install over it: the request to run, or none when the folder is refused, which the window then
    /// says next to the folder.
    pub fn begin(&mut self, installer: &dyn Installer) -> Option<InstallRequest> {
        let Some(dir) = self.folder.clone() else {
            self.folder_note = Some(PICK_A_FOLDER.into());
            return None;
        };
        if let Err(refused) = installer.check_folder(&dir) {
            self.folder_note = Some(refused.user_text());
            return None;
        }
        // Over an install the choice of autostart stays as it was: the window does not ask.
        let autostart = self.autostart && self.over.is_none();
        let request = InstallRequest { dir, autostart, version: self.own_version.clone(), self_exe: self.self_exe.clone() };
        self.request = Some(request.clone());
        self.start();
        Some(request)
    }

    /// Try again: the same install once more.
    pub fn retry(&mut self) -> Option<InstallRequest> {
        let request = self.request.clone()?;
        self.start();
        Some(request)
    }

    fn start(&mut self) {
        self.folder_note = None;
        self.progress_text = None;
        self.phase = Phase::Installing;
    }

    pub fn step(&mut self, step: Step) {
        match step {
            Step::Downloading(p) => self.progress_text = Some(progress_line(p)),
            Step::Stopping => self.progress_text = Some(STOPS_WHILE_INSTALLING.into()),
        }
    }

    pub fn finished(&mut self, result: Result<Installed, InstallError>) {
        self.phase = match result {
            Ok(installed) if installed.started => Phase::Closed,
            Ok(_) => Phase::NotStarted,
            // Found before anything was written: the person picks another folder and presses Install again.
            Err(e) if e.is_about_the_folder() => {
                self.folder_note = Some(e.user_text());
                Phase::Choosing
            }
            Err(e) => Phase::Failed(e),
        };
    }

    pub fn cancel(&mut self) {
        self.phase = Phase::Closed;
    }
}

enum Msg {
    Step(Step),
    Done(Result<Installed, InstallError>),
}

pub struct InstallView {
    model: Model,
    installer: Arc<dyn Installer>,
    focus: FocusHome,
}

impl InstallView {
    pub fn new(opts: &InstallerOptions, window: &mut Window, cx: &mut Context<Self>) -> InstallView {
        let mut view = InstallView { model: Model::new(opts), installer: opts.installer.clone(), focus: FocusHome::new(window, cx) };
        view.look_at_folder(cx);
        view
    }

    /// Whether the folder's StreamLoop runs is asked on a background thread, and the window updates when it
    /// answers.
    fn look_at_folder(&mut self, cx: &mut Context<Self>) {
        let installer = self.installer.clone();
        let Some(dir) = self.model.look_at_folder(installer.as_ref()) else { return };
        let asked = dir.clone();
        let answer = cx.background_spawn(async move { installer.running(&asked) });
        cx.spawn(async move |this, cx| {
            let running = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.model.stops_answer(&dir, running);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    fn install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let installer = self.installer.clone();
        let request = self.model.begin(installer.as_ref());
        self.run(request, window, cx);
    }

    fn try_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let request = self.model.retry();
        self.run(request, window, cx);
    }

    /// The install on a background thread; its steps and its end come back through a channel.
    fn run(&mut self, request: Option<InstallRequest>, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        let Some(request) = request else { return };
        let (tx, rx) = async_channel::unbounded::<Msg>();
        let installer = self.installer.clone();
        cx.background_spawn(async move {
            let steps = tx.clone();
            let mut last = None;
            let on_step = move |step: Step| {
                // The line changes once per whole MB; a step that would not change it is not sent.
                let line = match step {
                    Step::Downloading(p) => Some(progress_line(p)),
                    Step::Stopping => None,
                };
                if line.is_some() && line == last {
                    return;
                }
                last = line;
                let _ = steps.send_blocking(Msg::Step(step));
            };
            let result = installer.install(request, Box::new(on_step));
            let _ = tx.send(Msg::Done(result)).await;
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(msg) = rx.recv().await {
                let done = matches!(msg, Msg::Done(_));
                let alive = this
                    .update_in(cx, |this, window, cx| this.apply(msg, window, cx))
                    .is_ok();
                if done || !alive {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply(&mut self, msg: Msg, window: &mut Window, cx: &mut Context<Self>) {
        match msg {
            Msg::Step(step) => self.model.step(step),
            Msg::Done(result) => self.model.finished(result),
        }
        self.close_if_done(window, cx);
        cx.notify();
    }

    fn close_if_done(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if *self.model.phase() == Phase::Closed {
            window.remove_window();
            cx.quit();
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model.cancel();
        self.close_if_done(window, cx);
    }

    fn open_installed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, root)) = self.model.over.clone() {
            self.installer.open_installed(&root);
        }
        self.cancel(window, cx);
    }

    fn change_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(paths)) = answer.await {
                let _ = this.update(cx, |this, cx| {
                    let installer = this.installer.clone();
                    if this.model.picked(paths, installer.as_ref()).is_some() {
                        this.look_at_folder(cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn heading(text: &str) -> impl IntoElement {
        Label::new(text.to_string())
            .text_size(px(26.))
            .line_height(relative(PAGE_LINE_HEIGHT))
            .font_weight(FontWeight::SEMIBOLD)
    }

    fn choosing(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let note = self.model.folder_note().map(|n| Label::new(n.to_string()).text_color(rgb(ERROR_TEXT)));
        let stops = self.model.stops().then(|| Label::new(STOPS_WHILE_INSTALLING).text_color(rgb(MUTED)));
        let page = div().flex().flex_col().gap_3();
        if self.model.is_over() {
            let over = self.model.over.clone().unwrap_or_default();
            return page
                .child(Self::heading(TITLE))
                .child(Label::new(over_text(&over.0, &self.model.own_version)))
                .children(note)
                .children(stops)
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .mt_2()
                        .child(btn(Button::new("install-over-btn").label(INSTALL_OVER).primary()).on_click(cx.listener(|this, _, window, cx| this.install(window, cx))))
                        .child(btn(Button::new("open-btn").label(OPEN_STREAMLOOP)).on_click(cx.listener(|this, _, window, cx| this.open_installed(window, cx)))),
                )
                .into_any_element();
        }
        let folder = self.model.folder().map_or_else(|| "-".to_string(), |d| d.display().to_string());
        let autostart = Switch::new("autostart-switch")
            .checked(self.model.autostart())
            .accessibility_label(AUTOSTART_LABEL)
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.model.set_autostart(*checked);
                cx.notify();
            }));
        page.child(Self::heading(TITLE))
            .child(Label::new(BLURB).text_color(rgb(MUTED)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .mt_2()
                    .child(Label::new(INSTALL_IN))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(Label::new(folder).flex_1().min_w_0())
                            .child(btn(Button::new("change-btn").label(CHANGE)).on_click(cx.listener(|this, _, window, cx| this.change_folder(window, cx)))),
                    )
                    .children(note),
            )
            .child(div().flex().items_center().gap_3().child(autostart).child(Label::new(AUTOSTART_LABEL)))
            .children(stops)
            .child(
                div()
                    .flex()
                    .gap_3()
                    .mt_2()
                    .child(btn(Button::new("install-btn").label(INSTALL).primary()).on_click(cx.listener(|this, _, window, cx| this.install(window, cx))))
                    .child(btn(Button::new("cancel-btn").label(CANCEL)).on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx)))),
            )
            .into_any_element()
    }

    fn failed(&self, error: &InstallError, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(Self::heading(TITLE))
            .child(Label::new(error.user_text()).text_color(rgb(ERROR_TEXT)))
            .child(
                div()
                    .flex()
                    .gap_3()
                    .mt_2()
                    .child(btn(Button::new("try-again-btn").label(TRY_AGAIN).primary()).on_click(cx.listener(|this, _, window, cx| this.try_again(window, cx))))
                    .child(btn(Button::new("cancel-btn").label(CANCEL)).on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx))))
                    .child(btn(Button::new("show-details-btn").label(SHOW_DETAILS)).on_click(cx.listener(|this, _, _, _| this.installer.show_details()))),
            )
            .into_any_element()
    }
}

impl Render for InstallView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.model.phase().clone() {
            Phase::Choosing => self.choosing(cx),
            Phase::Installing => div()
                .flex()
                .flex_col()
                .gap_3()
                .child(Self::heading(TITLE))
                .child(Label::new(self.model.installing_text().to_string()))
                .children(self.model.close_refused().then(|| Label::new(CLOSE_REFUSED).text_color(rgb(MUTED))))
                .into_any_element(),
            Phase::Failed(error) => self.failed(&error, cx),
            Phase::NotStarted => div()
                .flex()
                .flex_col()
                .gap_3()
                .child(Self::heading(TITLE))
                .child(Label::new(NOT_STARTED))
                .child(div().mt_2().child(btn(Button::new("close-btn").label(CLOSE).primary()).on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx)))))
                .into_any_element(),
            Phase::Closed => div().into_any_element(),
        };
        div().track_focus(self.focus.handle()).size_full().p_6().bg(rgb(BG)).text_color(rgb(TEXT)).font_family(FONT).child(body)
    }
}

/// The window, opened and run until it closes.
pub fn run(opts: InstallerOptions) {
    // One install window at a time: a second one could run a second install into the same folder.
    let Some(_lock) = streamloop_common::instance::claim_installer(streamloop_common::instance::INSTALLER_MUTEX) else {
        return;
    };
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx: &mut App| {
        gpui_kit::init(cx);
        theme::init(cx);
        open(cx, &opts);
        cx.activate(true);
    });
}

/// Opens the install window.
pub fn open(cx: &mut App, opts: &InstallerOptions) -> gpui::AnyWindowHandle {
    let bounds = Bounds::centered(None, size(px(600.), px(420.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        is_resizable: false,
        titlebar: Some(gpui::TitlebarOptions { title: Some("StreamLoop".into()), ..Default::default() }),
        ..Default::default()
    };
    let opts = opts.clone();
    let (handle, _) = gpui_kit::open_window(options, cx, move |window, cx| build_view(&opts, window, cx)).expect("open the install window");
    handle
}

/// The view, with the window's close refused while the install runs.
fn build_view(opts: &InstallerOptions, window: &mut Window, cx: &mut App) -> gpui::Entity<InstallView> {
    let view = cx.new(|cx| InstallView::new(opts, window, cx));
    let watched = view.clone();
    window.on_window_should_close(cx, move |_, cx| {
        let refused = watched.update(cx, |view, cx| {
            let refused = view.model.refuse_close();
            cx.notify();
            refused
        });
        if !refused {
            cx.quit();
        }
        !refused
    });
    view
}

/// Notepad on the install's log, by full path.
pub fn details_command(log: &Path) -> Command {
    let mut c = procs::command(system_tool("notepad.exe"));
    c.arg(log);
    c
}

/// Set on the exe this window or the entry starts: a start that carries it and finds no install around it shows
/// the window and never starts an install again, so two exes cannot start each other for ever.
pub const OPENED_BY_INSTALLER: &str = "STREAMLOOP_OPENED_BY_INSTALLER";

/// `ROOT\streamloop.exe` with no arguments and the marker.
pub fn open_command(root: &Path) -> Command {
    let mut c = procs::command(Layout::new(root).exe);
    c.env(OPENED_BY_INSTALLER, "1").stdout(Stdio::null()).stderr(Stdio::null());
    c
}

/// `ROOT\streamloop.exe` with no arguments, as a double-click starts it; a thread of its own reaps it.
pub fn open_exe(root: &Path) -> bool {
    match open_command(root).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
            true
        }
        Err(_) => false,
    }
}

/// `streamloop_install::install` with the release source and the Windows the install runs on, and the processes
/// the window starts.
pub struct RealInstaller;

impl Installer for RealInstaller {
    fn install(&self, req: InstallRequest, mut progress: Box<dyn FnMut(Step) + Send>) -> Result<Installed, InstallError> {
        let env = streamloop_install::install::RealEnv::for_install()?;
        let source = streamloop_install::source::from_env();
        streamloop_install::install::install(&req, source.as_ref(), &env, &mut |step| progress(step))
    }

    fn check_folder(&self, dir: &Path) -> Result<bool, InstallError> {
        streamloop_install::install::check_folder(dir)
    }

    fn running(&self, root: &Path) -> bool {
        streamloop_install::install::running(root)
    }

    fn open_installed(&self, root: &Path) {
        open_exe(root);
    }

    fn show_details(&self) {
        if let Ok(mut child) = details_command(&streamloop_install::install::default_log_path()).spawn() {
            std::thread::spawn(move || child.wait());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use gpui::{AnyWindowHandle, TestAppContext};
    use gpui_kit::test::TestWindowExt;
    use streamloop_install::install::Progress;

    use super::*;
    use crate::test_support::{focused_of, press, shows};

    const OLD_ROOT: &str = r"C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop";
    const DEFAULT: &str = r"C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop";

    /// An installer that does nothing to the machine: it answers what it is told to and records what it was asked.
    struct Fake {
        folder: Mutex<Result<bool, InstallError>>,
        runs: Mutex<bool>,
        results: Mutex<Vec<Result<Installed, InstallError>>>,
        requests: Mutex<Vec<InstallRequest>>,
        opened: Mutex<Vec<PathBuf>>,
        details: Mutex<u32>,
    }

    impl Fake {
        fn new(results: Vec<Result<Installed, InstallError>>) -> Arc<Fake> {
            Arc::new(Fake {
                folder: Mutex::new(Ok(false)),
                runs: Mutex::new(false),
                results: Mutex::new(results),
                requests: Mutex::new(vec![]),
                opened: Mutex::new(vec![]),
                details: Mutex::new(0),
            })
        }
    }

    impl Installer for Fake {
        fn install(&self, req: InstallRequest, mut progress: Box<dyn FnMut(Step) + Send>) -> Result<Installed, InstallError> {
            self.requests.lock().unwrap().push(req);
            progress(Step::Downloading(Progress { received: 0, total: 150 * 1024 * 1024 }));
            progress(Step::Downloading(Progress { received: 42 * 1024 * 1024, total: 150 * 1024 * 1024 }));
            self.results.lock().unwrap().remove(0)
        }

        fn check_folder(&self, _dir: &Path) -> Result<bool, InstallError> {
            self.folder.lock().unwrap().clone()
        }

        fn running(&self, _root: &Path) -> bool {
            *self.runs.lock().unwrap()
        }

        fn open_installed(&self, root: &Path) {
            self.opened.lock().unwrap().push(root.to_path_buf());
        }

        fn show_details(&self) {
            *self.details.lock().unwrap() += 1;
        }
    }

    fn started() -> Result<Installed, InstallError> {
        Ok(Installed { root: PathBuf::from(DEFAULT), started: true })
    }

    fn options(fake: &Arc<Fake>, over: Option<&str>) -> InstallerOptions {
        InstallerOptions {
            own_version: "3.3.0".into(),
            self_exe: PathBuf::from(r"C:\Users\Åsa Öberg\Downloads\streamloop-v3.3.0.exe"),
            default_dir: Some(PathBuf::from(DEFAULT)),
            over: over.map(|v| (v.to_string(), PathBuf::from(OLD_ROOT))),
            installer: fake.clone(),
        }
    }

    fn open_window(cx: &mut TestAppContext, opts: &InstallerOptions) -> (gpui::Entity<InstallView>, AnyWindowHandle) {
        cx.update(gpui_kit::init);
        cx.update(crate::theme::init);
        let opts = opts.clone();
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| build_view(&opts, window, cx)).unwrap()
        });
        cx.run_until_parked();
        (view, handle)
    }

    fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// The labels of those of `ids` that the window shows, in the order given.
    fn buttons(cx: &mut TestAppContext, window: AnyWindowHandle, ids: &[&'static str]) -> Vec<String> {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            ids.iter().filter_map(|id| window.try_find(*id).and_then(|e| e.label().map(str::to_string))).collect()
        })
        .unwrap()
    }

    fn phase(cx: &mut TestAppContext, view: &gpui::Entity<InstallView>) -> Phase {
        view.read_with(cx, |v, _| v.model().phase().clone())
    }

    #[gpui::test]
    fn the_window_shows_the_default_folder_and_autostart_ticked(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![]);

        // Act
        let (view, window) = open_window(cx, &options(&fake, None));

        // Assert
        for text in [TITLE, BLURB, INSTALL_IN, DEFAULT, AUTOSTART_LABEL] {
            assert!(shows(cx, window, text), "{text}");
        }
        assert_eq!(buttons(cx, window, &["change-btn", "install-btn", "cancel-btn"]), [CHANGE, INSTALL, CANCEL]);
        assert!(!shows(cx, window, STOPS_WHILE_INSTALLING));
        assert!(view.read_with(cx, |v, _| v.model().autostart()));
    }

    #[gpui::test]
    fn the_tab_key_walks_the_windows_controls_and_marks_the_one_it_is_on(cx: &mut TestAppContext) {
        // Arrange
        let ids = ["change-btn", "autostart-switch", "install-btn", "cancel-btn"];
        let fake = Fake::new(vec![]);
        let (_, window) = open_window(cx, &options(&fake, None));

        // Act
        let walked = ids.map(|_| {
            press(cx, window, &["tab"]);
            focused_of(cx, window, &ids)
        });

        // Assert
        assert_eq!(walked, ids.map(Some));
    }

    #[gpui::test]
    fn enter_and_space_press_the_focused_control(cx: &mut TestAppContext) {
        // Arrange: the first try fails, so the pressed Install button goes and Try again comes
        let fake = Fake::new(vec![Err(InstallError::DownloadStopped), started()]);
        let (view, window) = open_window(cx, &options(&fake, None));

        // Act
        press(cx, window, &["tab", "tab", "space", "tab", "enter"]);
        let after_install = phase(cx, &view);
        press(cx, window, &["tab", "space"]);

        // Assert
        assert_eq!(after_install, Phase::Failed(InstallError::DownloadStopped));
        assert_eq!(phase(cx, &view), Phase::Closed);
        let autostart: Vec<bool> = fake.requests.lock().unwrap().iter().map(|r| r.autostart).collect();
        assert_eq!(autostart, [false, false], "Space turned the switch off");
    }

    #[gpui::test]
    fn install_shows_progress_then_closes(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![started()]);
        let (view, window) = open_window(cx, &options(&fake, None));
        let mut seen = vec![];

        // Act
        click(cx, window, "install-btn");
        seen.push(view.read_with(cx, |v, _| v.model().installing_text().to_string()));
        let now = phase(cx, &view);

        // Assert
        assert_eq!(seen, ["Installing StreamLoop... Downloading 42 of 150 MB."]);
        assert_eq!(now, Phase::Closed);
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!((requests[0].dir.as_path(), requests[0].autostart, requests[0].version.as_str()), (Path::new(DEFAULT), true, "3.3.0"));
    }

    /// A window whose install has begun and not ended, as while the parts download.
    fn installing(cx: &mut TestAppContext, fake: &Arc<Fake>) -> (gpui::Entity<InstallView>, AnyWindowHandle) {
        let (view, window) = open_window(cx, &options(fake, None));
        let installer: Arc<dyn Installer> = fake.clone();
        view.update(cx, |v, cx| {
            v.model.begin(installer.as_ref()).unwrap();
            v.model.step(Step::Downloading(Progress { received: 42 * 1024 * 1024, total: 150 * 1024 * 1024 }));
            cx.notify();
        });
        cx.run_until_parked();
        (view, window)
    }

    #[gpui::test]
    fn the_window_paints_the_downloaded_megabytes_while_the_install_runs(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![]);

        // Act
        let (view, window) = installing(cx, &fake);

        // Assert
        assert_eq!(phase(cx, &view), Phase::Installing);
        assert!(shows(cx, window, "Installing StreamLoop... Downloading 42 of 150 MB."));
    }

    #[gpui::test]
    fn closing_the_window_is_refused_while_installing_and_says_why(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![]);
        let (view, window) = installing(cx, &fake);
        assert!(!shows(cx, window, CLOSE_REFUSED));

        // Act
        crate::test_support::close(cx, window);

        // Assert
        assert_eq!(phase(cx, &view), Phase::Installing, "the window is still there and the install goes on");
        assert!(shows(cx, window, CLOSE_REFUSED));
        assert_eq!(CLOSE_REFUSED, "StreamLoop is installing. It closes by itself when it is done.");
    }

    #[test]
    fn a_close_is_refused_only_while_installing() {
        // Arrange
        let fake = Fake::new(vec![]);
        let mut model = Model::new(&options(&fake, None));
        let before = model.refuse_close();
        model.begin(fake.as_ref()).unwrap();

        // Act
        let during = model.refuse_close();
        model.finished(Err(InstallError::DownloadStopped));
        let after = model.refuse_close();

        // Assert
        assert_eq!((before, during, after), (false, true, false));
    }

    #[gpui::test]
    fn the_stop_note_arrives_when_the_background_check_answers(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![]);
        *fake.runs.lock().unwrap() = true;
        *fake.folder.lock().unwrap() = Ok(true);
        let (view, _) = open_window(cx, &options(&fake, None));

        // Act
        cx.run_until_parked();

        // Assert
        assert!(view.read_with(cx, |v, _| v.model().stops()));
    }

    #[test]
    fn a_slow_answer_about_an_earlier_folder_is_ignored() {
        // Arrange
        let fake = Fake::new(vec![]);
        let mut model = Model::new(&options(&fake, None));
        model.picked(Some(vec![PathBuf::from(r"D:\Other")]), fake.as_ref());

        // Act
        model.stops_answer(Path::new(DEFAULT), true);

        // Assert
        assert!(!model.stops());
    }

    #[test]
    fn the_installing_line_follows_the_progress_and_the_stop_of_a_running_install() {
        // Arrange
        let fake = Fake::new(vec![]);
        let mut model = Model::new(&options(&fake, None));
        model.begin(fake.as_ref()).unwrap();
        let before = model.installing_text().to_string();

        // Act
        model.step(Step::Stopping);
        let stopping = model.installing_text().to_string();
        model.step(Step::Downloading(Progress { received: 7 * 1024 * 1024, total: 100 * 1024 * 1024 }));

        // Assert
        assert_eq!(before, "Installing StreamLoop...");
        assert_eq!(stopping, STOPS_WHILE_INSTALLING);
        assert_eq!(model.installing_text(), "Installing StreamLoop... Downloading 7 of 100 MB.");
    }

    #[gpui::test]
    fn each_install_error_shows_its_text_with_try_again(cx: &mut TestAppContext) {
        for error in [
            InstallError::DownloadStopped,
            InstallError::NotWhatReleaseLists,
            InstallError::CannotWrite,
            InstallError::DiskFull { drive: "D:".into() },
            InstallError::NotStopped("Quit it from its tray icon.".into()),
            InstallError::NotInApps,
            InstallError::NoStartMenuLink,
            InstallError::NoAutostart,
            InstallError::NoStartMenu,
        ] {
            // Arrange
            let fake = Fake::new(vec![Err(error.clone())]);
            let (view, window) = open_window(cx, &options(&fake, None));

            // Act
            click(cx, window, "install-btn");

            // Assert
            assert_eq!(phase(cx, &view), Phase::Failed(error.clone()));
            assert!(shows(cx, window, &error.user_text()));
            assert!(error.user_text().starts_with("StreamLoop could not be installed: "));
            assert_eq!(buttons(cx, window, &["try-again-btn", "cancel-btn", "show-details-btn"]), [TRY_AGAIN, CANCEL, SHOW_DETAILS]);
        }
    }

    #[gpui::test]
    fn try_again_runs_the_install_again(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![Err(InstallError::DownloadStopped), started()]);
        let (view, window) = open_window(cx, &options(&fake, None));
        click(cx, window, "install-btn");

        // Act
        click(cx, window, "try-again-btn");

        // Assert
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].dir, requests[1].dir);
        assert_eq!(phase(cx, &view), Phase::Closed);
    }

    #[gpui::test]
    fn show_details_opens_the_log_through_the_installer(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![Err(InstallError::CannotWrite)]);
        let (_, window) = open_window(cx, &options(&fake, None));
        click(cx, window, "install-btn");

        // Act
        click(cx, window, "show-details-btn");

        // Assert
        assert_eq!(*fake.details.lock().unwrap(), 1);
    }

    #[gpui::test]
    fn a_folder_with_files_is_refused_before_install_starts(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![]);
        *fake.folder.lock().unwrap() = Err(InstallError::FolderNotEmpty);
        let (view, window) = open_window(cx, &options(&fake, None));

        // Act
        click(cx, window, "install-btn");

        // Assert
        assert_eq!(phase(cx, &view), Phase::Choosing);
        assert!(shows(cx, window, "That folder already has files in it. Pick an empty folder or a new one."));
        assert!(fake.requests.lock().unwrap().is_empty(), "the install never started");
    }

    #[gpui::test]
    fn a_folder_the_install_refuses_by_where_it_is_shows_next_to_the_folder(cx: &mut TestAppContext) {
        for error in [InstallError::NetworkFolder, InstallError::UsersOwnFolder, InstallError::LinkedFolder] {
            // Arrange
            let fake = Fake::new(vec![Err(error.clone())]);
            let (view, window) = open_window(cx, &options(&fake, None));

            // Act
            click(cx, window, "install-btn");

            // Assert
            assert_eq!(phase(cx, &view), Phase::Choosing, "{error:?}");
            assert!(shows(cx, window, &error.user_text()));
            assert_eq!(buttons(cx, window, &["install-btn"]), [INSTALL], "Install can be pressed again");
        }
    }

    #[gpui::test]
    fn free_space_found_by_the_install_shows_next_to_the_folder(cx: &mut TestAppContext) {
        // Arrange
        let error = InstallError::NoSpace { drive: "C:".into(), needed_mb: 220 };
        let fake = Fake::new(vec![Err(error.clone())]);
        let (view, window) = open_window(cx, &options(&fake, None));

        // Act
        click(cx, window, "install-btn");

        // Assert
        assert_eq!(phase(cx, &view), Phase::Choosing);
        assert!(shows(cx, window, &error.user_text()));
        assert_eq!(buttons(cx, window, &["install-btn"]), [INSTALL], "Install can be pressed again");
    }

    #[gpui::test]
    fn an_install_that_did_not_start_says_so_and_closes_on_close(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![Ok(Installed { root: PathBuf::from(DEFAULT), started: false })]);
        let (view, window) = open_window(cx, &options(&fake, None));

        // Act
        click(cx, window, "install-btn");

        // Assert
        assert_eq!(phase(cx, &view), Phase::NotStarted);
        assert!(shows(cx, window, NOT_STARTED));
        click(cx, window, "close-btn");
        assert_eq!(phase(cx, &view), Phase::Closed);
    }

    #[gpui::test]
    fn the_over_variant_names_both_versions(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![started()]);
        *fake.runs.lock().unwrap() = true;
        *fake.folder.lock().unwrap() = Ok(true);

        // Act
        let (view, window) = open_window(cx, &options(&fake, Some("3.2.2")));

        // Assert
        assert!(shows(cx, window, "StreamLoop 3.2.2 is installed on this PC. Install 3.3.0 over it? Your settings, sign-ins and videos stay."));
        assert!(shows(cx, window, STOPS_WHILE_INSTALLING));
        assert_eq!(buttons(cx, window, &["install-over-btn", "open-btn"]), [INSTALL_OVER, OPEN_STREAMLOOP]);
        assert_eq!(buttons(cx, window, &["change-btn"]), Vec::<String>::new());
        click(cx, window, "install-over-btn");
        let requests = fake.requests.lock().unwrap();
        assert_eq!((requests[0].dir.as_path(), requests[0].autostart), (Path::new(OLD_ROOT), false));
        assert_eq!(phase(cx, &view), Phase::Closed);
    }

    #[gpui::test]
    fn the_over_variant_leaves_out_the_stop_note_when_that_install_is_not_running(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![]);
        *fake.folder.lock().unwrap() = Ok(true);

        // Act
        let (_, window) = open_window(cx, &options(&fake, Some("3.2.2")));

        // Assert
        assert!(!shows(cx, window, STOPS_WHILE_INSTALLING));
    }

    #[gpui::test]
    fn open_streamloop_starts_the_installed_one_and_closes(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(vec![]);
        let (view, window) = open_window(cx, &options(&fake, Some("")));
        assert!(shows(cx, window, "An older StreamLoop is installed on this PC. Install 3.3.0 over it? Your settings, sign-ins and videos stay."));

        // Act
        click(cx, window, "open-btn");

        // Assert
        assert_eq!(*fake.opened.lock().unwrap(), vec![PathBuf::from(OLD_ROOT)]);
        assert_eq!(phase(cx, &view), Phase::Closed);
        cx.executor().advance_clock(Duration::from_secs(1));
    }

    #[test]
    fn a_picked_folder_replaces_the_folder_and_a_cancelled_pick_keeps_it() {
        // Arrange
        let fake = Fake::new(vec![]);
        *fake.runs.lock().unwrap() = true;
        *fake.folder.lock().unwrap() = Ok(true);
        let mut model = Model::new(&options(&fake, None));

        // Act
        model.picked(None, fake.as_ref());
        let kept = model.folder().map(Path::to_path_buf);
        let to_ask = model.picked(Some(vec![PathBuf::from(r"D:\Stream Loop")]), fake.as_ref());
        model.stops_answer(Path::new(r"D:\Stream Loop"), true);

        // Assert
        assert_eq!(kept, Some(PathBuf::from(DEFAULT)));
        assert_eq!(model.folder(), Some(Path::new(r"D:\Stream Loop")));
        assert_eq!(to_ask, Some(PathBuf::from(r"D:\Stream Loop")), "a folder that holds an install is asked about");
        assert!(model.stops(), "a picked folder that holds a running install says it stops");
    }

    #[test]
    fn the_installed_exe_is_started_with_the_marker_that_stops_a_loop() {
        // Act
        let command = open_command(Path::new(r"C:\SL"));

        // Assert
        let marker = command.get_envs().find(|(k, _)| *k == OPENED_BY_INSTALLER).and_then(|(_, v)| v);
        assert_eq!(marker.map(|v| v.to_string_lossy().into_owned()), Some("1".to_string()));
        assert!(command.get_program().to_string_lossy().ends_with(r"streamloop.exe"));
    }

    #[test]
    fn show_details_is_notepad_on_the_log_by_full_path() {
        // Act
        let command = details_command(Path::new(r"C:\Temp\streamloop-install.log"));

        // Assert
        let program = command.get_program().to_string_lossy().into_owned();
        assert!(Path::new(&program).is_absolute() && program.ends_with("notepad.exe"), "{program}");
        assert_eq!(command.get_args().collect::<Vec<_>>(), [r"C:\Temp\streamloop-install.log"]);
    }
}
