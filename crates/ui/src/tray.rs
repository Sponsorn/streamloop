//! The tray icon: its colour and tooltip from the stream line, its clicks and menu, and the tray hint.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    time::Duration,
};

use gpui::{App, AppContext, Task};

use crate::{
    api::{ApiError, client::Client, types::Status},
    app,
    logic::{Level, StreamLine, admin::format_duration, status_line},
    start::{self, HINT_AFTER, RETRYING, StartedKeeper},
};

/// The app's name, first in every tooltip and the tray hint's title.
pub const NAME: &str = "StreamLoop";
pub const TRAY_HINT: &str = "StreamLoop is still running. Quit it from the tray icon.";
/// While no window is open, the tray polls `GET /api/status` this often.
pub const CLOSED_POLL_EVERY: Duration = Duration::from_secs(5);
/// Windows shows at most this many UTF-16 units of a tray tooltip.
const TOOLTIP_UNITS: usize = 127;
const ELLIPSIS: char = '…';

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayColour {
    Green,
    Amber,
    Red,
    Grey,
}

/// Ok → Green, Warn → Amber, Err → Red, Muted → Grey; a server that cannot be reached → Red. Before the first
/// answer Grey, or Red once Connecting's `hint` is due.
pub fn colour(line: Option<&StreamLine>, reachable: bool, hint: Option<&str>) -> TrayColour {
    let Some(line) = line else {
        return if hint.is_some() {
            TrayColour::Red
        } else {
            TrayColour::Grey
        };
    };
    if !reachable {
        return TrayColour::Red;
    }
    match line.level {
        Level::Ok => TrayColour::Green,
        Level::Warn => TrayColour::Amber,
        Level::Err => TrayColour::Red,
        Level::Muted => TrayColour::Grey,
    }
}

