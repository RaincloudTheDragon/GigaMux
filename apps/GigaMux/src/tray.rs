//! Minimize-to-tray: Win32 notification area and Linux StatusNotifierItem (KDE Plasma).

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use egui::{ViewportCommand, ViewportId};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Clone, Copy)]
enum Event {
    Toggle,
    Quit,
    /// KWin reported that the main window's minimized state changed.
    #[cfg(target_os = "linux")]
    KwinMinimized(bool),
}

/// Forwards tray callbacks to the UI thread and wakes it, since a hidden window gets no redraws.
#[derive(Clone)]
struct Waker {
    tx: Sender<Event>,
    ctx: egui::Context,
}

impl Waker {
    fn send(&self, ev: Event) {
        let _ = self.tx.send(ev);
        self.ctx.request_repaint();
    }
}

/// tray-icon accepts its click handler only once per process, so route through a swappable slot.
static SINK: Mutex<Option<Waker>> = Mutex::new(None);

fn forward(ev: Event) {
    if let Some(w) = SINK.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        w.send(ev);
    }
}

fn install_handlers() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        TrayIconEvent::set_event_handler(Some(|ev| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
            {
                forward(Event::Toggle);
            }
        }));
        MenuEvent::set_event_handler(Some(Arc::new(|ev: MenuEvent| match ev.id.0.as_str() {
            "toggle" => forward(Event::Toggle),
            "quit" => forward(Event::Quit),
            _ => {}
        })));
    });
}

/// Owns the tray icon while minimize-to-tray is enabled.
#[derive(Default)]
pub struct Tray {
    live: Option<Live>,
}

struct Live {
    _icon: TrayIcon,
    rx: Receiver<Event>,
    hidden: bool,
    /// Ignore a stale minimized flag right after restoring (X11 updates it asynchronously).
    restoring: bool,
    children: Vec<ViewportId>,
    #[cfg(target_os = "linux")]
    kwin: Option<kwin::Kwin>,
}

impl Tray {
    /// True while the main window is tucked away in the tray.
    pub fn hidden(&self) -> bool {
        self.live.as_ref().is_some_and(|l| l.hidden)
    }

    /// Sync with the pref and handle tray events. Returns an error message when setup fails; the caller should turn the pref off.
    pub fn tick(
        &mut self,
        ctx: &egui::Context,
        frame: &eframe::Frame,
        enabled: bool,
    ) -> Option<String> {
        let window = frame.winit_window()?;
        if !enabled {
            if let Some(mut live) = self.live.take() {
                if live.hidden {
                    live.show(ctx, window);
                }
            }
            return None;
        }
        if self.live.is_none() {
            match Live::new(ctx, window) {
                Ok(live) => self.live = Some(live),
                Err(e) => return Some(format!("system tray unavailable: {e}")),
            }
        }
        let live = self.live.as_mut()?;
        while let Ok(ev) = live.rx.try_recv() {
            match ev {
                Event::Toggle if live.hidden => live.show(ctx, window),
                Event::Toggle => live.hide(ctx, window),
                Event::Quit => ctx.send_viewport_cmd(ViewportCommand::Close),
                #[cfg(target_os = "linux")]
                Event::KwinMinimized(m) => live.hidden = m,
            }
        }
        #[cfg(target_os = "linux")]
        if live.kwin.is_some() {
            return None;
        }
        let minimized = window.is_minimized() == Some(true);
        if !minimized {
            live.restoring = false;
        } else if !live.hidden && !live.restoring {
            live.hide(ctx, window);
        }
        // X11 does not always emit a redraw-worthy event when the WM minimizes a window.
        #[cfg(target_os = "linux")]
        if !live.hidden {
            ctx.request_repaint_after(std::time::Duration::from_millis(300));
        }
        None
    }
}

impl Live {
    fn new(ctx: &egui::Context, window: &winit::window::Window) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let waker = Waker {
            tx,
            ctx: ctx.clone(),
        };
        #[cfg(target_os = "linux")]
        let kwin = kwin::setup(window, waker.clone())?;
        #[cfg(windows)]
        let _ = window;

