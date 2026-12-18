//! Non-consuming outside-click observer for Hyprland.
//!
//! Wayland isolates client surfaces so a `zwlr_layer_shell_v1` surface with a shrunk input
//! region never receives pointer clicks outside its box, while focus-grab protocols swallow
//! the outside click instead of clicking the underlying app/webpage button.
//!
//! While the expanded notification box is open on Hyprland, JANODI temporarily registers a
//! `bindni` (`NON_CONSUMING | IGNORE_MODS`) mouse-down rule that emits `custom>>janodi_click`
//! on `.socket2.sock` and lets Hyprland pass the click straight through to the target window.
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

use gtk::glib;

const EVENT_TAG: &str = "custom>>janodi_click";
const BIND_BATCH: &[u8] = b"[[BATCH]]/keyword bindni , mouse:272, event, janodi_click;/keyword bindni , mouse:273, event, janodi_click;/keyword bindni , mouse:274, event, janodi_click";
const UNBIND_BATCH: &[u8] =
    b"[[BATCH]]/keyword unbind , mouse:272;/keyword unbind , mouse:273;/keyword unbind , mouse:274";

enum SocketCmd {
    Send(PathBuf, &'static [u8]),
    Flush(mpsc::Sender<()>),
}

fn socket_worker() -> &'static mpsc::Sender<SocketCmd> {
    static TX: OnceLock<mpsc::Sender<SocketCmd>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<SocketCmd>();
        let _ = std::thread::Builder::new()
            .name("janodi-outside-click".into())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        SocketCmd::Send(instance, payload) => {
                            let _ = send_socket1(&instance, payload);
                        }
                        SocketCmd::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
        tx
    })
}

fn send_socket1_async(instance: PathBuf, payload: &'static [u8]) {
    let _ = socket_worker().send(SocketCmd::Send(instance, payload));
}

#[derive(Default)]
pub struct OutsideClickWatcher {
    instance_dir: Option<PathBuf>,
    source: Option<glib::SourceId>,
    stream: Option<UnixStream>,
    armed: bool,
}

impl OutsideClickWatcher {
    pub fn set_armed(&mut self, armed: bool, on_click: impl Fn() + 'static) {
        if self.armed == armed {
            return;
        }
        if !armed {
            self.disarm();
            return;
        }
        let Some(instance) = hyprland_instance_dir() else {
            return;
        };
        let Ok(stream) = UnixStream::connect(instance.join(".socket2.sock")) else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        send_socket1_async(instance.clone(), BIND_BATCH);

        let fd = stream.as_raw_fd();
        let mut reader = match stream.try_clone() {
            Ok(clone) => clone,
            Err(_) => {
                send_socket1_async(instance, UNBIND_BATCH);
                return;
            }
        };
        let instance_for_reload = instance.clone();
        let mut pending = String::new();
        let mut buf = [0u8; 512];

        let source = glib::unix_fd_add_local(
            fd,
            glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
            move |_, condition| {
                if condition.intersects(glib::IOCondition::ERR | glib::IOCondition::HUP) {
                    return glib::ControlFlow::Break;
                }
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => return glib::ControlFlow::Break,
                        Ok(n) => {
                            let chunk = String::from_utf8_lossy(&buf[..n]);
                            let outcome = consume_socket2_chunk(&mut pending, &chunk);
                            if outcome.config_reloaded {
                                send_socket1_async(instance_for_reload.clone(), BIND_BATCH);
                            }
                            if outcome.clicked {
                                on_click();
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => return glib::ControlFlow::Break,
                    }
                }
                glib::ControlFlow::Continue
            },
        );

        self.instance_dir = Some(instance);
        self.stream = Some(stream);
        self.source = Some(source);
        self.armed = true;
    }

    pub fn disarm(&mut self) {
        if let Some(source) = self.source.take() {
            source.remove();
        }
        self.stream.take();
        if self.armed {
            self.armed = false;
            if let Some(instance) = self.instance_dir.take() {
                send_socket1_async(instance, UNBIND_BATCH);
            }
        }
    }

    pub fn disarm_and_flush(&mut self) {
        let was_armed = self.armed;
        self.disarm();
        if was_armed {
            let (ack_tx, ack_rx) = mpsc::channel();
            if socket_worker().send(SocketCmd::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv_timeout(Duration::from_millis(80));
            }
        }
    }
}

impl Drop for OutsideClickWatcher {
    fn drop(&mut self) {
        self.disarm_and_flush();
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
struct ChunkOutcome {
    clicked: bool,
    config_reloaded: bool,
}

fn consume_socket2_chunk(pending: &mut String, chunk: &str) -> ChunkOutcome {
    pending.push_str(chunk);
    if pending.len() > 8192 {
        pending.clear();
        return ChunkOutcome::default();
    }
    let mut outcome = ChunkOutcome::default();
    while let Some(nl) = pending.find('\n') {
        let line = pending[..nl].trim_end_matches('\r');
        if line == EVENT_TAG {
            outcome.clicked = true;
        } else if line.starts_with("configreloaded>>") {
            outcome.config_reloaded = true;
        }
        pending.drain(..=nl);
    }
    outcome
}

fn send_socket1(instance: &Path, payload: &[u8]) -> io::Result<()> {
    let mut ipc = UnixStream::connect(instance.join(".socket.sock"))?;
    let timeout = Some(Duration::from_millis(70));
    let _ = ipc.set_read_timeout(timeout);
    let _ = ipc.set_write_timeout(timeout);
    ipc.write_all(payload)?;
    let mut reply = [0u8; 64];
    let _ = ipc.read(&mut reply);
    Ok(())
}

fn hyprland_instance_dir() -> Option<PathBuf> {
    if env::var_os("WAYLAND_SOCKET").is_some() {
        return None;
    }
    let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR")?);
    let signature = PathBuf::from(env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?);
    if signature.file_name()? != signature.as_os_str() {
        return None;
    }
    let instance = runtime.join("hypr").join(signature);
    let lock = fs::read_to_string(instance.join("hyprland.lock")).ok()?;
    let display = env::var_os("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into());
    let socket = runtime.join(display);
    if !same_display(&runtime, &socket, &lock) {
        return None;
    }
    Some(instance)
}

fn same_display(runtime: &Path, display: &Path, lock: &str) -> bool {
    let Some(name) = lock.lines().nth(1).filter(|line| !line.is_empty()) else {
        return false;
    };
    runtime.join(name) == display
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fragmented_socket2_events_and_config_reloads() {
        let mut buf = String::new();
        assert_eq!(
            consume_socket2_chunk(&mut buf, "activewindow>>firefox\ncustom>>jan"),
            ChunkOutcome::default()
        );
        assert_eq!(
            consume_socket2_chunk(&mut buf, "odi_click\nconfigreloaded>>\n"),
            ChunkOutcome {
                clicked: true,
                config_reloaded: true,
            }
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn verifies_matching_wayland_display_in_hyprland_lock() {
        let runtime = Path::new("/run/user/1000");
        let lock = "901\nwayland-1\n";
        assert!(same_display(runtime, &runtime.join("wayland-1"), lock));
        assert!(!same_display(runtime, &runtime.join("wayland-0"), lock));
        assert!(!same_display(
            runtime,
            Path::new("/tmp/other/wayland-1"),
            lock
        ));
    }
}
