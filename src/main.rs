mod bus;
mod body;
mod demo;
mod inbox;
mod island;
mod motion;
mod outside_click;

use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::OsString;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use gtk::{gdk, gio::DBusConnection, glib};
use reko_lib::appearance::{ConfigStore, ConfigWatcher, Palette, RekoConfig};
use reko_lib::island_peer::{IslandRole, IslandSlotState, MultiPeerWatcher};
use reko_lib::notification_history::{format_relative_age, HistoryEntry};

use crate::inbox::{unix_time_ms, CloseReason, FinishOutcome, Inbox, Message};
use crate::island::{Input, Island};
use crate::outside_click::OutsideClickWatcher;

const USAGE: &str = "\
JANODI — Just another notification on dynamic island

Usage:
  janodi [--demo] [--no-animation]
  janodi history [--json | -j] [--older] [--limit <N> | -n <N>]
  janodi count [--older]
  janodi clear
  janodi remove <id>
  janodi hide

Daemon options:
  --demo              Show a scrollable notification demo without claiming org.freedesktop.Notifications
  --no-animation      Switch states immediately

Commands (talk to the running JANODI daemon):
  history             Print stored notifications (newest first; --json for ReCircles / scripts)
  count               Print the number of stored notifications (--older excludes on-screen alert)
  clear               Clear archived notification history
  remove <id>         Remove notification <id> from history (or dismiss it if active)
  hide                Hide the currently visible notification into history
  -h, --help          Print this help message
  -V, --version       Print the JANODI version";

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Daemon {
        demo: bool,
        animation: bool,
    },
    History {
        json: bool,
        older_only: bool,
        limit: Option<usize>,
    },
    Count {
        older_only: bool,
    },
    Clear,
    Remove {
        id: u32,
    },
    Hide,
    Help,
    Version,
}

fn parse_cli<I>(args: I) -> Result<CliCommand>
where
    I: IntoIterator<Item = OsString>,
{
    let mut iter = args.into_iter().peekable();
    match iter.peek().and_then(|a| a.to_str()) {
        Some("history") => {
            iter.next();
            let mut json = false;
            let mut older_only = false;
            let mut limit = None;
            while let Some(arg) = iter.next() {
                match arg.to_str() {
                    Some("--json" | "-j") => json = true,
                    Some("--older") => older_only = true,
                    Some("--limit" | "-n") => {
                        let Some(val) = iter.next() else {
                            bail!("--limit requires a positive integer. Usage: janodi history --limit <N>");
                        };
                        let n: usize = val
                            .to_str()
                            .and_then(|s| s.parse().ok())
                            .filter(|&n| n > 0)
                            .context("--limit requires a positive integer")?;
                        limit = Some(n);
                    }
                    Some("--help" | "-h") => return Ok(CliCommand::Help),
                    _ => bail!(
                        "Unknown argument {:?} for `janodi history`. Run `janodi --help` for usage.",
                        arg
                    ),
                }
            }
            Ok(CliCommand::History {
                json,
                older_only,
                limit,
            })
        }
        Some("count") => {
            iter.next();
            let mut older_only = false;
            for arg in iter {
                match arg.to_str() {
                    Some("--older") => older_only = true,
                    Some("--help" | "-h") => return Ok(CliCommand::Help),
                    _ => bail!(
                        "Unknown argument {:?} for `janodi count`. Usage: janodi count [--older]",
                        arg
                    ),
                }
            }
            Ok(CliCommand::Count { older_only })
        }
        Some("clear") => {
            iter.next();
            if let Some(extra) = iter.next() {
                if matches!(extra.to_str(), Some("--help" | "-h")) {
                    return Ok(CliCommand::Help);
                }
                bail!("Unexpected argument {:?} for `janodi clear`.", extra);
            }
            Ok(CliCommand::Clear)
        }
        Some("remove") => {
            iter.next();
            let Some(id_os) = iter.next() else {
                bail!("Usage: janodi remove <id>");
            };
            if matches!(id_os.to_str(), Some("--help" | "-h")) {
                return Ok(CliCommand::Help);
            }
            let id: u32 = id_os
                .to_str()
                .and_then(|s| s.parse().ok())
                .context("Notification <id> must be an unsigned integer")?;
            if let Some(extra) = iter.next() {
                bail!("Unexpected argument {:?} for `janodi remove`.", extra);
            }
            Ok(CliCommand::Remove { id })
        }
        Some("hide") => {
            iter.next();
            if let Some(extra) = iter.next() {
                if matches!(extra.to_str(), Some("--help" | "-h")) {
                    return Ok(CliCommand::Help);
                }
                bail!("Unexpected argument {:?} for `janodi hide`.", extra);
            }
            Ok(CliCommand::Hide)
        }
        _ => {
            let mut demo = false;
            let mut animation = true;
            for arg in iter {
                match arg.to_str() {
                    Some("--demo") => demo = true,
                    Some("--no-animation") => animation = false,
                    Some("--help" | "-h") => return Ok(CliCommand::Help),
                    Some("--version" | "-V") => return Ok(CliCommand::Version),
                    _ => bail!("Unknown argument {:?}. Run `janodi --help` for usage.", arg),
                }
            }
            Ok(CliCommand::Daemon { demo, animation })
        }
    }
}

