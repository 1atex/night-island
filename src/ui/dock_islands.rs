use crate::data::desktop_dock::DockSettings;
use crate::ui::gfx::{Gpu, Layer, Painter, rgba};
use crate::view::Rect;
use std::sync::Once;
use std::time::{Duration, Instant};
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{CompositionRoundedRectangleGeometry, Compositor, ContainerVisual, SpriteVisual};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, Result, w};
use windows_numerics::{Vector2, Vector3};

pub const SETTINGS: usize = 1006;
pub const WEATHER: usize = 1005;

pub(super) struct Plan {
    pub left: RECT,
    pub right: RECT,
    pub middle: RECT,
}

pub(super) fn plan(work: RECT, scale: f32, icon: u32, margin: u32) -> Plan {
    let s = scale.max(0.5);
    let width = (work.right - work.left) as f32 / s;
    let k = icon as f32 / 48.0;
    let (lw, rw) = if width >= 1400.0 * k {
        (300.0, 284.0)
    } else if width >= 1100.0 * k {
        (240.0, 260.0)
    } else if width >= 760.0 {
        (104.0, 208.0)
    } else if width >= 480.0 {
        (88.0, 168.0)
    } else {
        (96.0, 104.0)
    };
    let side = (12.0 * s).round() as i32;
    let gap = (8.0 * s).round() as i32;
    let bottom = work.bottom - (margin as f32 * s).round() as i32;
    let h = (48.0 * k).clamp(40.0, 64.0) * s;
    let lw = (lw * s).round() as i32;
    let rw = (rw * s).round() as i32;
    let left = RECT { left: work.left + side, top: bottom - h.round() as i32, right: work.left + side + lw, bottom };
    let right = RECT { left: work.right - side - rw, top: left.top, right: work.right - side, bottom };
    Plan { middle: RECT { left: left.right + gap, right: right.left - gap, ..work }, left, right }
}

pub(super) fn bell(distance: f32, pitch: f32) -> f32 {
    let u = (distance.abs() / (2.5 * pitch).max(1.0)).min(1.0);
    0.5 * (1.0 + (std::f32::consts::PI * u).cos())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Start,
    Search,
    Weather,
    Tray,
    Network,
    Volume,
    Keyboard,
    Clock,
    Notifications,
}

fn parts(role: Role, width: f32, height: f32) -> Vec<(Action, Rect)> {
    let mut out = Vec::new();
    if role == Role::Left {
        let start = 6.0;
        out.push((Action::Start, (start, 4.0, start + 40.0, height - 4.0)));
        let weather = width >= 220.0;
        let end = width - if weather { 76.0 } else { 6.0 };
        out.push((Action::Search, (52.0, 5.0, end.max(60.0), height - 5.0)));
        if weather {
            out.push((Action::Weather, (width - 72.0, 4.0, width - 6.0, height - 4.0)));
        }
    } else {
        let mut actions = vec![(Action::Tray, 30.0)];
        if width >= 240.0 {
            actions.push((Action::Network, 32.0));
        }
        if width >= 160.0 {
            actions.push((Action::Volume, 32.0));
        }
        if width >= 270.0 {
            actions.push((Action::Keyboard, 34.0));
        }
        actions.push((Action::Clock, if width >= 200.0 { 92.0 } else { 64.0 }));
        if width >= 160.0 {
            actions.push((Action::Notifications, 32.0));
        }
        let total: f32 = actions.iter().map(|(_, w)| w).sum();
        let k = ((width - 12.0) / total).min(1.0);
        let mut x = (width - total * k) * 0.5;
        for (action, w) in actions {
            out.push((action, (x, 4.0, x + w * k, height - 4.0)));
            x += w * k;
        }
    }
    out
}

fn contains(r: Rect, p: (f32, f32)) -> bool {
    p.0 >= r.0 && p.0 < r.2 && p.1 >= r.1 && p.1 < r.3
}

