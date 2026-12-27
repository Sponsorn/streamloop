//! The window's root view: the Connecting screen, the wizard or the dashboard, and what every view
//! shares: the dashboard's poll, toasts and confirm dialogs.

use std::{path::PathBuf, time::Duration};

use gpui::{
    AnyWindowHandle, App, AppContext, AsyncApp, ClickEvent, Context, Entity, FocusHandle,
    FontWeight, IntoElement, Render, SharedString, Subscription, Task, WeakEntity,
    Window, div, prelude::*, px, relative, rgb,
};
use gpui_kit::{
    base::TestSupportExt,
    component::{
        WindowExt,
        button::{Button, ButtonVariants},
        dialog::DialogEntrance,
        label::Label,
    },
};

use crate::{
    api::{
        ApiError,
        client::Client,
        types::{Event, Status, UpdateStatus},
    },
    dashboard::DashboardView,
    follow,
    logic::status_line,
    quit::{QUITTING_DETAIL, QUITTING_TITLE, quit_began_at, quitting_count},
    start::{self, Connecting, HINT_AFTER, SHOW_WHAT_HAPPENED, StartedKeeper},
    theme::{
        BG, ERROR_TEXT, FONT, GREEN, MUTED, TEXT, TOAST_ERROR_BG, TOAST_ERROR_BORDER,
        TOAST_SUCCESS_BG, TOAST_SUCCESS_BORDER,
    },
    tray::{TrayFeed, on_air_ms},
    widgets::{PAGE_LINE_HEIGHT, RestartNote, btn},
    wizard::WizardView,
};

/// admin.js polls every 2 s; the Connecting screen tries as often.
pub const POLL_EVERY: Duration = Duration::from_secs(2);
/// admin.js `showToast`.
pub const TOAST_FOR: Duration = Duration::from_secs(4);
/// Failed polls in a row that show the connection-lost banner and, while a full update runs, start
/// the restart wait.
const LOST_AFTER: u32 = 2;

/// The wall clock in milliseconds since the epoch. In tests it is the test scheduler's clock, which
/// `advance_clock` moves, so elapsed times are exact.
pub fn now_ms(cx: &App) -> i64 {
    cx.background_executor()
        .scheduler_executor()
        .scheduler()
        .clock()
        .utc_now()
        .timestamp_millis()
}