pub struct App {
    inbox: RefCell<Inbox>,
    island: Rc<Island>,
    demo: bool,
    store: Option<ConfigStore>,
    bus: Option<DBusConnection>,
    control_registered: Cell<bool>,
    outside_clicks: RefCell<OutsideClickWatcher>,
    _peer_watcher: RefCell<Option<MultiPeerWatcher>>,
    expiry: RefCell<Option<(Instant, glib::SourceId)>>,
    reload_timer: RefCell<Option<glib::SourceId>>,
    _config_watcher: RefCell<Option<ConfigWatcher>>,
}

impl App {
    pub fn receive(self: &Rc<Self>, replace: u32, message: Message) -> u32 {
        let leaving_outcome = self.inbox.borrow_mut().finish_leaving();
        self.handle_finish_outcome(leaving_outcome);
        let outcome = self
            .inbox
            .borrow_mut()
            .receive(replace, message, Instant::now());
        bus::cleanup_icons(&outcome.evicted_icons);
        if let Some(old_id) = outcome.superseded {
            self.closed(old_id, CloseReason::Expired);
        }
        self.emit_history_changed();
        self.refresh();
        outcome.id
    }

    pub fn receive_batch(self: &Rc<Self>, messages: impl IntoIterator<Item = Message>) -> u32 {
        let leaving_outcome = self.inbox.borrow_mut().finish_leaving();
        self.handle_finish_outcome(leaving_outcome);
        let now = Instant::now();
        let mut last_id = 0;
        let mut evicted_icons = Vec::new();
        let mut superseded_ids = Vec::new();
        {
            let mut inbox = self.inbox.borrow_mut();
            for message in messages {
                let outcome = inbox.receive(0, message, now);
                evicted_icons.extend(outcome.evicted_icons);
                if let Some(old_id) = outcome.superseded {
                    superseded_ids.push(old_id);
                }
                last_id = outcome.id;
            }
        }
        bus::cleanup_icons(&evicted_icons);
        for old_id in superseded_ids {
            self.closed(old_id, CloseReason::Expired);
        }
        if last_id != 0 {
            self.emit_history_changed();
            self.refresh();
        }
        last_id
    }

    pub fn close_from_client(self: &Rc<Self>, id: u32) -> bool {
        let outcome = self
            .inbox
            .borrow_mut()
            .close_from_client(id, Instant::now());
        let was_closed = !outcome.closed.is_empty();
        self.handle_finish_outcome(outcome);
        if was_closed {
            self.refresh();
        }
        was_closed
    }

    pub fn history_json(&self, older_only: bool) -> String {
        bus::flush_icon_worker();
        let entries = self.inbox.borrow().history_entries(older_only, unix_time_ms());
        serde_json::to_string(&entries).unwrap_or_else(|_| String::from("[]"))
    }

    pub fn history_count(&self, older_only: bool) -> u32 {
        self.inbox.borrow().count(older_only) as u32
    }

    pub fn clear_history(&self) -> u32 {
        let (cleared, evicted) = self.inbox.borrow_mut().clear_history();
        bus::cleanup_icons(&evicted);
        if cleared > 0 {
            self.emit_history_changed();
        }
        cleared as u32
    }

    pub fn remove_entry(self: &Rc<Self>, id: u32) -> bool {
        let (removed, outcome) = self.inbox.borrow_mut().remove_entry(id);
        let closed_active = !outcome.closed.is_empty();
        self.handle_finish_outcome(outcome);
        if closed_active {
            self.refresh();
        }
        removed
    }

    pub fn hide_from_control(self: &Rc<Self>) -> bool {
        let outcome = self.inbox.borrow_mut().hide_active();
        let hid = !outcome.closed.is_empty();
        self.handle_finish_outcome(outcome);
        if hid {
            self.refresh();
        }
        hid
    }

    pub fn island_slot_state(&self) -> IslandSlotState {
        self.island.slot_state()
    }

