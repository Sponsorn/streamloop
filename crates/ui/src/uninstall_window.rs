//! The dialog of `streamloop.exe uninstall`, which Settings, Apps runs: whether to remove StreamLoop, and whether
//! the settings and sign-ins go too. `Model` holds what the dialog decides; `UninstallView` draws it and runs the
//! uninstall on a background thread through the `Uninstaller`.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui::{
    App, AppContext, Bounds, Context, FontWeight, IntoElement, Render, Window, WindowBounds,
    WindowOptions, div, prelude::*, px, relative, rgb, size,
};
use gpui_kit::component::{
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    label::Label,
};

use crate::{
    theme::{self, BG, ERROR_TEXT, FONT, MUTED, TEXT},
    widgets::{FocusHome, PAGE_LINE_HEIGHT, btn},
};

pub const TITLE: &str = "Remove StreamLoop?";
pub const DETAIL: &str =
    "The stream stops, and StreamLoop and the videos it keeps ready are removed from this PC.";
pub const REMOVE_SETTINGS: &str = "Also remove my settings and sign-ins";
pub const REMOVE: &str = "Remove";
pub const CANCEL: &str = "Cancel";
pub const CLOSE: &str = "Close";
pub const REMOVING: &str = "Removing StreamLoop...";
pub const CLOSE_REFUSED: &str =
    "StreamLoop is being removed. This window closes by itself when it is done.";

/// What the dialog needs from the machine, so tests answer instead.
pub trait Uninstaller: Send + Sync {
    /// Whether `root` holds an install the uninstall may remove; the plain reason when it does not.
    fn check(&self, root: &Path) -> Result<(), String>;
    /// Quits StreamLoop, takes it out of Windows and hands its files to the copy that removes them; the plain
    /// reason when it could not.
    fn uninstall(&self, root: &Path, keep_settings: bool) -> Result<(), String>;
}

/// `streamloop.exe uninstall`: the install to remove and what removes it.
#[derive(Clone)]
pub struct UninstallerOptions {
    pub root: PathBuf,
    pub uninstaller: Arc<dyn Uninstaller>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Asking,
    Removing,
    /// The plain reason, shown with Close.
    Failed(String),
    /// The dialog has done its work.
    Closed,
}

/// What the dialog decides, apart from how it looks.
pub struct Model {
    remove_settings: bool,
    phase: Phase,
    close_refused: bool,
}