/// How long ago this app started the keeper.
pub(crate) fn since(started: &StartedKeeper, cx: &App) -> Duration {
    Duration::from_millis(now_ms(cx).saturating_sub(started.at_ms).max(0) as u64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Connecting,
    Wizard,
    Dashboard,
    Quitting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Error,
    Success,
}

/// What the wizard and the tabs need from the app: the API client and the app's shared services.
/// Each call runs once the current update is done, so a view may call it from inside a hook.
#[derive(Clone)]
pub struct AppHandle {
    pub client: Client,
    view: WeakEntity<AppView>,
    window: AnyWindowHandle,
}

impl AppHandle {
    pub fn toast(&self, text: impl Into<SharedString>, kind: ToastKind, cx: &mut App) {
        let text = text.into();
        self.later(cx, move |app, _, cx| app.toast(text, kind, cx));
    }

    pub fn poll_now(&self, cx: &mut App) {
        self.later(cx, |app, _, cx| app.poll_now(cx));
    }

    pub fn start_over(&self, cx: &mut App) {
        self.later(cx, |app, _, cx| app.start_over(cx));
    }

    /// The wizard's "Go to Dashboard".
    pub fn show_dashboard(&self, cx: &mut App) {
        self.later(cx, |app, window, cx| app.show_dashboard(window, cx));
    }

    /// A Settings save went through: every tab's `on_playlists_saved` runs.
    pub fn playlists_saved(&self, cx: &mut App) {
        self.later(cx, |app, window, cx| {
            if let Body::Dashboard(dashboard) = &app.body {
                dashboard.update(cx, |dashboard, cx| dashboard.on_playlists_saved(window, cx));
            }
        });
    }

    pub fn confirm(
        &self,
        title: &str,
        detail: &str,
        ok: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<bool> {
        confirm(title, Some(detail), ok, window, cx)
    }

    fn later(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
    ) {
        let (view, window) = (self.view.clone(), self.window);
        cx.defer(move |cx| {
            cx.update_window(window, |_, window, cx| {
                view.update(cx, |app, cx| f(app, window, cx))
            })
            .ok();
        });
    }
}

enum Body {
    Connecting,
    Wizard(Entity<WizardView>),
    Dashboard(Entity<DashboardView>),
    /// A quit is under way; `since_ms` is the moment of `POST /api/quit`'s 200.
    Quitting {
        since_ms: i64,
    },
}

struct Toast {
    id: u64,
    text: SharedString,
    kind: ToastKind,
}

type PollAnswer = (
    Result<Status, ApiError>,
    Result<Vec<Event>, ApiError>,
    Option<UpdateStatus>,
);

pub struct AppView {
    handle: AppHandle,
    /// Fed from Connecting's tries and the dashboard's polls while this window is open.
    tray: TrayFeed,
    body: Body,
    /// Until the first answer.
    starting: Option<StartedKeeper>,
    /// Holds the keyboard focus whenever no control does, so Tab always reaches the first control.
    focus: FocusHandle,
    failures: u32,
    toasts: Vec<Toast>,
    next_toast: u64,
    _focus_lost: Subscription,
    _hint_due: Option<Task<()>>,
    _connecting: Option<Task<()>>,
    _polling: Option<Task<()>>,
    _poll_once: Option<Task<()>>,
    /// Redraws the Quitting screen's seconds count.
    _quit_tick: Option<Task<()>>,
}

impl AppView {
    /// `started_keeper` when this app started the keeper before opening the window.
    pub fn new(
        client: Client,
        tray: TrayFeed,
        started_keeper: Option<StartedKeeper>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let handle = AppHandle {
            client,
            view: cx.weak_entity(),
            window: window.window_handle(),
        };
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let focus_lost = cx.on_focus_lost(window, |app, window, cx| app.focus.focus(window, cx));
        // Connecting redraws when the hint is due, which can fall between two tries.
        if let Some(s) = &started_keeper {
            tray.note_keeper_start(&s.root, s.at_ms);
        }
        let hint_due = started_keeper.as_ref().map(|s| {
            let due_in = HINT_AFTER.saturating_sub(since(s, cx));
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(due_in).await;
                this.update(cx, |_, cx| cx.notify()).ok();
            })
        });
        let mut view = Self {
            handle,
            tray,
            body: Body::Connecting,
            starting: started_keeper,
            focus,
            failures: 0,
            toasts: Vec::new(),
            next_toast: 0,
            _focus_lost: focus_lost,
            _hint_due: hint_due,
            _connecting: None,
            _polling: None,
            _poll_once: None,
            _quit_tick: None,
        };
        // A window opened during a quit shows the quit, counted from its 200.
        match quit_began_at(cx) {
            Some(since_ms) => view.show_quitting(since_ms, cx),
            None => view.connect(cx),
        }
        view
    }

    pub fn handle(&self) -> AppHandle {
        self.handle.clone()
    }

    pub fn screen(&self) -> Screen {
        match self.body {
            Body::Connecting => Screen::Connecting,
            Body::Wizard(_) => Screen::Wizard,
            Body::Dashboard(_) => Screen::Dashboard,
            Body::Quitting { .. } => Screen::Quitting,
        }
    }

    pub fn dashboard(&self) -> Option<Entity<DashboardView>> {
        match &self.body {
            Body::Dashboard(dashboard) => Some(dashboard.clone()),
            _ => None,
        }
    }

    pub fn wizard(&self) -> Option<Entity<WizardView>> {
        match &self.body {
            Body::Wizard(wizard) => Some(wizard.clone()),
            _ => None,
        }
    }

    pub fn toast(
        &mut self,
        text: impl Into<SharedString>,
        kind: ToastKind,
        cx: &mut Context<Self>,
    ) {
        let id = self.next_toast;
        self.next_toast += 1;
        self.toasts.push(Toast {
            id,
            text: text.into(),
            kind,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST_FOR).await;
            this.update(cx, |app, cx| {
                app.toasts.retain(|t| t.id != id);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn confirm(
        &mut self,
        title: &str,
        detail: &str,
        ok: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        confirm(title, Some(detail), ok, window, cx)
    }

    /// admin.js `pollOnce` outside the 2 s rhythm, as after an action. Only the dashboard polls.
    pub fn poll_now(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.body, Body::Dashboard(_)) {
            return;
        }
        let (client, window) = (self.handle.client.clone(), self.handle.window);
        self._poll_once = Some(cx.spawn(async move |this, cx| {
            poll(&this, &client, window, cx).await;
        }));
    }

    /// A page reload: the restart notes go, the token is read again, then Connecting, then the wizard or the dashboard with every form loaded fresh.
    pub fn start_over(&mut self, cx: &mut Context<Self>) {
        RestartNote::hide_all(cx);
        self.handle.client.forget_token();
        self.connect(cx);
    }

    pub fn show_dashboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let app = self.handle.clone();
        let dashboard = cx.new(|cx| DashboardView::new(&app, window, cx));
        self.open_dashboard(dashboard, cx);
    }

    /// Shows `dashboard` and starts the poll.
    pub(crate) fn open_dashboard(
        &mut self,
        dashboard: Entity<DashboardView>,
        cx: &mut Context<Self>,
    ) {
        self.set_body(Body::Dashboard(dashboard), cx);
        let (client, window) = (self.handle.client.clone(), self.handle.window);
        self._polling = Some(cx.spawn(async move |this, cx| {
            while poll(&this, &client, window, cx).await {
                cx.background_executor().timer(POLL_EVERY).await;
            }
        }));
    }

    fn show_wizard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let app = self.handle.clone();
        let wizard = cx.new(|cx| WizardView::new(app, window, cx));
        self.set_body(Body::Wizard(wizard), cx);
    }

    /// Replaces whatever shows with the Quitting screen, whose count runs from `since_ms`. Nothing replaces it
    /// afterwards: the app ends.
    pub fn show_quitting(&mut self, since_ms: i64, cx: &mut Context<Self>) {
        self.set_body(Body::Quitting { since_ms }, cx);
        self._connecting = None;
        self._hint_due = None;
        self._quit_tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        }));
    }

    /// Shows Connecting and tries `GET /api/status` every 2 s until it answers.
    fn connect(&mut self, cx: &mut Context<Self>) {
        self.set_body(Body::Connecting, cx);
        let (client, window, tray) = (
            self.handle.client.clone(),
            self.handle.window,
            self.tray.clone(),
        );
        self._connecting = Some(cx.spawn(async move |this, cx| {
            loop {
                let api = client.clone();
                match cx.background_spawn(async move { api.status() }).await {
                    Ok(status) => {
                        tray.answered(status_line(&status), on_air_ms(&status));
                        cx.update_window(window, |_, window, cx| {
                            this.update(cx, |app, cx| {
                                app.starting = None;
                                app._hint_due = None;
                                app.open_screen_for(&status, window, cx)
                            })
                        })
                        .ok();
                        // The dashboard's first poll reads the control process's version; the wizard does not poll.
                        if status.first_run {
                            let api = client.clone();
                            if let Ok(update) =
                                cx.background_spawn(async move { api.update_status() }).await
                            {
                                cx.update(|cx| {
                                    follow::check_from_window(update.current_version.as_deref(), cx)
                                });
                            }
                        }
                        return;
                    }
                    Err(_) => {
                        let now = cx.update(|cx| now_ms(cx));
                        tray.unreachable(now);
                    }
                }
                cx.background_executor().timer(POLL_EVERY).await;
            }
        }));
    }

    fn connecting_state(&self, cx: &App) -> Connecting {
        start::connecting(self.starting.is_some(), self.tray.connecting_hint(now_ms(cx)))
    }

    /// admin.js `init()`.
    fn open_screen_for(&mut self, status: &Status, window: &mut Window, cx: &mut Context<Self>) {
        if status.first_run {
            self.show_wizard(window, cx);
        } else {
            self.show_dashboard(window, cx);
        }
    }

    /// Replaces the screen and stops the old one's polling.
    fn set_body(&mut self, body: Body, cx: &mut Context<Self>) {
        if matches!(self.body, Body::Quitting { .. }) {
            return;
        }
        self.body = body;
        self._polling = None;
        self._poll_once = None;
        self.failures = 0;
        cx.notify();
    }

    fn apply_poll(
        &mut self,
        (status, events, update): PollAnswer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Body::Dashboard(dashboard) = &self.body else {
            return;
        };
        let dashboard = dashboard.clone();
        let (Ok(status), Ok(events)) = (status, events) else {
            self.failures += 1;
            if self.failures >= LOST_AFTER {
                dashboard.update(cx, |dashboard, cx| {
                    dashboard.set_connection_lost(true, cx);
                    dashboard.on_server_lost(cx);
                });
                // The tray turns red with the banner, not on a single failed poll.
                self.tray.unreachable(now_ms(cx));
            }
            return;
        };
        if self.failures >= LOST_AFTER {
            // Node makes a new token at every start, and it may have restarted while it was away.
            self.handle.client.forget_token();
        }
        self.failures = 0;
        dashboard.update(cx, |dashboard, cx| {
            dashboard.set_connection_lost(false, cx);
            dashboard.on_poll(&status, &events, update.as_ref(), window, cx);
        });
        // The stream card's line, so an update running shows as Updating.
        if let Some(line) = dashboard.read(cx).tray_line(cx) {
            self.tray.answered(line, on_air_ms(&status));
        }
    }

    /// admin.css `.toast-container`: top right.
    fn render_toasts(&self) -> impl IntoElement {
        div()
            .id("toasts")
            .test_support()
            .absolute()
            .top(px(16.))
            .right(px(16.))
            .max_w(px(380.))
            .flex()
            .flex_col()
            .gap_2()
            .children(self.toasts.iter().map(|toast| {
                let (bg, border, text) = match toast.kind {
                    ToastKind::Error => (TOAST_ERROR_BG, TOAST_ERROR_BORDER, ERROR_TEXT),
                    ToastKind::Success => (TOAST_SUCCESS_BG, TOAST_SUCCESS_BORDER, GREEN),
                };
                div()
                    .px_4()
                    .py_3()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(rgb(border))
                    .bg(rgb(bg))
                    .child(
                        Label::new(toast.text.clone())
                            .text_size(px(14.))
                            .text_color(rgb(text)),
                    )
            }))
    }
}