fn shortcut(key: Option<VIRTUAL_KEY>) {
    if [VK_LWIN, VK_RWIN, VK_CONTROL, VK_MENU, VK_SHIFT].iter().any(|k| unsafe { GetAsyncKeyState(k.0 as i32) } < 0) {
        return;
    }
    let mut keys = vec![(VK_LWIN, false)];
    if let Some(key) = key {
        keys.extend([(key, false), (key, true)]);
    }
    keys.push((VK_LWIN, true));
    let input: Vec<_> = keys
        .into_iter()
        .map(|(key, up)| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                    ..Default::default()
                },
            },
        })
        .collect();
    unsafe {
        if SendInput(&input, size_of::<INPUT>() as i32) != input.len() as u32 {
            let release = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_LWIN, dwFlags: KEYEVENTF_KEYUP, ..Default::default() } },
            };
            SendInput(&[release], size_of::<INPUT>() as i32);
        }
    }
}

struct State {
    hwnd: HWND,
    parent: HWND,
    role: Role,
    gpu: Gpu,
    content: Layer,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
    backdrop: Option<(SpriteVisual, CompositionRoundedRectangleGeometry)>,
    glass: Option<super::glass::Lens>,
    config: DockSettings,
    scale: f32,
    rect: RECT,
    size: (i32, i32),
    hover: Option<Action>,
    pressed: Option<Action>,
    feedback: super::feedback::Feedback,
    hide: f32,
    visible: bool,
    clock: String,
    date: String,
    volume: Option<f32>,
    muted: bool,
    online: bool,
    keyboard: String,
    weather: Option<crate::services::weather::Weather>,
    refreshed: Instant,
    hidden_capture: bool,
    frame: bool,
}

impl State {
    fn hit(&self, x: f32, y: f32) -> Option<Action> {
        let p = (x / self.scale - 4.0, y / self.scale - 4.0 - self.hide * 96.0);
        parts(
            self.role,
            (self.size.0 as f32 / self.scale - 8.0).max(1.0),
            (self.size.1 as f32 / self.scale - 8.0).max(1.0),
        )
        .into_iter()
        .find(|(_, r)| contains(*r, p))
        .map(|(a, _)| a)
    }

    fn refresh(&mut self) {
        if self.refreshed.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.refreshed = Instant::now();
        let clock = crate::view::clock();
        let volume = crate::platform::volume::get();
        let muted = crate::platform::volume::muted().unwrap_or(false);
        let online = windows::Networking::Connectivity::NetworkInformation::GetInternetConnectionProfile()
            .and_then(|p| p.GetNetworkConnectivityLevel())
            .is_ok_and(|v| v != windows::Networking::Connectivity::NetworkConnectivityLevel::None);
        let keyboard = crate::platform::panel_controls::keyboard_layout();
        let weather = crate::services::weather::snapshot();
        let changed = self.clock != clock.hh_mm
            || self.date != clock.date
            || self.volume != volume
            || self.muted != muted
            || self.online != online
            || self.keyboard != keyboard
            || self.weather != weather;
        self.clock = clock.hh_mm;
        self.date = clock.date;
        self.volume = volume;
        self.muted = muted;
        self.online = online;
        self.keyboard = keyboard;
        self.weather = weather;
        if changed {
            self.render();
        }
    }

