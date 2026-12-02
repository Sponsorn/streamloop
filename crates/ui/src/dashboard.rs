//! The dashboard (index.html `#view-dashboard`): the banners, the header and the five tabs.

use gpui::{
    AnyElement, AnyView, App, AppContext, Context, Div, Entity, FontWeight, Hsla, IntoElement,
    Render, ScrollHandle, Window, div, prelude::*, px, relative, rgb, transparent_black,
};
use gpui_kit::base::TestSupportExt;
use gpui_kit::component::{
    Selectable,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    label::Label,
};

use crate::{
    api::types::{Event, Status, UpdateStatus},
    app::{AppHandle, now_ms},
    cache::CacheView,
    logic::{StreamLine, admin::format_duration, update_running},
    monitor::MonitorView,
    playback::PlaybackView,
    settings::SettingsView,
    theme::{BG, BORDER, MAX_WIDTH, MUTED, RED, SURFACE, SURFACE_HOVER, TEXT, WHITE, YELLOW},
    twitch_signin::LAPSED,
    update::UpdateFlow,
    webhooks::WebhooksView,
    widgets::{FollowFocus, Followed, PAGE_LINE_HEIGHT, page_scrollbar, reveal_on_focus},
};

const LOST_TEXT: &str = "Can't reach the server. The dashboard may be out of date.";
const LAPSED_TEXT: &str = "The Twitch sign-in ended. Open Settings and press Connect Twitch.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Monitor,
    Playback,
    Cache,
    Webhooks,
    Settings,
}

impl Tab {
    pub const ALL: [Tab; 5] = [
        Tab::Monitor,
        Tab::Playback,
        Tab::Cache,
        Tab::Webhooks,
        Tab::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Monitor => "Monitor",
            Tab::Playback => "Playback",
            Tab::Cache => "Cache",
            Tab::Webhooks => "Webhooks",
            Tab::Settings => "Settings",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Tab::Monitor => "tab-monitor",
            Tab::Playback => "tab-playback",
            Tab::Cache => "tab-cache",
            Tab::Webhooks => "tab-webhooks",
            Tab::Settings => "tab-settings",
        }
    }
}