        install_handlers();
        let menu = Menu::new();
        menu.append_items(&[
            &MenuItem::with_id("toggle", "Show / hide GigaMux", true, None),
            &MenuItem::with_id("quit", "Quit GigaMux", true, None),
        ])
        .map_err(|e| e.to_string())?;
        let builder = TrayIconBuilder::new()
            .with_id("GigaMux")
            .with_icon(icon()?)
            .with_tooltip("GigaMux")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false);
        #[cfg(target_os = "linux")]
        let builder = builder.with_title("GigaMux").with_tooltip("");
        let icon = builder.build().map_err(|e| e.to_string())?;
        *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
        Ok(Self {
            _icon: icon,
            rx,
            hidden: false,
            restoring: false,
            children: Vec::new(),
            #[cfg(target_os = "linux")]
            kwin,
        })
    }

    fn hide(&mut self, ctx: &egui::Context, window: &winit::window::Window) {
        self.hidden = true;
        #[cfg(target_os = "linux")]
        if let Some(kwin) = &self.kwin {
            kwin.set_hidden(true);
            return;
        }
        self.children = ctx.input(|i| {
            i.raw
                .viewports
                .keys()
                .copied()
                .filter(|id| *id != ViewportId::ROOT)
                .collect()
        });
        for id in &self.children {
            ctx.send_viewport_cmd_to(*id, ViewportCommand::Visible(false));
        }
        // Stay minimized while hidden so eframe keeps running logic only.
        #[cfg(windows)]
        if window.is_minimized() != Some(true) {
            window.set_minimized(true);
        }
        window.set_visible(false);
    }

    fn show(&mut self, ctx: &egui::Context, window: &winit::window::Window) {
        self.hidden = false;
        #[cfg(target_os = "linux")]
        if let Some(kwin) = &self.kwin {
            kwin.set_hidden(false);
            ctx.request_repaint();
            return;
        }
        self.restoring = true;
        window.set_visible(true);
        window.set_minimized(false);
        window.focus_window();
        for id in self.children.drain(..) {
            ctx.send_viewport_cmd_to(id, ViewportCommand::Visible(true));
        }
        ctx.request_repaint();
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        *SINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Simple generated mark (play triangle on a rounded tile); the app ships no icon of its own.
fn icon() -> Result<Icon, String> {
    const N: u32 = 32;
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // Rounded-square coverage.
            let dx = (fx - 16.0).abs() - 10.0;
            let dy = (fy - 16.0).abs() - 10.0;
            let d = dx.max(0.0).hypot(dy.max(0.0)) - 5.5;
            let a = (0.5 - d).clamp(0.0, 1.0);
            // Right-pointing triangle.
            let tri = fx >= 11.0 && (fy - 16.0).abs() <= (23.0 - fx) * 0.6;
            let [r, g, b] = if tri { [255, 255, 255] } else { [52, 120, 220] };
            rgba.extend([r, g, b, (a * 255.0) as u8]);
        }
    }
    Icon::from_rgba(rgba, N, N).map_err(|e| e.to_string())
}

#[cfg(target_os = "linux")]
mod kwin {
    use std::path::PathBuf;
    use std::time::Duration;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use zbus::blocking::{connection, Connection};

    use super::{Event, Waker};

    // Keep in sync with PATH / IFACE in kwin_tray.js.
    const PATH: &str = "/org/gigamux/Tray";

    /// KWin script source with `call` appended as its entry point.
    fn script(call: &str) -> String {
        format!("{}\n{call};\n", include_str!("kwin_tray.js"))
    }

    struct Bridge(Waker);

    #[zbus::interface(name = "org.gigamux.Tray")]
    impl Bridge {
        fn minimized(&self, minimized: bool) {
            self.0.send(Event::KwinMinimized(minimized));
        }
    }

    /// KWin script that hides the main window from the taskbar/switcher whenever it is minimized.
    pub struct Kwin {
        conn: Connection,
        name: String,
        dir: PathBuf,
        seq: std::cell::Cell<u32>,
    }

