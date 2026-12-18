use std::cell::RefCell;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use gtk::gdk_pixbuf::{Colorspace, InterpType, Pixbuf};
use gtk::gio::{self, DBusConnection};
use gtk::glib::{self, thread_guard::ThreadGuard, Variant};
use gtk::prelude::*;
use reko_lib::island_peer::{self, IslandSlotState, JANODI_ENDPOINT};
use reko_lib::notification_history;

use crate::body::{RichBody, local_image_path};
use crate::inbox::{Action, CloseReason, Message, Urgency};
use crate::App;

const NOTIFY_INTERFACE: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";

pub const CONTROL_BUS_NAME: &str = notification_history::BUS_NAME;
pub const CONTROL_INTERFACE: &str = notification_history::INTERFACE;
pub const CONTROL_PATH: &str = notification_history::OBJECT_PATH;

const ICON_SIZE: i32 = 48;
static ICON_SEQ: AtomicU64 = AtomicU64::new(1);
static ICON_THEME_GEN: AtomicU64 = AtomicU64::new(1);
static ICON_THEME_HOOKED: AtomicBool = AtomicBool::new(false);

fn janodi_debug() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| env::var_os("JANODI_DEBUG").is_some())
}

enum IconIoTask {
    Save {
        path: PathBuf,
        pixels: glib::Bytes,
        has_alpha: bool,
        bits_per_sample: i32,
        width: i32,
        height: i32,
        rowstride: i32,
    },
    Remove(Vec<PathBuf>),
    CleanupOrphans(PathBuf, u32),
    Flush(mpsc::Sender<()>),
}