impl Model {
    /// The dialog for an install `check` found removable, or its reason when it found none.
    pub fn new(check: Result<(), String>) -> Model {
        Model {
            remove_settings: false,
            phase: match check {
                Ok(()) => Phase::Asking,
                Err(reason) => Phase::Failed(reason),
            },
            close_refused: false,
        }
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn remove_settings(&self) -> bool {
        self.remove_settings
    }

    pub fn set_remove_settings(&mut self, on: bool) {
        self.remove_settings = on;
    }

    /// Remove: whether the settings stay, for the uninstall to run with; none once it runs or after it.
    pub fn begin(&mut self) -> Option<bool> {
        if self.phase != Phase::Asking {
            return None;
        }
        self.phase = Phase::Removing;
        Some(!self.remove_settings)
    }

    pub fn finished(&mut self, result: Result<(), String>) {
        self.close_refused = false;
        self.phase = match result {
            Ok(()) => Phase::Closed,
            Err(reason) => Phase::Failed(reason),
        };
    }

    /// Cancel, and Close after a failure.
    pub fn cancel(&mut self) {
        self.phase = Phase::Closed;
    }

    /// The close button and Alt+F4: refused while the uninstall runs, since ending the process then could leave
    /// StreamLoop quit and still in Settings, Apps.
    pub fn refuse_close(&mut self) -> bool {
        let removing = self.phase == Phase::Removing;
        self.close_refused = removing;
        removing
    }

    pub fn close_refused(&self) -> bool {
        self.close_refused
    }
}

pub struct UninstallView {
    model: Model,
    root: PathBuf,
    uninstaller: Arc<dyn Uninstaller>,
    focus: FocusHome,
}

impl UninstallView {
    pub fn new(
        opts: &UninstallerOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> UninstallView {
        let check = opts.uninstaller.check(&opts.root);
        UninstallView {
            model: Model::new(check),
            root: opts.root.clone(),
            uninstaller: opts.uninstaller.clone(),
            focus: FocusHome::new(window, cx),
        }
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    /// The uninstall on a background thread; the dialog shows Removing until it ends.
    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(keep_settings) = self.model.begin() else {
            return;
        };
        cx.notify();
        let (uninstaller, root) = (self.uninstaller.clone(), self.root.clone());
        let result = cx.background_spawn(async move { uninstaller.uninstall(&root, keep_settings) });
        cx.spawn_in(window, async move |this, cx| {
            let result = result.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.model.finished(result);
                this.close_if_done(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model.cancel();
        self.close_if_done(window, cx);
    }

    fn close_if_done(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if *self.model.phase() == Phase::Closed {
            window.remove_window();
            cx.quit();
        }
    }

    fn heading(text: &str) -> impl IntoElement {
        Label::new(text.to_string())
            .text_size(px(26.))
            .line_height(relative(PAGE_LINE_HEIGHT))
            .font_weight(FontWeight::SEMIBOLD)
    }

    fn asking(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let remove_settings = Checkbox::new("remove-settings-checkbox")
            .checked(self.model.remove_settings())
            .label(REMOVE_SETTINGS)
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.model.set_remove_settings(*checked);
                cx.notify();
            }));
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(Self::heading(TITLE))
            .child(Label::new(DETAIL))
            .child(div().mt_2().child(remove_settings))
            .child(
                div()
                    .flex()
                    .gap_3()
                    .mt_2()
                    .child(
                        btn(Button::new("remove-btn").label(REMOVE).danger())
                            .on_click(cx.listener(|this, _, window, cx| this.remove(window, cx))),
                    )
                    .child(
                        btn(Button::new("cancel-btn").label(CANCEL))
                            .on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx))),
                    ),
            )
            .into_any_element()
    }

    fn failed(&self, reason: &str, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(Label::new(reason.to_string()).text_color(rgb(ERROR_TEXT)))
            .child(
                div().mt_2().child(
                    btn(Button::new("close-btn").label(CLOSE).primary())
                        .on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx))),
                ),
            )
            .into_any_element()
    }
}

impl Render for UninstallView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.model.phase().clone() {
            Phase::Asking => self.asking(cx),
            Phase::Removing => div()
                .flex()
                .flex_col()
                .gap_3()
                .child(Self::heading(TITLE))
                .child(Label::new(REMOVING))
                .children(
                    self.model
                        .close_refused()
                        .then(|| Label::new(CLOSE_REFUSED).text_color(rgb(MUTED))),
                )
                .into_any_element(),
            Phase::Failed(reason) => self.failed(&reason, cx),
            Phase::Closed => div().into_any_element(),
        };
        div()
            .track_focus(self.focus.handle())
            .size_full()
            .p_6()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family(FONT)
            .child(body)
    }
}

/// The uninstaller of `opts`, noting when an uninstall worked: the copy that removes the files then runs.
struct Watched {
    inner: Arc<dyn Uninstaller>,
    ran: Arc<AtomicBool>,
}

impl Uninstaller for Watched {
    fn check(&self, root: &Path) -> Result<(), String> {
        self.inner.check(root)
    }

    fn uninstall(&self, root: &Path, keep_settings: bool) -> Result<(), String> {
        let result = self.inner.uninstall(root, keep_settings);
        if result.is_ok() {
            self.ran.store(true, Ordering::SeqCst);
        }
        result
    }
}

/// `opts` with its uninstaller watched, and the flag that turns true once the copy runs.
fn watched(opts: &UninstallerOptions) -> (UninstallerOptions, Arc<AtomicBool>) {
    let ran = Arc::new(AtomicBool::new(false));
    let uninstaller = Arc::new(Watched { inner: opts.uninstaller.clone(), ran: ran.clone() });
    (UninstallerOptions { root: opts.root.clone(), uninstaller }, ran)
}

/// The dialog, opened and run until it closes: whether the copy that removes the files runs, which is false after
/// Cancel and after a failure.
pub fn run(opts: UninstallerOptions) -> bool {
    let (opts, ran) = watched(&opts);
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            theme::init(cx);
            open(cx, &opts);
            cx.activate(true);
        });
    ran.load(Ordering::SeqCst)
}

