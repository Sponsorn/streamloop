//! Settings' Twitch sign-in: Connect Twitch, the code to enter at twitch.tv/activate, and the account it
//! signed in as.

use gpui::{
    AnyElement, ClipboardItem, Context, Div, EventEmitter, FontWeight, IntoElement, Render,
    SharedString, Task, Window, div, prelude::*, px, rgb,
};
use gpui_kit::{
    base::TestSupportExt,
    component::{
        Disableable,
        button::{Button, ButtonVariants},
        label::Label,
    },
};

use crate::{
    api::{ApiError, client::Client, types::SignIn},
    app::{AppHandle, POLL_EVERY},
    theme::{BG, BORDER, ERROR_TEXT, MONO_FONT, MUTED, TEXT, YELLOW},
    widgets::{btn, reveal_on_focus, settings_panel},
};

const SIGNED_OUT: &str = "signed-out";
const WAITING: &str = "waiting";
const CONFIRM: &str = "confirm";
const SIGNED_IN: &str = "signed-in";
pub const LAPSED: &str = "lapsed";

/// The sign-in view's element, which tests scroll into view.
const SECTION: &str = "twitch-signin";
const CONNECT_LABEL: &str = "Connect Twitch";
const SIGNED_OUT_TEXT: &str =
    "Not connected. Connect Twitch so StreamLoop can check that your channel is live.";
const GO_TO: &str = "Go to twitch.tv/activate and enter";
const OPEN_ACTIVATE: &str = "Open twitch.tv/activate";
const LOG_IN_THERE: &str =
    "Log in there as the channel you stream to. The code works for 30 minutes.";
const NOT_SEEN: &str = "Not seen live on Twitch yet.";
const LAPSED_TEXT: &str = "The Twitch sign-in ended. Connect again to keep the check working.";
/// Revoking the token leaves the app on the account's Connections page, and Twitch has no call that removes it.
const CONNECTIONS_NOTE: &str =
    "Twitch still lists StreamLoop in the account's connections. Disconnect it there too to remove it from the account.";
const CONNECTIONS_URL: &str = "https://www.twitch.tv/settings/connections";

/// The config changed on the server; Settings reloads its form.
pub enum SignInEvent {
    Changed,
}

/// The sign-in as the control process has it, and the buttons that change it.
pub struct TwitchSignInView {
    app: AppHandle,
    /// The last answer; its state is empty until the first one.
    sign_in: SignIn,
    /// A button's request is under way, so every button is disabled.
    busy: bool,
    /// Why the last button's request failed, until the next button or the next time Settings shows.
    failed: Option<SharedString>,
    /// A Disconnect signed out, until the next button or the next time Settings shows.
    disconnected: bool,
    /// Reads the sign-in every 2 s while a code is out.
    _poll: Option<Task<()>>,
}

impl EventEmitter<SignInEvent> for TwitchSignInView {}