/// "StreamLoop: WORD", then "On air for" the encoder's uptime `on_air_ms` when it runs, then the reason when
/// there is one, each on its own line. Windows shows at most 127 UTF-16 units, so a longer reason is cut at its
/// last space that leaves room for "…", and "…" is added. Before the first answer "StreamLoop", or below it
/// Connecting's `hint` once it is due, cut the same way; when StreamLoop does not answer, Connecting's retry line.
pub fn tooltip(
    line: Option<&StreamLine>,
    on_air_ms: Option<u64>,
    reachable: bool,
    hint: Option<&str>,
) -> String {
    if let (None, Some(hint)) = (line, hint) {
        let room = TOOLTIP_UNITS.saturating_sub(units(NAME) + 1);
        return format!("{NAME}\n{}", fit(hint, room));
    }
    if !reachable {
        return format!("{NAME}\n{RETRYING}");
    }
    let Some(line) = line else {
        return NAME.to_string();
    };
    let mut head = format!("{NAME}: {}", line.word);
    if let Some(ms) = on_air_ms {
        head = format!("{head}
On air for {}", format_duration(ms));
    }
    match line.reason.as_deref().filter(|reason| !reason.is_empty()) {
        Some(reason) => {
            let room = TOOLTIP_UNITS.saturating_sub(units(&head) + 1);
            format!("{head}\n{}", fit(reason, room))
        }
        None => head,
    }
}

/// Windows counts a tooltip in UTF-16 units.
fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text` whole when it takes at most `room` units, else cut at its last space that leaves room for "…",
/// with "…" added. A first word too long for the room is cut where the room ends.
fn fit(text: &str, room: usize) -> String {
    if units(text) <= room {
        return text.to_string();
    }
    let room = room.saturating_sub(ELLIPSIS.len_utf16());
    let mut used = 0;
    let end = text
        .char_indices()
        .find(|(_, c)| {
            used += c.len_utf16();
            used > room
        })
        .map_or(text.len(), |(at, _)| at);
    let kept = &text[..end];
    let at_a_word = if text[end..].starts_with(' ') {
        kept
    } else {
        kept.rfind(' ').map_or(kept, |space| &kept[..space])
    };
    let cut = match at_a_word.trim_end() {
        "" => kept,
        words => words,
    };
    format!("{cut}{ELLIPSIS}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Open,
    Quit,
}

/// The encoder's uptime while it runs, which the tooltip shows as the time on air.
pub fn on_air_ms(status: &Status) -> Option<u64> {
    let encoder = status.supervisor.as_ref()?.encoder.as_ref()?;
    let uptime_s = encoder.uptime_s.filter(|_| encoder.alive)?;
    Some(uptime_s * 1000)
}

/// What the app asks of its tray icon. `Tray` is the real one; the UI tests record the calls.
pub trait TrayOutput {
    /// Shows `colour` with `tooltip`, which `tooltip()` has kept within Windows' limit.
    fn show(&mut self, colour: TrayColour, tooltip: &str);
    /// The tray hint's balloon.
    fn notify(&self, title: &str, text: &str);
}

/// The tray icon and what it shows: the stream line of the last answer this run and whether StreamLoop
/// answered since, plus the poll that feeds it while no window is open. Clones share it.
#[derive(Clone, Default)]
pub struct TrayFeed(Rc<RefCell<Feed>>);

#[derive(Default)]
struct Feed {
    output: Option<Box<dyn TrayOutput>>,
    line: Option<StreamLine>,
    on_air_ms: Option<u64>,
    unreachable: bool,
    closed_poll: Option<Task<()>>,
    /// Connecting's hint, once it is due with no answer yet this run.
    hint: Option<String>,
    hint_due: Option<Task<()>>,
    watch: Option<Watch>,
    /// When this app last started a keeper, at its own start or by the 30 s rule.
    last_start_ms: Option<i64>,
    root: Option<PathBuf>,
    /// The keeper's record says another StreamLoop holds the port, and nothing started since.
    port_taken: bool,
    /// A keeper of this app's has been waited on for 30 s with no answer; kept until the first answer, since a
    /// keeper started again by the rule restarts that count.
    did_not_start: bool,
}

/// Starts a keeper once nothing has answered for 30 s, from whichever poll learns it: the window's or the closed
/// window's.
struct Watch {
    silent_since_ms: Option<i64>,
    /// Gets how long nothing has answered and says whether it started a keeper.
    start: Box<dyn Fn(Duration) -> bool>,
    /// Whether the record says the port is taken, given when this app last started a keeper.
    port_taken: Box<dyn Fn(i64) -> bool>,
}

impl Watch {
    /// True when it started a keeper.
    fn silent(&mut self, now_ms: i64) -> bool {
        let since = *self.silent_since_ms.get_or_insert(now_ms);
        let silent_for = Duration::from_millis(now_ms.saturating_sub(since).max(0) as u64);
        if silent_for >= HINT_AFTER && (self.start)(silent_for) {
            self.silent_since_ms = Some(now_ms);
            return true;
        }
        false
    }
}

impl Feed {
    /// Reads the keeper's record again; the hint for the tray follows it once the first answer is still to come.
    fn refresh_hint(&mut self, now_ms: i64) {
        let since = self.last_start_ms.unwrap_or(0);
        if let Some(watch) = &self.watch {
            self.port_taken = (watch.port_taken)(since);
        }
        self.did_not_start |= self.last_start_ms.is_some_and(|at| now_ms - at >= HINT_AFTER.as_millis() as i64);
        if self.line.is_none() {
            self.hint = self.shown_hint().map(|k| k.text().to_string());
        }
    }

    fn shown_hint(&self) -> Option<start::Hint> {
        if self.port_taken {
            Some(start::Hint::PortTaken)
        } else if self.did_not_start {
            Some(start::Hint::DidNotStart)
        } else {
            None
        }
    }

    fn show(&mut self) {
        let reachable = !self.unreachable;
        let (line, hint) = (self.line.as_ref(), self.hint.as_deref());
        if let Some(output) = &mut self.output {
            let tip = tooltip(line, self.on_air_ms, reachable, hint);
            output.show(colour(line, reachable, hint), &tip);
        }
    }
}

impl TrayFeed {
    /// Shows what the feed holds on `output` now, and every change after.
    pub fn attach(&self, output: Box<dyn TrayOutput>) {
        let mut feed = self.0.borrow_mut();
        feed.output = Some(output);
        feed.show();
    }

    /// Drops the tray icon, which takes it off the taskbar, and stops the poll.
    pub fn detach(&self) {
        let (output, poll, hint_due) = {
            let mut feed = self.0.borrow_mut();
            (feed.output.take(), feed.closed_poll.take(), feed.hint_due.take())
        };
        drop((output, poll, hint_due));
    }

    /// Whether there is a tray icon to show anything on.
    pub fn has_icon(&self) -> bool {
        self.0.borrow().output.is_some()
    }

    /// Calls `start` with how long nothing has answered, from 30 s on at every poll that finds nothing; it says
    /// whether it started a keeper, after which the 30 s count again.
    pub fn watch_keeper(
        &self,
        root: Option<PathBuf>,
        start: impl Fn(Duration) -> bool + 'static,
        port_taken: impl Fn(i64) -> bool + 'static,
    ) {
        let mut feed = self.0.borrow_mut();
        feed.root = root;
        feed.watch = Some(Watch { silent_since_ms: None, start: Box::new(start), port_taken: Box::new(port_taken) });
    }

    /// When this app last started a keeper, and the install it started it in.
    pub fn last_keeper_start(&self) -> Option<(i64, Option<PathBuf>)> {
        let feed = self.0.borrow();
        feed.last_start_ms.map(|at| (at, feed.root.clone()))
    }

    /// The keeper's record says another StreamLoop holds the port, as of the last poll that found nothing.
    pub fn port_taken(&self) -> bool {
        self.0.borrow().port_taken
    }

    /// What Connecting adds under its title at `now_ms`. The "did not start" hint is due 30 s after the last
    /// keeper start, whether or not a poll has noticed yet.
    pub fn connecting_hint(&self, now_ms: i64) -> Option<start::Hint> {
        let feed = self.0.borrow();
        let due = feed.last_start_ms.is_some_and(|at| now_ms - at >= HINT_AFTER.as_millis() as i64);
        if feed.port_taken {
            Some(start::Hint::PortTaken)
        } else if feed.did_not_start || due {
            Some(start::Hint::DidNotStart)
        } else {
            None
        }
    }

    /// This app started a keeper in `root` at `at_ms`; the 30 s count from then.
    pub fn note_keeper_start(&self, root: &Path, at_ms: i64) {
        let mut feed = self.0.borrow_mut();
        feed.last_start_ms = Some(feed.last_start_ms.map_or(at_ms, |last| last.max(at_ms)));
        feed.root.get_or_insert_with(|| root.to_path_buf());
        if let Some(watch) = &mut feed.watch {
            watch.silent_since_ms = Some(at_ms);
        }
    }

    /// This app started the keeper as `started` says. Until StreamLoop first answers, the icon turns red when
    /// Connecting's hint is due, with the hint as its tooltip, whether a window is open or not.
    pub fn started_keeper(&self, started: &StartedKeeper, cx: &mut App) {
        let due_in = HINT_AFTER.saturating_sub(app::since(started, cx));
        self.note_keeper_start(&started.root, started.at_ms);
        // Weak: the feed owns this task, which must not keep the feed alive.
        let feed: Weak<RefCell<Feed>> = Rc::downgrade(&self.0);
        let due = cx.spawn(async move |cx| {
            cx.background_executor().timer(due_in).await;
            let now = cx.update(|cx| app::now_ms(cx));
            if let Some(feed) = feed.upgrade() {
                let mut feed = feed.borrow_mut();
                if feed.line.is_none() {
                    feed.refresh_hint(now);
                    feed.show();
                }
            }
        });
        self.0.borrow_mut().hint_due = Some(due);
    }

    /// StreamLoop answered, and its stream shows as `line`, on air for `on_air_ms`. The first answer ends
    /// Connecting's hint.
    pub fn answered(&self, line: StreamLine, on_air_ms: Option<u64>) {
        let hint_due = {
            let mut feed = self.0.borrow_mut();
            feed.line = Some(line);
            feed.on_air_ms = on_air_ms;
            feed.unreachable = false;
            feed.hint = None;
            feed.port_taken = false;
            feed.did_not_start = false;
            feed.last_start_ms = None;
            if let Some(watch) = &mut feed.watch {
                watch.silent_since_ms = None;
            }
            feed.show();
            feed.hint_due.take()
        };
        drop(hint_due);
    }

    /// StreamLoop did not answer. Before the first answer of the run the icon stays grey, until Connecting's
    /// hint is due.
    pub fn unreachable(&self, now_ms: i64) {
        let mut feed = self.0.borrow_mut();
        feed.unreachable = true;
        feed.refresh_hint(now_ms);
        let started = feed.watch.as_mut().is_some_and(|watch| watch.silent(now_ms));
        if started {
            feed.last_start_ms = Some(now_ms);
        }
        feed.show();
    }

    /// False when the last poll found nothing answering, as the icon shows it.
    pub fn reachable(&self) -> bool {
        !self.0.borrow().unreachable
    }

    pub fn notify(&self, title: &str, text: &str) {
        if let Some(output) = &self.0.borrow().output {
            output.notify(title, text);
        }
    }

    /// Polls `GET /api/status` at once and then every 5 s, until `stop_polling`. After a reconnect, an answer after
    /// polls that found nothing, it reads `GET /api/update/status` once and hands `on_reconnect` the version.
    /// It polls without a tray icon too, since the app follows an update from the reconnect.
    pub fn poll_while_closed(
        &self,
        client: Client,
        on_reconnect: impl Fn(&TrayFeed, Option<&str>, &mut App) + 'static,
        cx: &mut App,
    ) {
        // Weak: the feed owns this task, which must not keep the feed alive.
        let feed: Weak<RefCell<Feed>> = Rc::downgrade(&self.0);
        let poll = cx.spawn(async move |cx| {
            loop {
                let api = client.clone();
                let status = cx.background_spawn(async move { api.status() }).await;
                let Some(fed) = feed.upgrade() else {
                    return;
                };
                let fed = TrayFeed(fed);
                let reconnected = status.is_ok() && !fed.reachable();
                let now = cx.update(|cx| app::now_ms(cx));
                fed.take(status, now);
                drop(fed);
                if reconnected {
                    let api = client.clone();
                    let update = cx.background_spawn(async move { api.update_status() }).await;
                    if let (Ok(update), Some(fed)) = (update, feed.upgrade()) {
                        cx.update(|cx| on_reconnect(&TrayFeed(fed), update.current_version.as_deref(), cx));
                    }
                }
                cx.background_executor().timer(CLOSED_POLL_EVERY).await;
            }
        });
        self.0.borrow_mut().closed_poll = Some(poll);
    }

    pub fn stop_polling(&self) {
        self.0.borrow_mut().closed_poll = None;
    }

    /// One closed-window poll: any failure counts as StreamLoop not answering.
    fn take(&self, status: Result<Status, ApiError>, now_ms: i64) {
        match status {
            Ok(status) => self.answered(status_line(&status), on_air_ms(&status)),
            Err(_) => self.unreachable(now_ms),
        }
    }
}

#[cfg(windows)]
pub use real::Tray;

/// Without Windows there is no tray icon.
#[cfg(not(windows))]
pub struct Tray;

#[cfg(not(windows))]
impl Tray {
    pub fn new(
        _cx: &mut App,
        _on_event: impl Fn(TrayEvent, &mut App) + 'static,
    ) -> anyhow::Result<Tray> {
        Err(anyhow::anyhow!("the tray icon is Windows only"))
    }
}

#[cfg(not(windows))]
impl TrayOutput for Tray {
    fn show(&mut self, _colour: TrayColour, _tooltip: &str) {}
    fn notify(&self, _title: &str, _text: &str) {}
}

#[cfg(windows)]
mod real {
    use gpui::App;
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem},
    };
    use windows_sys::Win32::UI::{
        Shell::{NIF_INFO, NIIF_INFO, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW},
        WindowsAndMessaging::{
            CreateIconFromResourceEx, GetSystemMetrics, LR_DEFAULTCOLOR, SM_CXSMICON,
        },
    };

    use super::{NAME, TrayColour, TrayEvent, TrayOutput};

    const GREEN: &[u8] = include_bytes!("../assets/tray-green.ico");
    const AMBER: &[u8] = include_bytes!("../assets/tray-amber.ico");
    const RED: &[u8] = include_bytes!("../assets/tray-red.ico");
    const GREY: &[u8] = include_bytes!("../assets/tray-grey.ico");

    /// The tray icon on GPUI's main thread, whose message loop also runs the icon's hidden window.
    pub struct Tray {
        icon: TrayIcon,
        green: Icon,
        amber: Icon,
        red: Icon,
        grey: Icon,
        shown: (TrayColour, String),
    }

    impl Tray {
        /// The icon, grey until the first answer, with Open StreamLoop and Quit StreamLoop on a right click.
        /// Its clicks and menu reach `on_event` on GPUI's main thread. Call it once per process: tray-icon
        /// keeps the first event handlers it is given.
        pub fn new(
            cx: &mut App,
            on_event: impl Fn(TrayEvent, &mut App) + 'static,
        ) -> anyhow::Result<Tray> {
            let image = |ico: &[u8], colour: &str| {
                load_icon(ico).ok_or_else(|| anyhow::anyhow!("the {colour} tray icon did not load"))
            };
            let (green, amber, red, grey) = (
                image(GREEN, "green")?,
                image(AMBER, "amber")?,
                image(RED, "red")?,
                image(GREY, "grey")?,
            );
            let menu = Menu::new();
            let open = MenuItem::new("Open StreamLoop", true, None);
            let quit = MenuItem::new("Quit StreamLoop", true, None);
            menu.append_items(&[&open, &quit])?;
            let icon = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                // Its default opens the menu on a left click as well.
                .with_menu_on_left_click(false)
                .with_tooltip(NAME)
                .with_icon(grey.clone())
                .build()?;

            // The handlers run inside the icon's window procedure; GPUI takes the events from this channel.
            let (events, received) = async_channel::unbounded::<TrayEvent>();
            let clicks = events.clone();
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                if let Some(event) = click(&event) {
                    let _ = clicks.try_send(event);
                }
            }));
            let (open, quit) = (open.id().clone(), quit.id().clone());
            MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
                let event = if event.id == open {
                    TrayEvent::Open
                } else if event.id == quit {
                    TrayEvent::Quit
                } else {
                    return;
                };
                let _ = events.try_send(event);
            }));
            cx.spawn(async move |cx| {
                while let Ok(event) = received.recv().await {
                    cx.update(|cx| on_event(event, cx));
                }
            })
            .detach();

            Ok(Tray {
                icon,
                green,
                amber,
                red,
                grey,
                shown: (TrayColour::Grey, NAME.to_string()),
            })
        }

        fn image(&self, colour: TrayColour) -> &Icon {
            match colour {
                TrayColour::Green => &self.green,
                TrayColour::Amber => &self.amber,
                TrayColour::Red => &self.red,
                TrayColour::Grey => &self.grey,
            }
        }
    }

    impl TrayOutput for Tray {
        fn show(&mut self, colour: TrayColour, tooltip: &str) {
            if colour != self.shown.0 {
                let _ = self.icon.set_icon(Some(self.image(colour).clone()));
            }
            if tooltip != self.shown.1 {
                let _ = self.icon.set_tooltip(Some(tooltip));
            }
            self.shown = (colour, tooltip.to_string());
        }

        fn notify(&self, title: &str, text: &str) {
            // tray-icon keeps the icon's id to itself: 2 for a process's first tray icon. Only this
            // window's icons can match, so the first id the shell takes is ours.
            let _ = (1..=8).any(|id| balloon(&self.icon, id, title, text));
        }
    }

    /// A left click or a double click opens the window; a right click opens the menu by itself.
    pub(super) fn click(event: &TrayIconEvent) -> Option<TrayEvent> {
        match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => Some(TrayEvent::Open),
            _ => None,
        }
    }

    /// The image of `ico` nearest the small-icon size, larger ones first, as an icon handle.
    fn load_icon(ico: &[u8]) -> Option<Icon> {
        // SAFETY: reads a system metric.
        let want = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as u32;
        let count = u16::from_le_bytes([*ico.get(4)?, *ico.get(5)?]) as usize;
        let (side, image) = (0..count)
            .filter_map(|i| {
                let entry = ico.get(6 + 16 * i..6 + 16 * (i + 1))?;
                let side = if entry[0] == 0 {
                    256
                } else {
                    u32::from(entry[0])
                };
                let len = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
                let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
                Some((side, ico.get(offset..offset.checked_add(len)?)?))
            })
            .min_by_key(|(side, _)| (*side < want, side.abs_diff(want)))?;
        // SAFETY: `image` is one whole icon image of an .ico, alive for the call; 0x30000 is the format
        // version the call requires.
        let handle = unsafe {
            CreateIconFromResourceEx(
                image.as_ptr(),
                image.len() as u32,
                1,
                0x0003_0000,
                side as i32,
                side as i32,
                LR_DEFAULTCOLOR,
            )
        };
        (!handle.is_null()).then(|| Icon::from_handle(handle as isize))
    }

    fn balloon(icon: &TrayIcon, id: u32, title: &str, text: &str) -> bool {
        // SAFETY: all zeroes is a valid NOTIFYICONDATAW.
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = icon.window_handle();
        data.uID = id;
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        copy_terminated(&mut data.szInfoTitle, title);
        copy_terminated(&mut data.szInfo, text);
        // SAFETY: `data` is sized as the call requires and names an icon of this process's own window.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 }
    }

    /// `text` into `field`, cut to leave the zero that ends it.
    fn copy_terminated(field: &mut [u16], text: &str) {
        let room = field.len().saturating_sub(1);
        for (slot, unit) in field.iter_mut().zip(text.encode_utf16().take(room)) {
            *slot = unit;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn line(word: &'static str, level: Level, reason: Option<&str>) -> StreamLine {
        StreamLine {
            word,
            level,
            reason: reason.map(str::to_string),
        }
    }

    const RETRY_TIP: &str = "StreamLoop\nCan't reach StreamLoop. Retrying...";

    #[test]
    fn each_level_has_its_colour() {
        // Arrange
        let lines = [
            line("Live", Level::Ok, None),
            line("Starting", Level::Warn, None),
            line("Off air", Level::Err, None),
            line("Stopped", Level::Muted, None),
        ];

        // Act
        let colours = lines.each_ref().map(|l| colour(Some(l), true, None));

        // Assert
        assert_eq!(
            colours,
            [
                TrayColour::Green,
                TrayColour::Amber,
                TrayColour::Red,
                TrayColour::Grey
            ]
        );
    }

    #[test]
    fn grey_before_the_first_answer() {
        // Act
        let (waiting, failing) = (colour(None, true, None), colour(None, false, None));
        let tip = tooltip(None, None, true, None);

        // Assert
        assert_eq!((waiting, failing), (TrayColour::Grey, TrayColour::Grey));
        assert_eq!(tip, "StreamLoop");
    }

    #[test]
    fn red_when_the_server_cannot_be_reached() {
        // Arrange
        let live = line("Live", Level::Ok, None);

        // Act
        let shown = colour(Some(&live), false, None);
        let tips = [tooltip(Some(&live), None, false, None), tooltip(None, None, false, None)];

        // Assert
        assert_eq!(shown, TrayColour::Red);
        assert_eq!(tips, [RETRY_TIP, RETRY_TIP]);
    }

    #[test]
    fn red_with_connecting_s_hint_before_the_first_answer() {
        // Arrange
        let hint = "StreamLoop did not start.";

        // Act
        let shown = colour(None, false, Some(hint));
        let tip = tooltip(None, None, false, Some(hint));

        // Assert
        assert_eq!(shown, TrayColour::Red);
        assert_eq!(
            tip,
            "StreamLoop\nStreamLoop did not start."
        );
    }

    #[test]
    fn an_answer_outranks_connecting_s_hint() {
        // Arrange
        let (live, hint) = (line("Live", Level::Ok, None), "StreamLoop did not start.");

        // Act
        let answered = (colour(Some(&live), true, Some(hint)), tooltip(Some(&live), None, true, Some(hint)));
        let lost = (colour(Some(&live), false, Some(hint)), tooltip(Some(&live), None, false, Some(hint)));

        // Assert
        assert_eq!(answered, (TrayColour::Green, "StreamLoop: Live".to_string()));
        assert_eq!(lost, (TrayColour::Red, RETRY_TIP.to_string()));
    }

    #[test]
    fn a_long_hint_is_cut_at_a_word_within_127_characters() {
        // Arrange
        let hint = "StreamLoop did not start. This sentence is far longer than any the app shows, so the tooltip has to cut it at a word to stay inside what Windows allows.";

        // Act
        let tip = tooltip(None, None, false, Some(hint));

        // Assert
        assert_cut_at_a_word(&tip, &format!("StreamLoop\n{hint}"));
    }

    #[test]
    fn the_tooltip_says_how_long_the_stream_has_been_on_air() {
        // Arrange: 31 h 12 min of encoder uptime
        let live = line("Live", Level::Ok, None);
        let on_air = Some(112_320_000);

        // Act
        let tip = tooltip(Some(&live), on_air, true, None);

        // Assert
        assert_eq!(tip, "StreamLoop: Live
On air for 31h 12m");
    }

    #[test]
    fn the_reason_follows_the_on_air_line_within_127_characters() {
        // Arrange
        let short = line("Recovering", Level::Warn, Some("Recovering the current video."));
        let reason = "YouTube is blocking requests. Next try at 14:05. The slate is on air until the                       playlist loads again, and the encoder keeps the connection to Twitch open.";
        let long = line("Recovering", Level::Warn, Some(reason));

        // Act
        let tips = [short, long].map(|l| tooltip(Some(&l), Some(7_500_000), true, None));

        // Assert
        assert_eq!(
            tips[0],
            "StreamLoop: Recovering
On air for 2h 5m
Recovering the current video."
        );
        assert_cut_at_a_word(
            &tips[1],
            &format!("StreamLoop: Recovering
On air for 2h 5m
{reason}"),
        );
    }

    #[test]
    fn on_air_time_comes_from_a_live_encoder_only() {
        // Arrange
        let status = |alive: bool, uptime: Value| -> Status {
            serde_json::from_value(serde_json::json!({
                "stream": { "state": "live" },
                "supervisor": { "encoder": { "alive": alive, "uptimeS": uptime } }
            }))
            .unwrap()
        };

        // Act
        let times = [
            on_air_ms(&status(true, 3725.into())),
            on_air_ms(&status(false, 3725.into())),
            on_air_ms(&status(true, Value::Null)),
            on_air_ms(&Status::default()),
        ];

        // Assert
        assert_eq!(times, [Some(3_725_000), None, None, None]);
    }

    #[test]
    fn the_tooltip_carries_the_word_and_the_reason() {
        // Arrange
        let live = line("Live", Level::Ok, None);
        let off_air = line("Off air", Level::Err, Some("The encoder is not running."));

        // Act
        let tips = [tooltip(Some(&live), None, true, None), tooltip(Some(&off_air), None, true, None)];

        // Assert
        assert_eq!(
            tips,
            [
                "StreamLoop: Live",
                "StreamLoop: Off air\nThe encoder is not running."
            ]
        );
    }

    /// The tooltip with its "…" taken off is the start of `whole`, and `whole` goes on with a space there.
    fn assert_cut_at_a_word(tip: &str, whole: &str) {
        assert!(
            tip.encode_utf16().count() <= 127,
            "{} units",
            tip.encode_utf16().count()
        );
        assert!(tip.chars().count() <= 127);
        let kept = tip.strip_suffix('…').expect("the tooltip ends in …");
        assert!(
            whole.starts_with(kept),
            "{kept:?} is not the start of the line"
        );
        assert!(
            whole[kept.len()..].starts_with(' '),
            "{kept:?} ends inside a word"
        );
        assert!(!kept.ends_with(' '));
    }

    #[test]
    fn a_long_reason_is_cut_at_a_word_within_127_characters() {
        // Arrange: one reason of plain words, one whose letters take two UTF-16 units each
        let plain = "YouTube is blocking requests. Next try at 14:05. The slate is on air until the \
                     playlist loads again, and the encoder keeps the connection to Twitch open.";
        let wide = "𝐒𝐥𝐚𝐭𝐞 𝐨𝐧 𝐚𝐢𝐫 ".repeat(8);
        let lines = [
            line("Off air", Level::Err, Some(plain)),
            line("Recovering", Level::Warn, Some(wide.trim_end())),
        ];

        // Act
        let tips = lines.each_ref().map(|l| tooltip(Some(l), None, true, None));

        // Assert
        assert_cut_at_a_word(&tips[0], &format!("StreamLoop: Off air\n{plain}"));
        assert_cut_at_a_word(
            &tips[1],
            &format!("StreamLoop: Recovering\n{}", wide.trim_end()),
        );
        assert!(
            tips[1].chars().count() < 100,
            "the limit counts UTF-16 units"
        );
    }

    #[test]
    fn a_reason_with_no_space_is_cut_at_the_limit() {
        // Arrange
        let long_word = "x".repeat(300);
        let off_air = line("Off air", Level::Err, Some(&long_word));

        // Act
        let tip = tooltip(Some(&off_air), None, true, None);

        // Assert
        assert_eq!(tip.encode_utf16().count(), 127);
        assert!(tip.starts_with("StreamLoop: Off air\nxxx"));
        assert!(tip.ends_with("x…"));
    }

    #[cfg(windows)]
    #[test]
    fn a_left_click_and_a_double_click_open_the_window_and_a_right_click_does_not() {
        use tray_icon::{
            MouseButton, MouseButtonState, Rect, TrayIconEvent, TrayIconId, dpi::PhysicalPosition,
        };

        // Arrange
        let click = |button, button_state| TrayIconEvent::Click {
            id: TrayIconId::new("tray"),
            position: PhysicalPosition::default(),
            rect: Rect::default(),
            button,
            button_state,
        };
        let double = |button| TrayIconEvent::DoubleClick {
            id: TrayIconId::new("tray"),
            position: PhysicalPosition::default(),
            rect: Rect::default(),
            button,
        };
        let events = [
            click(MouseButton::Left, MouseButtonState::Up),
            double(MouseButton::Left),
            click(MouseButton::Left, MouseButtonState::Down),
            click(MouseButton::Right, MouseButtonState::Up),
            double(MouseButton::Right),
        ];

        // Act
        let opened = events.each_ref().map(real::click);

        // Assert
        assert_eq!(
            opened,
            [
                Some(TrayEvent::Open),
                Some(TrayEvent::Open),
                None,
                None,
                None
            ]
        );
    }
}