    fn render(&mut self) {
        let s = self.scale;
        let rect = (
            4.0 * s,
            (4.0 + self.hide * 96.0) * s,
            self.size.0 as f32 - 4.0 * s,
            (self.size.1 as f32 - 4.0 * s) + self.hide * 96.0 * s,
        );
        let radius = ((rect.3 - rect.1) * 0.5).min(24.0 * s);
        self.feedback.set_enabled(self.config.animations && super::feedback::motion_allowed());
        if let Some((sprite, geometry)) = &self.backdrop {
            super::glass::Lens::sync(&mut self.glass, sprite, geometry, s);
            if let Some(glass) = &self.glass {
                let _ = glass.resize(self.size);
            }
            let _ = sprite.SetIsVisible((self.config.blur || self.glass.is_some()) && self.hide < 0.99);
            let _ = sprite.SetOffset(Vector3 { X: rect.0, Y: rect.1, Z: 0.0 });
            let size = Vector2 { X: rect.2 - rect.0, Y: rect.3 - rect.1 };
            let _ = sprite.SetSize(size);
            let _ = geometry.SetSize(size);
            let _ = geometry.SetCornerRadius(Vector2 { X: radius, Y: radius });
        }
        let _ = self.content.paint(&self.gpu, |p| {
            let _ = self.paint(p, rect, radius);
        });
        unsafe {
            let region = CreateRoundRectRgn(
                rect.0.floor() as i32,
                rect.1.floor() as i32,
                rect.2.ceil() as i32 + 1,
                rect.3.ceil() as i32 + 1,
                (radius * 2.0) as i32,
                (radius * 2.0) as i32,
            );
            if SetWindowRgn(self.hwnd, Some(region), false) == 0 {
                let _ = DeleteObject(region.into());
            }
        }
        if self.feedback.active() && !self.frame && self.visible {
            self.frame = unsafe { SetTimer(Some(self.hwnd), 1, if self.config.economy { 33 } else { 16 }, None) } != 0;
        }
    }

    fn paint(&self, p: &Painter, panel: Rect, radius: f32) -> Result<()> {
        if self.hide > 0.99 {
            return Ok(());
        }
        let s = self.scale;
        super::desktop_dock::paint_material(
            p,
            panel,
            radius,
            s,
            &self.config,
            if self.glass.is_some() {
                super::desktop_dock::Material::ClearGlass
            } else {
                super::desktop_dock::Material::Classic
            },
        )?;
        let width = (panel.2 - panel.0) / s;
        let height = (panel.3 - panel.1) / s;
        for (action, r) in parts(self.role, width, height) {
            let r = (panel.0 + r.0 * s, panel.1 + r.1 * s, panel.0 + r.2 * s, panel.1 + r.3 * s);
            let alpha = self.feedback.sample(
                200 + action as u64,
                if self.pressed == Some(action) {
                    0.20
                } else if self.hover == Some(action) {
                    0.10
                } else {
                    0.0
                },
                0.0,
                140,
            );
            if alpha > 0.001 {
                p.fill_round_rect(r, 14.0 * s, rgba(1.0, 1.0, 1.0, alpha))?;
            }
            let ink = rgba(0.96, 0.97, 1.0, 0.95);
            match action {
                Action::Start => {
                    let cx = (r.0 + r.2) * 0.5;
                    let cy = (r.1 + r.3) * 0.5;
                    let press = if self.pressed == Some(action) { 0.85 } else { 1.0 };
                    let a = 8.0 * s * press;
                    let gap = 1.5 * s;
                    for (x, y) in [(-1.0, -1.0), (0.0, -1.0), (-1.0, 0.0), (0.0, 0.0)] {
                        let x = cx + x * (a + gap) + gap * 0.5;
                        let y = cy + y * (a + gap) + gap * 0.5;
                        p.fill_round_gradient(
                            (x, y, x + a, y + a),
                            s,
                            rgba(0.50, 0.86, 1.0, 1.0),
                            rgba(0.04, 0.52, 0.88, 1.0),
                        )?;
                    }
                }
                Action::Search => {
                    p.fill_round_rect(r, 15.0 * s, rgba(1.0, 1.0, 1.0, 0.065))?;
                    let field = r.2 - r.0 > 70.0 * s;
                    let g = if field { (r.0 + 8.0 * s, r.1, r.0 + 32.0 * s, r.3) } else { r };
                    p.glyph('\u{E721}', g, 17.0 * s, ink)?;
                    if field {
                        p.text(
                            "Search",
                            (g.2 + 3.0 * s, r.1, r.2 - 7.0 * s, r.3),
                            12.0 * s,
                            DWRITE_FONT_WEIGHT_NORMAL,
                            windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_LEADING,
                            rgba(0.9, 0.92, 0.96, 0.65),
                        )?;
                    }
                }
                Action::Weather => {
                    if let Some(w) = &self.weather {
                        crate::view::weather_icon(p, r.0 + 16.0 * s, (r.1 + r.3) * 0.5, 12.0 * s, w.sky, w.night)?;
                        p.text(
                            &format!("{:.0}°", w.temp),
                            (r.0 + 30.0 * s, r.1, r.2, r.3),
                            15.0 * s,
                            DWRITE_FONT_WEIGHT_SEMI_BOLD,
                            DWRITE_TEXT_ALIGNMENT_CENTER,
                            ink,
                        )?;
                    } else {
                        p.text("Weather", r, 11.0 * s, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, ink)?;
                    }
                }
                Action::Clock => {
                    let cy = (r.1 + r.3) * 0.5;
                    p.text(
                        &self.clock,
                        (r.0, r.1, r.2, cy + 2.0 * s),
                        13.0 * s,
                        DWRITE_FONT_WEIGHT_SEMI_BOLD,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                        ink,
                    )?;
                    p.text(
                        &self.date,
                        (r.0, cy, r.2, r.3),
                        10.0 * s,
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_TEXT_ALIGNMENT_CENTER,
                        rgba(0.9, 0.92, 0.96, 0.65),
                    )?;
                }
                Action::Keyboard => p.text(
                    &self.keyboard,
                    r,
                    11.0 * s,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    ink,
                )?,
                Action::Volume => p.glyph(
                    if self.muted || self.volume == Some(0.0) { '\u{E74F}' } else { '\u{E767}' },
                    r,
                    18.0 * s,
                    ink,
                )?,
                Action::Network => p.glyph(if self.online { '\u{E701}' } else { '\u{EB5E}' }, r, 18.0 * s, ink)?,
                Action::Tray => p.glyph('\u{E70E}', r, 13.0 * s, ink)?,
                Action::Notifications => p.glyph('\u{E7F4}', r, 17.0 * s, ink)?,
            }
        }
        Ok(())
    }