/// One admin.js `pollOnce`: status and events must answer, the update status may fail.
/// False once the window is closed.
async fn poll(
    this: &WeakEntity<AppView>,
    client: &Client,
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
) -> bool {
    if cx.update_window(window, |_, _, _| ()).is_err() {
        return false;
    }
    let (a, b, c) = (client.clone(), client.clone(), client.clone());
    let status = cx.background_spawn(async move { a.status() });
    let events = cx.background_spawn(async move { b.events() });
    let update = cx.background_spawn(async move { c.update_status().ok() });
    let answer = (status.await, events.await, update.await);
    let control_version = answer.2.as_ref().and_then(|u| u.current_version.clone());
    let open = cx
        .update_window(window, |_, window, cx| {
            this.update(cx, |app, cx| app.apply_poll(answer, window, cx))
                .is_ok()
        })
        .unwrap_or(false);
    // Outside the window's update: following saves the window state, which reads the window.
    if open {
        cx.update(|cx| follow::check_from_window(control_version.as_deref(), cx));
    }
    open
}

/// A dialog drawn in the window, with `title`, `detail` under it when there is one, and the buttons `ok` and Cancel;
/// true only for `ok`. The keyboard starts on Cancel, Tab stays inside the dialog and Escape answers Cancel, as
/// closing the window or asking something else does.
pub(crate) fn confirm(
    title: &str,
    detail: Option<&str>,
    ok: &str,
    window: &mut Window,
    cx: &mut App,
) -> Task<bool> {
    window.close_all_dialogs(cx);
    let (answer, answered) = async_channel::bounded(1);
    let [title, ok] = [title, ok].map(|text| SharedString::from(text.to_string()));
    let detail = detail.map(|text| SharedString::from(text.to_string()));
    let (ok_focus, cancel_focus) = (cx.focus_handle(), cx.focus_handle());
    let first_focus = cancel_focus.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        let choose = |yes: bool| {
            let answer = answer.clone();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                answer.try_send(yes).ok();
                window.close_dialog(cx);
            }
        };
        let (escaped, entered, ok_focused) = (answer.clone(), answer.clone(), ok_focus.clone());
        dialog
            .w(px(440.))
            .centered()
            .close_button(false)
            .overlay_closable(false)
            .entrance(DialogEntrance::None)
            .on_cancel(move |_, _, _| {
                escaped.try_send(false).ok();
                true
            })
            // The toolkit sends every Enter here, whichever button has the focus.
            .on_ok(move |_, window, _| {
                entered.try_send(ok_focused.is_focused(window)).ok();
                true
            })
            .child(
                div()
                    .id("confirm-title")
                    .test_support()
                    .child(
                        Label::new(title.clone())
                            .text_size(px(18.))
                            .line_height(relative(PAGE_LINE_HEIGHT))
                            .font_weight(FontWeight::SEMIBOLD),
                    ),
            )
            .children(detail.clone().map(|detail| {
                div()
                    .id("confirm-detail")
                    .test_support()
                    .child(Label::new(detail).text_color(rgb(MUTED)))
            }))
            .child(
                div()
                    .id("confirm-buttons")
                    .test_support()
                    .flex()
                    .justify_end()
                    .gap(px(12.))
                    .mt(px(12.))
                    // The dialog clips its content, and the focus ring is drawn outside the button.
                    .pb(px(4.))
                    .child(
                        btn(Button::new("confirm-ok").primary().label(ok.clone()))
                            .track_focus(&ok_focus)
                            .on_click(choose(true)),
                    )
                    .child(
                        btn(Button::new("confirm-cancel").label("Cancel"))
                            .track_focus(&cancel_focus)
                            .on_click(choose(false)),
                    ),
            )
    });
    first_focus.focus(window, cx);
    cx.background_spawn(async move { answered.recv().await.unwrap_or(false) })
}