pub fn open(cx: &mut App, opts: &UninstallerOptions) -> gpui::AnyWindowHandle {
    let bounds = Bounds::centered(None, size(px(560.), px(300.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        is_resizable: false,
        titlebar: Some(gpui::TitlebarOptions {
            title: Some("StreamLoop".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opts = opts.clone();
    let (handle, _) =
        gpui_kit::open_window(options, cx, move |window, cx| build_view(&opts, window, cx))
            .expect("open the uninstall dialog");
    handle
}

/// The view, with the window's close refused while the uninstall runs.
fn build_view(
    opts: &UninstallerOptions,
    window: &mut Window,
    cx: &mut App,
) -> gpui::Entity<UninstallView> {
    let view = cx.new(|cx| UninstallView::new(opts, window, cx));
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

/// `streamloop_install::uninstall` on the Windows it runs on.
pub struct RealUninstaller;

impl Uninstaller for RealUninstaller {
    fn check(&self, root: &Path) -> Result<(), String> {
        streamloop_install::uninstall::check(root)
    }

    fn uninstall(&self, root: &Path, keep_settings: bool) -> Result<(), String> {
        let targets = streamloop_install::registration::Targets::from_env()
            .map_err(|_| streamloop_install::uninstall::NO_START_MENU.to_string())?;
        streamloop_install::uninstall::uninstall(
            root,
            keep_settings,
            &targets,
            &streamloop_install::uninstall::quit_streamloop,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use gpui::{AnyWindowHandle, TestAppContext};
    use gpui_kit::test::TestWindowExt;

    use super::*;
    use crate::test_support::{close, focused_of, press, shows};

    const ROOT: &str = r"C:\Users\Åsa Öberg\AppData\Local\Programs\StreamLoop";
    const DID_NOT_STOP: &str = "StreamLoop could not be removed: it did not stop. An update is running. Try again when it is done.";

    /// An uninstaller that does nothing to the machine: it answers what it is told to and records each call.
    struct Fake {
        check: Result<(), String>,
        answer: Mutex<Result<(), String>>,
        calls: Mutex<Vec<(PathBuf, bool)>>,
    }

    impl Fake {
        fn new(check: Result<(), String>, answer: Result<(), String>) -> Arc<Fake> {
            Arc::new(Fake {
                check,
                answer: Mutex::new(answer),
                calls: Mutex::new(vec![]),
            })
        }

        fn calls(&self) -> Vec<(PathBuf, bool)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Uninstaller for Fake {
        fn check(&self, _root: &Path) -> Result<(), String> {
            self.check.clone()
        }

        fn uninstall(&self, root: &Path, keep_settings: bool) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push((root.to_path_buf(), keep_settings));
            self.answer.lock().unwrap().clone()
        }
    }

    fn options(fake: &Arc<Fake>) -> UninstallerOptions {
        UninstallerOptions {
            root: PathBuf::from(ROOT),
            uninstaller: fake.clone(),
        }
    }

    fn open_dialog(
        cx: &mut TestAppContext,
        fake: &Arc<Fake>,
    ) -> (gpui::Entity<UninstallView>, AnyWindowHandle) {
        open_with(cx, options(fake))
    }

    fn open_with(
        cx: &mut TestAppContext,
        opts: UninstallerOptions,
    ) -> (gpui::Entity<UninstallView>, AnyWindowHandle) {
        cx.update(gpui_kit::init);
        cx.update(crate::theme::init);
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                build_view(&opts, window, cx)
            })
            .unwrap()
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

    fn buttons(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        ids: &[&'static str],
    ) -> Vec<String> {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            ids.iter()
                .filter_map(|id| window.try_find(*id).and_then(|e| e.label().map(str::to_string)))
                .collect()
        })
        .unwrap()
    }

    /// The box's label and whether it is ticked, when the dialog shows it.
    fn checkbox(cx: &mut TestAppContext, window: AnyWindowHandle) -> Option<(String, Option<bool>)> {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window
                .try_find("remove-settings-checkbox")
                .map(|e| (e.label().unwrap_or_default().to_string(), e.checked()))
        })
        .unwrap()
    }

    fn phase(cx: &mut TestAppContext, view: &gpui::Entity<UninstallView>) -> Phase {
        view.read_with(cx, |v, _| v.model().phase().clone())
    }

    #[gpui::test]
    fn the_dialog_asks_with_the_box_unticked(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(Ok(()), Ok(()));

        // Act
        let (view, window) = open_dialog(cx, &fake);

        // Assert
        for text in [TITLE, DETAIL] {
            assert!(shows(cx, window, text), "{text}");
        }
        assert_eq!(
            checkbox(cx, window),
            Some((REMOVE_SETTINGS.to_string(), Some(false)))
        );
        assert_eq!(
            buttons(cx, window, &["remove-btn", "cancel-btn"]),
            [REMOVE, CANCEL]
        );
        assert!(!view.read_with(cx, |v, _| v.model().remove_settings()));
        assert_eq!(TITLE, "Remove StreamLoop?");
        assert_eq!(
            DETAIL,
            "The stream stops, and StreamLoop and the videos it keeps ready are removed from this PC."
        );
        assert_eq!(REMOVE_SETTINGS, "Also remove my settings and sign-ins");
    }

    #[gpui::test]
    fn the_dialog_sends_nothing_on_cancel(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(Ok(()), Ok(()));
        let (view, window) = open_dialog(cx, &fake);

        // Act
        click(cx, window, "cancel-btn");

        // Assert
        assert!(fake.calls().is_empty(), "Cancel sends nothing");
        assert_eq!(phase(cx, &view), Phase::Closed);
    }

    #[gpui::test]
    fn the_tab_key_walks_the_dialogs_controls_and_marks_the_one_it_is_on(cx: &mut TestAppContext) {
        // Arrange
        let ids = ["remove-settings-checkbox", "remove-btn", "cancel-btn"];
        let fake = Fake::new(Ok(()), Ok(()));
        let (_, window) = open_dialog(cx, &fake);

        // Act
        let walked: Vec<_> = (0..4)
            .map(|_| {
                press(cx, window, &["tab"]);
                focused_of(cx, window, &ids)
            })
            .collect();
        press(cx, window, &["shift-tab"]);
        let back = focused_of(cx, window, &ids);

        // Assert
        assert_eq!(walked, [Some(ids[0]), Some(ids[1]), Some(ids[2]), Some(ids[0])]);
        assert_eq!(back, Some(ids[2]));
    }

    #[gpui::test]
    fn enter_and_space_press_the_focused_control(cx: &mut TestAppContext) {
        for (keys, calls) in [
            (&["tab", "tab", "enter"][..], vec![(PathBuf::from(ROOT), true)]),
            (&["tab", "space", "tab", "space"], vec![(PathBuf::from(ROOT), false)]),
            (&["tab", "tab", "tab", "enter"], vec![]),
        ] {
            // Arrange
            let fake = Fake::new(Ok(()), Ok(()));
            let (view, window) = open_dialog(cx, &fake);

            // Act
            press(cx, window, keys);

            // Assert
            assert_eq!(fake.calls(), calls, "{keys:?}");
            assert_eq!(phase(cx, &view), Phase::Closed, "{keys:?}");
        }
    }

    #[gpui::test]
    fn the_keyboard_still_works_after_the_pressed_button_is_gone(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(Ok(()), Err(DID_NOT_STOP.to_string()));
        let (view, window) = open_dialog(cx, &fake);

        // Act
        press(cx, window, &["tab", "tab", "enter"]);
        let failed = phase(cx, &view);
        press(cx, window, &["tab", "enter"]);

        // Assert
        assert_eq!(failed, Phase::Failed(DID_NOT_STOP.to_string()));
        assert_eq!(phase(cx, &view), Phase::Closed, "Tab found Close and Enter pressed it");
    }

    #[gpui::test]
    fn remove_keeps_the_settings_and_closes(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(Ok(()), Ok(()));
        let (view, window) = open_dialog(cx, &fake);

        // Act
        click(cx, window, "remove-btn");

        // Assert
        assert_eq!(fake.calls(), [(PathBuf::from(ROOT), true)]);
        assert_eq!(phase(cx, &view), Phase::Closed);
    }

    #[gpui::test]
    fn the_ticked_box_removes_the_settings_too(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(Ok(()), Ok(()));
        let (view, window) = open_dialog(cx, &fake);

        // Act
        click(cx, window, "remove-settings-checkbox");
        let ticked = view.read_with(cx, |v, _| v.model().remove_settings());
        let shown = checkbox(cx, window).and_then(|(_, checked)| checked);
        click(cx, window, "remove-btn");

        // Assert
        assert!(ticked);
        assert_eq!(shown, Some(true));
        assert_eq!(fake.calls(), [(PathBuf::from(ROOT), false)]);
    }

    #[gpui::test]
    fn a_failed_uninstall_shows_its_reason_with_close(cx: &mut TestAppContext) {
        // Arrange
        let fake = Fake::new(Ok(()), Err(DID_NOT_STOP.to_string()));
        let (view, window) = open_dialog(cx, &fake);

        // Act
        click(cx, window, "remove-btn");

        // Assert
        assert_eq!(phase(cx, &view), Phase::Failed(DID_NOT_STOP.to_string()));
        assert!(shows(cx, window, DID_NOT_STOP));
        assert_eq!(buttons(cx, window, &["close-btn", "remove-btn"]), [CLOSE]);
        click(cx, window, "close-btn");
        assert_eq!(phase(cx, &view), Phase::Closed);
        assert_eq!(fake.calls().len(), 1, "Close sends nothing more");
    }

    #[gpui::test]
    fn a_folder_that_is_no_install_opens_on_its_reason_and_offers_no_remove(
        cx: &mut TestAppContext,
    ) {
        // Arrange
        let reason = format!(
            "StreamLoop could not be removed: {ROOT} does not hold a StreamLoop install. Nothing was changed."
        );
        let fake = Fake::new(Err(reason.clone()), Ok(()));

        // Act
        let (view, window) = open_dialog(cx, &fake);

        // Assert
        assert_eq!(phase(cx, &view), Phase::Failed(reason.clone()));
        assert!(shows(cx, window, &reason));
        assert_eq!(buttons(cx, window, &["remove-btn", "close-btn"]), [CLOSE]);
        assert!(fake.calls().is_empty());
    }

    #[gpui::test]
    fn the_dialog_tells_that_the_copy_runs_only_after_remove_worked(cx: &mut TestAppContext) {
        for (answer, button, copy_runs) in [
            (Ok(()), "remove-btn", true),
            (Err(DID_NOT_STOP.to_string()), "remove-btn", false),
            (Ok(()), "cancel-btn", false),
        ] {
            // Arrange
            let fake = Fake::new(Ok(()), answer.clone());
            let (opts, ran) = watched(&options(&fake));
            let (_, window) = open_with(cx, opts);

            // Act
            click(cx, window, button);

            // Assert
            assert_eq!(ran.load(Ordering::SeqCst), copy_runs, "{answer:?} after {button}");
        }
    }

    #[gpui::test]
    fn closing_the_window_is_refused_while_removing_and_says_why(cx: &mut TestAppContext) {
        // Arrange: an uninstall that has begun and not ended
        let fake = Fake::new(Ok(()), Ok(()));
        let (view, window) = open_dialog(cx, &fake);
        view.update(cx, |v, cx| {
            v.model.begin();
            cx.notify();
        });
        cx.run_until_parked();

        // Act
        close(cx, window);

        // Assert
        assert_eq!(phase(cx, &view), Phase::Removing);
        assert!(shows(cx, window, REMOVING));
        assert!(shows(cx, window, CLOSE_REFUSED));
    }

    #[test]
    fn a_close_is_refused_only_while_removing() {
        // Arrange
        let mut model = Model::new(Ok(()));
        let before = model.refuse_close();
        model.begin();

        // Act
        let during = model.refuse_close();
        model.finished(Err(DID_NOT_STOP.to_string()));
        let after = model.refuse_close();

        // Assert
        assert_eq!((before, during, after), (false, true, false));
    }

    #[test]
    fn remove_runs_once_however_often_it_is_pressed() {
        // Arrange
        let mut model = Model::new(Ok(()));

        // Act
        let first = model.begin();
        let second = model.begin();

        // Assert
        assert_eq!((first, second), (Some(true), None));
    }
}