    fn has_owner(conn: &Connection, name: &str) -> bool {
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(name,),
        )
        .and_then(|m| m.body().deserialize::<bool>())
        .unwrap_or(false)
    }

    /// Check for a StatusNotifier host and attach to KWin when present. `None` means plain X11 handling.
    pub fn setup(window: &winit::window::Window, waker: Waker) -> Result<Option<Kwin>, String> {
        let conn = connection::Builder::session()
            .and_then(|b| {
                b.method_timeout(Duration::from_secs(3))
                    .serve_at(PATH, Bridge(waker))
            })
            .and_then(|b| b.build())
            .map_err(|e| e.to_string())?;
        if !has_owner(&conn, "org.kde.StatusNotifierWatcher") {
            return Err("no StatusNotifier tray host is running".into());
        }
        if !has_owner(&conn, "org.kde.KWin") {
            let wayland = window
                .window_handle()
                .is_ok_and(|h| matches!(h.as_raw(), RawWindowHandle::Wayland(_)));
            return if wayland {
                Err("Wayland needs KDE Plasma (KWin); use GIGAMUX_X11=1 elsewhere".into())
            } else {
                Ok(None)
            };
        }
        let pid = std::process::id();
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let svc = conn.unique_name().ok_or("no D-Bus name")?.to_string();
        // Unique per connection: KWin unloads lazily, so a quick re-enable must not reuse the name.
        let name = format!(
            "gigamux-tray-{pid}-{}",
            svc.trim_start_matches(':').replace('.', "-")
        );
        let kwin = Kwin {
            conn,
            name,
            dir,
            seq: Default::default(),
        };
        let src = script(&format!("watchMain({pid}, \"{svc}\", \"{}\")", kwin.name));
        kwin.load(&kwin.name, &src)?;
        Ok(Some(kwin))
    }

    impl Kwin {
        fn unload(&self, name: &str) {
            let _ = self.conn.call_method(
                Some("org.kde.KWin"),
                "/Scripting",
                Some("org.kde.kwin.Scripting"),
                "unloadScript",
                &(name,),
            );
        }

        fn load(&self, name: &str, src: &str) -> Result<(), String> {
            let file = self.dir.join(format!("{name}.js"));
            std::fs::write(&file, src).map_err(|e| e.to_string())?;
            let path = file.to_string_lossy().into_owned();
            let res = (|| {
                let id: i32 = self
                    .conn
                    .call_method(
                        Some("org.kde.KWin"),
                        "/Scripting",
                        Some("org.kde.kwin.Scripting"),
                        "loadScript",
                        &(path.as_str(), name),
                    )?
                    .body()
                    .deserialize()?;
                if id < 0 {
                    return Err(zbus::Error::Failure("KWin refused the script".into()));
                }
                let run = self.conn.call_method(
                    Some("org.kde.KWin"),
                    format!("/Scripting/Script{id}").as_str(),
                    Some("org.kde.kwin.Script"),
                    "run",
                    &(),
                );
                if run.is_err() {
                    // KWin script ids can collide after an unload; `start` runs every pending script.
                    self.conn.call_method(
                        Some("org.kde.KWin"),
                        "/Scripting",
                        Some("org.kde.kwin.Scripting"),
                        "start",
                        &(),
                    )?;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(())
            })();
            let _ = std::fs::remove_file(&file);
            res.map_err(|e: zbus::Error| {
                self.unload(name);
                e.to_string()
            })
        }

        /// Run a one-shot KWin script to hide or restore the window.
        pub fn set_hidden(&self, hidden: bool) {
            // KWin unloads lazily, so give each command its own name.
            self.seq.set(self.seq.get() + 1);
            let name = format!("{}-{}", self.name, self.seq.get());
            let src = script(&format!("setHidden({}, {hidden})", std::process::id()));
            let _ = self.load(&name, &src);
            self.unload(&name);
        }
    }

    impl Drop for Kwin {
        fn drop(&mut self) {
            self.unload(&self.name);
        }
    }
}