    fn activate(&mut self, action: Action) {
        match action {
            Action::Start => shortcut(None),
            Action::Search => shortcut(Some(VK_S)),
            Action::Network | Action::Volume => shortcut(Some(VK_A)),
            Action::Clock | Action::Notifications => shortcut(Some(VK_N)),
            Action::Keyboard => crate::platform::panel_controls::next_keyboard_layout(),
            Action::Tray => crate::platform::system_tray::toggle_at((self.rect.right, self.rect.top)),
            Action::Weather => unsafe {
                let _ =
                    PostMessageW(Some(self.parent), super::desktop_dock::WM_DESKTOP_DOCK, WPARAM(WEATHER), LPARAM(0));
            },
        }
        self.refreshed = Instant::now() - Duration::from_secs(2);
    }
}

extern "system" fn proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, message, w, l);
        }
        let state = &mut *ptr;
        let point = (l.0 as i16 as f32, (l.0 >> 16) as i16 as f32);
        match message {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER if w.0 == 1 => {
                let _ = KillTimer(Some(hwnd), 1);
                state.frame = false;
                state.render();
                LRESULT(0)
            }
            WM_TIMER if w.0 == 2 => {
                state.refresh();
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let next = state.hit(point.0, point.1);
                if state.hover != next {
                    state.hover = next;
                    state.render();
                }
                let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                state.hover = None;
                state.render();
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                state.pressed = state.hit(point.0, point.1);
                SetCapture(hwnd);
                state.render();
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let pressed = state.pressed.take();
                if let Some(action) = pressed.filter(|a| Some(*a) == state.hit(point.0, point.1)) {
                    state.activate(action);
                }
                let _ = ReleaseCapture();
                state.render();
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                state.pressed = None;
                state.render();
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                let _ =
                    PostMessageW(Some(state.parent), super::desktop_dock::WM_DESKTOP_DOCK, WPARAM(SETTINGS), LPARAM(0));
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let mut point = POINT { x: l.0 as i16 as i32, y: (l.0 >> 16) as i16 as i32 };
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut point);
                if state.hit(point.x as f32, point.y as f32) == Some(Action::Volume) {
                    let delta = (w.0 >> 16) as i16 as f32 / 120.0 * 0.02;
                    crate::platform::volume::set((state.volume.unwrap_or(0.5) + delta).clamp(0.0, 1.0));
                    state.refreshed = Instant::now() - Duration::from_secs(2);
                    state.refresh();
                }
                LRESULT(0)
            }
            WM_CLOSE => LRESULT(0),
            _ => DefWindowProcW(hwnd, message, w, l),
        }
    }
}