fn connecting(state: &Connecting, root: Option<PathBuf>) -> impl IntoElement {
    let link = state
        .hint()
        .filter(|hint| hint.has_link())
        .zip(root)
        .map(|(_, root)| {
            btn(Button::new("show-what-happened").label(SHOW_WHAT_HAPPENED))
                .on_click(move |_, _, _| start::show_what_happened(&root))
        });
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_4()
        .p_4()
        .text_center()
        .child(
            Label::new(state.title())
                .text_size(px(28.))
                .line_height(relative(PAGE_LINE_HEIGHT))
                .font_weight(FontWeight::SEMIBOLD),
        )
        .children(
            state
                .hint()
                .map(|hint| Label::new(hint.text()).text_color(rgb(MUTED))),
        )
        .children(link)
}

fn quitting(since_ms: i64, now_ms: i64) -> impl IntoElement {
    let seconds = (now_ms - since_ms).max(0) as u64 / 1000;
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_4()
        .p_4()
        .text_center()
        .child(
            Label::new(QUITTING_TITLE)
                .text_size(px(28.))
                .line_height(relative(PAGE_LINE_HEIGHT))
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(Label::new(QUITTING_DETAIL))
        .child(Label::new(quitting_count(seconds)).text_color(rgb(MUTED)))
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.body {
            Body::Connecting => {
                let root = self.tray.last_keeper_start().and_then(|(_, root)| root);
                connecting(&self.connecting_state(cx), root).into_any_element()
            }
            Body::Wizard(view) => view.clone().into_any_element(),
            Body::Dashboard(view) => view.clone().into_any_element(),
            Body::Quitting { since_ms } => quitting(*since_ms, now_ms(cx)).into_any_element(),
        };
        div()
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family(FONT)
            .child(body)
            .child(self.render_toasts())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{TestAppContext, WindowOptions};
    use gpui_kit::test::TestWindowExt;
    use serde_json::json;

    use super::*;
    use crate::{
        api::{ApiError, fake::FakeApi},
        dashboard::Tab,
        test_support::{
            self, answer_confirm, answer_polls, asked, count, events_json, full_offer_json, open_app, open_app_started,
            open_shell, progress_json, record_tray, shows, status_json,
        },
        tray::TrayColour,
        widgets::{ActionView, Busy, action_button, run_action},
    };

    const BANNER: &str = "Can't reach the server. The dashboard may be out of date.";

    fn screen(cx: &mut TestAppContext, app: &Entity<AppView>) -> Screen {
        app.read_with(cx, |app, _| app.screen())
    }

    #[gpui::test]
    fn shows_connecting_until_the_server_answers(cx: &mut TestAppContext) {
        let fake = FakeApi::new();
        let (app, window) = open_app(cx, fake.clone());

        assert_eq!(screen(cx, &app), Screen::Connecting);
        assert!(shows(cx, window, "Can't reach StreamLoop. Retrying..."));
        assert!(!shows(cx, window, "Starting StreamLoop..."));

        fake.reply("GET", "/api/status", Ok(status_json("live", false)));
        cx.executor().advance_clock(POLL_EVERY);

        assert_eq!(screen(cx, &app), Screen::Dashboard);
        assert!(!shows(cx, window, "Can't reach StreamLoop. Retrying..."));
    }

    #[gpui::test]
    fn a_start_with_nothing_answering_shows_starting_then_the_hint(cx: &mut TestAppContext) {
        // Arrange
        let root = std::path::PathBuf::from(r"C:\Temp\sl4 Ö (x)");
        let hint = "StreamLoop did not start.";
        let fake = FakeApi::new();

        // Act
        let (app, window) = open_app_started(cx, fake.clone(), root, Duration::ZERO);

        // Assert
        assert_eq!(screen(cx, &app), Screen::Connecting);
        assert!(shows(cx, window, "Starting StreamLoop..."));
        assert!(!shows(cx, window, "Can't reach StreamLoop. Retrying..."));
        cx.executor().advance_clock(Duration::from_secs(29));
        assert!(!shows(cx, window, hint));
        cx.executor().advance_clock(Duration::from_secs(1));
        assert!(shows(cx, window, "Starting StreamLoop..."));
        assert!(shows(cx, window, hint));
        assert_eq!(count(&fake, "GET", "/api/status"), 16, "one try every 2 s");

        fake.reply("GET", "/api/status", Ok(status_json("live", false)));
        cx.executor().advance_clock(POLL_EVERY);
        assert_eq!(screen(cx, &app), Screen::Dashboard);

        fake.reply("GET", "/api/status", Err(ApiError::Unreachable));
        app.update(cx, |app, cx| app.start_over(cx));
        cx.run_until_parked();
        assert_eq!(screen(cx, &app), Screen::Connecting);
        assert!(
            shows(cx, window, "Can't reach StreamLoop. Retrying..."),
            "Starting shows only until the first answer"
        );
    }

    #[gpui::test]
    fn the_hint_is_due_30_s_after_the_keeper_started_not_after_the_window_opened(
        cx: &mut TestAppContext,
    ) {
        // Arrange: the keeper started 10 s before the window opened, as a slow GPUI start-up leaves it
        let root = std::path::PathBuf::from(r"C:\Temp\sl4 Ö (x)");
        let hint = "StreamLoop did not start.";
        let (_, window) =
            open_app_started(cx, FakeApi::new(), root, Duration::from_secs(10));

        // Act
        cx.executor().advance_clock(Duration::from_secs(19));
        let at_29_s = shows(cx, window, hint);
        cx.executor().advance_clock(Duration::from_secs(1));
        let at_30_s = shows(cx, window, hint);

        // Assert
        assert!(!at_29_s);
        assert!(at_30_s);
    }

    /// The label of Connecting's "Show what happened" button, when it shows.
    fn link_label(cx: &mut TestAppContext, window: gpui::AnyWindowHandle) -> Option<String> {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.try_find("show-what-happened").and_then(|e| e.label().map(str::to_string))
        })
        .unwrap()
    }

    #[gpui::test]
    fn connecting_shows_did_not_start_with_show_what_happened_after_30_s(cx: &mut TestAppContext) {
        // Arrange
        let root = std::path::PathBuf::from(r"C:\Temp\sl4 Ö (x)");
        let (_, window) = open_app_started(cx, FakeApi::new(), root, Duration::ZERO);

        // Act
        cx.executor().advance_clock(Duration::from_secs(29));
        let at_29_s = (shows(cx, window, "StreamLoop did not start."), link_label(cx, window));
        cx.executor().advance_clock(Duration::from_secs(1));

        // Assert
        assert_eq!(at_29_s, (false, None));
        assert!(shows(cx, window, "StreamLoop did not start."));
        assert_eq!(link_label(cx, window).as_deref(), Some("Show what happened"));
        assert!(!shows(cx, window, "START.bat"));
    }

    /// A shell whose 30 s rule counts its keeper starts and reads the record of `root`.
    fn watching(root: &std::path::Path) -> (crate::Shell, FakeApi_, std::rc::Rc<std::cell::Cell<u32>>) {
        let fake = FakeApi::new();
        let shell = test_support::shell(fake.clone());
        let starts = std::rc::Rc::new(std::cell::Cell::new(0));
        let (counted, root) = (starts.clone(), root.to_path_buf());
        shell.tray.watch_keeper(
            Some(root.clone()),
            move |_| {
                counted.set(counted.get() + 1);
                true
            },
            move |since_ms| start::port_taken_since(&root, since_ms),
        );
        (shell, fake, starts)
    }

    type FakeApi_ = std::sync::Arc<FakeApi>;

    #[gpui::test]
    fn a_port_taken_record_shows_its_text(cx: &mut TestAppContext) {
        // Arrange: the app started no keeper and nothing answers, as when 2.x holds the port
        let root = std::env::temp_dir().join(format!("sl-ui-port-taken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        let (shell, _fake, starts) = watching(&root);
        let (_, window) = open_shell(cx, &shell, None);
        cx.executor().advance_clock(Duration::from_secs(31));
        let started = starts.get();
        let retrying = shows(cx, window, "Can't reach StreamLoop. Retrying...");
        let no_text = !shows(cx, window, "StreamLoop did not start.");

        // Act: the keeper the rule started ends because the port is taken
        let at = chrono::DateTime::from_timestamp_millis(cx.update(|cx| now_ms(cx)) + 1000)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        streamloop_common::keeper_record::KeeperRecord {
            keeper_pid: 4100,
            last_exit: Some(streamloop_common::keeper_record::LastExit {
                code: Some(2),
                at,
                action: streamloop_common::keeper_record::KeeperAction::PortTaken,
            }),
            ..Default::default()
        }
        .write(&streamloop_common::paths::Layout::new(&root).keeper_record)
        .unwrap();
        cx.executor().advance_clock(Duration::from_secs(2) + Duration::from_secs(1));

        // Assert
        assert_eq!(started, 1);
        assert!(retrying && no_text);
        assert!(shows(
            cx,
            window,
            "Another StreamLoop is already running on this PC. Quit it, then start this one again."
        ));
        assert!(!shows(cx, window, "StreamLoop did not start."));
        assert_eq!(link_label(cx, window), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[gpui::test]
    fn a_keeper_started_by_the_30_s_rule_gets_the_hint_30_s_later(cx: &mut TestAppContext) {
        // Arrange
        let root = std::env::temp_dir().join(format!("sl-ui-rule-hint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        let (shell, _fake, starts) = watching(&root);
        let (_, window) = open_shell(cx, &shell, None);
        cx.executor().advance_clock(Duration::from_secs(31));
        let right_after = (shows(cx, window, "StreamLoop did not start."), link_label(cx, window));

        // Act
        cx.executor().advance_clock(Duration::from_secs(27));
        let before_due = shows(cx, window, "StreamLoop did not start.");
        cx.executor().advance_clock(Duration::from_secs(4));

        // Assert
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(right_after, (false, None));
        assert!(!before_due);
        assert!(shows(cx, window, "StreamLoop did not start."));
        assert_eq!(link_label(cx, window).as_deref(), Some("Show what happened"));
        assert!(starts.get() >= 1);
    }

    #[gpui::test]
    fn the_tray_stays_grey_and_says_retrying_until_the_first_answer(cx: &mut TestAppContext) {
        // Arrange
        let fake = FakeApi::new();
        let shell = test_support::shell(fake.clone());
        let tray = record_tray(&shell);

        // Act
        open_shell(cx, &shell, None);
        cx.executor().advance_clock(POLL_EVERY * 2);
        let connecting = tray.borrow().now().0;
        let connecting_tip = tray.borrow().now().1.to_string();
        fake.reply("GET", "/api/status", Ok(status_json("live", false)));
        cx.executor().advance_clock(POLL_EVERY);

        // Assert
        assert_eq!(connecting, TrayColour::Grey);
        assert_eq!(
            connecting_tip,
            "StreamLoop\nCan't reach StreamLoop. Retrying..."
        );
        assert_eq!(tray.borrow().now(), (TrayColour::Green, "StreamLoop: Live"));
    }

    #[gpui::test]
    fn the_tray_says_how_long_the_stream_has_been_on_air_while_the_window_is_open(
        cx: &mut TestAppContext,
    ) {
        // Arrange
        let fake = FakeApi::new();
        answer_polls(&fake);
        let shell = test_support::shell(fake.clone());
        let tray = record_tray(&shell);
        open_shell(cx, &shell, None);
        let mut live = status_json("live", false);
        live["supervisor"]["encoder"]["uptimeS"] = json!(171_000);

        // Act
        fake.reply("GET", "/api/status", Ok(live));
        cx.executor().advance_clock(POLL_EVERY);

        // Assert
        assert_eq!(
            tray.borrow().now(),
            (TrayColour::Green, "StreamLoop: Live
On air for 47h 30m")
        );
    }

    #[gpui::test]
    fn the_tray_follows_the_stream_card_while_the_window_is_open(cx: &mut TestAppContext) {
        // Arrange
        let fake = FakeApi::new();
        answer_polls(&fake);
        let shell = test_support::shell(fake.clone());
        let tray = record_tray(&shell);
        open_shell(cx, &shell, None);
        let live = tray.borrow().now().0;

        // Act: a full update downloads, then the server stops answering
        let mut progress = progress_json(cx, "download", "running", 5.);
        progress["downloadPercent"] = json!(42);
        fake.reply(
            "GET",
            "/api/update/status",
            Ok(full_offer_json("downloading", progress)),
        );
        cx.executor().advance_clock(POLL_EVERY);
        let updating = tray.borrow().now().0;
        let updating_tip = tray.borrow().now().1.to_string();
        fake.reply("GET", "/api/status", Err(ApiError::Unreachable));
        cx.executor().advance_clock(POLL_EVERY);
        let one_failure = tray.borrow().now().0;
        cx.executor().advance_clock(POLL_EVERY);
        let two_failures = tray.borrow().now().0;

        // Assert
        assert_eq!(live, TrayColour::Green);
        assert_eq!(updating, TrayColour::Amber);
        assert_eq!(updating_tip, "StreamLoop: Updating\nDownloading, 42%, 7 s");
        assert_eq!(
            one_failure,
            TrayColour::Amber,
            "one failed poll changes nothing"
        );
        assert_eq!(
            two_failures,
            TrayColour::Red,
            "red with the connection-lost banner"
        );
    }

    #[gpui::test]
    fn opens_the_wizard_on_a_first_run(cx: &mut TestAppContext) {
        let fake = FakeApi::new();
        fake.reply("GET", "/api/status", Ok(status_json("off-air", true)));
        let (app, _) = open_app(cx, fake.clone());

        cx.executor().advance_clock(Duration::from_secs(10));

        assert_eq!(screen(cx, &app), Screen::Wizard);
        assert_eq!(count(&fake, "GET", "/api/events"), 0);
    }

    #[gpui::test]
    fn polls_every_two_seconds(cx: &mut TestAppContext) {
        let fake = FakeApi::new();
        answer_polls(&fake);
        let (app, _) = open_app(cx, fake.clone());
        assert_eq!(screen(cx, &app), Screen::Dashboard);
        let paths = ["/api/status", "/api/events", "/api/update/status"];
        let before = paths.map(|p| count(&fake, "GET", p));

        cx.executor().advance_clock(Duration::from_secs(6));

        let after = paths.map(|p| count(&fake, "GET", p));
        assert_eq!(after, before.map(|n| n + 3));
    }

    #[gpui::test]
    fn shows_the_banner_after_two_failed_polls(cx: &mut TestAppContext) {
        let fake = FakeApi::new();
        fake.reply("GET", "/api/status", Ok(status_json("live", false)));
        fake.reply("GET", "/api/events", Ok(events_json(3)));
        // `/api/update/status` stays unanswered throughout: admin.js ignores it, so it never fails a poll.
        let (_, window) = open_app(cx, fake.clone());
        assert!(!shows(cx, window, BANNER));

        fake.reply("GET", "/api/status", Err(ApiError::Unreachable));
        cx.executor().advance_clock(POLL_EVERY);
        assert!(!shows(cx, window, BANNER));
        cx.executor().advance_clock(POLL_EVERY);
        assert!(shows(cx, window, BANNER));
        assert_eq!(fake.token_forgets(), 0);

        fake.reply("GET", "/api/status", Ok(status_json("live", false)));
        cx.executor().advance_clock(POLL_EVERY);
        assert!(!shows(cx, window, BANNER));
        assert_eq!(fake.token_forgets(), 1);
    }

    #[gpui::test]
    fn start_over_hides_the_restart_notes(cx: &mut TestAppContext) {
        let fake = FakeApi::new();
        answer_polls(&fake);
        let (app, _) = open_app(cx, fake);
        let notes = [crate::playback::NOTE, crate::settings::NOTE];
        cx.update(|cx| notes.iter().for_each(|note| note.show(cx)));
        assert!(cx.update(|cx| notes.iter().all(|note| note.shown(cx))));

        app.update(cx, |app, cx| app.start_over(cx));
        cx.run_until_parked();

        assert_eq!(screen(cx, &app), Screen::Dashboard);
        assert!(cx.update(|cx| notes.iter().all(|note| !note.shown(cx))));
    }

    #[gpui::test]
    fn hides_a_toast_after_four_seconds(cx: &mut TestAppContext) {
        let (app, window) = open_app(cx, FakeApi::new());

        app.update(cx, |app, cx| app.toast("Saved.", ToastKind::Success, cx));
        assert!(shows(cx, window, "Saved."));

        cx.executor().advance_clock(Duration::from_millis(3900));
        assert!(shows(cx, window, "Saved."));
        cx.executor().advance_clock(Duration::from_millis(200));
        assert!(!shows(cx, window, "Saved."));
    }

    #[gpui::test]
    fn toasts_show_top_right(cx: &mut TestAppContext) {
        let (app, window) = open_app(cx, FakeApi::new());

        app.update(cx, |app, cx| app.toast("Saved.", ToastKind::Success, cx));

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let toasts = window.find("toasts").bounds();
            assert_eq!(toasts.top(), px(16.));
            assert_eq!(toasts.right(), window.viewport_size().width - px(16.));
        })
        .unwrap();
    }

    #[gpui::test]
    fn closing_the_window_with_a_poll_pending_does_not_panic(cx: &mut TestAppContext) {
        let fake = FakeApi::new();
        answer_polls(&fake);
        let (app, window) = open_app(cx, fake.clone());
        let polled = count(&fake, "GET", "/api/status");

        // One step runs the poll up to its requests; their replies are still held back.
        app.update(cx, |app, cx| app.poll_now(cx));
        cx.executor().tick();
        cx.update_window(window, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(count(&fake, "GET", "/api/status"), polled + 1);

        cx.executor().advance_clock(Duration::from_secs(10));
        assert_eq!(count(&fake, "GET", "/api/status"), polled + 1);
    }

    struct Probe {
        app: AppHandle,
        busy: Busy,
    }

    impl ActionView for Probe {
        fn busy(&mut self) -> &mut Busy {
            &mut self.busy
        }
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().child(
                action_button("probe", "Next", &self.busy).on_click(cx.listener(
                    |this, _, window, cx| {
                        let app = this.app.clone();
                        run_action(
                            this,
                            "probe",
                            &app,
                            |c| c.player("next"),
                            |_, _, _, _| {},
                            window,
                            cx,
                        );
                    },
                )),
            )
        }
    }

    #[gpui::test]
    fn a_failed_post_brings_the_button_back(cx: &mut TestAppContext) {
        let fake = FakeApi::new();
        answer_polls(&fake);
        let (app, window) = open_app(cx, fake.clone());
        let handle = app.read_with(cx, |app, _| app.handle());
        let (probe, _) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                    cx.new(|_| Probe {
                        app: handle,
                        busy: Busy::default(),
                    })
                })
            })
            .unwrap();
        cx.run_until_parked();
        let polled = count(&fake, "GET", "/api/status");

        cx.update_window(probe, |_, window, cx| {
            window.click("probe", cx);
            assert_eq!(window.find("probe").disabled(), Some(true));
            window.click("probe", cx);
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(fake.posts().len(), 1);
        assert!(shows(cx, window, "Can't reach the server."));
        cx.update_window(probe, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("probe").disabled(), None);
        })
        .unwrap();
        assert_eq!(count(&fake, "GET", "/api/status"), polled + 1);
    }

    /// Asks whether to stop the stream in the app's window.
    fn ask(cx: &mut TestAppContext, app: &Entity<AppView>, window: AnyWindowHandle) -> Task<bool> {
        let answer = cx
            .update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| {
                    app.confirm(
                        "Stop the stream?",
                        "The channel goes offline until you start it again.",
                        "Stop stream",
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        cx.run_until_parked();
        answer
    }

    /// The answer, or `None` while the dialog still waits for one.
    fn given(cx: &mut TestAppContext, answer: Task<bool>) -> Option<bool> {
        cx.run_until_parked();
        answer.is_ready().then(|| cx.foreground_executor().block_test(answer))
    }

    fn press(cx: &mut TestAppContext, window: AnyWindowHandle, keys: &[&str]) {
        for key in keys {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.press(key, cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn a_confirm_leaves_room_for_the_focus_ring_under_its_buttons(cx: &mut TestAppContext) {
        // Arrange
        let (app, window) = open_app(cx, FakeApi::new());

        // Act
        let _stop = ask(cx, &app, window);
        cx.run_until_parked();

        // Assert
        let [row, cancel] = cx
            .update_window(window, |_, window, _| {
                ["confirm-buttons", "confirm-cancel"].map(|id| window.find(id).bounds())
            })
            .unwrap();
        assert!(row.bottom() - cancel.bottom() >= px(3.), "{row:?} {cancel:?}");
    }

    #[gpui::test]
    fn confirm_is_true_only_for_the_first_button(cx: &mut TestAppContext) {
        let (app, window) = open_app(cx, FakeApi::new());

        let stop = ask(cx, &app, window);
        assert_eq!(
            asked(cx),
            Some((
                "Stop the stream?".into(),
                "The channel goes offline until you start it again.".into()
            ))
        );
        assert!(!cx.has_pending_prompt(), "no Windows message box, which plays a sound");
        answer_confirm(cx, "Stop stream");
        assert_eq!(given(cx, stop), Some(true));
        assert_eq!(asked(cx), None);

        let cancel = ask(cx, &app, window);
        answer_confirm(cx, "Cancel");
        assert_eq!(given(cx, cancel), Some(false));
        assert_eq!(asked(cx), None);
    }

    #[gpui::test]
    fn the_keyboard_answers_a_confirm_dialog(cx: &mut TestAppContext) {
        for (keys, yes) in [
            // Cancel has the focus at first, so a stray key press stops nothing.
            (&["enter"][..], false),
            (&["space"], false),
            (&["escape"], false),
            (&["tab", "enter"], true),
            (&["tab", "space"], true),
            (&["shift-tab", "enter"], true),
            (&["tab", "tab", "enter"], false),
            (&["tab", "escape"], false),
        ] {
            // Arrange
            let (app, window) = open_app(cx, FakeApi::new());
            let answer = ask(cx, &app, window);

            // Act
            press(cx, window, keys);

            // Assert
            assert_eq!(asked(cx), None, "{keys:?} closes the dialog");
            assert_eq!(given(cx, answer), Some(yes), "{keys:?}");
            cx.update_window(window, |_, window, _| window.remove_window()).unwrap();
        }
    }

    #[gpui::test]
    fn the_confirm_dialogs_focused_button_is_marked(cx: &mut TestAppContext) {
        // Arrange
        let (app, window) = open_app(cx, FakeApi::new());
        let _answer = ask(cx, &app, window);
        let focused = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                ["confirm-cancel", "confirm-ok"].map(|id| window.find(id).focused() == Some(true))
            })
            .unwrap()
        };

        // Act
        let first = focused(cx);
        press(cx, window, &["tab"]);
        let after_tab = focused(cx);

        // Assert
        assert_eq!((first, after_tab), ([true, false], [false, true]));
    }

    #[gpui::test]
    fn a_question_nobody_answers_counts_as_no(cx: &mut TestAppContext) {
        // Arrange
        let (app, window) = open_app(cx, FakeApi::new());
        let replaced = ask(cx, &app, window);

        // Act
        let closed_with_the_window = ask(cx, &app, window);
        let after_the_second = given(cx, replaced);
        cx.update_window(window, |_, window, _| window.remove_window()).unwrap();
        cx.run_until_parked();

        // Assert
        assert_eq!(after_the_second, Some(false), "a new question takes the place of the one before it");
        assert_eq!(given(cx, closed_with_the_window), Some(false));
    }

    #[gpui::test]
    fn shows_the_header_and_the_four_tabs(cx: &mut TestAppContext) {
        let fake = FakeApi::new();
        answer_polls(&fake);
        let (_, window) = open_app(cx, fake);

        assert!(shows(cx, window, "StreamLoop"));
        assert!(shows(cx, window, "Uptime: 1m 5s"));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let tabs = [
                "tab-monitor",
                "tab-playback",
                "tab-webhooks",
                "tab-settings",
            ]
            .map(|id| window.find(id).label().map(str::to_string));
            assert_eq!(
                tabs,
                ["Monitor", "Playback", "Webhooks", "Settings"].map(|l| Some(l.to_string()))
            );
        })
        .unwrap();
    }

    #[gpui::test]
    fn the_tab_key_walks_the_tabs_in_page_order(cx: &mut TestAppContext) {
        let fake = FakeApi::new();
        answer_polls(&fake);
        let (app, window) = open_app(cx, fake);

        let dashboard = app
            .read_with(cx, |app, _| app.dashboard())
            .expect("the dashboard shows");
        cx.update_window(window, |_, window, cx| {
            window.press("tab", cx);
            window.press("tab", cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(
            dashboard.read_with(cx, |dashboard, _| dashboard.selected_tab()),
            Tab::Playback
        );
    }
}