    fn emit_island_slot_state(&self, state: IslandSlotState) {
        if self.control_registered.get() {
            if let Some(conn) = &self.bus {
                bus::island_state_changed(conn, state);
            }
        }
    }

    fn handle_finish_outcome(&self, outcome: FinishOutcome) {
        bus::cleanup_icons(&outcome.evicted_icons);
        let any_closed = !outcome.closed.is_empty();
        for (id, reason) in outcome.closed {
            self.closed(id, reason);
        }
        if outcome.history_changed || any_closed {
            self.emit_history_changed();
        }
    }

    fn emit_history_changed(&self) {
        if self.control_registered.get() {
            if let Some(conn) = &self.bus {
                let count = self.inbox.borrow().count(false) as u32;
                bus::history_changed(conn, count);
            }
        }
    }

    fn input(self: &Rc<Self>, input: Input) {
        let now = Instant::now();
        match input {
            Input::Expand => {
                if !self.inbox.borrow_mut().expand(now) {
                    return;
                }
            }
            Input::SelectPrev => {
                if !self.inbox.borrow_mut().select_prev(now) {
                    return;
                }
            }
            Input::SelectNext => {
                if !self.inbox.borrow_mut().select_next(now) {
                    return;
                }
            }
            Input::Hover(inside) => {
                self.inbox.borrow_mut().hover(inside, now);
            }
            Input::Dismiss => {
                let outcome = self.inbox.borrow_mut().dismiss();
                self.handle_finish_outcome(outcome);
            }
            Input::PreviewReady => {}
            Input::Invoke { id, revision, key } => {
                let invoked = self.inbox.borrow_mut().invoke(id, revision, &key);
                if let Some(invoked) = invoked {
                    if let Some(connection) = &self.bus {
                        bus::action_invoked(connection, invoked.action_id, &key);
                    }
                    if invoked.closes {
                        self.handle_finish_outcome(invoked.finish);
                    }
                }
            }
            Input::SlotChanged(state) => {
                self.emit_island_slot_state(state);
                return;
            }
            Input::ExitFinished => {
                let outcome = self.inbox.borrow_mut().finish_leaving();
                self.handle_finish_outcome(outcome);
                return;
            }
        }
        self.refresh();
    }