impl TwitchSignInView {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            sign_in: SignIn::default(),
            busy: false,
            failed: None,
            disconnected: false,
            _poll: None,
        }
    }

    /// Settings shows: the sign-in as the server has it, followed while a code is out. While a button's
    /// request runs, its answer decides instead.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.failed = None;
        self.disconnected = false;
        self.follow(false, cx);
        cx.notify();
    }

    /// Settings is hidden: nothing is read until it shows again.
    pub fn stop(&mut self) {
        self._poll = None;
    }

    /// Reads the sign-in, after one poll's wait when `wait_first`, and again every 2 s while a code is out.
    /// A read that fails keeps what shows.
    fn follow(&mut self, wait_first: bool, cx: &mut Context<Self>) {
        let client = self.app.client.clone();
        self._poll = Some(cx.spawn(async move |this, cx| {
            if wait_first {
                cx.background_executor().timer(POLL_EVERY).await;
            }
            loop {
                let api = client.clone();
                let answer = cx.background_spawn(async move { api.twitch_auth() }).await;
                let waiting = this
                    .update(cx, |this, cx| {
                        if let Ok(sign_in) = answer {
                            this.show(sign_in, cx);
                        }
                        this.sign_in.state == WAITING
                    })
                    .unwrap_or(false);
                if !waiting {
                    return;
                }
                cx.background_executor().timer(POLL_EVERY).await;
            }
        }));
    }

    /// Its answer shows, or its error under the buttons. Polling stops until the answer, so an older read
    /// cannot overwrite it.
    fn send(
        &mut self,
        request: impl FnOnce(&Client) -> Result<SignIn, ApiError> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.send_then(request, |_| {}, cx);
    }

    /// `send`, with `after` run on the view once an answer shows.
    fn send_then(
        &mut self,
        request: impl FnOnce(&Client) -> Result<SignIn, ApiError> + Send + 'static,
        after: fn(&mut Self),
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.failed = None;
        self.disconnected = false;
        self._poll = None;
        cx.notify();
        let client = self.app.client.clone();
        cx.spawn(async move |this, cx| {
            let answer = cx.background_spawn(async move { request(&client) }).await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match answer {
                    Ok(sign_in) => {
                        this.show(sign_in, cx);
                        after(this);
                    }
                    Err(err) => this.failed = Some(err.to_string().into()),
                }
                if this.sign_in.state == WAITING {
                    this.follow(true, cx);
                }
                // The dashboard's lapse banner follows at once.
                this.app.poll_now(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// A move into `signed-in` or `signed-out` saved the config, which Settings then reads again.
    fn show(&mut self, sign_in: SignIn, cx: &mut Context<Self>) {
        let before = std::mem::replace(&mut self.sign_in, sign_in);
        let now = self.sign_in.state.as_str();
        if !before.state.is_empty() && before.state != now && matches!(now, SIGNED_IN | SIGNED_OUT)
        {
            cx.emit(SignInEvent::Changed);
        }
        cx.notify();
    }

    fn button(&self, id: &'static str, label: impl Into<SharedString>) -> Button {
        btn(Button::new(id).label(label)).disabled(self.busy)
    }

    fn connect_button(&self, cx: &mut Context<Self>) -> Button {
        self.button("twitch-connect", CONNECT_LABEL)
            .primary()
            .on_click(cx.listener(|this, _, _, cx| this.send(Client::twitch_connect, cx)))
    }

    fn disconnect_button(&self, cx: &mut Context<Self>) -> Button {
        self.button("twitch-disconnect", "Disconnect")
            .on_click(cx.listener(|this, _, _, cx| {
                this.send_then(
                    Client::twitch_disconnect,
                    |this| this.disconnected = this.sign_in.state == SIGNED_OUT,
                    cx,
                )
            }))
    }

    fn render_signed_out(&self, cx: &mut Context<Self>) -> Div {
        let connections = self.disconnected.then(|| {
            row()
                .justify_between()
                .child(div().flex_1().min_w_0().child(note(CONNECTIONS_NOTE, MUTED)))
                .child(reveal_on_focus(
                    btn(Button::new("twitch-open-connections").label("Open Twitch connections"))
                        .on_click(|_, _, cx| cx.open_url(CONNECTIONS_URL)),
                ))
        });
        column()
            .child(line(SIGNED_OUT_TEXT))
            .child(row().child(reveal_on_focus(self.connect_button(cx))))
            .children(connections)
    }

    fn render_waiting(&self, cx: &mut Context<Self>) -> Div {
        let code = self.sign_in.user_code.clone().unwrap_or_default();
        let copy = btn(Button::new("twitch-copy-code").label("Copy code")).on_click({
            let code = code.clone();
            move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(code.clone()))
        });
        let open = self
            .sign_in
            .verification_uri
            .clone()
            .filter(|uri| opens_on_twitch(uri))
            .map(|uri| {
                btn(Button::new("twitch-open-activate").label(OPEN_ACTIVATE))
                    .on_click(move |_, _, cx| cx.open_url(&uri))
            });
        let cancel = self
            .button("twitch-cancel", "Cancel")
            .on_click(cx.listener(|this, _, _, cx| this.send(Client::twitch_cancel, cx)));
        column()
            .child(line(GO_TO))
            .child(
                row()
                    .child(
                        div()
                            .id("twitch-code")
                            .px(px(16.))
                            .py(px(8.))
                            .bg(rgb(BG))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .rounded(px(8.))
                            .child(
                                Label::new(code)
                                    .font_family(MONO_FONT)
                                    .text_size(px(24.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(TEXT)),
                            )
                            .test_support(),
                    )
                    .child(reveal_on_focus(copy))
                    .children(open.map(reveal_on_focus)),
            )
            .child(
                row()
                    .justify_between()
                    .child(div().flex_1().min_w_0().child(note(LOG_IN_THERE, MUTED)))
                    .child(reveal_on_focus(cancel)),
            )
    }

    fn render_signed_in(&self, cx: &mut Context<Self>) -> Div {
        let login = self.sign_in.login.as_deref().unwrap_or_default();
        let account = div()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .id("twitch-connected-as")
                    .child(line(format!("Connected as {login}.")))
                    .test_support(),
            )
            .when(!self.sign_in.seen_live, |account| {
                account.child(
                    div()
                        .id("twitch-not-seen")
                        .child(note(NOT_SEEN, YELLOW))
                        .test_support(),
                )
            });
        row()
            .justify_between()
            .child(account)
            .child(reveal_on_focus(self.disconnect_button(cx)))
    }

    fn render_confirm(&self, cx: &mut Context<Self>) -> Div {
        let login = self.sign_in.login.as_deref().unwrap_or_default();
        let channel = self.sign_in.channel.as_deref().unwrap_or_default();
        let question = format!(
            "You signed in as {login}, but StreamLoop checks {channel}. Check {login} instead?"
        );
        let use_it = self
            .button("twitch-confirm-use", format!("Use {login}"))
            .primary()
            .on_click(
                cx.listener(|this, _, _, cx| this.send(|client| client.twitch_confirm(true), cx)),
            );
        let cancel = self.button("twitch-confirm-cancel", "Cancel").on_click(
            cx.listener(|this, _, _, cx| this.send(|client| client.twitch_confirm(false), cx)),
        );
        column().child(line(question)).child(
            row()
                .child(reveal_on_focus(use_it))
                .child(reveal_on_focus(cancel)),
        )
    }

    /// A lapsed sign-in is still stored, so Disconnect forgets it as from `signed-in`.
    fn render_lapsed(&self, cx: &mut Context<Self>) -> Div {
        column().child(line(LAPSED_TEXT)).child(
            row()
                .child(reveal_on_focus(self.connect_button(cx)))
                .child(reveal_on_focus(self.disconnect_button(cx))),
        )
    }
}

impl Render for TwitchSignInView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state: Option<AnyElement> = match self.sign_in.state.as_str() {
            SIGNED_OUT => Some(self.render_signed_out(cx).into_any_element()),
            WAITING => Some(self.render_waiting(cx).into_any_element()),
            CONFIRM => Some(self.render_confirm(cx).into_any_element()),
            SIGNED_IN => Some(self.render_signed_in(cx).into_any_element()),
            LAPSED => Some(self.render_lapsed(cx).into_any_element()),
            // No answer yet, or a control process older than the sign-in: only the own app's fields show.
            _ => None,
        };
        let error = self
            .failed
            .clone()
            .or_else(|| self.sign_in.error.clone().map(SharedString::from));
        div()
            .id(SECTION)
            .when_some(state, |section, state| {
                section.child(
                    settings_panel()
                        .mt(px(12.))
                        .child(state)
                        .children(error.map(|error| {
                            div()
                                .id("twitch-error")
                                .mt(px(12.))
                                .child(note(error, ERROR_TEXT))
                                .test_support()
                        })),
                )
            })
            .test_support()
    }
}