/// A tab's view. `DashboardView` calls the hooks; each does nothing unless the tab overrides it.
pub trait TabView: Render {
    /// admin.js `showDashboard()`: the dashboard opened, with every tab built fresh.
    fn on_dashboard_open(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// admin.js `switchTab()`: the user picked this tab, also when it was showing already.
    fn on_tab_shown(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// The user picked another tab while this one showed.
    fn on_tab_hidden(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Every poll that answered, whether this tab shows or not. `now_ms` is the poll's time, so
    /// every elapsed time it shows matches the banner's.
    fn on_poll(
        &mut self,
        _status: &Status,
        _events: &[Event],
        _update: Option<&UpdateStatus>,
        _now_ms: i64,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    /// admin.js `handleSettingsSave()` reloading `loadPlaylistSelector()`: a save may have changed the playlists.
    fn on_playlists_saved(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// The tab's form differs from what is saved, which its label marks.
    fn unsaved(&self, _cx: &App) -> bool {
        false
    }

    /// The bar under the page while the tab shows: `widgets::save_bar` while the form differs from what is
    /// saved or its save is under way.
    fn save_bar(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<AnyElement> {
        None
    }
}

/// A tab's entity with its type erased, so the dashboard keeps them all in one list.
trait AnyTab {
    fn view(&self) -> AnyView;
    fn dashboard_open(&self, window: &mut Window, cx: &mut App);
    fn shown(&self, window: &mut Window, cx: &mut App);
    fn hidden(&self, window: &mut Window, cx: &mut App);
    fn poll(
        &self,
        status: &Status,
        events: &[Event],
        update: Option<&UpdateStatus>,
        now_ms: i64,
        window: &mut Window,
        cx: &mut App,
    );
    fn playlists_saved(&self, window: &mut Window, cx: &mut App);
    fn unsaved(&self, cx: &App) -> bool;
    fn save_bar(&self, window: &mut Window, cx: &mut App) -> Option<AnyElement>;
}

impl<T: TabView> AnyTab for Entity<T> {
    fn view(&self) -> AnyView {
        self.clone().into()
    }

    fn dashboard_open(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |tab, cx| tab.on_dashboard_open(window, cx));
    }

    fn shown(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |tab, cx| tab.on_tab_shown(window, cx));
    }

    fn hidden(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |tab, cx| tab.on_tab_hidden(window, cx));
    }

    fn poll(
        &self,
        status: &Status,
        events: &[Event],
        update: Option<&UpdateStatus>,
        now_ms: i64,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.update(cx, |tab, cx| {
            tab.on_poll(status, events, update, now_ms, window, cx)
        });
    }

    fn playlists_saved(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |tab, cx| tab.on_playlists_saved(window, cx));
    }

    fn unsaved(&self, cx: &App) -> bool {
        self.read(cx).unsaved(cx)
    }

    fn save_bar(&self, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
        self.update(cx, |tab, cx| tab.save_bar(window, cx))
    }
}

fn build_tab(
    tab: Tab,
    app: &AppHandle,
    flow: &Entity<UpdateFlow>,
    window: &mut Window,
    cx: &mut Context<DashboardView>,
) -> Box<dyn AnyTab> {
    match tab {
        Tab::Monitor => {
            Box::new(cx.new(|cx| MonitorView::new(app.clone(), flow.clone(), window, cx)))
        }
        Tab::Playback => Box::new(cx.new(|cx| PlaybackView::new(app.clone(), window, cx))),
        Tab::Cache => Box::new(cx.new(|_| CacheView::new(app.clone()))),
        Tab::Webhooks => Box::new(cx.new(|cx| WebhooksView::new(app.clone(), window, cx))),
        Tab::Settings => {
            Box::new(cx.new(|cx| SettingsView::new(app.clone(), flow.clone(), window, cx)))
        }
    }
}

pub struct DashboardView {
    tabs: Vec<(Tab, Box<dyn AnyTab>)>,
    /// The update banner, which Settings' Update Now shares.
    flow: Entity<UpdateFlow>,
    selected: Tab,
    uptime_ms: Option<u64>,
    connection_lost: bool,
    /// The last poll that answered found the Twitch sign-in lapsed.
    twitch_lapsed: bool,
    scroll: ScrollHandle,
    followed: Followed,
}

impl DashboardView {
    pub fn new(app: &AppHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_tabs(app, build_tab, window, cx)
    }

    fn with_tabs(
        app: &AppHandle,
        build: impl Fn(
            Tab,
            &AppHandle,
            &Entity<UpdateFlow>,
            &mut Window,
            &mut Context<Self>,
        ) -> Box<dyn AnyTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let flow = cx.new(|cx| UpdateFlow::new(app.clone(), cx));
        let tabs: Vec<_> = Tab::ALL
            .into_iter()
            .map(|tab| (tab, build(tab, app, &flow, window, cx)))
            .collect();
        for (_, tab) in &tabs {
            tab.dashboard_open(window, cx);
        }
        Self {
            tabs,
            flow,
            selected: Tab::Monitor,
            uptime_ms: None,
            connection_lost: false,
            twitch_lapsed: false,
            scroll: ScrollHandle::new(),
            followed: Followed::default(),
        }
    }

    /// How far the column is scrolled down.
    #[cfg(test)]
    pub(crate) fn scroll_offset(&self) -> gpui::Pixels {
        -self.scroll.offset().y
    }

    pub fn selected_tab(&self) -> Tab {
        self.selected
    }

    /// The view of `tab`, so a test can read that tab's own state.
    #[cfg(test)]
    pub(crate) fn tab_view(&self, tab: Tab) -> AnyView {
        self.tabs
            .iter()
            .find(|(t, _)| *t == tab)
            .map(|(_, view)| view.view())
            .expect("every tab is built")
    }

    pub fn select_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        if tab != self.selected
            && let Some((_, view)) = self.tabs.iter().find(|(t, _)| *t == self.selected)
        {
            view.hidden(window, cx);
        }
        self.selected = tab;
        if let Some((_, view)) = self.tabs.iter().find(|(t, _)| *t == tab) {
            view.shown(window, cx);
        }
        cx.notify();
    }

    pub fn on_poll(
        &mut self,
        status: &Status,
        events: &[Event],
        update: Option<&UpdateStatus>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // One time for the whole poll, as admin.js `pollOnce` renders the banner and the stream
        // line together.
        let now = now_ms(cx);
        self.flow.update(cx, |flow, cx| {
            flow.on_poll(&status.stream.state, update, now, cx)
        });
        // admin.js `renderStream` returns before the uptime while a full update runs.
        if !update_running(self.flow.read(cx).progress()) {
            self.uptime_ms = Some(status.uptime_ms);
        }
        self.twitch_lapsed = status
            .twitch
            .as_ref()
            .and_then(|twitch| twitch.sign_in.as_ref())
            .is_some_and(|sign_in| sign_in.state == LAPSED);
        for (_, tab) in &self.tabs {
            tab.poll(status, events, update, now, window, cx);
        }
        cx.notify();
    }

    /// The Monitor tab's stream card line, as the tray icon shows it.
    pub fn tray_line(&self, cx: &App) -> Option<StreamLine> {
        let (_, monitor) = self.tabs.iter().find(|(tab, _)| *tab == Tab::Monitor)?;
        let monitor = monitor.view().downcast::<MonitorView>().ok()?;
        Some(monitor.read(cx).tray_line())
    }

    pub fn on_playlists_saved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (_, tab) in &self.tabs {
            tab.playlists_saved(window, cx);
        }
    }

