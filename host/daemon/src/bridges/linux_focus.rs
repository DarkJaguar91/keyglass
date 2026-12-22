//! The focused window on Wayland desktops, from the compositor's own IPC.
//!
//! Wayland gives a client no view of other clients' windows, so `xdotool` sees only XWayland
//! windows there. Compositors that report focus over IPC are followed instead: a background thread
//! keeps one subscription open and caches the focused window, so [`FocusTracker::current`] never
//! blocks or starts a process.
//!
//! Supported: Umbriel, through its `windows` event stream.
//!
//! keyglassd usually starts as a systemd user service before the compositor, so it can't rely on
//! the compositor's environment variables. Sockets are found in `$XDG_RUNTIME_DIR` instead, and
//! looked for again whenever the connection ends.

use crate::bridges::ActiveWindowInfo;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// How long to wait before looking for a compositor again when none is reachable.
const RETRY: Duration = Duration::from_secs(5);

/// The longest IPC line read. A `windows` snapshot lists every window; this is far beyond any
/// real desktop and keeps a misbehaving peer from growing the daemon's memory without bound.
const MAX_LINE: u64 = 8 * 1024 * 1024;

/// The focused window as the compositor reports it, before it's turned into an
/// [`ActiveWindowInfo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusedWindow {
    pub app_id: String,
    pub title: String,
    pub pid: Option<u32>,
}

#[derive(Debug, Default)]
struct Shared {
    /// Whether a compositor subscription is open. While it is, its answer is authoritative, even
    /// when no window is focused.
    connected: bool,
    focused: Option<FocusedWindow>,
}

/// Follows the focused window through the compositor's IPC on a background thread.
pub struct FocusTracker {
    shared: Arc<Mutex<Shared>>,
}

impl FocusTracker {
    /// The process-wide tracker, started on first use. Several sensor bridges ask for the active
    /// window; they share one subscription.
    pub fn global() -> &'static FocusTracker {
        static TRACKER: OnceLock<FocusTracker> = OnceLock::new();
        TRACKER.get_or_init(|| FocusTracker::spawn(umbriel_sockets))
    }

    /// Starts a tracker that connects to the first socket `discover` returns that accepts a
    /// connection, in order.
    fn spawn(discover: fn() -> Vec<PathBuf>) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let thread_shared = Arc::clone(&shared);
        let _ = std::thread::Builder::new()
            .name("keyglass-focus-ipc".into())
            .spawn(move || loop {
                for path in discover() {
                    if let Ok(stream) = UnixStream::connect(&path) {
                        follow_umbriel(stream, &thread_shared);
                        break;
                    }
                }
                std::thread::sleep(RETRY);
            });
        Self { shared }
    }

    /// `None` when no compositor subscription is open, so the caller can fall back to another
    /// source. `Some(None)` when the compositor reports no focused window.
    pub fn current(&self) -> Option<Option<ActiveWindowInfo>> {
        let g = self.shared.lock().unwrap();
        if !g.connected {
            return None;
        }
        Some(
            g.focused
                .as_ref()
                .map(|w| active_window_info(w, Path::new("/proc"))),
        )
    }
}

/// Subscribes to Umbriel's `windows` events on `stream` and records the focused window from each
/// snapshot until the connection ends.
fn follow_umbriel(mut stream: UnixStream, shared: &Mutex<Shared>) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if stream
        .write_all(b"{\"cmd\":\"subscribe\",\"events\":[\"windows\"]}\n")
        .is_err()
    {
        return;
    }
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) if line.last() != Some(&b'\n') => break, // Over MAX_LINE.
            Ok(_) => {}
        }
        match parse_umbriel_line(&line) {
            UmbrielLine::Windows(focused) => {
                let mut g = shared.lock().unwrap();
                g.connected = true;
                g.focused = focused;
            }
            UmbrielLine::Error => break,
            UmbrielLine::Other => {}
        }
    }
    *shared.lock().unwrap() = Shared::default();
}

#[derive(Debug, PartialEq, Eq)]
enum UmbrielLine {
    /// A `windows` snapshot, with the window that has keyboard focus.
    Windows(Option<FocusedWindow>),
    /// An `{"err": ...}` reply: the subscription was refused and the connection closes.
    Error,
    Other,
}