    fn on_global_click(self: &Rc<Self>) {
        if !self.inbox.borrow().is_expanded() {
            return;
        }
        if !self.island.is_pointer_inside() {
            let _ = self.hide_from_control();
            return;
        }
        // Fallback for touchscreens or instant cursor jumps where pointer_inside was true
        // from an earlier hover: verify GTK actually received a surface button press.
        let click_time = Instant::now();
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(20), move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            if !app.inbox.borrow().is_expanded() {
                return;
            }
            let pressed_inside = app
                .island
                .last_surface_press()
                .is_some_and(|t| t + Duration::from_millis(8) >= click_time);
            if !pressed_inside {
                app.island.notify_outside_click();
                let _ = app.hide_from_control();
            }
        });
    }

    fn sync_outside_click_watcher(self: &Rc<Self>) {
        let expanded = self.inbox.borrow().is_expanded();
        let weak = Rc::downgrade(self);
        self.outside_clicks
            .borrow_mut()
            .set_armed(expanded, move || {
                if let Some(app) = weak.upgrade() {
                    app.on_global_click();
                }
            });
    }

    fn refresh(self: &Rc<Self>) {
        let finalize_now = {
            let inbox = self.inbox.borrow();
            self.island.render(&inbox);
            if !self.demo {
                self.arm_timer(inbox.next_deadline());
            }
            inbox.is_leaving() && self.island.is_primary_hidden_at_rest()
        };
        if finalize_now {
            let outcome = self.inbox.borrow_mut().finish_leaving();
            self.handle_finish_outcome(outcome);
        }
        if !self.demo {
            self.sync_outside_click_watcher();
        }
    }

    fn schedule_config_reload(self: &Rc<Self>) {
        let mut slot = self.reload_timer.borrow_mut();
        if let Some(prev) = slot.take() {
            prev.remove();
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(Duration::from_millis(60), move || {
            if let Some(app) = weak.upgrade() {
                app.reload_timer.borrow_mut().take();
                app.reload_config();
            }
        });
        *slot = Some(source);
    }

    fn reload_config(self: &Rc<Self>) {
        let Some(store) = &self.store else {
            return;
        };
        match store.load_config() {
            Ok((cfg, palette)) => {
                let inbox = self.inbox.borrow();
                self.island.apply_config(&cfg.appearance, palette, &inbox);
            }
            Err(err) => {
                eprintln!("JANODI: {err}");
            }
        }
    }

    fn watch_config(self: &Rc<Self>) {
        let Some(store) = &self.store else {
            return;
        };
        let weak = Rc::downgrade(self);
        let watcher = ConfigWatcher::watch(store, move || {
            if let Some(app) = weak.upgrade() {
                app.schedule_config_reload();
            }
        });
        *self._config_watcher.borrow_mut() = Some(watcher);
    }

    fn arm_timer(self: &Rc<Self>, deadline: Option<Instant>) {
        let mut expiry = self.expiry.borrow_mut();
        if expiry.as_ref().map(|(time, _)| *time) == deadline {
            return;
        }
        if let Some((_, previous)) = expiry.take() {
            previous.remove();
        }
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let milliseconds = remaining.as_nanos().div_ceil(1_000_000).max(1) as u64;
            let app = Rc::downgrade(self);
            let source =
                glib::timeout_add_local_once(Duration::from_millis(milliseconds), move || {
                    if let Some(app) = app.upgrade() {
                        app.expiry.borrow_mut().take();
                        let now = Instant::now();
                        let (flushed, close_outcome) =
                            app.inbox.borrow_mut().flush_pending_closes(now);
                        app.handle_finish_outcome(close_outcome);
                        let expired = app.inbox.borrow_mut().begin_expire(now);
                        if flushed || expired {
                            app.refresh();
                        } else {
                            let next = app.inbox.borrow().next_deadline();
                            app.arm_timer(next);
                        }
                    }
                });
            *expiry = Some((deadline, source));
        }
    }

    fn shutdown(&self) {
        self.emit_island_slot_state(IslandSlotState::HIDDEN);
        self._peer_watcher.borrow_mut().take();
        self.outside_clicks.borrow_mut().disarm_and_flush();
        let (_, mut icons) = self.inbox.borrow_mut().clear_history();
        let active_outcome = self.inbox.borrow_mut().hide_active();
        icons.extend(active_outcome.evicted_icons);
        let leaving_outcome = self.inbox.borrow_mut().finish_leaving();
        icons.extend(leaving_outcome.evicted_icons);
        let (_, more_icons) = self.inbox.borrow_mut().clear_history();
        icons.extend(more_icons);
        bus::cleanup_icons(&icons);
        bus::flush_icon_worker();
    }

    fn closed(&self, id: u32, reason: CloseReason) {
        if let Some(connection) = &self.bus {
            bus::closed(connection, id, reason);
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("JANODI: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    match parse_cli(std::env::args_os().skip(1))? {
        CliCommand::Help => {
            println!("{USAGE}");
            Ok(())
        }
        CliCommand::Version => {
            println!("JANODI {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        CliCommand::History {
            json,
            older_only,
            limit,
        } => run_history_command(json, older_only, limit),
        CliCommand::Count { older_only } => {
            println!("{}", bus::client_get_count(older_only)?);
            Ok(())
        }
        CliCommand::Clear => {
            let cleared = bus::client_clear_history()?;
            println!("Cleared {cleared} notification(s).");
            Ok(())
        }
        CliCommand::Remove { id } => {
            if !bus::client_remove(id)? {
                bail!("No notification with id {id} in JANODI history.");
            }
            Ok(())
        }
        CliCommand::Hide => {
            let _ = bus::client_hide_active()?;
            Ok(())
        }
        CliCommand::Daemon { demo, animation } => run_daemon(demo, animation),
    }
}

fn run_history_command(json: bool, older_only: bool, limit: Option<usize>) -> Result<()> {
    let raw_json = bus::client_get_history_json(older_only)?;
    if json {
        if let Some(max) = limit {
            let mut value: Vec<serde_json::Value> =
                serde_json::from_str(&raw_json).context("Invalid JSON from JANODI daemon")?;
            value.truncate(max);
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else {
            let value: serde_json::Value =
                serde_json::from_str(&raw_json).context("Invalid JSON from JANODI daemon")?;
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        return Ok(());
    }

    let mut entries: Vec<HistoryEntry> =
        reko_lib::notification_history::parse_history_json(&raw_json)?;
    if let Some(max) = limit {
        entries.truncate(max);
    }
    if entries.is_empty() {
        println!("No notifications in history.");
        return Ok(());
    }
    for entry in entries {
        let mut tags = String::new();
        if entry.critical {
            tags.push_str(" [CRITICAL]");
        }
        if entry.active {
            tags.push_str(" [ACTIVE]");
        }
        let header = if entry.summary.is_empty() {
            format!(
                "#{} [{}] {}{tags}",
                entry.id,
                format_relative_age(entry.age_secs),
                entry.app
            )
        } else {
            format!(
                "#{} [{}] {} — {}{tags}",
                entry.id,
                format_relative_age(entry.age_secs),
                entry.app,
                entry.summary
            )
        };
        println!("{header}");
        if !entry.body.is_empty() {
            for line in entry.body.lines() {
                println!("  {line}");
            }
        }
    }
    Ok(())
}

fn run_daemon(demo: bool, animation: bool) -> Result<()> {
    let (store, reko_cfg, palette) = match ConfigStore::open() {
        Ok(store) => match store.load_config() {
            Ok((cfg, palette)) => (Some(store), cfg, palette),
            Err(err) => {
                eprintln!("JANODI: {err}; using default appearance");
                (Some(store), RekoConfig::default(), Palette::default())
            }
        },
        Err(err) => {
            eprintln!("JANODI: {err}; using default appearance");
            (None, RekoConfig::default(), Palette::default())
        }
    };

    gdk::set_allowed_backends("wayland");
    gtk::init().context("Could not open a GTK window. Start JANODI from a Wayland session.")?;
    if !gtk_layer_shell::is_supported() {
        bail!("The compositor does not support the Wayland layer-shell protocol.");
    }
    reko_lib::wayland_blur::Blur::prewarm();
    bus::cleanup_orphaned_icons_async();
    let screen = gdk::Screen::default().context("Wayland session has no display")?;
    let bus_conn = if demo {
        bus::connect().ok()
    } else {
        Some(bus::connect()?)
    };

    let owner = Rc::new(OnceCell::<std::rc::Weak<App>>::new());
    let input = {
        let owner = owner.clone();
        Rc::new(move |event| {
            let Some(app) = owner.get().cloned() else {
                return;
            };
            glib::idle_add_local_once(move || {
                if let Some(app) = app.upgrade() {
                    app.input(event);
                }
            });
        })
    };
    let island = Island::new(&screen, animation, &reko_cfg.appearance, palette, demo, input)?;
    let app = Rc::new(App {
        inbox: RefCell::new(Inbox::default()),
        island,
        demo,
        store,
        bus: bus_conn,
        control_registered: Cell::new(false),
        outside_clicks: RefCell::new(OutsideClickWatcher::default()),
        _peer_watcher: RefCell::new(None),
        expiry: RefCell::new(None),
        reload_timer: RefCell::new(None),
        _config_watcher: RefCell::new(None),
    });
    owner
        .set(Rc::downgrade(&app))
        .expect("App is initialized once");

    app.watch_config();
    if let Some(connection) = &app.bus {
        if !demo {
            bus::register(connection, &app).context("Could not start the notification service")?;
        }
        let registered = bus::register_control(connection, &app, !demo)
            .context("Could not start JANODI control service")?;
        app.control_registered.set(registered);
        let weak_app = Rc::downgrade(&app);
        let watcher =
            MultiPeerWatcher::connect_for_role(connection, IslandRole::Janodi, move |peers| {
                if let Some(app) = weak_app.upgrade() {
                    app.island.set_peers(peers);
                }
            });
        app.island.set_peers(&watcher.states());
        *app._peer_watcher.borrow_mut() = Some(watcher);
    }

    app.refresh();
    glib::unix_signal_add_local_once(libc::SIGINT, gtk::main_quit);
    glib::unix_signal_add_local_once(libc::SIGTERM, gtk::main_quit);
    if demo {
        demo::start(&app);
    }
    gtk::main();
    app.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(slice: &[&str]) -> Vec<OsString> {
        slice.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_daemon_and_history_cli_subcommands() {
        assert_eq!(
            parse_cli(args(&[])).unwrap(),
            CliCommand::Daemon {
                demo: false,
                animation: true
            }
        );
        assert_eq!(
            parse_cli(args(&["--demo", "--no-animation"])).unwrap(),
            CliCommand::Daemon {
                demo: true,
                animation: false
            }
        );
        assert_eq!(
            parse_cli(args(&["history", "--json", "--older", "--limit", "15"])).unwrap(),
            CliCommand::History {
                json: true,
                older_only: true,
                limit: Some(15)
            }
        );
        assert_eq!(
            parse_cli(args(&["count", "--older"])).unwrap(),
            CliCommand::Count { older_only: true }
        );
        assert_eq!(parse_cli(args(&["clear"])).unwrap(), CliCommand::Clear);
        assert_eq!(
            parse_cli(args(&["remove", "42"])).unwrap(),
            CliCommand::Remove { id: 42 }
        );
        assert_eq!(parse_cli(args(&["hide"])).unwrap(), CliCommand::Hide);
    }
}