    pub fn set_connection_lost(&mut self, lost: bool, cx: &mut Context<Self>) {
        if self.connection_lost != lost {
            self.connection_lost = lost;
            cx.notify();
        }
    }

    /// Two polls in a row failed; a full update may have Node down.
    pub fn on_server_lost(&mut self, cx: &mut Context<Self>) {
        self.flow.update(cx, |flow, cx| flow.server_lost(cx));
    }

    fn render_header(&self) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .justify_between()
            .mb(px(32.))
            .child(
                Label::new("StreamLoop")
                    .text_size(px(20.))
                    .line_height(relative(PAGE_LINE_HEIGHT))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .children(self.uptime_ms.map(|ms| {
                Label::new(format!("Uptime: {}", format_duration(ms)))
                    .text_size(px(12.))
                    .text_color(rgb(MUTED))
            }))
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .gap_1()
            .mb(px(20.))
            .children(Tab::ALL.map(|tab| {
                let active = tab == self.selected;
                let unsaved = self
                    .tabs
                    .iter()
                    .any(|(t, view)| *t == tab && view.unsaved(cx));
                reveal_on_focus(
                    Button::new(tab.id())
                        .label(tab.label())
                        .when(unsaved, |button| {
                            button
                                .accessibility_label(format!("{}, unsaved changes", tab.label()))
                                .child(unsaved_dot(tab))
                        })
                        .custom(tab_colors(active, cx))
                        .selected(active)
                        .px_4()
                        .border_1()
                        .border_color(if active {
                            rgb(BORDER).into()
                        } else {
                            transparent_black()
                        })
                        .on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.select_tab(tab, window, cx)
                            }),
                        ),
                )
            }))
    }
}

/// admin.css `.tab` and `.tab.active`.
fn tab_colors(active: bool, cx: &App) -> ButtonCustomVariant {
    let hsla = |color: u32| -> Hsla { rgb(color).into() };
    if active {
        ButtonCustomVariant::new(cx)
            .color(hsla(SURFACE))
            .foreground(hsla(TEXT))
            .hover(hsla(SURFACE))
            .active(hsla(SURFACE))
    } else {
        ButtonCustomVariant::new(cx)
            .color(transparent_black())
            .foreground(hsla(MUTED))
            .hover(hsla(SURFACE_HOVER))
            .active(hsla(SURFACE_HOVER))
    }
}

