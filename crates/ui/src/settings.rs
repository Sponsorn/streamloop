//! The Settings tab (index.html `#panel-settings`): playlists, the stream, the Twitch check,
//! startup, updates and Quit StreamLoop.

use gpui::{
    AnyElement, App, AppContext, Context, Div, Entity, FontWeight, HighlightStyle, IntoElement,
    Render, SharedString, Subscription, Window, div, prelude::*, px, rgb,
};
use gpui_kit::component::{
    Disableable, Sizable,
    button::{Button, ButtonVariants},
    input::InputState,
    label::Label,
    switch::Switch,
};
use serde_json::{Value, json};
use streamloop_common::stream_key;

use crate::{
    api::types::Config,
    app::{AppHandle, ToastKind},
    dashboard::TabView,
    logic::{
        admin::{
            PlaylistEntry, check_update_result, collect_playlists, stream_key_state, without_blanks,
        },
        autostart_label, changed_fields,
    },
    quit,
    theme::MUTED,
    twitch_signin::{SignInEvent, TwitchSignInView},
    update::UpdateFlow,
    widgets::{
        ActionView, Busy, PlaylistRowIds, PlaylistRows, RestartNote, Run, SAVE_RESET, btn,
        form_group, hint, put_text, reload_warning, reveal_on_focus, rich, save_bar, section,
        settings_panel, summary_button, text_input, text_of, toggle_row,
    },
};

pub const NOTE: RestartNote = RestartNote {
    id: "set-restart-note",
    button: "set-restart-stream",
    text: "The new ingest URL applies after the stream restarts. Viewers see a short drop.",
};

const ROW_IDS: PlaylistRowIds = PlaylistRowIds {
    id: "set-pl-id",
    name: "set-pl-name",
    remove: "set-pl-remove",
    add: "set-add-playlist",
};

const SAVE_LABEL: &str = "Save Settings";
const PLAYLISTS_HINT: &str = "Playlists play in this order, then start over. To switch now, press ▶ on a video on the Monitor tab.";
const INGEST_HINT: &str =
    "The default is rtmp://live.twitch.tv/app. A blank field keeps the saved URL.";
const TWITCH_LABEL: &str = "Check that Twitch is receiving the stream";
const TWITCH_DESC: &str = "Restart the stream when the encoder runs but the channel is offline, or when the picture on Twitch stops moving (for example after Twitch's 48-hour disconnect)";
const OWN_APP: &str = "Use your own Twitch app instead";
/// The config fields a Twitch sign-in saves.
const SIGN_IN_FIELDS: [&str; 2] = ["twitchLivenessEnabled", "twitchChannel"];
const AUTOSTART_LABEL: &str = "Start StreamLoop when I sign in to Windows";
const AUTO_START_LABEL: &str = "Start the stream when StreamLoop starts";
const AUTO_START_DESC: &str = "When off, StreamLoop comes up without streaming and waits for Start";
const CHECK_LABEL: &str = "Check for Updates";
const YTDLP_LABEL: &str = "Update yt-dlp";
const YTDLP_HINT: &str = "yt-dlp updates itself on startup. Update it by hand if playlists show fewer videos than expected.";
const QUIT_LABEL: &str = "Quit StreamLoop";

/// The Settings tab, with admin.js's settings variables as fields.
pub struct SettingsView {
    app: AppHandle,
    /// The dashboard's update banner, which Update Now runs and a check renders.
    flow: Entity<UpdateFlow>,
    busy: Busy,
    playlists: Entity<PlaylistRows>,
    ingest: Entity<InputState>,
    /// Masked. The key stays here until the one `POST /api/stream-key` that saves it.
    stream_key: Entity<InputState>,
    client_id: Entity<InputState>,
    /// Masked. It shows what the server sent, `********` for a saved secret.
    client_secret: Entity<InputState>,
    channel: Entity<InputState>,
    sign_in: Entity<TwitchSignInView>,
    /// `supervisor.streamKeySet`: the state line, Set or Replace, and the key's placeholder.
    key_set: bool,
    key_saving: bool,
    twitch_enabled: bool,
    /// The fields of an install's own Twitch app show.
    own_app_open: bool,
    /// `settingsConfig`: the config the form was filled from, which a save is measured against.
    loaded: Value,
    /// `settingsLoaded`.
    form_loaded: bool,
    /// Counts form loads; an answer to an older one is dropped.
    form_loads: usize,
    form_loading: bool,
    /// The last form load's error, until a load works.
    load_error: Option<SharedString>,
    save_label: &'static str,
    save_disabled: bool,
    autostart: bool,
    /// `#autostart-target`.
    autostart_target: SharedString,
    auto_start_stream: bool,
    checking: bool,
    check_result: SharedString,
    /// `#settings-update-btn` shows after a check that found an update, unless in dev mode.
    update_now_shown: bool,
    ytdlp_updating: bool,
    ytdlp_result: SharedString,
    _notes: Subscription,
    _sign_in_changed: Subscription,
}