/// Parses one line of Umbriel's event stream. Window entries carry `active` (the window holds
/// keyboard focus), `app_id`, `title` and `pid` (`-1` for an XWayland window that publishes none).
fn parse_umbriel_line(line: &[u8]) -> UmbrielLine {
    let Ok(msg) = serde_json::from_slice::<Value>(line) else {
        return UmbrielLine::Other;
    };
    if msg.get("err").is_some() {
        return UmbrielLine::Error;
    }
    if msg.get("event").and_then(Value::as_str) != Some("windows") {
        return UmbrielLine::Other;
    }
    let Some(windows) = msg.get("data").and_then(Value::as_array) else {
        return UmbrielLine::Other;
    };
    let focused = windows
        .iter()
        .find(|w| w.get("active").and_then(Value::as_bool) == Some(true))
        .map(|w| {
            let text = |key| {
                w.get(key)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            FocusedWindow {
                app_id: text("app_id"),
                title: text("title"),
                pid: w
                    .get("pid")
                    .and_then(Value::as_i64)
                    .filter(|p| *p > 0)
                    .and_then(|p| u32::try_from(p).ok()),
            }
        });
    UmbrielLine::Windows(focused)
}

/// Umbriel's IPC sockets, most recently created first: `$UMBRIEL_SOCKET` when the daemon has it,
/// then every `umbriel-*.sock` in the runtime directory (one per running session).
fn umbriel_sockets() -> Vec<PathBuf> {
    let env = std::env::var_os("UMBRIEL_SOCKET")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        // SAFETY: getuid has no preconditions and can't fail.
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
    find_umbriel_sockets(env, &runtime_dir)
}

fn find_umbriel_sockets(env: Option<PathBuf>, runtime_dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(runtime_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("umbriel-") && name.ends_with(".sock")
        })
        .map(|e| {
            let modified = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, e.path())
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    env.into_iter()
        .chain(found.into_iter().map(|(_, p)| p))
        .fold(Vec::new(), |mut out, p| {
            if !out.contains(&p) {
                out.push(p);
            }
            out
        })
}

/// The window in the shape the profile matcher uses on every platform: the Wayland app ID (the
/// desktop file ID, like macOS's bundle ID), the executable's name (like Windows' exe name), and
/// the title.
fn active_window_info(w: &FocusedWindow, proc_root: &Path) -> ActiveWindowInfo {
    let process_name = w
        .pid
        .and_then(|pid| process_name(proc_root, pid))
        .unwrap_or_default();
    ActiveWindowInfo {
        app_id: w.app_id.clone(),
        process_name,
        window_title: w.title.clone(),
    }
}

/// The name of `pid`'s executable, from `/proc/<pid>/exe`, else its `comm`. Nix's wrappers run the
/// real program as `.<name>-wrapped`; that's reported as `<name>`.
fn process_name(proc_root: &Path, pid: u32) -> Option<String> {
    let dir = proc_root.join(pid.to_string());
    let name = std::fs::read_link(dir.join("exe"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| {
            std::fs::read_to_string(dir.join("comm"))
                .ok()
                .map(|s| s.trim_end().to_string())
        })?;
    let name = name
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix("-wrapped"))
        .unwrap_or(&name);
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    /// A window entry as Umbriel 1148b7e writes it (trimmed to the fields that matter here).
    fn entry(app_id: &str, title: &str, pid: i64, active: bool) -> Value {
        serde_json::json!({
            "id": format!("{app_id}-id"), "workspace": "1", "scratchpad": "",
            "active": active, "app_id": app_id, "title": title, "xdg_tag": "",
            "floating": false, "focused": !active, "xwayland": pid < 0, "pid": pid,
        })
    }

    fn windows_event(entries: Vec<Value>) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({ "event": "windows", "data": entries })).unwrap()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "keyglass-focus-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_active_window_of_a_snapshot_is_the_focused_one() {
        // `focused` is the workspace's remembered focus, not the seat's: `active` decides.
        let line = windows_event(vec![
            entry("org.gnome.Nautilus", "Files", 10, false),
            entry("firefox", "Keyglass — Mozilla Firefox", 42, true),
        ]);
        assert_eq!(
            parse_umbriel_line(&line),
            UmbrielLine::Windows(Some(FocusedWindow {
                app_id: "firefox".into(),
                title: "Keyglass — Mozilla Firefox".into(),
                pid: Some(42),
            }))
        );
    }

    #[test]
    fn a_snapshot_without_an_active_window_has_no_focus() {
        let line = windows_event(vec![entry("foot", "~", 7, false)]);
        assert_eq!(parse_umbriel_line(&line), UmbrielLine::Windows(None));
        assert_eq!(
            parse_umbriel_line(&windows_event(vec![])),
            UmbrielLine::Windows(None)
        );
    }

    #[test]
    fn an_xwayland_window_without_a_pid_has_none() {
        let line = windows_event(vec![entry("steam", "Steam", -1, true)]);
        let UmbrielLine::Windows(Some(w)) = parse_umbriel_line(&line) else {
            panic!("no focused window");
        };
        assert_eq!(w.pid, None);
    }

    #[test]
    fn other_events_errors_and_noise_are_told_apart() {
        assert_eq!(
            parse_umbriel_line(br#"{"event":"workspaces","data":[]}"#),
            UmbrielLine::Other
        );
        assert_eq!(
            parse_umbriel_line(br#"{"err":"unknown subscription event: windows"}"#),
            UmbrielLine::Error
        );
        assert_eq!(parse_umbriel_line(b"not json"), UmbrielLine::Other);
        assert_eq!(
            parse_umbriel_line(br#"{"event":"windows","data":{}}"#),
            UmbrielLine::Other
        );
    }

    #[test]
    fn sockets_are_found_in_the_runtime_dir_newest_first_after_the_environment() {
        let dir = temp_dir("sockets");
        for name in [
            "umbriel-wayland-0.sock",
            "umbriel-wayland-1.sock",
            "sway-ipc.sock",
        ] {
            std::fs::write(dir.join(name), b"").unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let env = dir.join("umbriel-wayland-0.sock");
        assert_eq!(
            find_umbriel_sockets(Some(env.clone()), &dir),
            vec![env, dir.join("umbriel-wayland-1.sock")]
        );
        assert_eq!(
            find_umbriel_sockets(None, &dir.join("missing")),
            Vec::<PathBuf>::new()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_process_name_comes_from_the_executable_without_nix_wrapping() {
        let root = temp_dir("proc");
        let make = |pid: u32, exe: Option<&str>, comm: &str| {
            let d = root.join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            if let Some(exe) = exe {
                std::os::unix::fs::symlink(exe, d.join("exe")).unwrap();
            }
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
        };
        make(1, Some("/usr/lib/firefox/firefox"), "firefox");
        make(
            2,
            Some("/nix/store/abc-firefox/bin/.firefox-wrapped"),
            ".firefox-wrappe",
        );
        make(3, None, "foot");
        assert_eq!(process_name(&root, 1).as_deref(), Some("firefox"));
        assert_eq!(process_name(&root, 2).as_deref(), Some("firefox"));
        assert_eq!(process_name(&root, 3).as_deref(), Some("foot"));
        assert_eq!(process_name(&root, 4), None);

        let info = active_window_info(
            &FocusedWindow {
                app_id: "firefox".into(),
                title: "Page".into(),
                pid: Some(2),
            },
            &root,
        );
        assert_eq!(
            info,
            ActiveWindowInfo {
                app_id: "firefox".into(),
                process_name: "firefox".into(),
                window_title: "Page".into(),
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_tracker_follows_the_stream_and_lets_go_when_it_ends() {
        let dir = temp_dir("stream");
        let path = dir.join("umbriel-wayland-9.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let client = UnixStream::connect(&path).unwrap();
        let follower = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || follow_umbriel(client, &shared))
        };

        let (mut server, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(server.try_clone().unwrap())
            .read_line(&mut request)
            .unwrap();
        assert_eq!(
            request,
            "{\"cmd\":\"subscribe\",\"events\":[\"windows\"]}\n"
        );

        let wait_for = |want: Option<&str>| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let g = shared.lock().unwrap();
                let got = g.focused.as_ref().map(|w| w.app_id.clone());
                if g.connected && got.as_deref() == want {
                    return;
                }
                drop(g);
                assert!(Instant::now() < deadline, "focus never became {want:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        for (entries, want) in [
            (vec![entry("foot", "~", 7, true)], Some("foot")),
            (
                vec![
                    entry("foot", "~", 7, false),
                    entry("code", "main.rs", 8, true),
                ],
                Some("code"),
            ),
            (vec![entry("code", "main.rs", 8, false)], None),
        ] {
            let mut line = windows_event(entries);
            line.push(b'\n');
            server.write_all(&line).unwrap();
            wait_for(want);
        }

        drop(server);
        follower.join().unwrap();
        let g = shared.lock().unwrap();
        assert!(!g.connected && g.focused.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