/// The dot after a tab's label while its form differs from what is saved.
fn unsaved_dot(tab: Tab) -> impl IntoElement {
    div()
        .id(format!("{}-unsaved", tab.id()))
        .size(px(6.))
        .ml(px(6.))
        .rounded_full()
        .bg(rgb(YELLOW))
        .test_support()
}

fn lost_banner() -> impl IntoElement {
    banner(LOST_TEXT, RED, WHITE)
}

/// Until a poll finds the sign-in working again or gone.
fn lapsed_banner() -> impl IntoElement {
    banner(LAPSED_TEXT, YELLOW, BG).id("twitch-lapse-banner")
}

fn banner(text: &'static str, colour: u32, text_colour: u32) -> Div {
    div()
        .w_full()
        .flex()
        .justify_center()
        .px_4()
        .py(px(10.))
        .bg(rgb(colour))
        .child(
            Label::new(text)
                .text_size(px(14.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(text_colour)),
        )
}

impl Render for DashboardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self.tabs.iter().find(|(tab, _)| *tab == self.selected);
        let panel = shown.map(|(_, view)| view.view());
        let save_bar = shown.and_then(|(_, view)| view.save_bar(window, cx));
        let column = div()
            .id("dashboard")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(
                div().w_full().flex().justify_center().child(
                    div()
                        .w_full()
                        .max_w(px(MAX_WIDTH))
                        .px_4()
                        .py_6()
                        .child(self.render_header())
                        .child(self.render_tabs(cx))
                        .children(panel),
                ),
            );
        // The banners stay at the top and the save bar at the bottom while the page scrolls between them.
        div()
            .size_full()
            .flex()
            .flex_col()
            .when(self.connection_lost, |d| d.child(lost_banner()))
            .when(self.twitch_lapsed, |d| d.child(lapsed_banner()))
            .child(self.flow.clone())
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(FollowFocus::new(column, &self.scroll, &self.followed))
                    .child(page_scrollbar("dashboard-scrollbar", &self.scroll)),
            )
            .children(save_bar)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    use gpui::{AppContext, TestAppContext, WindowOptions, point};
    use gpui_kit::test::TestWindowExt;

    use super::*;
    use crate::{
        api::fake::FakeApi,
        app::POLL_EVERY,
        test_support::{
            answer_polls, banner_texts, config_json, open_app, sign_in_json, status_json,
        },
    };

    const LAPSED_BANNER: &str = "The Twitch sign-in ended. Open Settings and press Connect Twitch.";

    /// A live dashboard whose status carries a Twitch sign-in in `state`, or none, as from a control process
    /// older than the sign-in.
    fn signed_in(state: Option<&str>) -> Arc<FakeApi> {
        let fake = FakeApi::new();
        answer_polls(&fake);
        let mut status = status_json("live", false);
        match state {
            Some(state) => status["twitch"]["signIn"] = sign_in_json(state, Some("mychannel")),
            None => {
                status["twitch"].as_object_mut().unwrap().remove("signIn");
            }
        }
        fake.reply("GET", "/api/status", Ok(status));
        fake
    }

    struct Recorder {
        tab: Tab,
        log: Rc<RefCell<Vec<String>>>,
    }

    impl Render for Recorder {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    impl TabView for Recorder {
        fn on_dashboard_open(&mut self, _: &mut Window, _: &mut Context<Self>) {
            self.log.borrow_mut().push(format!("open {:?}", self.tab));
        }

        fn on_tab_shown(&mut self, _: &mut Window, _: &mut Context<Self>) {
            self.log.borrow_mut().push(format!("shown {:?}", self.tab));
        }

        fn on_tab_hidden(&mut self, _: &mut Window, _: &mut Context<Self>) {
            self.log.borrow_mut().push(format!("hidden {:?}", self.tab));
        }

        fn on_playlists_saved(&mut self, _: &mut Window, _: &mut Context<Self>) {
            self.log.borrow_mut().push(format!("saved {:?}", self.tab));
        }

        fn on_poll(
            &mut self,
            status: &Status,
            events: &[Event],
            update: Option<&UpdateStatus>,
            _: i64,
            _: &mut Window,
            _: &mut Context<Self>,
        ) {
            let line = format!(
                "poll {:?} {} {} {}",
                self.tab,
                status.uptime_ms,
                events.len(),
                update.is_some()
            );
            self.log.borrow_mut().push(line);
        }
    }

    type Log = Rc<RefCell<Vec<String>>>;

    fn recording(
        log: Log,
    ) -> impl Fn(
        Tab,
        &AppHandle,
        &Entity<UpdateFlow>,
        &mut Window,
        &mut Context<DashboardView>,
    ) -> Box<dyn AnyTab> {
        move |tab, _, _, _, cx| {
            Box::new(cx.new(|_| Recorder {
                tab,
                log: log.clone(),
            }))
        }
    }

    #[gpui::test]
    fn calls_the_tab_hooks(cx: &mut TestAppContext) {
        let (app, _) = open_app(cx, FakeApi::new());
        let handle = app.read_with(cx, |app, _| app.handle());
        let log = Log::default();

        let (window, dashboard) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| {
                        DashboardView::with_tabs(&handle, recording(log.clone()), window, cx)
                    })
                })
            })
            .unwrap();
        assert_eq!(
            *log.borrow(),
            [
                "open Monitor",
                "open Playback",
                "open Cache",
                "open Webhooks",
                "open Settings"
            ]
        );
        assert_eq!(
            dashboard.read_with(cx, |dashboard, _| dashboard.selected_tab()),
            Tab::Monitor
        );
        log.borrow_mut().clear();

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("tab-settings", cx);
            let status = Status {
                uptime_ms: 5000,
                ..Status::default()
            };
            dashboard.update(cx, |dashboard, cx| {
                dashboard.on_poll(&status, &[Event::default()], None, window, cx)
            });
        })
        .unwrap();

        assert_eq!(
            dashboard.read_with(cx, |dashboard, _| dashboard.selected_tab()),
            Tab::Settings
        );
        assert_eq!(
            *log.borrow(),
            [
                "hidden Monitor",
                "shown Settings",
                "poll Monitor 5000 1 false",
                "poll Playback 5000 1 false",
                "poll Cache 5000 1 false",
                "poll Webhooks 5000 1 false",
                "poll Settings 5000 1 false",
            ]
        );
    }

    #[gpui::test]
    fn every_tab_hears_a_playlist_save_from_another_view(cx: &mut TestAppContext) {
        let (app, window) = open_app(cx, FakeApi::new());
        let handle = app.read_with(cx, |app, _| app.handle());
        let log = Log::default();
        cx.update_window(window, |_, window, cx| {
            let dashboard =
                cx.new(|cx| DashboardView::with_tabs(&handle, recording(log.clone()), window, cx));
            app.update(cx, |app, cx| app.open_dashboard(dashboard, cx));
        })
        .unwrap();

        cx.update(|cx| handle.playlists_saved(cx));
        cx.run_until_parked();

        let saved: Vec<String> = log
            .borrow()
            .iter()
            .filter(|line| line.starts_with("saved"))
            .cloned()
            .collect();
        assert_eq!(
            saved,
            [
                "saved Monitor",
                "saved Playback",
                "saved Cache",
                "saved Webhooks",
                "saved Settings"
            ]
        );
    }

    #[gpui::test]
    fn the_dashboard_has_a_scrollbar_that_scrolls_the_page(cx: &mut TestAppContext) {
        // Arrange
        let fake = FakeApi::new();
        answer_polls(&fake);
        fake.reply("GET", "/api/config", Ok(config_json()));
        let (app, window) = open_app(cx, fake);
        let dashboard = app
            .read_with(cx, |app, _| app.dashboard())
            .expect("the dashboard shows");
        let bar = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.click("tab-webhooks", cx);
                window.find("dashboard-scrollbar").bounds()
            })
            .unwrap();
        let viewport = cx
            .update_window(window, |_, window, _| window.viewport_size())
            .unwrap();

        // Act: click the track near the bottom of the right edge, below the thumb.
        cx.update_window(window, |_, window, cx| {
            window.click_at(
                "dashboard-scrollbar",
                point(bar.right() - px(4.), bar.bottom() - px(20.)),
                cx,
            );
            window.render_frame(cx);
        })
        .unwrap();

        // Assert
        assert_eq!(
            bar.size, viewport,
            "the scrollbar runs along the whole window"
        );
        assert!(
            dashboard.read_with(cx, |d, _| d.scroll_offset()) > px(0.),
            "clicking the scrollbar scrolled the page"
        );
    }

    #[gpui::test]
    fn a_lapsed_sign_in_shows_a_banner(cx: &mut TestAppContext) {
        // Arrange
        let fake = signed_in(Some("lapsed"));

        // Act
        let (_, window) = open_app(cx, fake);

        // Assert
        assert_eq!(banner_texts(cx, window), [LAPSED_BANNER]);
    }

    #[gpui::test]
    fn no_banner_while_signed_in(cx: &mut TestAppContext) {
        // Arrange
        let fake = signed_in(Some("signed-in"));

        // Act
        let (_, window) = open_app(cx, fake);

        // Assert
        assert!(banner_texts(cx, window).is_empty());
    }

    #[gpui::test]
    fn no_banner_from_a_control_process_without_the_sign_in(cx: &mut TestAppContext) {
        // Arrange
        let fake = signed_in(None);

        // Act
        let (_, window) = open_app(cx, fake);

        // Assert
        assert!(banner_texts(cx, window).is_empty());
    }

    #[gpui::test]
    fn the_banner_goes_once_a_poll_finds_the_sign_in_working(cx: &mut TestAppContext) {
        // Arrange
        let fake = signed_in(Some("lapsed"));
        let (_, window) = open_app(cx, fake.clone());
        let lapsed = banner_texts(cx, window);
        let mut status = status_json("live", false);
        status["twitch"]["signIn"] = sign_in_json("signed-in", Some("mychannel"));
        fake.reply("GET", "/api/status", Ok(status));

        // Act
        cx.executor().advance_clock(POLL_EVERY);
        cx.run_until_parked();

        // Assert
        assert_eq!(lapsed, [LAPSED_BANNER]);
        assert!(banner_texts(cx, window).is_empty());
    }

    #[test]
    fn the_tabs_are_monitor_playback_cache_webhooks_settings() {
        let labels = Tab::ALL.map(Tab::label);

        assert_eq!(
            labels,
            ["Monitor", "Playback", "Cache", "Webhooks", "Settings"]
        );
    }

    #[gpui::test]
    fn switching_tabs_hides_the_old_tab_before_showing_the_new_one(cx: &mut TestAppContext) {
        let (app, _) = open_app(cx, FakeApi::new());
        let handle = app.read_with(cx, |app, _| app.handle());
        let log = Log::default();
        let (window, _) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| {
                        DashboardView::with_tabs(&handle, recording(log.clone()), window, cx)
                    })
                })
            })
            .unwrap();
        log.borrow_mut().clear();

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("tab-cache", cx);
            window.click("tab-cache", cx);
            window.click("tab-monitor", cx);
        })
        .unwrap();

        // The second click on the tab already showing hides nothing.
        assert_eq!(
            *log.borrow(),
            [
                "hidden Monitor",
                "shown Cache",
                "shown Cache",
                "hidden Cache",
                "shown Monitor"
            ]
        );
    }
}