struct Side {
    state: Box<State>,
}
impl Side {
    fn new(parent: HWND, c: &Compositor, gpu: &Gpu, role: Role) -> Result<Self> {
        static CLASS: Once = Once::new();
        let instance = unsafe { GetModuleHandleW(None)? };
        CLASS.call_once(|| unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("NightIsland.DockSatellite"),
                ..Default::default()
            });
        });
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("NightIsland.DockSatellite"),
                w!("Night Island Dock"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            )?
        };
        let build = (|| {
            let target = unsafe { c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)? };
            let root = c.CreateContainerVisual()?;
            root.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
            let backdrop = super::desktop_dock::create_backdrop(hwnd, c, &root);
            let content = gpu.layer(c, (1, 1))?;
            root.Children()?.InsertAtTop(&content.sprite)?;
            target.SetRoot(&root)?;
            Ok(Box::new(State {
                hwnd,
                parent,
                role,
                gpu: gpu.popup(),
                content,
                _target: target,
                _root: root,
                backdrop,
                glass: None,
                config: DockSettings::default(),
                scale: 1.0,
                rect: RECT::default(),
                size: (1, 1),
                hover: None,
                pressed: None,
                feedback: super::feedback::Feedback::with_capacity(24),
                hide: 0.0,
                visible: false,
                clock: crate::view::clock().hh_mm,
                date: crate::view::clock().date,
                volume: None,
                muted: false,
                online: false,
                keyboard: String::new(),
                weather: None,
                refreshed: Instant::now() - Duration::from_secs(2),
                hidden_capture: false,
                frame: false,
            }))
        })();
        let mut state = match build {
            Ok(state) => state,
            Err(error) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return Err(error);
            }
        };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw mut *state) as isize);
        }
        Ok(Self { state })
    }

    fn sync(&mut self, rect: RECT, scale: f32, config: &DockSettings, hide: f32, visible: bool, capture: bool) {
        let state = &mut self.state;
        let size = (
            (rect.right - rect.left) + (8.0 * scale).ceil() as i32,
            (rect.bottom - rect.top) + (8.0 * scale).ceil() as i32,
        );
        let changed = state.rect != rect
            || state.scale != scale
            || state.size != size
            || state.config != *config
            || (state.hide - hide).abs() > 0.0001;
        if state.rect != rect || state.size != size || state.scale != scale {
            state.rect = rect;
            state.scale = scale;
            state.size = size;
            unsafe {
                let _ = SetWindowPos(
                    state.hwnd,
                    None,
                    rect.left - (4.0 * scale) as i32,
                    rect.top - (4.0 * scale) as i32,
                    size.0,
                    size.1,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let _ = state.content.resize(size);
            if let Some(glass) = &state.glass {
                let _ = glass.resize(size);
            }
        }
        if state.config != *config {
            state.config = config.clone();
        }
        state.hide = hide;
        if state.hidden_capture != capture {
            state.hidden_capture = capture;
            unsafe {
                let _ = SetWindowDisplayAffinity(state.hwnd, if capture { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
            }
        }
        if state.visible != visible {
            state.visible = visible;
            unsafe {
                let _ = ShowWindow(state.hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
                if visible {
                    SetTimer(Some(state.hwnd), 2, 1000, None);
                } else {
                    let _ = KillTimer(Some(state.hwnd), 2);
                }
            }
        }
        if visible || changed {
            state.refresh();
        }
        if changed {
            state.render();
        }
    }
}
impl Drop for Side {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.state.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.state.hwnd);
        }
    }
}

pub(super) struct Islands {
    left: Side,
    right: Side,
}
impl Islands {
    pub fn new(parent: HWND, c: &Compositor, gpu: &Gpu) -> Result<Self> {
        Ok(Self { left: Side::new(parent, c, gpu, Role::Left)?, right: Side::new(parent, c, gpu, Role::Right)? })
    }
    pub fn sync(&mut self, plan: &Plan, scale: f32, config: &DockSettings, hide: f32, visible: bool, capture: bool) {
        self.left.sync(plan.left, scale, config, hide, visible, capture);
        self.right.sync(plan.right, scale, config, hide, visible, capture);
    }
    pub fn near(&self, point: POINT) -> bool {
        [&self.left, &self.right].iter().any(|side| {
            let r = side.state.rect;
            let y = if side.state.hide > 0.95 { r.bottom - (4.0 * side.state.scale) as i32 } else { r.top };
            point.x >= r.left
                && point.x < r.right
                && point.y >= y
                && point.y <= r.bottom + (12.0 * side.state.scale) as i32
        })
    }
    #[cfg(test)]
    pub fn paint_preview(&self, p: &Painter, plan: &Plan) -> Result<()> {
        for (side, r) in [(&self.left, plan.left), (&self.right, plan.right)] {
            side.state.paint(
                p,
                (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32),
                24.0 * side.state.scale,
            )?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn handles(&self) -> [HWND; 2] {
        [self.left.state.hwnd, self.right.state.hwnd]
    }

    pub fn set_capture(&self, hidden: bool) {
        for side in [&self.left, &self.right] {
            unsafe {
                let _ =
                    SetWindowDisplayAffinity(side.state.hwnd, if hidden { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
            }
        }
    }
    pub fn snow_ledges(&self) -> Vec<(f32, f32, f32, f32, f32)> {
        [&self.left, &self.right]
            .iter()
            .filter(|s| s.state.visible && s.state.hide < 0.01)
            .map(|s| {
                let r = s.state.rect;
                (
                    r.left as f32,
                    r.top as f32,
                    (r.right - r.left) as f32,
                    (r.bottom - r.top) as f32,
                    ((r.bottom - r.top) as f32 * 0.5).min(24.0 * s.state.scale),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn three_islands_fit_small_and_fullhd_monitors_at_every_scale() {
        for width in [640, 800, 1024, 1366, 1920, 2560, 3840] {
            for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
                for icon in [32, 48, 72] {
                    let work = RECT { left: -width, top: -20, right: 0, bottom: 1060 };
                    let p = plan(work, s, icon, 8);
                    assert!(p.left.left >= work.left && p.right.right <= work.right);
                    assert!(p.middle.right > p.middle.left, "{width} {s} {icon}");
                    assert!(p.left.right < p.middle.left && p.middle.right < p.right.left);
                    assert_eq!(p.left.bottom, p.right.bottom);
                }
            }
        }
    }

    #[test]
    fn buttons_remain_inside_their_island_and_never_overlap() {
        for width in [96.0, 104.0, 168.0, 208.0, 240.0, 260.0, 284.0, 300.0] {
            for role in [Role::Left, Role::Right] {
                let items = parts(role, width, 48.0);
                for (_, r) in &items {
                    assert!(r.0 >= 0.0 && r.2 <= width && r.2 > r.0);
                    assert!(r.1 >= 0.0 && r.3 <= 48.0 && r.3 > r.1);
                }
                for pair in items.windows(2) {
                    assert!(pair[0].1.2 <= pair[1].1.0);
                }
            }
        }
    }

    #[test]
    fn borrowed_magnification_is_continuous_and_settles_at_the_rest_centres() {
        assert_eq!(bell(0.0, 54.0), 1.0);
        assert!(bell(54.0, 54.0) > bell(108.0, 54.0));
        assert_eq!(bell(135.0, 54.0), 0.0);
        assert_eq!(bell(-54.0, 54.0), bell(54.0, 54.0));
        let before = bell(53.99, 54.0);
        assert!((before - bell(54.01, 54.0)).abs() < 0.001);
    }
}