impl SettingsView {
    pub fn new(
        app: AppHandle,
        flow: Entity<UpdateFlow>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let playlists = cx.new(|_| PlaylistRows::new(app.clone(), ROW_IDS));
        let sign_in = cx.new(|_| TwitchSignInView::new(app.clone()));
        let sign_in_changed = cx.subscribe_in(
            &sign_in,
            window,
            |this, _, SignInEvent::Changed, window, cx| this.reload_sign_in_fields(window, cx),
        );
        let (_, _, key_placeholder) = stream_key_state(false);
        let input = |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        Self {
            app,
            flow,
            busy: Busy::default(),
            playlists,
            ingest: input("rtmp://live.twitch.tv/app", window, cx),
            stream_key: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(key_placeholder)
            }),
            client_id: input("Your Twitch application Client ID", window, cx),
            client_secret: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("Your Twitch application Client Secret")
            }),
            channel: input("Your Twitch channel name (lowercase)", window, cx),
            sign_in,
            key_set: false,
            key_saving: false,
            twitch_enabled: false,
            own_app_open: false,
            loaded: Value::Null,
            form_loaded: false,
            form_loads: 0,
            form_loading: false,
            load_error: None,
            save_label: SAVE_LABEL,
            save_disabled: false,
            autostart: false,
            autostart_target: "-".into(),
            auto_start_stream: true,
            checking: false,
            check_result: SharedString::default(),
            update_now_shown: false,
            ytdlp_updating: false,
            ytdlp_result: SharedString::default(),
            _notes: RestartNote::observe(cx),
            _sign_in_changed: sign_in_changed,
        }
    }

    /// admin.js `loadSettings`.
    fn load_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form_loads += 1;
        let load = self.form_loads;
        self.form_loading = true;
        let client = self.app.client.clone();
        cx.spawn_in(window, async move |this, cx| {
            let answer = cx.background_spawn(async move { client.config() }).await;
            this.update_in(cx, |this, window, cx| {
                if this.form_loads != load {
                    return;
                }
                this.form_loading = false;
                match answer {
                    Ok(config) => {
                        this.load_error = None;
                        this.fill(config, window, cx);
                    }
                    Err(err) => {
                        let error = SharedString::from(err.to_string());
                        this.load_error = Some(error.clone());
                        this.app.toast(
                            format!("Could not load settings: {error}"),
                            ToastKind::Error,
                            cx,
                        );
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn fill(&mut self, config: Value, window: &mut Window, cx: &mut Context<Self>) {
        let settings = Config::from_value(&config);
        self.playlists
            .update(cx, |rows, cx| rows.set(&settings.playlists, window, cx));
        put_text(&self.ingest, &settings.supervisor.ingest_url, window, cx);
        self.show_key_state(settings.supervisor.stream_key_set, window, cx);
        self.twitch_enabled = settings.twitch_liveness_enabled;
        put_text(&self.client_id, &settings.twitch_client_id, window, cx);
        put_text(
            &self.client_secret,
            &settings.twitch_client_secret,
            window,
            cx,
        );
        put_text(&self.channel, &settings.twitch_channel, window, cx);
        self.auto_start_stream = settings.auto_start_stream;
        self.loaded = config;
        self.form_loaded = true;
        cx.notify();
    }

    /// A sign-in saved the Twitch check's switch and channel. Both come from the server again, as saved, and
    /// the rest of the form keeps what was typed.
    fn reload_sign_in_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.form_loaded {
            self.load_form(window, cx);
            return;
        }
        let client = self.app.client.clone();
        cx.spawn_in(window, async move |this, cx| {
            let answer = cx.background_spawn(async move { client.config() }).await;
            this.update_in(cx, |this, window, cx| match answer {
                Ok(config) if this.form_loaded => {
                    let settings = Config::from_value(&config);
                    this.twitch_enabled = settings.twitch_liveness_enabled;
                    put_text(&this.channel, &settings.twitch_channel, window, cx);
                    for field in SIGN_IN_FIELDS {
                        this.loaded[field] = config[field].clone();
                    }
                    cx.notify();
                }
                // A save's own reload since then fills the whole form.
                Ok(_) => {}
                Err(err) => this.app.toast(
                    format!("Could not load settings: {err}"),
                    ToastKind::Error,
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    /// admin.js `renderStreamKeyState`.
    fn show_key_state(&mut self, is_set: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.key_set = is_set;
        let (_, _, placeholder) = stream_key_state(is_set);
        self.stream_key.update(cx, |state, cx| {
            state.set_placeholder(placeholder, window, cx)
        });
    }

    /// admin.js `handleStreamKeySet`. The key goes out once, untrimmed, and the field is emptied
    /// only when the server took it.
    fn set_stream_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.key_saving {
            return;
        }
        let key = text_of(&self.stream_key, cx);
        if key.trim().is_empty() {
            self.app
                .toast("Paste the stream key first.", ToastKind::Error, cx);
            return;
        }
        let ingest = text_of(&self.ingest, cx);
        // A blank field keeps the saved ingest, which only the server knows.
        if !ingest.trim().is_empty()
            && let Some(problem) = stream_key::problem(&key, &ingest)
        {
            self.app.toast(problem, ToastKind::Error, cx);
            return;
        }
        self.key_saving = true;
        cx.notify();
        let client = self.app.client.clone();
        cx.spawn_in(window, async move |this, cx| {
            let answer = cx
                .background_spawn(async move { client.set_stream_key(&key, &ingest) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.key_saving = false;
                match answer {
                    Ok(()) => {
                        put_text(&this.stream_key, "", window, cx);
                        this.show_key_state(true, window, cx);
                        this.app.toast("Stream key saved.", ToastKind::Success, cx);
                    }
                    Err(err) => this.app.toast(
                        format!("Could not save the stream key: {err}"),
                        ToastKind::Error,
                        cx,
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// admin.js `handleSettingsSave`.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.save_disabled {
            return;
        }
        if !self.form_loaded {
            // Measured against no config, every field would go out and blank the saved settings.
            match &self.load_error {
                Some(error) => self.app.toast(
                    format!("Could not load settings: {error}"),
                    ToastKind::Error,
                    cx,
                ),
                None if !self.form_loading => self.load_form(window, cx),
                None => {}
            }
            return;
        }
        let Ok(playlists) = self.playlists.update(cx, |rows, cx| rows.collect(cx)) else {
            return;
        };
        if playlists.is_empty() {
            self.app
                .toast("Add at least one playlist.", ToastKind::Error, cx);
            return;
        }
        let body = changed_fields(&self.loaded, &self.edited(playlists, cx));
        self.save_disabled = true;
        if body.as_object().is_none_or(|b| b.is_empty()) {
            self.save_label = "No changes";
            self.reset_save_button(cx);
            cx.notify();
            return;
        }
        self.save_label = "Saving...";
        cx.notify();
        let client = self.app.client.clone();
        cx.spawn_in(window, async move |this, cx| {
            let answer = cx
                .background_spawn(async move { client.save_config(body) })
                .await;
            this.update_in(cx, |this, window, cx| {
                match answer {
                    Ok(saved) => {
                        reload_warning(&this.app, &saved, cx);
                        this.save_label = "Saved";
                        if saved.restart_required {
                            NOTE.show(cx);
                        }
                        this.form_loaded = false;
                        this.load_form(window, cx);
                        this.app.playlists_saved(cx);
                    }
                    Err(err) => {
                        this.app
                            .toast(format!("Could not save: {err}"), ToastKind::Error, cx)
                    }
                }
                this.reset_save_button(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The form as a save measures it against the loaded config.
    fn edited(&self, playlists: Vec<PlaylistEntry>, cx: &App) -> Value {
        json!({
            "playlists": playlists,
            "supervisor": without_blanks(json!({ "ingestUrl": text_of(&self.ingest, cx).trim() })),
            "twitchLivenessEnabled": self.twitch_enabled,
            "twitchClientId": text_of(&self.client_id, cx).trim(),
            "twitchClientSecret": text_of(&self.client_secret, cx),
            "twitchChannel": text_of(&self.channel, cx).trim(),
        })
    }

    /// The form differs from the loaded config, as a save would find it. A playlist row that would not save
    /// counts as a change.
    fn has_changes(&self, cx: &App) -> bool {
        if !self.form_loaded {
            return false;
        }
        let Ok(playlists) = collect_playlists(&self.playlists.read(cx).texts(cx)) else {
            return true;
        };
        let changed = changed_fields(&self.loaded, &self.edited(playlists, cx));
        changed.as_object().is_some_and(|fields| !fields.is_empty())
    }

    /// The form again from the loaded config.
    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.form_loaded && !self.save_disabled {
            self.fill(self.loaded.clone(), window, cx);
        }
    }

    fn reset_save_button(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_RESET).await;
            this.update(cx, |this, cx| {
                this.save_label = SAVE_LABEL;
                this.save_disabled = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// admin.js `loadAutostart`. A failed read leaves the switch as it is.
    fn load_autostart(&mut self, cx: &mut Context<Self>) {
        let client = self.app.client.clone();
        cx.spawn(async move |this, cx| {
            let answer = cx.background_spawn(async move { client.autostart() }).await;
            this.update(cx, |this, cx| {
                match answer {
                    Ok(status) => {
                        // On only when it starts this install, so a file another install owns offers the takeover.
                        this.autostart = status.this_install;
                        this.autostart_target = autostart_label(&status).into();
                    }
                    Err(_) => this.autostart_target = "-".into(),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// admin.js `handleAutostartToggle`: the change, then the state as the server reads it.
    fn change_autostart(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.autostart = enabled;
        cx.notify();
        let client = self.app.client.clone();
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_spawn(async move { client.set_autostart(enabled) })
                .await;
            this.update(cx, |this, cx| {
                if let Err(err) = answer {
                    this.app.toast(
                        format!("Could not change autostart: {err}"),
                        ToastKind::Error,
                        cx,
                    );
                }
                this.load_autostart(cx);
            })
            .ok();
        })
        .detach();
    }

    /// admin.js `handleAutoStartStreamToggle`: a failed save puts the switch back.
    fn change_auto_start_stream(&mut self, on: bool, cx: &mut Context<Self>) {
        self.auto_start_stream = on;
        cx.notify();
        let client = self.app.client.clone();
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_spawn(
                    async move { client.save_config(json!({ "autoStartStream": on })) },
                )
                .await;
            this.update(cx, |this, cx| match answer {
                Ok(saved) => reload_warning(&this.app, &saved, cx),
                Err(err) => {
                    this.app.toast(
                        format!("Could not change the setting: {err}"),
                        ToastKind::Error,
                        cx,
                    );
                    this.auto_start_stream = !on;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// admin.js `handleCheckUpdate`. An update on offer also goes to the banner.
    fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if self.checking {
            return;
        }
        self.checking = true;
        self.check_result = SharedString::default();
        cx.notify();
        let client = self.app.client.clone();
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_spawn(async move { client.update_check() })
                .await;
            this.update(cx, |this, cx| {
                this.checking = false;
                match answer {
                    Ok(status) => {
                        this.check_result = check_update_result(&status).into();
                        this.update_now_shown = status.update_available && !status.is_dev_mode;
                        if status.update_available {
                            this.flow
                                .update(cx, |flow, cx| flow.show_status(&status, cx));
                        }
                    }
                    Err(err) => this.check_result = format!("Check failed: {err}").into(),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// admin.js `handleYtdlpUpdate`.
    fn update_ytdlp(&mut self, cx: &mut Context<Self>) {
        if self.ytdlp_updating {
            return;
        }
        self.ytdlp_updating = true;
        self.ytdlp_result = SharedString::default();
        cx.notify();
        let client = self.app.client.clone();
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_spawn(async move { client.ytdlp_update() })
                .await;
            this.update(cx, |this, cx| {
                this.ytdlp_updating = false;
                this.ytdlp_result = match answer {
                    Ok(update) => format!("Updated to yt-dlp {}", update.version),
                    Err(err) => format!("Update failed: {err}"),
                }
                .into();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_playlists(&self) -> Div {
        settings_panel().child(
            div()
                .mb(px(16.))
                .child(self.playlists.clone())
                .child(hint(PLAYLISTS_HINT)),
        )
    }

    fn render_stream(&self, cx: &mut Context<Self>) -> Div {
        let (state, button_label, _) = stream_key_state(self.key_set);
        // admin.css `.btn-secondary.btn-small`.
        let set = Button::new("set-stream-key-btn")
            .label(button_label)
            .small()
            .h(px(28.))
            .px(px(12.))
            .disabled(self.key_saving)
            .on_click(cx.listener(|this, _, window, cx| this.set_stream_key(window, cx)));
        let key = div()
            .child(
                // admin.css `.input-row`.
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().child(text_input(
                        &self.stream_key,
                        "set-stream-key",
                        "Twitch stream key",
                        false,
                    )))
                    .child(reveal_on_focus(set)),
            )
            .child(hint(state));
        settings_panel()
            .child(form_group(
                "Ingest URL",
                text_input(&self.ingest, "set-ingest", "Ingest URL", false),
                Some(INGEST_HINT),
            ))
            .child(form_group("Stream key", key, None))
    }

    fn render_twitch(&self, cx: &mut Context<Self>) -> Div {
        let toggle = Switch::new("twitch-enabled-toggle")
            .checked(self.twitch_enabled)
            .accessibility_label(TWITCH_LABEL)
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.twitch_enabled = *checked;
                cx.notify();
            }));
        section("Twitch Liveness Check")
            .child(toggle_row(TWITCH_LABEL, &[TWITCH_DESC.into()], toggle))
            .child(self.sign_in.clone())
            .child(self.render_own_app(cx))
    }

    /// The fields of an install's own Twitch app, folded under their summary: for an install whose
    /// bundled app stops working. The save bar saves them.
    fn render_own_app(&self, cx: &mut Context<Self>) -> Div {
        let summary = summary_button("set-twitch-own-app", OWN_APP, self.own_app_open).on_click(
            cx.listener(|this, _, _, cx| {
                this.own_app_open = !this.own_app_open;
                cx.notify();
            }),
        );
        div()
            .mt(px(8.))
            .child(div().flex().py(px(4.)).child(reveal_on_focus(summary)))
            .when(self.own_app_open, |d| d.child(self.render_own_app_fields()))
    }

    /// admin.css `.twitch-fields`.
    fn render_own_app_fields(&self) -> Div {
        let channel_hint = rich(
            &[
                Run::Plain("The channel name from your Twitch URL: twitch.tv/"),
                Run::Strong("yourname"),
            ],
            HighlightStyle {
                font_weight: Some(FontWeight::BOLD),
                ..HighlightStyle::default()
            },
        );
        settings_panel()
            .mt(px(4.))
            .child(form_group(
                "Twitch Client ID",
                text_input(
                    &self.client_id,
                    "set-twitch-client-id",
                    "Twitch Client ID",
                    false,
                ),
                None,
            ))
            .child(form_group(
                "Twitch Client Secret",
                text_input(
                    &self.client_secret,
                    "set-twitch-client-secret",
                    "Twitch Client Secret",
                    false,
                ),
                None,
            ))
            .child(
                form_group(
                    "Twitch Channel Name",
                    text_input(
                        &self.channel,
                        "set-twitch-channel",
                        "Twitch Channel Name",
                        false,
                    ),
                    None,
                )
                .child(
                    div()
                        .mt(px(2.))
                        .text_size(px(11.))
                        .text_color(rgb(MUTED))
                        .child(channel_hint),
                ),
            )
    }

    fn render_startup(&self, cx: &mut Context<Self>) -> Div {
        let autostart = Switch::new("autostart-toggle")
            .checked(self.autostart)
            .accessibility_label(AUTOSTART_LABEL)
            .on_click(
                cx.listener(|this, checked: &bool, _, cx| this.change_autostart(*checked, cx)),
            );
        let auto_start_stream = Switch::new("auto-start-stream-toggle")
            .checked(self.auto_start_stream)
            .accessibility_label(AUTO_START_LABEL)
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.change_auto_start_stream(*checked, cx)
            }));
        let target: SharedString = format!("Autostart: {}", self.autostart_target).into();
        // admin.css `.section-gap`.
        section("Startup")
            .mt(px(24.))
            .child(toggle_row(
                AUTOSTART_LABEL,
                &[target],
                autostart,
            ))
            .child(
                // admin.css `.toggle-row-stacked`.
                toggle_row(
                    AUTO_START_LABEL,
                    &[AUTO_START_DESC.into()],
                    auto_start_stream,
                )
                .mt(px(8.)),
            )
    }

    fn render_updates(&self, cx: &mut Context<Self>) -> Div {
        let check = btn(Button::new("check-update-btn")
            .label(if self.checking {
                "Checking..."
            } else {
                CHECK_LABEL
            })
            .disabled(self.checking))
        .on_click(cx.listener(|this, _, _, cx| this.check_for_updates(cx)));
        let update_now = self.update_now_shown.then(|| {
            btn(Button::new("settings-update-btn").primary().label("Update Now")).on_click(
                cx.listener(|this, _, _, cx| this.flow.update(cx, |flow, cx| flow.apply(cx))),
            )
        });
        let ytdlp = btn(Button::new("update-ytdlp-btn")
            .label(if self.ytdlp_updating {
                "Updating..."
            } else {
                YTDLP_LABEL
            })
            .disabled(self.ytdlp_updating))
        .on_click(cx.listener(|this, _, _, cx| this.update_ytdlp(cx)));
        section("Updates")
            .child(action_row(
                [check].into_iter().chain(update_now),
                self.check_result.clone(),
            ))
            .child(action_row([ytdlp], self.ytdlp_result.clone()))
            .child(hint(YTDLP_HINT))
    }

    fn render_quit(&self) -> Div {
        let quit = btn(Button::new("quit-btn").danger().label(QUIT_LABEL)).on_click(|_, _, cx| {
            // The dialog opens in this window, which this click is still updating.
            cx.defer(|cx| {
                if let Some(shell) = crate::main_shell(cx) {
                    quit::ask_to_quit(&shell, cx);
                }
            });
        });
        section("Quit").child(action_row([quit], SharedString::default()))
    }
}

#[cfg(test)]
impl SettingsView {
    fn stream_key_text(&self, cx: &gpui::App) -> String {
        text_of(&self.stream_key, cx)
    }

    /// Ingest URL, Twitch Client ID, Client Secret and Channel Name.
    fn values(&self, cx: &gpui::App) -> Vec<String> {
        [
            &self.ingest,
            &self.client_id,
            &self.client_secret,
            &self.channel,
        ]
        .into_iter()
        .map(|input| text_of(input, cx))
        .collect()
    }
}

impl ActionView for SettingsView {
    fn busy(&mut self) -> &mut Busy {
        &mut self.busy
    }
}

impl TabView for SettingsView {
    /// admin.js `showDashboard()`: `loadSettings()` and `loadAutostart()`.
    fn on_dashboard_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load_form(window, cx);
        self.load_autostart(cx);
    }

    /// admin.js `switchTab('settings')`: the form again only when it is not loaded. The Twitch sign-in is
    /// read each time.
    fn on_tab_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.form_loaded && !self.form_loading {
            self.load_form(window, cx);
        }
        self.sign_in.update(cx, |sign_in, cx| sign_in.load(cx));
    }

    fn on_tab_hidden(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.sign_in.update(cx, |sign_in, _| sign_in.stop());
    }

    fn unsaved(&self, cx: &App) -> bool {
        self.has_changes(cx)
    }

    fn save_bar(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let unsaved = self.has_changes(cx);
        if !unsaved && self.save_label == SAVE_LABEL {
            return None;
        }
        let discard = Button::new("set-discard")
            .disabled(self.save_disabled)
            .on_click(cx.listener(|this, _, window, cx| this.discard(window, cx)));
        let save = Button::new("set-btn")
            .label(self.save_label)
            .disabled(self.save_disabled)
            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx)));
        Some(save_bar(unsaved, discard, save).into_any_element())
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .child(section("Playlists").child(self.render_playlists()))
            .child(section("Stream").child(self.render_stream(cx)))
            .child(self.render_twitch(cx))
            .children(NOTE.render(&self.app, &self.busy, cx))
            .child(self.render_startup(cx))
            .child(self.render_updates(cx))
            .child(self.render_quit())
    }
}

/// admin.css `.action-row`: its buttons, then the `.result-line`.
fn action_row(buttons: impl IntoIterator<Item = Button>, result: SharedString) -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(12.))
        .mb(px(12.))
        .children(buttons.into_iter().map(reveal_on_focus))
        .when(!result.is_empty(), |row| {
            row.child(Label::new(result).text_size(px(13.)).text_color(rgb(MUTED)))
        })
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use gpui::{AnyWindowHandle, ElementId, TestAppContext, px};
    use gpui_kit::test::TestWindowExt;
    use serde_json::{Value, json};
    use streamloop_common::stream_key::NOT_A_TWITCH_KEY;

    use super::*;
    use crate::{
        api::{ApiError, fake::FakeApi},
        app::{AppView, POLL_EVERY, TOAST_FOR},
        dashboard::Tab,
        quit::{QUIT_DETAIL, QUIT_TITLE},
        test_support::{
            UPDATE_RUNNING, answer_confirm, answer_polls, asked, config_json, count, open_app, painted, reveal_in_page,
            saved_json, shows, sign_in_json,
        },
        widgets::{SAVE_RESET, UNSAVED},
    };

    const VIDEO_URL: &str = "That looks like a single video URL. Paste a playlist URL or a playlist ID (starts with PL).";
    const NOTE_TEXT: &str =
        "The new ingest URL applies after the stream restarts. Viewers see a short drop.";
    const OTHER_EXE: &str = r"C:\StreamLoop3-old\streamloop\streamloop.exe";

    /// `GET /api/autostart`.
    fn autostart_json(enabled: bool, target: Option<&str>, this_install: bool) -> Value {
        json!({ "enabled": enabled, "target": target, "thisInstall": this_install })
    }

    fn open_settings(
        cx: &mut TestAppContext,
        config: Value,
    ) -> (Arc<FakeApi>, AnyWindowHandle, Entity<AppView>) {
        open_settings_with(cx, Ok(config), autostart_json(false, None, false))
    }

    /// Opens the dashboard on `config` and `autostart`, then the Settings tab, with no Twitch sign-in. Every
    /// POST the tab sends answers as Node does when it works.
    fn open_settings_with(
        cx: &mut TestAppContext,
        config: Result<Value, ApiError>,
        autostart: Value,
    ) -> (Arc<FakeApi>, AnyWindowHandle, Entity<AppView>) {
        let fake = FakeApi::new();
        answer_polls(&fake);
        fake.reply("GET", "/api/config", config);
        fake.reply("GET", "/api/autostart", Ok(autostart));
        fake.reply("POST", "/api/config", Ok(saved_json(false)));
        fake.reply(
            "POST",
            "/api/stream-key",
            Ok(json!({ "ok": true, "streamKeySet": true })),
        );
        fake.reply("POST", "/api/autostart", Ok(json!({ "ok": true })));
        fake.reply(
            "POST",
            "/api/yt-dlp/update",
            Ok(json!({ "ok": true, "version": "2026.11.01" })),
        );
        fake.reply("POST", "/api/quit", Ok(json!({ "ok": true })));
        fake.reply(
            "GET",
            "/api/twitch/auth",
            Ok(sign_in_json("signed-out", None)),
        );
        let (app, window) = open_app(cx, fake.clone());
        click(cx, window, "tab-settings");
        cx.run_until_parked();
        (fake, window, app)
    }

    fn settings(cx: &mut TestAppContext, app: &Entity<AppView>) -> Entity<SettingsView> {
        let dashboard = app
            .read_with(cx, |app, _| app.dashboard())
            .expect("the dashboard shows");
        dashboard
            .read_with(cx, |dashboard, _| dashboard.tab_view(Tab::Settings))
            .downcast::<SettingsView>()
            .unwrap_or_else(|_| panic!("the Settings tab is a SettingsView"))
    }

    fn rows(cx: &mut TestAppContext, view: &Entity<SettingsView>) -> Entity<PlaylistRows> {
        view.read_with(cx, |view, _| view.playlists.clone())
    }

    /// The key of the playlist row at `index`, which its element ids carry.
    fn row_key(cx: &mut TestAppContext, view: &Entity<SettingsView>, index: usize) -> usize {
        let rows = rows(cx, view);
        rows.read_with(cx, |rows, _| rows.keys()[index])
    }

    fn row_values(cx: &mut TestAppContext, view: &Entity<SettingsView>) -> Vec<(String, String)> {
        let rows = rows(cx, view);
        rows.read_with(cx, |rows, cx| rows.values(cx))
    }

    fn marks(cx: &mut TestAppContext, view: &Entity<SettingsView>) -> Vec<bool> {
        let rows = rows(cx, view);
        rows.read_with(cx, |rows, _| rows.marks())
    }

    /// Controls the wheel can be sent to: the window draws only part of the tab.
    const LANDMARKS: [&str; 16] = [
        "tab-settings",
        "set-add-playlist",
        "set-ingest",
        "set-stream-key",
        "set-stream-key-btn",
        "twitch-enabled-toggle",
        "twitch-connect",
        "set-twitch-own-app",
        "set-twitch-client-id",
        "set-twitch-client-secret",
        "set-twitch-channel",
        "set-btn",
        "autostart-toggle",
        "auto-start-stream-toggle",
        "update-ytdlp-btn",
        "quit-btn",
    ];

    /// Scrolls the dashboard so `id` sits in the middle of the window.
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
    }

    /// Replaces the text of the one-line input `id` with `text`.
    fn type_into(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        id: impl Into<ElementId>,
        text: &str,
    ) {
        click(cx, window, id);
        cx.update_window(window, |_, window, cx| {
            window.press("ctrl-a", cx);
            if text.is_empty() {
                window.press("backspace", cx);
            } else {
                window.input(text, cx);
            }
        })
        .unwrap();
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
        id: impl Into<ElementId>,
    ) -> (Option<String>, bool) {
        let id = id.into();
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

    /// An element's accessible label and placeholder.
    fn named(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        id: impl Into<ElementId>,
    ) -> (Option<String>, Option<String>) {
        let id = id.into();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let element = window.find(id);
            (
                element.label().map(str::to_string),
                element.placeholder().map(str::to_string),
            )
        })
        .unwrap()
    }

    fn checked(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) -> Option<bool> {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.find(id).checked()
        })
        .unwrap()
    }

    fn save(cx: &mut TestAppContext, window: AnyWindowHandle) {
        click(cx, window, "set-btn");
        cx.run_until_parked();
    }

    fn bodies(fake: &FakeApi, path: &str) -> Vec<Value> {
        fake.posts()
            .into_iter()
            .filter(|r| r.path == path)
            .map(|r| r.body.unwrap_or_default())
            .collect()
    }

    fn config_posts(fake: &FakeApi) -> Vec<Value> {
        bodies(fake, "/api/config")
    }

    /// How many times `text` is painted, as several toasts of one text are.
    fn painted_count(cx: &mut TestAppContext, window: AnyWindowHandle, text: &str) -> usize {
        painted(cx, window).iter().filter(|t| *t == text).count()
    }

    #[gpui::test]
    fn the_save_bar_shows_while_a_setting_differs_from_the_saved_one(cx: &mut TestAppContext) {
        // Arrange
        let (_, window, _) = open_settings(cx, config_json());
        let before = (
            present(cx, window, "save-bar"),
            present(cx, window, "tab-settings-unsaved"),
        );

        // Act
        type_into(cx, window, "set-ingest", "rtmp://ingest.test/app");
        let edited = (
            present(cx, window, "save-bar"),
            present(cx, window, "tab-settings-unsaved"),
            shows(cx, window, UNSAVED),
            button(cx, window, "set-btn"),
        );
        type_into(cx, window, "set-ingest", "rtmp://live.twitch.tv/app");
        let typed_back = present(cx, window, "save-bar");

        // Assert
        assert_eq!(before, (false, false));
        assert_eq!(
            edited,
            (true, true, true, (Some("Save Settings".into()), false))
        );
        assert!(!typed_back, "the form matches the saved settings again");
    }

    #[gpui::test]
    fn discard_puts_the_saved_settings_back(cx: &mut TestAppContext) {
        // Arrange
        let (fake, window, app) = open_settings(cx, config_json());
        let view = settings(cx, &app);
        click(cx, window, "set-twitch-own-app");
        type_into(cx, window, "set-twitch-channel", "otherchannel");

        // Act
        click(cx, window, "set-discard");

        // Assert
        assert_eq!(view.read_with(cx, |v, cx| v.values(cx))[3], "");
        assert!(!present(cx, window, "save-bar"));
        assert!(config_posts(&fake).is_empty());
    }

    #[gpui::test]
    fn the_save_bar_sits_under_the_page_at_the_bottom_of_the_window(cx: &mut TestAppContext) {
        // Arrange
        let (_, window, _) = open_settings(cx, config_json());

        // Act
        type_into(cx, window, "set-ingest", "rtmp://ingest.test/app");

        // Assert
        let (bar, page, height) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (
                    window.find("save-bar").bounds(),
                    window.find("dashboard-scrollbar").bounds(),
                    window.viewport_size().height,
                )
            })
            .unwrap();
        assert_eq!(bar.bottom(), height);
        assert_eq!(page.bottom(), bar.top());
    }

    #[gpui::test]
    fn the_save_bar_lines_up_with_the_page_above_it(cx: &mut TestAppContext) {
        // Arrange
        let (_, window, _) = open_settings(cx, config_json());

        // Act
        type_into(cx, window, "set-ingest", "rtmp://ingest.test/app");

        // Assert
        let (note, save, tab, page) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (
                    window.find("save-bar-note").bounds(),
                    window.find("set-btn").bounds(),
                    window.find("tab-monitor").bounds(),
                    window.find("dashboard-scrollbar").bounds(),
                )
            })
            .unwrap();
        assert!(page.size.width > px(crate::theme::MAX_WIDTH), "the window is wider than the page column");
        assert_eq!(note.left(), tab.left());
        assert_eq!(save.right() - page.left(), page.right() - tab.left());
    }

    #[gpui::test]
    fn the_form_shows_the_saved_settings(cx: &mut TestAppContext) {
        let mut config = config_json();
        config["playlists"] = json!([{ "id": "PLmain", "name": "Main" }, { "id": "PLnoname" }]);
        config["supervisor"]["ingestUrl"] = json!("rtmp://ingest.test/app");
        config["twitchLivenessEnabled"] = json!(true);
        config["twitchClientId"] = json!("abc123");
        config["twitchClientSecret"] = json!("********");
        config["twitchChannel"] = json!("loopchannel");
        let autostart = autostart_json(true, Some(r"C:\StreamLoop3\streamloop\streamloop.exe"), true);
        let (_, window, app) = open_settings_with(cx, Ok(config), autostart);
        let view = settings(cx, &app);

        assert_eq!(
            row_values(cx, &view),
            [
                ("PLmain".to_string(), "Main".to_string()),
                ("PLnoname".to_string(), String::new())
            ]
        );
        assert_eq!(
            view.read_with(cx, |view, cx| view.values(cx)),
            [
                "rtmp://ingest.test/app",
                "abc123",
                "********",
                "loopchannel"
            ]
        );
        assert!(shows(cx, window, "A stream key is set."));
        for hint in [
            "Playlists play in this order, then start over. To switch now, press ▶ on a video on the Monitor tab.",
            "The default is rtmp://live.twitch.tv/app. A blank field keeps the saved URL.",
        ] {
            assert!(shows(cx, window, hint), "{hint}");
        }
        assert_eq!(checked(cx, window, "twitch-enabled-toggle"), Some(true));
        assert_eq!(checked(cx, window, "autostart-toggle"), Some(true));
        click(cx, window, "set-twitch-own-app");
        reveal(cx, window, "set-twitch-channel");
        assert!(shows(
            cx,
            window,
            "The channel name from your Twitch URL: twitch.tv/yourname"
        ));
        reveal(cx, window, "autostart-toggle");
        assert!(shows(cx, window, "Autostart: This install"));
        let key = row_key(cx, &view, 0);
        assert_eq!(
            named(cx, window, ("set-pl-id", key)),
            (
                Some("Playlist ID or URL".into()),
                Some("PLxxxxxxxxxxxxxxxx".into())
            )
        );
        assert_eq!(
            named(cx, window, ("set-pl-name", key)),
            (Some("Playlist name".into()), Some("Name (optional)".into()))
        );
        assert_eq!(
            button(cx, window, ("set-pl-remove", key)),
            (Some("Remove playlist".into()), false)
        );
        // Both secrets are masked, so neither is drawn or read out.
        assert!(view.read_with(cx, |view, cx| {
            view.stream_key.read(cx).presentation().is_masked()
                && view.client_secret.read(cx).presentation().is_masked()
        }));
    }

    #[gpui::test]
    fn loads_once_until_its_own_save(cx: &mut TestAppContext) {
        let (fake, window, app) = open_settings_with(
            cx,
            Err(ApiError::Server("config.json is not valid JSON".into())),
            autostart_json(false, None, false),
        );
        let view = settings(cx, &app);
        assert!(shows(
            cx,
            window,
            "Could not load settings: config.json is not valid JSON"
        ));
        // The Monitor tab's dropdown read it once; the form when the dashboard opened, and again
        // when the tab showed, since that first load failed.
        assert_eq!(count(&fake, "GET", "/api/config"), 3);
        assert_eq!(count(&fake, "GET", "/api/autostart"), 1);

        fake.reply("GET", "/api/config", Ok(config_json()));
        click(cx, window, "tab-settings");
        cx.run_until_parked();

        assert_eq!(count(&fake, "GET", "/api/config"), 4);
        assert_eq!(row_values(cx, &view).len(), 2);

        click(cx, window, "tab-settings");
        cx.run_until_parked();
        assert_eq!(count(&fake, "GET", "/api/config"), 4);

        let key = row_key(cx, &view, 0);
        type_into(cx, window, ("set-pl-name", key), "Renamed");
        save(cx, window);

        // The form and the Monitor tab's dropdown read it again.
        assert_eq!(count(&fake, "GET", "/api/config"), 6);
        click(cx, window, "tab-settings");
        cx.run_until_parked();
        assert_eq!(count(&fake, "GET", "/api/config"), 6);
        assert_eq!(count(&fake, "GET", "/api/autostart"), 1);
    }

    #[gpui::test]
    fn a_save_before_the_form_loads_sends_nothing(cx: &mut TestAppContext) {
        let why = "config.json is not valid JSON";
        let (fake, window, app) = open_settings_with(
            cx,
            Err(ApiError::Server(why.into())),
            autostart_json(false, None, false),
        );
        let view = settings(cx, &app);
        click(cx, window, "set-add-playlist");
        let key = row_key(cx, &view, 0);
        type_into(cx, window, ("set-pl-id", key), "PLnew");
        cx.executor().advance_clock(TOAST_FOR);
        let reads = count(&fake, "GET", "/api/config");
        let bar = present(cx, window, "save-bar");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.save(window, cx))
        })
        .unwrap();
        cx.run_until_parked();

        // A blank form measured against nothing would blank every saved setting.
        assert!(!bar, "nothing to measure the form against");
        assert!(config_posts(&fake).is_empty());
        let toast = format!("Could not load settings: {why}");
        assert_eq!(painted_count(cx, window, &toast), 1);
        assert_eq!(count(&fake, "GET", "/api/config"), reads);

        // With no load error to show, Save loads the form again instead.
        fake.reply("GET", "/api/config", Ok(config_json()));
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.load_error = None;
                view.save(window, cx);
            })
        })
        .unwrap();
        cx.run_until_parked();

        assert!(config_posts(&fake).is_empty());
        assert_eq!(count(&fake, "GET", "/api/config"), reads + 1);
        assert_eq!(row_values(cx, &view).len(), 2);
    }

    #[gpui::test]
    fn stream_key_set_clears_the_field(cx: &mut TestAppContext) {
        let mut config = config_json();
        config["supervisor"]["streamKeySet"] = json!(false);
        let (fake, window, app) = open_settings(cx, config);
        let view = settings(cx, &app);
        assert!(shows(
            cx,
            window,
            "No stream key is set. The stream cannot start without one."
        ));
        assert_eq!(
            button(cx, window, "set-stream-key-btn"),
            (Some("Set".into()), false)
        );
        assert_eq!(
            named(cx, window, "set-stream-key"),
            (
                Some("Twitch stream key".into()),
                Some("Paste your Twitch stream key".into())
            )
        );

        click(cx, window, "set-stream-key-btn");
        cx.run_until_parked();
        assert!(shows(cx, window, "Paste the stream key first."));
        type_into(cx, window, "set-stream-key", "   ");
        click(cx, window, "set-stream-key-btn");
        cx.run_until_parked();
        type_into(cx, window, "set-stream-key", "mychannel");
        click(cx, window, "set-stream-key-btn");
        cx.run_until_parked();
        assert!(shows(cx, window, NOT_A_TWITCH_KEY));
        assert_eq!(count(&fake, "POST", "/api/stream-key"), 0);

        type_into(cx, window, "set-stream-key", "live_123_abc");
        click(cx, window, "set-stream-key-btn");
        assert_eq!(
            button(cx, window, "set-stream-key-btn"),
            (Some("Set".into()), true)
        );
        cx.run_until_parked();

        assert_eq!(
            bodies(&fake, "/api/stream-key"),
            [json!({ "key": "live_123_abc", "ingestUrl": "rtmp://live.twitch.tv/app" })]
        );
        assert_eq!(view.read_with(cx, |view, cx| view.stream_key_text(cx)), "");
        assert!(shows(cx, window, "A stream key is set."));
        assert!(shows(cx, window, "Stream key saved."));
        assert_eq!(
            button(cx, window, "set-stream-key-btn"),
            (Some("Replace".into()), false)
        );
        assert_eq!(
            named(cx, window, "set-stream-key").1.as_deref(),
            Some("Paste a new key to replace it")
        );

        let why = "The supervisor program was not found, so the key cannot be encrypted.";
        fake.reply("POST", "/api/stream-key", Err(ApiError::Server(why.into())));
        type_into(cx, window, "set-stream-key", "live_123_def");
        click(cx, window, "set-stream-key-btn");
        cx.run_until_parked();

        assert!(shows(
            cx,
            window,
            &format!("Could not save the stream key: {why}")
        ));
        assert_eq!(
            view.read_with(cx, |view, cx| view.stream_key_text(cx)),
            "live_123_def"
        );
        assert_eq!(
            button(cx, window, "set-stream-key-btn"),
            (Some("Replace".into()), false)
        );
    }

    #[gpui::test]
    fn save_sends_only_changed_fields(cx: &mut TestAppContext) {
        let mut config = config_json();
        config["twitchClientSecret"] = json!("********");
        config["twitchClientId"] = json!("myclient");
        let (fake, window, app) = open_settings(cx, config);
        let view = settings(cx, &app);

        let first = row_key(cx, &view, 0);
        type_into(cx, window, ("set-pl-name", first), "Renamed");
        save(cx, window);

        assert_eq!(
            config_posts(&fake),
            [json!({ "playlists": [
                { "id": "PLmain", "name": "Renamed" }, { "id": "PLsecond", "name": "Second" }
            ]})]
        );
        assert_eq!(button(cx, window, "set-btn"), (Some("Saved".into()), true));
        cx.executor()
            .advance_clock(SAVE_RESET - Duration::from_millis(1));
        assert_eq!(button(cx, window, "set-btn"), (Some("Saved".into()), true));
        cx.executor().advance_clock(Duration::from_millis(1));
        assert!(!present(cx, window, "save-bar"), "the form matches the save");

        // A blank ingest field keeps the saved URL, and the masked secret was not touched.
        type_into(cx, window, "set-ingest", "");
        assert!(!present(cx, window, "save-bar"));
        assert_eq!(config_posts(&fake).len(), 1);

        type_into(cx, window, "set-ingest", " rtmp://ingest.test/app ");
        // The own app's fields, under their fold, still save.
        click(cx, window, "set-twitch-own-app");
        type_into(cx, window, "set-twitch-client-id", " myclient ");
        type_into(cx, window, "set-twitch-client-secret", " new secret ");
        type_into(cx, window, "set-twitch-channel", " loopchannel ");
        click(cx, window, "twitch-enabled-toggle");
        save(cx, window);

        assert_eq!(
            config_posts(&fake)[1],
            json!({
                "supervisor": { "ingestUrl": "rtmp://ingest.test/app" },
                "twitchLivenessEnabled": true,
                "twitchClientSecret": " new secret ",
                "twitchChannel": "loopchannel"
            })
        );
    }

    #[gpui::test]
    fn save_needs_a_playlist(cx: &mut TestAppContext) {
        let (fake, window, app) = open_settings(cx, config_json());
        let view = settings(cx, &app);

        for _ in 0..2 {
            let key = row_key(cx, &view, 0);
            click(cx, window, ("set-pl-remove", key));
        }
        assert!(row_values(cx, &view).is_empty());
        save(cx, window);

        assert!(shows(cx, window, "Add at least one playlist."));
        assert!(config_posts(&fake).is_empty());
        assert_eq!(
            button(cx, window, "set-btn"),
            (Some("Save Settings".into()), false)
        );

        // A row left blank is no playlist either.
        click(cx, window, "set-add-playlist");
        assert_eq!(row_values(cx, &view), [(String::new(), String::new())]);
        cx.executor().advance_clock(TOAST_FOR);
        save(cx, window);

        assert!(shows(cx, window, "Add at least one playlist."));
        assert!(config_posts(&fake).is_empty());
    }

    #[gpui::test]
    fn add_playlist_appends_a_row_that_is_saved(cx: &mut TestAppContext) {
        let (fake, window, app) = open_settings(cx, config_json());
        let view = settings(cx, &app);
        assert_eq!(
            button(cx, window, "set-add-playlist"),
            (Some("+ Add Playlist".into()), false)
        );

        click(cx, window, "set-add-playlist");
        let added = row_key(cx, &view, 2);
        type_into(
            cx,
            window,
            ("set-pl-id", added),
            "https://www.youtube.com/playlist?list=PLthird",
        );
        let second = row_key(cx, &view, 1);
        click(cx, window, ("set-pl-remove", second));
        save(cx, window);

        assert_eq!(
            config_posts(&fake),
            [json!({ "playlists": [{ "id": "PLmain", "name": "Main" }, { "id": "PLthird" }] })]
        );
    }

    #[gpui::test]
    fn a_video_url_marks_its_row_and_sends_nothing(cx: &mut TestAppContext) {
        let (fake, window, app) = open_settings(cx, config_json());
        let view = settings(cx, &app);
        let (a, b) = (row_key(cx, &view, 0), row_key(cx, &view, 1));

        type_into(
            cx,
            window,
            ("set-pl-id", a),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        );
        type_into(cx, window, ("set-pl-id", b), "https://youtu.be/dQw4w9WgXcQ");
        save(cx, window);

        assert_eq!(painted_count(cx, window, VIDEO_URL), 2);
        assert_eq!(marks(cx, &view), [true, true]);
        assert!(config_posts(&fake).is_empty());
        cx.executor().advance_clock(TOAST_FOR);

        type_into(
            cx,
            window,
            ("set-pl-id", a),
            "https://www.youtube.com/playlist?list=PLfixed",
        );
        save(cx, window);

        assert_eq!(painted_count(cx, window, VIDEO_URL), 1);
        assert_eq!(marks(cx, &view), [false, true]);
        assert!(config_posts(&fake).is_empty());
        cx.executor().advance_clock(TOAST_FOR);

        type_into(cx, window, ("set-pl-id", b), "PLother");
        save(cx, window);

        assert_eq!(marks(cx, &view), [false, false]);
        assert_eq!(
            config_posts(&fake),
            [json!({ "playlists": [
                { "id": "PLfixed", "name": "Main" }, { "id": "PLother", "name": "Second" }
            ]})]
        );
    }

    #[gpui::test]
    fn a_second_save_click_while_saving_sends_nothing(cx: &mut TestAppContext) {
        let (fake, window, app) = open_settings(cx, config_json());
        let view = settings(cx, &app);
        let key = row_key(cx, &view, 0);
        type_into(cx, window, ("set-pl-name", key), "Renamed");

        reveal(cx, window, "set-btn");
        cx.update_window(window, |_, window, cx| {
            window.click("set-btn", cx);
            window.click("set-btn", cx);
            // Past the disabled button too, as a keyboard or a stale frame could reach it.
            view.update(cx, |view, cx| view.save(window, cx));
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(config_posts(&fake).len(), 1);
    }

    #[gpui::test]
    fn save_reloads_the_monitor_dropdown(cx: &mut TestAppContext) {
        let (fake, window, app) = open_settings(cx, config_json());
        let view = settings(cx, &app);
        let reads = count(&fake, "GET", "/api/config");
        let mut renamed = config_json();
        renamed["playlists"][0]["name"] = json!("Main VODs");
        fake.reply("GET", "/api/config", Ok(renamed));

        let key = row_key(cx, &view, 0);
        type_into(cx, window, ("set-pl-name", key), "Main VODs");
        save(cx, window);

        assert_eq!(count(&fake, "GET", "/api/config"), reads + 2);
        assert_eq!(row_values(cx, &view)[0].1, "Main VODs");
        click(cx, window, "tab-monitor");
        cx.run_until_parked();
        let chosen = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.find("playlist-select").value().map(str::to_string)
            })
            .unwrap();
        assert_eq!(chosen.as_deref(), Some("Main VODs (playing)"));
    }

    #[gpui::test]
    fn save_shows_the_restart_note_when_asked(cx: &mut TestAppContext) {
        let (fake, window, _) = open_settings(cx, config_json());

        type_into(cx, window, "set-ingest", "rtmp://ingest.test/app");
        save(cx, window);
        assert!(!present(cx, window, "set-restart-note"));
        cx.executor().advance_clock(SAVE_RESET);

        fake.reply("POST", "/api/config", Ok(saved_json(true)));
        type_into(cx, window, "set-ingest", "rtmp://other.test/app");
        save(cx, window);

        reveal(cx, window, "set-restart-note");
        assert!(shows(cx, window, NOTE_TEXT));
        assert_eq!(
            button(cx, window, "set-restart-stream"),
            (Some("Restart stream".into()), false)
        );
    }

    #[gpui::test]
    fn a_failed_save_says_why(cx: &mut TestAppContext) {
        let (fake, window, app) = open_settings(cx, config_json());
        let view = settings(cx, &app);
        let reads = count(&fake, "GET", "/api/config");
        fake.reply(
            "POST",
            "/api/config",
            Err(ApiError::Server("Invalid playlist ID".into())),
        );

        let key = row_key(cx, &view, 0);
        type_into(cx, window, ("set-pl-name", key), "Renamed");
        save(cx, window);

        assert!(shows(cx, window, "Could not save: Invalid playlist ID"));
        assert_eq!(
            button(cx, window, "set-btn"),
            (Some("Saving...".into()), true)
        );
        assert_eq!(count(&fake, "GET", "/api/config"), reads);
        cx.executor().advance_clock(SAVE_RESET);
        assert_eq!(
            button(cx, window, "set-btn"),
            (Some("Save Settings".into()), false)
        );
    }

    #[gpui::test]
    fn a_save_during_an_update_shows_the_refusal(cx: &mut TestAppContext) {
        let (fake, window, app) = open_settings(cx, config_json());
        let view = settings(cx, &app);
        fake.reply(
            "POST",
            "/api/config",
            Err(ApiError::Server(UPDATE_RUNNING.into())),
        );

        let key = row_key(cx, &view, 0);
        type_into(cx, window, ("set-pl-name", key), "Renamed");
        save(cx, window);

        assert!(shows(
            cx,
            window,
            &format!("Could not save: {UPDATE_RUNNING}")
        ));
        assert_eq!(count(&fake, "POST", "/api/config"), 1);
    }

    #[gpui::test]
    fn the_seven_steps_are_gone(cx: &mut TestAppContext) {
        // Arrange
        let (_, window, _) = open_settings(cx, config_json());

        // Act
        reveal(cx, window, "twitch-enabled-toggle");

        // Assert
        assert!(!present(cx, window, "set-twitch-howto"));
        assert!(!shows(cx, window, "How do I get Twitch API credentials?"));
        assert!(!shows(cx, window, "Register Your Application"));
    }

    #[gpui::test]
    fn the_own_app_fields_are_folded_away(cx: &mut TestAppContext) {
        // Arrange
        let (_, window, _) = open_settings(cx, config_json());
        let fields = [
            "set-twitch-client-id",
            "set-twitch-client-secret",
            "set-twitch-channel",
        ];
        let folded = fields.map(|id| present(cx, window, id));

        // Act
        click(cx, window, "set-twitch-own-app");

        // Assert
        assert_eq!(folded, [false; 3]);
        assert_eq!(
            button(cx, window, "set-twitch-own-app").0.as_deref(),
            Some("Use your own Twitch app instead")
        );
        assert_eq!(fields.map(|id| present(cx, window, id)), [true; 3]);
    }

    /// Settings with Connect pressed, the code out, and the server about to answer that the sign-in finished
    /// and saved `mychannel` with the check on.
    fn waiting_for_approval(
        cx: &mut TestAppContext,
    ) -> (Arc<FakeApi>, AnyWindowHandle, Entity<SettingsView>) {
        let (fake, window, app) = open_settings(cx, config_json());
        fake.reply(
            "POST",
            "/api/twitch/connect",
            Ok(sign_in_json("waiting", None)),
        );
        fake.reply("GET", "/api/twitch/auth", Ok(sign_in_json("waiting", None)));
        click(cx, window, "twitch-connect");
        cx.run_until_parked();
        let mut saved = config_json();
        saved["twitchLivenessEnabled"] = json!(true);
        saved["twitchChannel"] = json!("mychannel");
        fake.reply("GET", "/api/config", Ok(saved));
        (fake, window, settings(cx, &app))
    }

    /// Twitch approves the code, and the next poll reads it.
    fn approve(cx: &mut TestAppContext, fake: &FakeApi) {
        fake.reply(
            "GET",
            "/api/twitch/auth",
            Ok(sign_in_json("signed-in", Some("mychannel"))),
        );
        cx.executor().advance_clock(POLL_EVERY);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_finished_sign_in_reloads_the_form(cx: &mut TestAppContext) {
        // Arrange
        let (fake, window, view) = waiting_for_approval(cx);
        let reads = count(&fake, "GET", "/api/config");

        // Act
        approve(cx, &fake);

        // Assert
        assert_eq!(count(&fake, "GET", "/api/config"), reads + 1);
        assert_eq!(
            view.read_with(cx, |view, cx| view.values(cx))[3],
            "mychannel"
        );
        assert_eq!(checked(cx, window, "twitch-enabled-toggle"), Some(true));
        assert!(
            !present(cx, window, "save-bar"),
            "the form matches what the server saved"
        );
    }

    #[gpui::test]
    fn a_finished_sign_in_keeps_unsaved_edits(cx: &mut TestAppContext) {
        // Arrange
        let (fake, window, view) = waiting_for_approval(cx);
        type_into(cx, window, "set-ingest", "rtmp://ingest.test/app");

        // Act
        approve(cx, &fake);
        let edited = view.read_with(cx, |view, cx| view.values(cx));
        save(cx, window);

        // Assert
        assert_eq!(edited[0], "rtmp://ingest.test/app");
        assert_eq!(edited[3], "mychannel");
        assert_eq!(
            config_posts(&fake),
            [json!({ "supervisor": { "ingestUrl": "rtmp://ingest.test/app" } })],
            "the sign-in's fields count as saved"
        );
    }

    #[gpui::test]
    fn autostart_toggle_posts_and_reads_back(cx: &mut TestAppContext) {
        let (fake, window, _) = open_settings(cx, config_json());
        reveal(cx, window, "autostart-toggle");
        assert!(shows(cx, window, "Autostart: Off"));
        assert_eq!(checked(cx, window, "autostart-toggle"), Some(false));
        assert_eq!(
            named(cx, window, "autostart-toggle").0.as_deref(),
            Some("Start StreamLoop when I sign in to Windows")
        );
        let this_exe = r"C:\StreamLoop3\streamloop\streamloop.exe";
        fake.reply(
            "GET",
            "/api/autostart",
            Ok(autostart_json(true, Some(this_exe), true)),
        );

        let before = fake.requests().len();
        click(cx, window, "autostart-toggle");
        cx.run_until_parked();

        let sent: Vec<(&str, String, Option<Value>)> = fake.requests()[before..]
            .iter()
            .filter(|r| r.path == "/api/autostart")
            .map(|r| (r.method, r.path.clone(), r.body.clone()))
            .collect();
        assert_eq!(
            sent,
            [
                (
                    "POST",
                    "/api/autostart".to_string(),
                    Some(json!({ "enabled": true }))
                ),
                ("GET", "/api/autostart".to_string(), None)
            ]
        );
        assert!(shows(cx, window, "Autostart: This install"));
        assert_eq!(checked(cx, window, "autostart-toggle"), Some(true));

        // Another install took autostart over in the meantime: Node refuses with 409.
        let refusal = format!("Autostart points to another StreamLoop install: {OTHER_EXE}.");
        fake.reply(
            "POST",
            "/api/autostart",
            Err(ApiError::Server(refusal.clone())),
        );
        fake.reply(
            "GET",
            "/api/autostart",
            Ok(autostart_json(true, Some(OTHER_EXE), false)),
        );
        click(cx, window, "autostart-toggle");
        cx.run_until_parked();

        assert_eq!(
            bodies(&fake, "/api/autostart")[1],
            json!({ "enabled": false })
        );
        assert!(shows(
            cx,
            window,
            &format!("Could not change autostart: {refusal}")
        ));
        assert!(shows(
            cx,
            window,
            &format!("Autostart: Another install: {OTHER_EXE}")
        ));
        assert_eq!(checked(cx, window, "autostart-toggle"), Some(false));

        // An unreadable state reads "-" and leaves the switch where the click put it.
        fake.reply("POST", "/api/autostart", Ok(json!({ "ok": true })));
        fake.reply("GET", "/api/autostart", Err(ApiError::Unreachable));
        click(cx, window, "autostart-toggle");
        cx.run_until_parked();

        assert!(shows(cx, window, "Autostart: -"));
        assert_eq!(checked(cx, window, "autostart-toggle"), Some(true));
    }

    #[gpui::test]
    fn the_autostart_line_names_streamloop_exe(cx: &mut TestAppContext) {
        let (_, window, _) = open_settings_with(
            cx,
            Ok(config_json()),
            autostart_json(true, Some(OTHER_EXE), false),
        );
        reveal(cx, window, "autostart-toggle");

        assert!(shows(
            cx,
            window,
            r"Autostart: Another install: C:\StreamLoop3-old\streamloop\streamloop.exe"
        ));
        assert!(!shows(cx, window, "START.bat"));
    }

    #[gpui::test]
    fn the_autostart_line_reads_start_streamloop_when_i_sign_in_to_windows(cx: &mut TestAppContext) {
        // Arrange
        let (_, window, _) = open_settings(cx, config_json());

        // Act
        reveal(cx, window, "autostart-toggle");

        // Assert
        assert!(shows(cx, window, "Start StreamLoop when I sign in to Windows"));
        assert!(!shows(cx, window, "Run on Windows startup"));
        assert!(!shows(cx, window, "Start StreamLoop when Windows starts"));
    }

    #[gpui::test]
    fn settings_has_no_web_dashboard_toggle(cx: &mut TestAppContext) {
        // The config still holds the old key, as an upgraded install's does.
        let (fake, window, _) = open_settings(cx, config_json());
        reveal(cx, window, "auto-start-stream-toggle");

        assert!(shows(cx, window, "Start the stream when StreamLoop starts"));
        assert!(!shows(
            cx,
            window,
            "Open the web dashboard when StreamLoop starts"
        ));
        assert!(!shows(
            cx,
            window,
            "Opens the web dashboard in your browser each time the server starts"
        ));
        assert!(config_posts(&fake).is_empty());
    }

    #[gpui::test]
    fn auto_start_stream_loads_on_unless_the_config_has_false(cx: &mut TestAppContext) {
        let mut without_key = config_json();
        without_key
            .as_object_mut()
            .unwrap()
            .remove("autoStartStream");
        let (_, window, _) = open_settings(cx, without_key);
        reveal(cx, window, "auto-start-stream-toggle");
        assert_eq!(checked(cx, window, "auto-start-stream-toggle"), Some(true));

        let mut off = config_json();
        off["autoStartStream"] = json!(false);
        let (_, window, _) = open_settings(cx, off);
        reveal(cx, window, "auto-start-stream-toggle");
        assert_eq!(checked(cx, window, "auto-start-stream-toggle"), Some(false));
    }

    #[gpui::test]
    fn auto_start_stream_flips_back_when_the_save_fails(cx: &mut TestAppContext) {
        let (fake, window, _) = open_settings(cx, config_json());
        reveal(cx, window, "auto-start-stream-toggle");
        assert!(shows(cx, window, "Start the stream when StreamLoop starts"));
        assert!(shows(
            cx,
            window,
            "When off, StreamLoop comes up without streaming and waits for Start"
        ));
        assert_eq!(
            named(cx, window, "auto-start-stream-toggle").0.as_deref(),
            Some("Start the stream when StreamLoop starts")
        );
        assert_eq!(checked(cx, window, "auto-start-stream-toggle"), Some(true));

        click(cx, window, "auto-start-stream-toggle");
        cx.run_until_parked();

        assert_eq!(config_posts(&fake), [json!({ "autoStartStream": false })]);
        assert_eq!(checked(cx, window, "auto-start-stream-toggle"), Some(false));

        fake.reply(
            "POST",
            "/api/config",
            Err(ApiError::Server("EPERM: operation not permitted".into())),
        );
        click(cx, window, "auto-start-stream-toggle");
        assert_eq!(checked(cx, window, "auto-start-stream-toggle"), Some(true));
        cx.run_until_parked();

        assert_eq!(config_posts(&fake)[1], json!({ "autoStartStream": true }));
        assert!(shows(
            cx,
            window,
            "Could not change the setting: EPERM: operation not permitted"
        ));
        assert_eq!(checked(cx, window, "auto-start-stream-toggle"), Some(false));
    }

    #[gpui::test]
    fn ytdlp_update_reports_the_version(cx: &mut TestAppContext) {
        let (fake, window, _) = open_settings(cx, config_json());
        reveal(cx, window, "update-ytdlp-btn");
        assert!(shows(
            cx,
            window,
            "yt-dlp updates itself on startup. Update it by hand if playlists show fewer videos than expected."
        ));

        click(cx, window, "update-ytdlp-btn");
        assert_eq!(
            button(cx, window, "update-ytdlp-btn"),
            (Some("Updating...".into()), true)
        );
        cx.run_until_parked();

        assert!(shows(cx, window, "Updated to yt-dlp 2026.11.01"));
        assert_eq!(
            button(cx, window, "update-ytdlp-btn"),
            (Some("Update yt-dlp".into()), false)
        );

        fake.reply(
            "POST",
            "/api/yt-dlp/update",
            Err(ApiError::Server("yt-dlp exited with code 1".into())),
        );
        click(cx, window, "update-ytdlp-btn");
        assert!(!shows(cx, window, "Updated to yt-dlp 2026.11.01"));
        cx.run_until_parked();

        assert!(shows(
            cx,
            window,
            "Update failed: yt-dlp exited with code 1"
        ));
        assert_eq!(
            button(cx, window, "update-ytdlp-btn"),
            (Some("Update yt-dlp".into()), false)
        );
        assert_eq!(count(&fake, "POST", "/api/yt-dlp/update"), 2);
    }

    #[gpui::test]
    fn quit_from_settings_confirms_then_posts_quit(cx: &mut TestAppContext) {
        // Arrange
        let (fake, window, _) = open_settings(cx, config_json());
        let label = button(cx, window, "quit-btn");

        // Act
        click(cx, window, "quit-btn");
        cx.run_until_parked();
        let question = asked(cx);
        answer_confirm(cx, "Quit");
        cx.run_until_parked();

        // Assert
        assert_eq!(label, (Some("Quit StreamLoop".into()), false));
        assert_eq!(
            question,
            Some((QUIT_TITLE.to_string(), QUIT_DETAIL.to_string()))
        );
        assert_eq!(count(&fake, "POST", "/api/quit"), 1);
        assert_eq!(count(&fake, "POST", "/api/shutdown"), 0);
    }

    #[gpui::test]
    fn the_tab_key_reaches_every_control_in_page_order(cx: &mut TestAppContext) {
        let (_, window, app) = open_settings(cx, config_json());
        let view = settings(cx, &app);
        let (a, b) = (row_key(cx, &view, 0), row_key(cx, &view, 1));
        click(cx, window, ("set-pl-id", a));

        let stops: Vec<ElementId> = vec![
            ("set-pl-name", a).into(),
            ("set-pl-remove", a).into(),
            ("set-pl-id", b).into(),
            ("set-pl-name", b).into(),
            ("set-pl-remove", b).into(),
            "set-add-playlist".into(),
            "set-ingest".into(),
            "set-stream-key".into(),
            "set-stream-key-btn".into(),
            "twitch-enabled-toggle".into(),
            "twitch-connect".into(),
            "set-twitch-own-app".into(),
            "autostart-toggle".into(),
            "auto-start-stream-toggle".into(),
            "check-update-btn".into(),
            "update-ytdlp-btn".into(),
            "quit-btn".into(),
        ];
        walk(cx, window, &stops, "tab");

        // Back up to the own app's summary, open it with Enter, and its fields join the order.
        let back: Vec<ElementId> = stops[..stops.len() - 1]
            .iter()
            .rev()
            .take_while(|id| **id != ElementId::from("set-twitch-own-app"))
            .cloned()
            .chain(["set-twitch-own-app".into()])
            .collect();
        walk(cx, window, &back, "shift-tab");
        cx.update_window(window, |_, window, cx| window.press("enter", cx))
            .unwrap();
        let opened: Vec<ElementId> = vec![
            "set-twitch-client-id".into(),
            "set-twitch-client-secret".into(),
            "set-twitch-channel".into(),
            "autostart-toggle".into(),
        ];
        walk(cx, window, &opened, "tab");
    }

    /// The Updates section's Check for Updates and Update Now.
    mod updates {
        use super::*;
        use crate::test_support::{offered_json, update_json};

        const NOTICE: &str = "This release bundles Node 22.24.0. Install the full ZIP to get it.";

        fn answer_check(fake: &FakeApi, answer: Result<Value, ApiError>) {
            fake.reply("POST", "/api/update/check", answer);
        }

        /// The banner button's label and whether it is disabled.
        fn banner(cx: &mut TestAppContext, window: AnyWindowHandle) -> Option<(String, bool)> {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.try_find("update-btn").map(|button| {
                    (
                        button.label().unwrap_or_default().to_string(),
                        button.disabled() == Some(true),
                    )
                })
            })
            .unwrap()
        }

        #[gpui::test]
        fn update_now_looks_like_the_buttons_beside_it(cx: &mut TestAppContext) {
            // Arrange
            let (fake, window, _) = open_settings(cx, config_json());
            reveal(cx, window, "check-update-btn");
            answer_check(&fake, Ok(offered_json("idle")));

            // Act
            click(cx, window, "check-update-btn");
            cx.run_until_parked();

            // Assert
            let (check, update) = cx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    (
                        window.find("check-update-btn").bounds(),
                        window.find("settings-update-btn").bounds(),
                    )
                })
                .unwrap();
            assert_eq!(update.size.height, check.size.height);
        }

        #[gpui::test]
        fn check_shows_up_to_date_or_the_new_version(cx: &mut TestAppContext) {
            let (fake, window, _) = open_settings(cx, config_json());
            fake.reply(
                "POST",
                "/api/update/apply",
                Ok(json!({ "ok": true, "message": "Update started" })),
            );
            reveal(cx, window, "check-update-btn");
            assert_eq!(
                button(cx, window, "check-update-btn"),
                (Some("Check for Updates".into()), false)
            );
            assert!(!present(cx, window, "settings-update-btn"));

            // Up to date: no Update Now.
            answer_check(&fake, Ok(update_json("idle")));
            click(cx, window, "check-update-btn");
            assert_eq!(
                button(cx, window, "check-update-btn"),
                (Some("Checking...".into()), true)
            );
            cx.run_until_parked();
            assert!(shows(cx, window, "Up to date (v3.0.5)"));
            assert_eq!(
                button(cx, window, "check-update-btn"),
                (Some("Check for Updates".into()), false)
            );
            assert!(!present(cx, window, "settings-update-btn"));
            assert_eq!(banner(cx, window), None);

            // A new version, with the Node notice: Update Now, and the banner shows it too.
            let mut noted = offered_json("idle");
            noted["notice"] = json!(NOTICE);
            answer_check(&fake, Ok(noted));
            click(cx, window, "check-update-btn");
            assert!(!shows(cx, window, "Up to date (v3.0.5)"));
            cx.run_until_parked();
            assert!(shows(cx, window, &format!("v3.0.6 is available. {NOTICE}")));
            assert_eq!(
                button(cx, window, "settings-update-btn"),
                (Some("Update Now".into()), false)
            );
            assert_eq!(banner(cx, window), Some(("Update Now".into(), false)));

            // Dev mode: the version, but no Update Now; the banner says Dev Mode.
            let mut dev = offered_json("idle");
            dev["isDevMode"] = json!(true);
            answer_check(&fake, Ok(dev));
            click(cx, window, "check-update-btn");
            cx.run_until_parked();
            assert!(shows(cx, window, "v3.0.6 is available."));
            assert!(!present(cx, window, "settings-update-btn"));
            assert_eq!(banner(cx, window), Some(("Dev Mode".into(), true)));

            // A failed check says why and leaves Update Now as it was.
            answer_check(
                &fake,
                Err(ApiError::Server("GitHub API returned 403".into())),
            );
            click(cx, window, "check-update-btn");
            cx.run_until_parked();
            assert!(shows(cx, window, "Check failed: GitHub API returned 403"));
            assert!(!present(cx, window, "settings-update-btn"));
            assert_eq!(count(&fake, "POST", "/api/update/check"), 4);

            // Settings' Update Now runs the banner's update, and only one at a time.
            answer_check(&fake, Ok(offered_json("idle")));
            click(cx, window, "check-update-btn");
            cx.run_until_parked();
            fake.reply("GET", "/api/update/status", Ok(offered_json("downloading")));
            click(cx, window, "settings-update-btn");
            assert_eq!(banner(cx, window), Some(("Starting...".into(), true)));
            cx.run_until_parked();
            assert_eq!(banner(cx, window), Some(("Downloading...".into(), true)));
            click(cx, window, "settings-update-btn");
            cx.run_until_parked();
            assert_eq!(count(&fake, "POST", "/api/update/apply"), 1);
        }

        #[gpui::test]
        fn the_tab_key_reaches_update_now_after_a_check(cx: &mut TestAppContext) {
            let (fake, window, _) = open_settings(cx, config_json());
            answer_check(&fake, Ok(offered_json("idle")));
            click(cx, window, "check-update-btn");
            cx.run_until_parked();
            // A click focuses an input, never a button.
            click(cx, window, "set-twitch-own-app");
            click(cx, window, "set-twitch-channel");

            let stops: Vec<ElementId> = vec![
                "autostart-toggle".into(),
                "auto-start-stream-toggle".into(),
                "check-update-btn".into(),
                "settings-update-btn".into(),
                "update-ytdlp-btn".into(),
            ];
            walk(cx, window, &stops, "tab");
        }
    }

    /// Presses `key` once per stop and checks that each gets the focus and is scrolled into view.
    fn walk(cx: &mut TestAppContext, window: AnyWindowHandle, stops: &[ElementId], key: &str) {
        for id in stops {
            cx.update_window(window, |_, window, cx| {
                window.press(key, cx);
                // The frame that sees the new focus scrolls; the next one draws it there.
                window.render_frame(cx);
                window.render_frame(cx);
                let element = window.find(id.clone());
                assert_eq!(element.focused(), Some(true), "{id:?}");
                let (bounds, height) = (element.bounds(), window.viewport_size().height);
                assert!(
                    bounds.top() >= px(0.) && bounds.bottom() <= height,
                    "{id:?} in view: {bounds:?}"
                );
            })
            .unwrap();
        }
    }
}