fn icon_io_worker() -> &'static mpsc::Sender<IconIoTask> {
    static TX: OnceLock<mpsc::Sender<IconIoTask>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<IconIoTask>();
        let _ = std::thread::Builder::new()
            .name("janodi-icon-io".into())
            .spawn(move || {
                while let Ok(task) = rx.recv() {
                    match task {
                        IconIoTask::Save {
                            path,
                            pixels,
                            has_alpha,
                            bits_per_sample,
                            width,
                            height,
                            rowstride,
                        } => {
                            if let Some(dir) = path.parent() {
                                let _ = fs::create_dir_all(dir);
                            }
                            let pb = Pixbuf::from_bytes(
                                &pixels,
                                Colorspace::Rgb,
                                has_alpha,
                                bits_per_sample,
                                width,
                                height,
                                rowstride,
                            );
                            let _ = pb.savev(&path, "png", &[]);
                        }
                        IconIoTask::Remove(paths) => {
                            for path in paths {
                                let _ = fs::remove_file(path);
                            }
                        }
                        IconIoTask::CleanupOrphans(dir, self_pid) => {
                            if let Ok(entries) = fs::read_dir(&dir) {
                                for entry in entries.flatten() {
                                    let name = entry.file_name();
                                    let Some(s) = name.to_str() else {
                                        continue;
                                    };
                                    let Some(rest) = s.strip_prefix("icon-") else {
                                        continue;
                                    };
                                    let Some((pid_str, _)) = rest.split_once('-') else {
                                        continue;
                                    };
                                    if let Ok(pid) = pid_str.parse::<u32>() {
                                        if pid != self_pid
                                            && !std::path::Path::new(&format!("/proc/{pid}")).exists()
                                        {
                                            let _ = fs::remove_file(entry.path());
                                        }
                                    }
                                }
                            }
                        }
                        IconIoTask::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
        tx
    })
}

pub fn flush_icon_worker() {
    let (ack_tx, ack_rx) = mpsc::channel();
    if icon_io_worker().send(IconIoTask::Flush(ack_tx)).is_ok() {
        let _ = ack_rx.recv_timeout(Duration::from_millis(200));
    }
}

pub fn cleanup_orphaned_icons_async() {
    if let Some(dir) = icon_cache_dir() {
        let _ = icon_io_worker().send(IconIoTask::CleanupOrphans(dir, std::process::id()));
    }
}

const NOTIFY_XML: &str = r#"
<node>
  <interface name="org.freedesktop.Notifications">
    <method name="GetCapabilities">
      <arg name="capabilities" type="as" direction="out"/>
    </method>
    <method name="Notify">
      <arg name="app_name" type="s" direction="in"/>
      <arg name="replaces_id" type="u" direction="in"/>
      <arg name="app_icon" type="s" direction="in"/>
      <arg name="summary" type="s" direction="in"/>
      <arg name="body" type="s" direction="in"/>
      <arg name="actions" type="as" direction="in"/>
      <arg name="hints" type="a{sv}" direction="in"/>
      <arg name="expire_timeout" type="i" direction="in"/>
      <arg name="id" type="u" direction="out"/>
    </method>
    <method name="CloseNotification">
      <arg name="id" type="u" direction="in"/>
    </method>
    <method name="GetServerInformation">
      <arg name="name" type="s" direction="out"/>
      <arg name="vendor" type="s" direction="out"/>
      <arg name="version" type="s" direction="out"/>
      <arg name="spec_version" type="s" direction="out"/>
    </method>
    <signal name="NotificationClosed">
      <arg name="id" type="u"/>
      <arg name="reason" type="u"/>
    </signal>
    <signal name="ActionInvoked">
      <arg name="id" type="u"/>
      <arg name="action_key" type="s"/>
    </signal>
  </interface>
</node>
"#;

const CONTROL_XML: &str = r#"
<node>
  <interface name="dev.rekosk.Janodi">
    <method name="GetHistoryJson">
      <arg name="older_only" type="b" direction="in"/>
      <arg name="json" type="s" direction="out"/>
    </method>
    <method name="GetCount">
      <arg name="older_only" type="b" direction="in"/>
      <arg name="count" type="u" direction="out"/>
    </method>
    <method name="ClearHistory">
      <arg name="cleared" type="u" direction="out"/>
    </method>
    <method name="Remove">
      <arg name="id" type="u" direction="in"/>
      <arg name="removed" type="b" direction="out"/>
    </method>
    <method name="HideActive">
      <arg name="hid" type="b" direction="out"/>
    </method>
    <method name="GetIslandState">
      <arg name="visible" type="b" direction="out"/>
      <arg name="shown_at_us" type="t" direction="out"/>
      <arg name="target_width" type="d" direction="out"/>
      <arg name="minimized" type="b" direction="out"/>
    </method>
    <signal name="HistoryChanged">
      <arg name="count" type="u"/>
    </signal>
    <signal name="IslandStateChanged">
      <arg name="visible" type="b"/>
      <arg name="shown_at_us" type="t"/>
      <arg name="target_width" type="d"/>
      <arg name="minimized" type="b"/>
    </signal>
  </interface>
</node>
"#;

type Hints = HashMap<String, Variant>;
type NotifyArguments = (String, u32, String, String, String, Vec<String>, Hints, i32);

pub fn connect() -> Result<DBusConnection> {
    Ok(island_peer::connect_session()?)
}

pub fn register(connection: &DBusConnection, app: &Rc<App>) -> Result<()> {
    let node = gio::DBusNodeInfo::for_xml(NOTIFY_XML)?;
    let interface = node
        .lookup_interface(NOTIFY_INTERFACE)
        .context("Missing D-Bus notifications interface")?;
    let app_weak = Mutex::new(ThreadGuard::new(Rc::downgrade(app)));
    connection.register_object(
        NOTIFY_PATH,
        &interface,
        move |_, _, _, _, method, args, invocation| {
            let Some(app) = app_weak.lock().unwrap().get_ref().upgrade() else {
                invocation.return_dbus_error("org.freedesktop.DBus.Error.Failed", "JANODI exited");
                return;
            };
            match method {
                "GetCapabilities" => {
                    let supported = vec![
                        "actions", "body", "body-markup", "body-hyperlinks", "body-images",
                        "icon-static", "persistence",
                    ];
                    invocation.return_value(Some(&(supported,).to_variant()));
                }
                "GetServerInformation" => {
                    let info = ("JANODI", "JANODI", env!("CARGO_PKG_VERSION"), "1.3");
                    invocation.return_value(Some(&info.to_variant()));
                }
                "Notify" => {
                    if let Some(args) = args.get::<NotifyArguments>() {
                        let (replace, message) = message_from(args);
                        if janodi_debug() {
                            eprintln!(
                                "JANODI debug Notify: app={:?} desktop_entry={:?} replaces_id={} summary={:?} body={:?} timeout={:?} transient={} sync={}",
                                message.app,
                                message.desktop_entry,
                                replace,
                                message.summary,
                                message.body,
                                message.timeout,
                                message.transient,
                                message.synchronous
                            );
                        }
                        let id = app.receive(replace, message);
                        if janodi_debug() {
                            eprintln!("JANODI debug Notify -> id={id}");
                        }
                        invocation.return_value(Some(&(id,).to_variant()));
                    } else {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.InvalidArgs",
                            "Invalid notification parameters",
                        );
                    }
                }
                "CloseNotification" => {
                    if let Some((id,)) = args.get::<(u32,)>() {
                        if janodi_debug() {
                            eprintln!("JANODI debug CloseNotification: id={id}");
                        }
                        if app.close_from_client(id) {
                            invocation.return_value(None);
                        } else {
                            invocation.return_dbus_error(
                                "org.freedesktop.Notifications.Error.InvalidNotification",
                                "",
                            );
                        }
                    } else {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.InvalidArgs",
                            "Expected a notification ID",
                        );
                    }
                }
                _ => invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.UnknownMethod",
                    "Unknown notification method",
                ),
            }
        },
        |_, _, _, _, _| ().to_variant(),
        |_, _, _, _, _, _| false,
    )?;

    let reply = connection.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "RequestName",
        Some(&(NOTIFY_INTERFACE, 4u32).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        5_000,
        gio::Cancellable::NONE,
    )?;
    if !matches!(reply.get::<(u32,)>(), Some((1 | 4,))) {
        bail!(
            "A notification daemon already owns {NOTIFY_INTERFACE}. Stop it before starting JANODI, or use --demo to try the island."
        );
    }
    Ok(())
}