/// Whether the code's page is one of Twitch's own, the only kind the Open button hands to the browser.
fn opens_on_twitch(uri: &str) -> bool {
    uri.starts_with("https://www.twitch.tv/")
}

fn column() -> Div {
    div().flex().flex_col().gap(px(12.))
}

fn row() -> Div {
    div().flex().flex_wrap().items_center().gap(px(12.))
}

/// A line in the page's text colour.
fn line(text: impl Into<SharedString>) -> Label {
    Label::new(text).text_size(px(14.)).text_color(rgb(TEXT))
}

/// A smaller line in `colour`.
fn note(text: impl Into<SharedString>, colour: u32) -> Label {
    Label::new(text).text_size(px(13.)).text_color(rgb(colour))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::{AnyWindowHandle, ElementId, TestAppContext};
    use gpui_kit::test::TestWindowExt;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        api::{ApiError, fake::FakeApi},
        app::POLL_EVERY,
        test_support::{
            UPDATE_RUNNING, answer_polls, config_json, count, open_app, reveal_in_page, shows,
            sign_in_json,
        },
    };

    const AUTH: &str = "/api/twitch/auth";
    const SIGNED_OUT_TEXT: &str =
        "Not connected. Connect Twitch so StreamLoop can check that your channel is live.";
    const GO_TO: &str = "Go to twitch.tv/activate and enter";
    const LOG_IN_THERE: &str =
        "Log in there as the channel you stream to. The code works for 30 minutes.";
    const NOT_SEEN: &str = "Not seen live on Twitch yet.";
    const LAPSED_TEXT: &str = "The Twitch sign-in ended. Connect again to keep the check working.";
    const NO_ANSWER: &str = "Twitch did not answer. Try again.";
    const ACTIVATE_URL: &str = "https://www.twitch.tv/activate?public=true&device-code=RDZRQQPW";
    const CONNECTIONS_NOTE: &str =
        "Twitch still lists StreamLoop in the account's connections. Disconnect it there too to remove it from the account.";
    const CONNECTIONS_URL: &str = "https://www.twitch.tv/settings/connections";

    /// Controls on the Settings tab the wheel can be sent to: the window draws only part of the tab.
    const LANDMARKS: [&str; 7] = [
        "tab-settings",
        "set-ingest",
        "set-stream-key",
        "twitch-enabled-toggle",
        "set-twitch-own-app",
        "autostart-toggle",
        "quit-btn",
    ];

    /// A live dashboard whose sign-in reads `auth`.
    fn scripted(auth: Value) -> Arc<FakeApi> {
        let fake = FakeApi::new();
        answer_polls(&fake);
        fake.reply("GET", "/api/config", Ok(config_json()));
        fake.reply("GET", AUTH, Ok(auth));
        fake
    }

    /// Opens the app on `fake` and picks the Settings tab.
    fn open_settings(cx: &mut TestAppContext, fake: &Arc<FakeApi>) -> AnyWindowHandle {
        let (_, window) = open_app(cx, fake.clone());
        click(cx, window, "tab-settings");
        window
    }

    fn reveal(cx: &mut TestAppContext, window: AnyWindowHandle, id: impl Into<ElementId>) {
        let id = id.into();
        cx.update_window(window, |_, window, cx| {
            reveal_in_page(window, cx, &id, LANDMARKS.map(ElementId::from))
        })
        .unwrap();
    }

    fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: impl Into<ElementId>) {
        let id = id.into();
        reveal(cx, window, id.clone());
        cx.update_window(window, |_, window, cx| window.click(id, cx))
            .unwrap();
        cx.run_until_parked();
    }

    /// Whether the sign-in section shows `text`, once it is scrolled into view.
    fn section_shows(cx: &mut TestAppContext, window: AnyWindowHandle, text: &str) -> bool {
        reveal(cx, window, SECTION);
        shows(cx, window, text)
    }

    fn present(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) -> bool {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.try_find(id).is_some()
        })
        .unwrap()
    }

    /// A button's label and whether it is disabled.
    fn button(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        id: &'static str,
    ) -> (Option<String>, bool) {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let button = window.find(id);
            (
                button.label().map(str::to_string),
                button.disabled() == Some(true),
            )
        })
        .unwrap()
    }

    fn bodies(fake: &FakeApi, path: &str) -> Vec<Value> {
        fake.posts()
            .into_iter()
            .filter(|r| r.path == path)
            .map(|r| r.body.unwrap_or_default())
            .collect()
    }

    /// Moves the clock on by one poll.
    fn poll(cx: &mut TestAppContext) {
        cx.executor().advance_clock(POLL_EVERY);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_signed_out_section_offers_connect(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("signed-out", None));

        // Act
        let window = open_settings(cx, &fake);

        // Assert
        assert!(section_shows(cx, window, SIGNED_OUT_TEXT));
        assert_eq!(
            button(cx, window, "twitch-connect"),
            (Some("Connect Twitch".into()), false)
        );
        assert!(!present(cx, window, "twitch-disconnect"));
        assert!(!present(cx, window, "twitch-open-connections"));
        assert_eq!(count(&fake, "GET", AUTH), 1);
    }

    #[gpui::test]
    fn connect_shows_the_code_and_the_activate_button(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("signed-out", None));
        fake.reply(
            "POST",
            "/api/twitch/connect",
            Ok(sign_in_json("waiting", None)),
        );
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-connect");

        // Assert
        assert_eq!(count(&fake, "POST", "/api/twitch/connect"), 1);
        assert!(section_shows(cx, window, GO_TO));
        assert!(present(cx, window, "twitch-code"));
        assert!(shows(cx, window, "RDZRQQPW"));
        assert!(shows(cx, window, LOG_IN_THERE));
        assert_eq!(
            button(cx, window, "twitch-open-activate").0.as_deref(),
            Some("Open twitch.tv/activate")
        );
        assert_eq!(
            button(cx, window, "twitch-cancel").0.as_deref(),
            Some("Cancel")
        );
        assert!(!present(cx, window, "twitch-connect"));
    }

    #[gpui::test]
    fn copy_code_puts_the_code_on_the_clipboard(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("waiting", None));
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-copy-code");

        // Assert
        assert_eq!(
            button(cx, window, "twitch-copy-code").0.as_deref(),
            Some("Copy code")
        );
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("RDZRQQPW")
        );
        assert!(fake.posts().is_empty());
    }

    #[gpui::test]
    fn the_activate_button_opens_the_page_twitch_named(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("waiting", None));
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-open-activate");

        // Assert
        assert_eq!(cx.opened_url().as_deref(), Some(ACTIVATE_URL));
        assert!(fake.posts().is_empty());
    }

    #[test]
    fn opens_only_twitch_s_own_pages() {
        assert!(opens_on_twitch(ACTIVATE_URL));
        assert!(opens_on_twitch("https://www.twitch.tv/activate"));
        assert!(!opens_on_twitch("http://www.twitch.tv/activate"));
        assert!(!opens_on_twitch(
            "https://www.twitch.tv.example.com/activate"
        ));
        assert!(!opens_on_twitch("https://twitch.tv/activate"));
        assert!(!opens_on_twitch("file:///C:/Windows/System32/calc.exe"));
        assert!(!opens_on_twitch(""));
    }

    #[gpui::test]
    fn a_code_with_a_page_off_twitch_shows_no_open_button(cx: &mut TestAppContext) {
        // Arrange
        let mut waiting = sign_in_json("waiting", None);
        waiting["verificationUri"] = json!("https://example.com/activate");
        let fake = scripted(waiting);

        // Act
        let window = open_settings(cx, &fake);

        // Assert
        assert!(section_shows(cx, window, GO_TO));
        assert!(shows(cx, window, "RDZRQQPW"));
        assert!(!present(cx, window, "twitch-open-activate"));
        assert_eq!(cx.opened_url(), None);
    }

    #[gpui::test]
    fn the_section_polls_while_waiting_and_switches_on_approval(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("waiting", None));
        let window = open_settings(cx, &fake);
        poll(cx);
        poll(cx);
        let while_waiting = count(&fake, "GET", AUTH);

        // Act: Twitch approves, and the next poll reads it.
        fake.reply(
            "GET",
            AUTH,
            Ok(sign_in_json("signed-in", Some("mychannel"))),
        );
        poll(cx);
        let on_approval = count(&fake, "GET", AUTH);
        for _ in 0..5 {
            poll(cx);
        }

        // Assert
        assert_eq!(
            while_waiting, 3,
            "one read as Settings opened, then one every 2 s"
        );
        assert_eq!(on_approval, 4);
        assert!(section_shows(cx, window, "Connected as mychannel."));
        assert_eq!(
            count(&fake, "GET", AUTH),
            on_approval,
            "no reads once the code is used"
        );
    }

    #[gpui::test]
    fn no_poll_runs_while_another_tab_shows(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("waiting", None));
        let window = open_settings(cx, &fake);
        let opened = count(&fake, "GET", AUTH);

        // Act
        click(cx, window, "tab-monitor");
        for _ in 0..5 {
            poll(cx);
        }
        let hidden = count(&fake, "GET", AUTH);
        click(cx, window, "tab-settings");

        // Assert
        assert_eq!(hidden, opened);
        assert_eq!(
            count(&fake, "GET", AUTH),
            opened + 1,
            "read again as Settings shows"
        );
    }

    #[gpui::test]
    fn cancel_goes_back_to_connect(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("waiting", None));
        fake.reply(
            "POST",
            "/api/twitch/cancel",
            Ok(sign_in_json("signed-out", None)),
        );
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-cancel");
        let reads = count(&fake, "GET", AUTH);
        for _ in 0..5 {
            poll(cx);
        }

        // Assert
        assert_eq!(count(&fake, "POST", "/api/twitch/cancel"), 1);
        assert_eq!(count(&fake, "POST", "/api/twitch/disconnect"), 0);
        assert!(present(cx, window, "twitch-connect"));
        assert!(!present(cx, window, "twitch-code"));
        assert_eq!(
            count(&fake, "GET", AUTH),
            reads,
            "no reads once the code is gone"
        );
    }

    #[gpui::test]
    fn cancel_keeps_a_stored_sign_in(cx: &mut TestAppContext) {
        // Arrange: a second Connect while signed in, cancelled before the code was used.
        let fake = scripted(sign_in_json("waiting", Some("mychannel")));
        fake.reply(
            "POST",
            "/api/twitch/cancel",
            Ok(sign_in_json("signed-in", Some("mychannel"))),
        );
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-cancel");

        // Assert
        assert_eq!(count(&fake, "POST", "/api/twitch/cancel"), 1);
        assert_eq!(count(&fake, "POST", "/api/twitch/disconnect"), 0);
        assert!(section_shows(cx, window, "Connected as mychannel."));
    }

    #[gpui::test]
    fn a_confirm_asks_before_switching_channels(cx: &mut TestAppContext) {
        // Arrange
        let mut confirm = sign_in_json("confirm", Some("newchannel"));
        confirm["channel"] = json!("oldchannel");
        let fake = scripted(confirm);
        fake.reply(
            "POST",
            "/api/twitch/confirm",
            Ok(sign_in_json("signed-in", Some("newchannel"))),
        );
        let window = open_settings(cx, &fake);
        let asked = (
            section_shows(
                cx,
                window,
                "You signed in as newchannel, but StreamLoop checks oldchannel. Check newchannel instead?",
            ),
            button(cx, window, "twitch-confirm-use").0,
            button(cx, window, "twitch-confirm-cancel").0,
        );

        // Act
        click(cx, window, "twitch-confirm-use");

        // Assert
        assert_eq!(
            asked,
            (true, Some("Use newchannel".into()), Some("Cancel".into()))
        );
        assert_eq!(
            bodies(&fake, "/api/twitch/confirm"),
            [json!({ "use": true })]
        );
        assert!(section_shows(cx, window, "Connected as newchannel."));
    }

    #[gpui::test]
    fn cancelling_a_confirm_keeps_the_old_channel(cx: &mut TestAppContext) {
        // Arrange
        let mut confirm = sign_in_json("confirm", Some("newchannel"));
        confirm["channel"] = json!("oldchannel");
        let fake = scripted(confirm);
        fake.reply(
            "POST",
            "/api/twitch/confirm",
            Ok(sign_in_json("signed-out", None)),
        );
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-confirm-cancel");

        // Assert
        assert_eq!(
            bodies(&fake, "/api/twitch/confirm"),
            [json!({ "use": false })]
        );
        assert!(present(cx, window, "twitch-connect"));
    }

    #[gpui::test]
    fn a_signed_in_section_names_the_channel(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("signed-in", Some("mychannel")));

        // Act
        let window = open_settings(cx, &fake);

        // Assert
        assert!(section_shows(cx, window, "Connected as mychannel."));
        assert!(present(cx, window, "twitch-connected-as"));
        assert_eq!(
            button(cx, window, "twitch-disconnect"),
            (Some("Disconnect".into()), false)
        );
        assert!(!present(cx, window, "twitch-not-seen"));
        assert!(!present(cx, window, "twitch-connect"));
    }

    #[gpui::test]
    fn a_channel_not_seen_live_yet_says_so(cx: &mut TestAppContext) {
        // Arrange
        let mut signed_in = sign_in_json("signed-in", Some("mychannel"));
        signed_in["seenLive"] = json!(false);
        let fake = scripted(signed_in);

        // Act
        let window = open_settings(cx, &fake);

        // Assert
        assert!(present(cx, window, "twitch-not-seen"));
        assert!(section_shows(cx, window, NOT_SEEN));
    }

    #[gpui::test]
    fn disconnect_posts_and_shows_connect_again(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("signed-in", Some("mychannel")));
        fake.reply(
            "POST",
            "/api/twitch/disconnect",
            Ok(sign_in_json("signed-out", None)),
        );
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-disconnect");

        // Assert
        assert_eq!(count(&fake, "POST", "/api/twitch/disconnect"), 1);
        assert!(section_shows(cx, window, SIGNED_OUT_TEXT));
        assert!(present(cx, window, "twitch-connect"));
        assert!(!present(cx, window, "twitch-connected-as"));
    }

    #[gpui::test]
    fn disconnect_points_to_twitch_s_connections_page(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("signed-in", Some("mychannel")));
        fake.reply(
            "POST",
            "/api/twitch/disconnect",
            Ok(sign_in_json("signed-out", None)),
        );
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-disconnect");
        click(cx, window, "twitch-open-connections");

        // Assert
        assert!(section_shows(cx, window, CONNECTIONS_NOTE));
        assert_eq!(
            button(cx, window, "twitch-open-connections").0.as_deref(),
            Some("Open Twitch connections")
        );
        assert_eq!(cx.opened_url().as_deref(), Some(CONNECTIONS_URL));
    }

    #[gpui::test]
    fn the_connections_note_goes_when_settings_shows_again(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("signed-in", Some("mychannel")));
        fake.reply(
            "POST",
            "/api/twitch/disconnect",
            Ok(sign_in_json("signed-out", None)),
        );
        let window = open_settings(cx, &fake);
        click(cx, window, "twitch-disconnect");
        fake.reply("GET", AUTH, Ok(sign_in_json("signed-out", None)));

        // Act
        click(cx, window, "tab-monitor");
        click(cx, window, "tab-settings");

        // Assert
        assert!(section_shows(cx, window, SIGNED_OUT_TEXT));
        assert!(!shows(cx, window, CONNECTIONS_NOTE));
        assert!(!present(cx, window, "twitch-open-connections"));
    }

    #[gpui::test]
    fn a_lapsed_sign_in_offers_connect_again(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("lapsed", Some("mychannel")));

        // Act
        let window = open_settings(cx, &fake);

        // Assert
        assert!(section_shows(cx, window, LAPSED_TEXT));
        assert_eq!(
            button(cx, window, "twitch-connect"),
            (Some("Connect Twitch".into()), false)
        );
        assert!(present(cx, window, "twitch-disconnect"));
    }

    #[gpui::test]
    fn a_connect_error_shows_under_the_button(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("signed-out", None));
        fake.reply(
            "POST",
            "/api/twitch/connect",
            Err(ApiError::Server(NO_ANSWER.into())),
        );
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-connect");

        // Assert
        assert!(section_shows(cx, window, NO_ANSWER));
        let (error, connect) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (
                    window.find("twitch-error").bounds(),
                    window.find("twitch-connect").bounds(),
                )
            })
            .unwrap();
        assert!(
            error.top() >= connect.bottom(),
            "{error:?} under {connect:?}"
        );
        assert_eq!(
            button(cx, window, "twitch-connect"),
            (Some("Connect Twitch".into()), false)
        );
    }

    #[gpui::test]
    fn a_refusal_during_an_update_shows_under_the_buttons(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("signed-in", Some("mychannel")));
        fake.reply(
            "POST",
            "/api/twitch/disconnect",
            Err(ApiError::Server(UPDATE_RUNNING.into())),
        );
        let window = open_settings(cx, &fake);

        // Act
        click(cx, window, "twitch-disconnect");

        // Assert
        assert!(section_shows(cx, window, UPDATE_RUNNING));
        assert!(shows(cx, window, "Connected as mychannel."));
    }

    #[gpui::test]
    fn the_sign_in_error_from_the_server_shows_under_the_button(cx: &mut TestAppContext) {
        // Arrange
        let why = "The sign-in did not finish on Twitch. Press Connect Twitch to get a new code.";
        let mut refused = sign_in_json("signed-out", None);
        refused["error"] = json!(why);
        let fake = scripted(refused);

        // Act
        let window = open_settings(cx, &fake);

        // Assert
        assert!(section_shows(cx, window, why));
    }

    #[gpui::test]
    fn a_second_click_while_connecting_sends_nothing(cx: &mut TestAppContext) {
        // Arrange
        let fake = scripted(sign_in_json("signed-out", None));
        fake.reply(
            "POST",
            "/api/twitch/connect",
            Ok(sign_in_json("waiting", None)),
        );
        let window = open_settings(cx, &fake);
        reveal(cx, window, "twitch-connect");

        // Act
        cx.update_window(window, |_, window, cx| {
            window.click("twitch-connect", cx);
            window.click("twitch-connect", cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Assert
        assert_eq!(count(&fake, "POST", "/api/twitch/connect"), 1);
    }
}
