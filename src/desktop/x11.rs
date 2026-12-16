//! Linux X11 backend. The capture connection never selects global events.
//! Each event subscriber has its own XI2 connection and lifetime.

mod capture;
mod events;
pub(crate) mod keyboard;

use std::sync::Mutex;

use x11rb::{
    connection::Connection,
    protocol::{
        randr::ConnectionExt as _,
        xproto::{self, AtomEnum, ConnectionExt as _, KeyButMask, Window},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

use super::*;

pub(crate) use events::PILL_ATOM;
pub use events::XInputSources;

type XResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn backend(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Backend(error.to_string())
}

#[derive(Clone)]
pub struct X11Desktop {
    core: Arc<DesktopCore>,
    conn: Arc<RustConnection>,
    root: Window,
    screen: usize,
    capture: Arc<Mutex<capture::Capture>>,
    capabilities: Capabilities,
}

impl X11Desktop {
    pub fn new() -> Result<Self, DesktopError> {
        let (conn, screen) =
            x11rb::connect(None).map_err(|e| DesktopError::Unavailable(e.to_string()))?;
        let root = conn.setup().roots[screen].root;
        let capture = capture::Capture::new(&conn, screen).map_err(backend)?;
        let capabilities = Capabilities {
            capture: true,
            capture_exclusion: true, // paired hide + synchronization in the X11 overlay
            input_injection: conn
                .xtest_get_version(2, 2)
                .is_ok_and(|v| v.reply().is_ok()),
            physical_input_monitoring: events::XInputSources::query(&conn).is_ok(),
        };
        Ok(Self {
            core: Arc::default(),
            conn: Arc::new(conn),
            root,
            screen,
            capture: Arc::new(Mutex::new(capture)),
            capabilities,
        })
    }

    /// Reports the effective transport, including fallback after an SHM failure.
    pub fn uses_shm(&self) -> bool {
        self.capture.lock().unwrap().uses_shm()
    }

    fn displays(&self) -> XResult<Vec<MonitorInfo>> {
        let conn = &*self.conn;
        let mut monitors = Vec::new();
        if let Ok(cookie) = conn.randr_get_monitors(self.root, true)
            && let Ok(reply) = cookie.reply()
        {
            for m in reply.monitors {
                let name = conn.get_atom_name(m.name)?.reply()?.name;
                monitors.push(MonitorInfo {
                    id: String::from_utf8_lossy(&name).into_owned(),
                    bounds: Rect {
                        x: m.x.into(),
                        y: m.y.into(),
                        width: m.width.into(),
                        height: m.height.into(),
                    },
                    scale_factor: scale(
                        m.width,
                        m.width_in_millimeters,
                        m.height,
                        m.height_in_millimeters,
                    ),
                    primary: m.primary,
                });
            }
        }
        if monitors.is_empty() {
            let geom = conn.get_geometry(self.root)?.reply()?;
            let s = &conn.setup().roots[self.screen];
            monitors.push(MonitorInfo {
                id: self.root.to_string(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: geom.width.into(),
                    height: geom.height.into(),
                },
                scale_factor: scale(
                    geom.width,
                    s.width_in_millimeters.into(),
                    geom.height,
                    s.height_in_millimeters.into(),
                ),
                primary: true,
            });
        }
        if !monitors.iter().any(|m| m.primary) {
            monitors[0].primary = true;
        }
        Ok(monitors)
    }

    fn focused(&self) -> XResult<Option<WindowInfo>> {
        let conn = &*self.conn;
        let atom =
            |name: &[u8]| -> XResult<u32> { Ok(conn.intern_atom(true, name)?.reply()?.atom) };
        let property = |id, name: u32| -> XResult<Vec<u8>> {
            if name == x11rb::NONE {
                return Ok(Vec::new());
            }
            Ok(conn
                .get_property(false, id, name, AtomEnum::ANY, 0, 4096)?
                .reply()?
                .value)
        };
        let mut id = conn.get_input_focus()?.reply()?.focus;
        if id <= 1 || id == self.root {
            let value = property(self.root, atom(b"_NET_ACTIVE_WINDOW")?)?;
            let Ok(bytes) = value.try_into() else {
                return Ok(None);
            };
            id = u32::from_ne_bytes(bytes);
        }
        let net_name = atom(b"_NET_WM_NAME")?;
        while id > 1 && id != self.root {
            // Child widgets often own keyboard focus. Walk up to their client.
            let mut title = property(id, net_name)?;
            if title.is_empty() {
                title = property(id, AtomEnum::WM_NAME.into())?;
            }
            let class = property(id, AtomEnum::WM_CLASS.into())?;
            if title.is_empty() && class.is_empty() {
                let parent = conn.query_tree(id)?.reply()?.parent;
                if parent > 1 && parent != self.root {
                    id = parent;
                    continue;
                }
            }
            let geom = conn.get_geometry(id)?.reply()?;
            let pos = conn.translate_coordinates(id, self.root, 0, 0)?.reply()?;
            return Ok(Some(WindowInfo {
                id: id.to_string(),
                title: String::from_utf8_lossy(&title)
                    .trim_end_matches('\0')
                    .into(),
                app: class
                    .rsplit(|&c| c == 0)
                    .find(|part| !part.is_empty())
                    .map(|v| String::from_utf8_lossy(v).into_owned()),
                bounds: Some(Rect {
                    x: pos.dst_x.into(),
                    y: pos.dst_y.into(),
                    width: geom.width.into(),
                    height: geom.height.into(),
                }),
            }));
        }
        Ok(None)
    }

    fn send_button(&self, detail: u8, pressed: bool) -> Result<(), DesktopError> {
        let event = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(event, detail, 0, self.root, 0, 0, 0)
            .map_err(backend)?
            .check()
            .map_err(backend)
    }
}

fn scale(w: u16, mm_w: u32, h: u16, mm_h: u32) -> f64 {
    match (mm_w, mm_h) {
        (0, 0) => 1.0,
        (0, _) => f64::from(h) * 25.4 / (f64::from(mm_h) * 96.0),
        (_, _) => f64::from(w) * 25.4 / (f64::from(mm_w) * 96.0),
    }
}

impl Driver for X11Desktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }
    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        self.displays().map_err(backend)
    }
    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        self.capture
            .lock()
            .unwrap()
            .grab(&self.conn, self.root, bounds)
            .map_err(backend)
    }
    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        // A focused client can disappear between GetInputFocus and GetProperty.
        self.focused().or_else(|e| {
            if matches!(e.downcast_ref::<x11rb::errors::ReplyError>(),
                Some(x11rb::errors::ReplyError::X11Error(x)) if x.error_kind == x11rb::protocol::ErrorKind::Window)
            { Ok(None) } else { Err(backend(e)) }
        })
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let p = self
            .conn
            .query_pointer(self.root)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        Ok(p.same_screen.then_some((
            p.root_x.into(),
            p.root_y.into(),
            p.mask.contains(KeyButMask::BUTTON1),
            p.mask.contains(KeyButMask::BUTTON3),
        )))
    }
    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        let pixel =
            |v| i16::try_from(v).map_err(|_| DesktopError::InvalidInput(format!("XTest {v}")));
        self.conn
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                0,
                self.root,
                pixel(x)?,
                pixel(y)?,
                0,
            )
            .map_err(backend)?
            .check()
            .map_err(backend)
    }
    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        self.send_button(
            match button {
                MouseButton::Left => 1,
                MouseButton::Middle => 2,
                MouseButton::Right => 3,
            },
            pressed,
        )
    }
    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        let button = if delta > 0 { 4 } else { 5 };
        self.send_button(button, true)?;
        self.send_button(button, false)
    }
    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        keyboard::key(&self.conn, key, pressed)
    }
    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        keyboard::type_text(&self.conn, self.root, text)
            .await
            .map_err(backend)
    }
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        events::subscribe()
    }
    fn caps(&self) -> Capabilities {
        self.capabilities
    }
}