/// Registers `dev.rekosk.Janodi` at `/dev/rekosk/Janodi` so `janodi history` / `clear` /
/// `remove` and ReCircles can inspect and manage stored notifications.
pub fn register_control(connection: &DBusConnection, app: &Rc<App>, required: bool) -> Result<bool> {
    if !island_peer::request_bus_name(connection, CONTROL_BUS_NAME)? {
        if required {
            bail!("Another JANODI instance already owns {CONTROL_BUS_NAME}.");
        }
        return Ok(false);
    }

    let node = gio::DBusNodeInfo::for_xml(CONTROL_XML)?;
    let interface = node
        .lookup_interface(CONTROL_INTERFACE)
        .context("Missing D-Bus control interface")?;
    let app_weak = Mutex::new(ThreadGuard::new(Rc::downgrade(app)));
    connection.register_object(
        CONTROL_PATH,
        &interface,
        move |_, _, _, _, method, args, invocation| {
            let Some(app) = app_weak.lock().unwrap().get_ref().upgrade() else {
                invocation.return_dbus_error("org.freedesktop.DBus.Error.Failed", "JANODI exited");
                return;
            };
            match method {
                "GetHistoryJson" => {
                    let older_only = args.get::<(bool,)>().is_some_and(|(b,)| b);
                    let json = app.history_json(older_only);
                    invocation.return_value(Some(&(json,).to_variant()));
                }
                "GetCount" => {
                    let older_only = args.get::<(bool,)>().is_some_and(|(b,)| b);
                    let count = app.history_count(older_only);
                    invocation.return_value(Some(&(count,).to_variant()));
                }
                "ClearHistory" => {
                    let cleared = app.clear_history();
                    invocation.return_value(Some(&(cleared,).to_variant()));
                }
                "Remove" => {
                    if let Some((id,)) = args.get::<(u32,)>() {
                        let removed = app.remove_entry(id);
                        invocation.return_value(Some(&(removed,).to_variant()));
                    } else {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.InvalidArgs",
                            "Expected a notification ID",
                        );
                    }
                }
                "HideActive" => {
                    let hid = app.hide_from_control();
                    invocation.return_value(Some(&(hid,).to_variant()));
                }
                "GetIslandState" => {
                    let state = app.island_slot_state();
                    invocation.return_value(Some(&state.to_variant()));
                }
                _ => invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.UnknownMethod",
                    "Unknown control method",
                ),
            }
        },
        |_, _, _, _, _| ().to_variant(),
        |_, _, _, _, _, _| false,
    )?;

    Ok(true)
}

pub fn closed(connection: &DBusConnection, id: u32, reason: CloseReason) {
    emit(
        connection,
        NOTIFY_PATH,
        NOTIFY_INTERFACE,
        "NotificationClosed",
        &(id, reason as u32).to_variant(),
    );
}

pub fn action_invoked(connection: &DBusConnection, id: u32, key: &str) {
    emit(
        connection,
        NOTIFY_PATH,
        NOTIFY_INTERFACE,
        "ActionInvoked",
        &(id, key).to_variant(),
    );
}

pub fn history_changed(connection: &DBusConnection, count: u32) {
    if let Err(err) = notification_history::emit_history_changed(connection, count) {
        eprintln!("JANODI: {err}");
    }
}

pub fn island_state_changed(connection: &DBusConnection, state: IslandSlotState) {
    if let Err(err) = island_peer::emit_island_state_changed(connection, JANODI_ENDPOINT, state) {
        eprintln!("JANODI: {err}");
    }
}

fn emit(connection: &DBusConnection, path: &str, iface: &str, name: &str, args: &Variant) {
    if let Err(error) = connection.emit_signal(None, path, iface, name, Some(args)) {
        eprintln!("JANODI: could not emit {name}: {error}");
    }
}

pub fn client_get_history_json(older_only: bool) -> Result<String> {
    Ok(notification_history::get_history_json(older_only)?)
}

pub fn client_get_count(older_only: bool) -> Result<u32> {
    Ok(notification_history::get_count(older_only)?)
}

pub fn client_clear_history() -> Result<u32> {
    Ok(notification_history::clear_history()?)
}

pub fn client_remove(id: u32) -> Result<bool> {
    Ok(notification_history::remove(id)?)
}

pub fn client_hide_active() -> Result<bool> {
    Ok(notification_history::hide_active()?)
}

pub fn icon_cache_dir() -> Option<PathBuf> {
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())?;
    Some(runtime.join("janodi").join("icons"))
}

fn cache_icon_png(pixbuf: &Pixbuf) -> Option<PathBuf> {
    let dir = icon_cache_dir()?;
    let seq = ICON_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = dir.join(format!("icon-{pid}-{seq}.png"));
    let task = IconIoTask::Save {
        path: path.clone(),
        pixels: pixbuf.read_pixel_bytes(),
        has_alpha: pixbuf.has_alpha(),
        bits_per_sample: pixbuf.bits_per_sample(),
        width: pixbuf.width(),
        height: pixbuf.height(),
        rowstride: pixbuf.rowstride(),
    };
    let _ = icon_io_worker().send(task);
    Some(path)
}

pub fn cleanup_icons(paths: &[PathBuf]) {
    if !paths.is_empty() {
        let _ = icon_io_worker().send(IconIoTask::Remove(paths.to_vec()));
    }
}

fn message_from(args: NotifyArguments) -> (u32, Message) {
    let (app, replaces_id, app_icon, summary, body, actions, hints, timeout) = args;
    let urgency_raw = hints
        .get("urgency")
        .and_then(Variant::get::<u8>)
        .unwrap_or(1);
    let urgency = match urgency_raw {
        0 => Urgency::Low,
        2 => Urgency::Critical,
        _ => Urgency::Normal,
    };
    let critical = urgency == Urgency::Critical;
    let timeout = match (critical, timeout) {
        (true, _) | (_, 0) => None,
        (_, 1..) => Some(Duration::from_millis(timeout as u64)),
        _ => Some(Duration::from_secs(5)),
    };
    let actions = actions
        .chunks_exact(2)
        .filter(|pair| !pair[0].is_empty())
        .map(|pair| Action {
            key: pair[0].clone(),
            label: if pair[1].trim().is_empty() {
                if pair[0] == "default" {
                    String::from("Open")
                } else {
                    pair[0].clone()
                }
            } else {
                pair[1].clone()
            },
        })
        .collect();
    let flag = |key| {
        hints
            .get(key)
            .and_then(Variant::get::<bool>)
            .unwrap_or(false)
    };
    let transient = flag("transient");
    let progress = hints
        .get("value")
        .and_then(Variant::get::<i32>)
        .map(|value| value.clamp(0, 100) as u8);
    let synchronous = hints.contains_key("value")
        || hints.contains_key("synchronous")
        || hints.contains_key("private-synchronous")
        || hints.contains_key("x-canonical-private-synchronous")
        || hints.contains_key("x-dunst-stack-tag");
    let desktop_entry = hints
        .get("desktop-entry")
        .and_then(Variant::str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let icon = notification_icon(&app_icon, &hints);
    let icon_path = if transient {
        None
    } else {
        icon.as_ref().and_then(cache_icon_png)
    };
    let (body, rich_body) = RichBody::parse(body);
    (
        replaces_id,
        Message {
            app,
            summary,
            body,
            rich_body: rich_body.map(Rc::new),
            icon,
            app_icon: app_icon.trim().to_owned(),
            desktop_entry,
            icon_path,
            actions,
            timeout,
            urgency,
            critical,
            resident: flag("resident"),
            transient,
            synchronous,
            progress,
        },
    )
}

fn notification_icon(app_icon: &str, hints: &Hints) -> Option<Pixbuf> {
    let hint = |key| hints.get(key).and_then(Variant::str);
    for key in ["image-data", "image_data"] {
        if let Some(icon) = hints.get(key).and_then(raw_icon) {
            return Some(icon);
        }
    }
    for name in [hint("image-path"), hint("image_path"), Some(app_icon)]
        .into_iter()
        .flatten()
    {
        if let Some(icon) = named_icon(name) {
            return Some(icon);
        }
    }
    if let Some(icon) = hints.get("icon_data").and_then(raw_icon) {
        return Some(icon);
    }
    let desktop = hint("desktop-entry")?;
    let filename = if desktop.ends_with(".desktop") {
        desktop.to_owned()
    } else {
        format!("{desktop}.desktop")
    };
    let icon = gio::DesktopAppInfo::new(&filename)?.icon()?;
    gtk::IconTheme::default()?
        .lookup_by_gicon(&icon, ICON_SIZE, gtk::IconLookupFlags::FORCE_SIZE)?
        .load_icon()
        .ok()
}

fn raw_icon(value: &Variant) -> Option<Pixbuf> {
    if value.type_().as_str() != "(iiibiiay)" {
        return None;
    }
    let (width, height, stride) = (
        value.child_get::<i32>(0),
        value.child_get::<i32>(1),
        value.child_get::<i32>(2),
    );
    let alpha = value.child_get::<bool>(3);
    let bits = value.child_get::<i32>(4);
    let channels = value.child_get::<i32>(5);
    if !(1..=2048).contains(&width)
        || !(1..=2048).contains(&height)
        || bits != 8
        || channels != if alpha { 4 } else { 3 }
        || !(width * channels..=16_384).contains(&stride)
    {
        return None;
    }
    let bytes = value.child_value(6);
    let bytes = bytes.fixed_array::<u8>().ok()?;
    let length = ((height - 1) * stride + width * channels) as usize;
    let bytes = glib::Bytes::from(bytes.get(..length)?);
    let icon = Pixbuf::from_bytes(&bytes, Colorspace::Rgb, alpha, bits, width, height, stride);
    let longest_side = width.max(height);
    if longest_side <= ICON_SIZE {
        return Some(icon);
    }
    icon.scale_simple(
        (width * ICON_SIZE / longest_side).max(1),
        (height * ICON_SIZE / longest_side).max(1),
        InterpType::Bilinear,
    )
}

pub(crate) fn named_icon(name: &str) -> Option<Pixbuf> {
    if name.is_empty() {
        return None;
    }
    if !name.contains('/') {
        let theme = gtk::IconTheme::default()?;
        if !ICON_THEME_HOOKED.swap(true, Ordering::AcqRel) {
            theme.connect_changed(|_| {
                ICON_THEME_GEN.fetch_add(1, Ordering::Relaxed);
            });
        }
        let theme_gen = ICON_THEME_GEN.load(Ordering::Relaxed);
        thread_local! {
            static NAMED_ICON_CACHE: RefCell<(u64, HashMap<String, Option<Pixbuf>>)> =
                RefCell::new((0, HashMap::new()));
        }
        return NAMED_ICON_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.0 != theme_gen {
                cache.0 = theme_gen;
                cache.1.clear();
            }
            if let Some(hit) = cache.1.get(name) {
                return hit.clone();
            }
            let loaded = theme
                .load_icon(name, ICON_SIZE, gtk::IconLookupFlags::FORCE_SIZE)
                .ok()
                .flatten();
            if cache.1.len() >= 64 {
                cache.1.clear();
            }
            cache.1.insert(name.to_owned(), loaded.clone());
            loaded
        });
    }
    let path = local_image_path(name)?;
    let metadata = fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > 16 * 1024 * 1024 {
        return None;
    }
    Pixbuf::from_file_at_scale(path, ICON_SIZE, ICON_SIZE, true).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_value_is_a_clamped_integer_percentage() {
        let parse = |value: Variant| {
            message_from((
                "Files".into(),
                7,
                String::new(),
                "Backup".into(),
                String::new(),
                Vec::new(),
                Hints::from([("value".into(), value)]),
                -1,
            ))
        };
        let (replace, message) = parse(65_i32.to_variant());
        assert_eq!(replace, 7);
        assert_eq!(message.progress, Some(65));
        assert!(message.synchronous);
        assert_eq!(parse((-10_i32).to_variant()).1.progress, Some(0));
        assert_eq!(parse(135_i32.to_variant()).1.progress, Some(100));
        assert_eq!(parse("65".to_variant()).1.progress, None);
    }
}
