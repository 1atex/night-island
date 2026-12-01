use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{CompositionRoundedRectangleGeometry, Compositor, ContainerVisual, SpriteVisual};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::DirectWrite::{DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER};
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRoundRectRgn, DeleteObject, RGN_OR, SetWindowRgn};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetDoubleClickTime, GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_MENU,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, Result, w};
use windows_numerics::{Vector2, Vector3};

use crate::data::desktop_dock::{DockSettings, Pin, key};
use crate::platform::{apps, desktop_dock as desktop};
use crate::ui::feedback::{Feedback, motion_allowed};
use crate::ui::gfx::{Gpu, Layer, rgba};
use crate::view::Rect;

pub const WM_DESKTOP_DOCK: u32 = WM_APP + 70;
const PULSE: usize = 1;
const FRAME: usize = 2;
const BACKDROP_REFRESH: usize = 3;
const PREVIEW_HOVER: usize = 4;
const WINDOW_FLIGHT: usize = 5;
const ALT_REVEAL: usize = 6;
const FILE_HOVER: usize = 7;

#[derive(Clone, PartialEq, Eq)]
enum FileTarget {
    App(String),
    Window(isize),
}

#[derive(Default)]
struct FileHover {
    surface: isize,
    left: Option<Instant>,
    candidate: Option<(FileTarget, Instant)>,
    handled: Option<FileTarget>,
    chooser: bool,
}

#[derive(Clone)]
pub struct Entry {
    pub pin: Pin,
    pub pinned: bool,
    pub windows: Vec<desktop::Window>,
    pub(super) icon: Option<Arc<apps::Icon>>,
}

pub enum Request {
    Save,
    Launch(Entry),
    AllWindows,
    Activate(desktop::Window),
    Menu(Option<Entry>),
    Capture(Entry),
    Add,
}

struct State {
    hwnd: HWND,
    parent: HWND,
    config: DockSettings,
    islands: Option<super::dock_islands::Islands>,
    gpu: Gpu,
    content: Layer,
    backdrop: Option<(SpriteVisual, CompositionRoundedRectangleGeometry)>,
    glass: Option<super::glass::Lens>,
    hyperglass: super::dock_hyperglass::Surface,
    icon_bitmaps: RefCell<crate::ui::gfx::IconBitmapCache>,
    icons: apps::DockIconCache,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
    entries: Vec<Entry>,
    scan: Vec<desktop::Window>,
    targets: HashMap<String, String>,
    monitor: desktop::Monitor,
    scale: f32,
    size: (i32, i32),
    origin: (i32, i32),
    rects: Vec<(usize, Rect)>,
    panel: Rect,
    region_shapes: Vec<[i32; 6]>,
    feedback: Feedback,
    frame_pending: bool,
    frame_timers: crate::platform::frame_timers::FrameTimers,
    hint_label: Option<(usize, String)>,
    hint_alpha: f32,
    pointer: Option<(f32, f32)>,
    magnification: rustyfiles_glass::magnify::Presence,
    magnify_x: f32,
    hover: Option<usize>,
    pressed: Option<(usize, f32)>,
    dragging: bool,
    drag_snapshot: Option<Vec<Pin>>,
    file_hover: Option<FileHover>,
    file_registration: Option<crate::platform::dnd::FileRegistration>,
    drop_slots: Vec<(usize, f32)>,
    leave_at: Instant,
    scanned_at: Instant,
    hidden: bool,
    reveal: f32,
    suppressed: bool,
    fullscreen: bool,
    offset: usize,
    request: Option<Request>,
    menu_open: bool,
    allowed_visible: bool,
    resumed: bool,
    preview: Option<crate::ui::dock_preview::Preview>,
    switcher: Option<super::dock_switcher::Switcher>,
    pending_switch: Option<super::dock_alt_tab::Cycle>,
    shortcut: Option<super::dock_alt_tab::Shortcut>,
    launching: HashMap<String, Instant>,
    last_app_click: Option<(String, Instant)>,
    transition_icon: Option<(isize, Instant)>,
    flight: Option<super::dock_window_motion::Flight>,
    actions: Arc<crate::platform::dock_actions::Client>,
    preview_candidate: Option<(String, Instant)>,
    capture_hidden: std::cell::Cell<bool>,
}

pub struct Dock {
    state: Box<State>,
}

fn inside(rect: Rect, point: (f32, f32)) -> bool {
    point.0 >= rect.0 && point.0 < rect.2 && point.1 >= rect.1 && point.1 < rect.3
}

pub fn capacity(width: f32, scale: f32, icon: f32, zoom: f32) -> usize {
    (((width / scale - 48.0 - icon * (zoom - 1.0) * 3.0) / (icon + 12.0)).floor() as usize).clamp(2, 64)
}

fn motion_key(target: &str, channel: u64) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    target.hash(&mut hash);
    (hash.finish() | (1 << 63)) ^ (channel << 56)
}

fn region_shape(rect: Rect, radius: f32, padding: f32) -> [i32; 6] {
    let diameter = ((radius + padding) * 2.0).ceil() as i32;
    [
        (rect.0 - padding).floor() as i32,
        (rect.1 - padding).floor() as i32,
        (rect.2 + padding).ceil() as i32 + 1,
        (rect.3 + padding).ceil() as i32 + 1,
        diameter,
        diameter,
    ]
}

pub(super) fn create_backdrop(
    hwnd: HWND,
    compositor: &Compositor,
    root: &ContainerVisual,
) -> Option<(SpriteVisual, CompositionRoundedRectangleGeometry)> {
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute};
    let enabled = windows::core::BOOL::from(true);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            (&raw const enabled).cast(),
            size_of::<windows::core::BOOL>() as u32,
        );
    }
    crate::island::appearance::set_host_backdrop(hwnd, true);
    let sprite = compositor.CreateSpriteVisual().ok()?;
    sprite.SetBrush(&compositor.CreateHostBackdropBrush().ok()?).ok()?;
    let geometry = compositor.CreateRoundedRectangleGeometry().ok()?;
    sprite.SetClip(&compositor.CreateGeometricClipWithGeometry(&geometry).ok()?).ok()?;
    root.Children().ok()?.InsertAtBottom(&sprite).ok()?;
    Some((sprite, geometry))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Material {
    Classic,
    ClearGlass,
    SmokedGlass,
}

pub(super) fn paint_material(
    p: &crate::ui::gfx::Painter,
    panel: Rect,
    radius: f32,
    s: f32,
    config: &DockSettings,
    material: Material,
) -> Result<()> {
    let (r, g, b) = crate::ui::theme::hsv(config.tint_hue, config.tint_saturation, config.tint_brightness);
    let opacity = if config.blur { config.blur_opacity } else { config.opacity };
    match material {
        Material::ClearGlass => {
            let alpha = 0.15 + 0.18 * opacity;
            p.card_shadow(panel, radius, s)?;
            return p.fill_round_gradient(
                panel,
                radius,
                rgba(0.78 + r * 0.22, 0.79 + g * 0.21, 0.82 + b * 0.18, alpha),
                rgba(0.58 + r * 0.42, 0.60 + g * 0.40, 0.65 + b * 0.35, alpha * 0.88),
            );
        }
        Material::SmokedGlass => {
            let alpha = 0.55 + 0.27 * opacity;
            return p.fill_round_gradient(
                panel,
                radius,
                rgba(r + 0.045, g + 0.05, b + 0.065, alpha),
                rgba(r, g, b, alpha),
            );
        }
        Material::Classic => {}
    }
    let alpha = opacity;
    p.fill_round_gradient(
        panel,
        radius,
        rgba((r + 0.045).min(1.0), (g + 0.045).min(1.0), (b + 0.05).min(1.0), alpha),
        rgba(r, g, b, alpha),
    )?;
    p.stroke_round_rect(panel, radius, s, rgba(1.0, 1.0, 1.0, 0.19))?;
    p.stroke_round_rect(
        (panel.0 + s, panel.1 + s, panel.2 - s, panel.3 - s),
        (radius - s).max(0.0),
        s,
        rgba(0.0, 0.0, 0.0, 0.12),
    )
}

impl State {
    fn post(&mut self, request: Request) {
        if self.request.is_none() {
            self.request = Some(request);
            unsafe {
                let _ = PostMessageW(Some(self.parent), WM_DESKTOP_DOCK, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn schedule_backdrop_refresh(&self) {
        if (self.config.blur || self.glass.is_some()) && !self.suppressed && self.backdrop.is_some() {
            unsafe {
                SetTimer(Some(self.hwnd), BACKDROP_REFRESH, 120, None);
            }
        }
    }

    fn refresh_backdrop(&self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), BACKDROP_REFRESH);
        }
        if self.hyperglass.running() || !(self.config.blur || self.glass.is_some()) || self.suppressed {
            return;
        }
        if let Some(glass) = &self.glass {
            let _ = glass.refresh();
        } else if let Some((backdrop, _)) = &self.backdrop {
            let _ = backdrop
                .Compositor()
                .and_then(|compositor| compositor.CreateHostBackdropBrush())
                .and_then(|brush| backdrop.SetBrush(&brush));
        }
    }

    fn refresh(&mut self, force: bool) {
        if self.suppressed || self.pressed.is_some() || self.menu_open {
            return;
        }
        let force = force || std::mem::take(&mut self.resumed);
        let scan = desktop::cached_windows();
        self.scanned_at = Instant::now();
        if !force && scan == self.scan {
            return;
        }
        self.scan = scan;
        let previous: Vec<String> = self.entries.iter().map(|e| key(&e.pin.target)).collect();
        let mut entries: Vec<Entry> = self
            .config
            .pins
            .iter()
            .map(|pin| {
                let resolved = self
                    .targets
                    .entry(pin.target.clone())
                    .or_insert_with(|| key(&desktop::resolved_target(&pin.target)));
                Entry {
                    pin: pin.clone(),
                    pinned: true,
                    windows: self.scan.iter().filter(|w| key(&w.path) == *resolved).cloned().collect(),
                    icon: None,
                }
            })
            .collect();
        if self.config.show_running {
            for window in &self.scan {
                if entries.iter().any(|e| e.windows.iter().any(|w| w.handle == window.handle)) {
                    continue;
                }
                let target = key(&window.path);
                if let Some(entry) = entries.iter_mut().find(|e| key(&e.pin.target) == target) {
                    entry.windows.push(window.clone());
                } else {
                    entries.push(Entry {
                        pin: if window.island_settings {
                            Pin { name: window.title.clone(), target: window.path.clone(), icon: String::new() }
                        } else {
                            Pin::from_path(&window.path)
                        },
                        pinned: false,
                        windows: vec![window.clone()],
                        icon: None,
                    });
                }
            }
            let pinned = self.config.pins.len();
            entries[pinned..]
                .sort_by_key(|e| previous.iter().position(|k| *k == key(&e.pin.target)).unwrap_or(usize::MAX));
        }
        if previous != entries.iter().map(|entry| key(&entry.pin.target)).collect::<Vec<_>>() {
            self.hover = None;
            self.pointer = None;
            self.preview_candidate = None;
        }
        if !self.launching.is_empty() {
            for window in &self.scan {
                self.launching.remove(&key(&window.path));
            }
        }
        self.entries = entries;
        self.enable_shortcut();
        if let Some(preview) = &mut self.preview {
            if let Some(entry) = self.entries.iter().find(|e| e.pin.target == preview.target()) {
                preview.sync_entry(entry);
            } else {
                preview.hide();
            }
        }
        self.targets.retain(|target, _| self.config.pins.iter().any(|p| p.target == *target));
        self.offset = self.offset.min(self.entries.len().saturating_sub(1));
        self.layout();
        self.load_icons();
        self.render();
    }

    fn load_icons(&mut self) {
        let requested = (self.config.icon_size as f32 * self.config.zoom * self.scale).ceil() as u32;
        let slots = capacity(
            (self.dock_area().right - self.dock_area().left) as f32,
            self.scale,
            self.config.icon_size as f32,
            self.config.zoom,
        )
        .saturating_sub(usize::from(self.config.show_add));
        let mut targets: Vec<_> = self
            .entries
            .iter()
            .flat_map(|e| [e.pin.target.clone(), e.pin.icon.clone()])
            .filter(|path| !path.is_empty())
            .collect();
        if let Some(switcher) = &self.switcher {
            switcher.retain_icon_paths(&mut targets);
        }
        self.icons.retain(&targets);
        let tile = self.glass.is_some() && self.config.glass_icon_tiles;
        for (i, entry) in self.entries.iter_mut().enumerate() {
            entry.icon = if i >= self.offset && i < self.offset + slots {
                if entry.pin.icon.is_empty() {
                    self.icons.get_variant(&entry.pin.target, requested, tile)
                } else {
                    self.icons
                        .get(&entry.pin.icon, requested)
                        .or_else(|| self.icons.get_variant(&entry.pin.target, requested, tile))
                }
            } else {
                None
            };
        }
        self.icon_bitmaps
            .borrow_mut()
            .retain(self.entries.iter().filter_map(|e| e.icon.as_ref()).map(|icon| Arc::as_ptr(icon) as usize));
    }

    fn update_suppression(&mut self) -> bool {
        let screen = if self.config.hide_fullscreen || !self.config.fullscreen_alt_tab {
            desktop::foreground_fullscreen()
        } else {
            None
        };
        if self.fullscreen != screen.is_some() {
            self.fullscreen = screen.is_some();
            self.enable_shortcut();
        }
        let suppressed = (self.config.hide_fullscreen && screen == Some(self.monitor.bounds))
            || desktop::foreground_app_hidden(&self.monitor, &self.config.hidden_apps);
        self.set_suppressed(suppressed);
        suppressed
    }

    fn set_suppressed(&mut self, suppressed: bool) {
        if suppressed != self.suppressed {
            self.suppressed = suppressed;
            self.sync_islands(self.reveal);
            if suppressed {
                self.hyperglass.sync(&self.config, self.panel, self.panel_radius(), false);
            }
            self.enable_shortcut();
            if suppressed {
                if self.switcher.as_ref().is_some_and(|s| !s.keyboard()) {
                    self.switcher.take();
                }
                self.finish_flight();
            }
            self.hide_preview();
            self.pointer = None;
            self.hover = None;
            self.pressed = None;
            self.dragging = false;
            self.frame_pending = false;
            self.frame_timers.update(FRAME, false);
            unsafe {
                let _ = KillTimer(Some(self.hwnd), FRAME);
                if suppressed {
                    let _ = KillTimer(Some(self.hwnd), BACKDROP_REFRESH);
                    let _ = PostMessageW(Some(self.hwnd), WM_APP + 72, WPARAM(0), LPARAM(0));
                }
                SetTimer(Some(self.hwnd), PULSE, if suppressed { 500 } else { 200 }, None);
                if self.allowed_visible {
                    let _ = ShowWindow(self.hwnd, if suppressed { SW_HIDE } else { SW_SHOWNOACTIVATE });
                }
            }
            if let Some((backdrop, _)) = &self.backdrop {
                let _ = backdrop.SetIsVisible(!suppressed && (self.config.blur || self.glass.is_some()));
            }
            if !suppressed {
                self.schedule_backdrop_refresh();
                self.resumed = true;
                self.scanned_at = Instant::now() - Duration::from_secs(3);
                self.leave_at = Instant::now();
            }
        }
    }

    fn dock_area(&self) -> windows::Win32::Foundation::RECT {
        if self.config.three_islands {
            super::dock_islands::plan(self.monitor.work, self.scale, self.config.icon_size, self.config.margin).middle
        } else {
            self.monitor.work
        }
    }

    fn sync_islands(&mut self, hide: f32) {
        if !self.config.three_islands {
            self.islands.take();
            return;
        }
        if self.islands.is_none()
            && let Ok(c) = self.content.sprite.Compositor()
        {
            match super::dock_islands::Islands::new(self.parent, &c, &self.gpu) {
                Ok(islands) => self.islands = Some(islands),
                Err(error) => crate::log_warn!("Dock side islands unavailable: {error}"),
            }
        }
        let plan = super::dock_islands::plan(self.monitor.work, self.scale, self.config.icon_size, self.config.margin);
        if let Some(islands) = &mut self.islands {
            islands.sync(
                &plan,
                self.scale,
                &self.config,
                hide,
                self.allowed_visible && !self.suppressed,
                self.capture_hidden.get(),
            );
        }
    }

    fn panel_radius(&self) -> f32 {
        (if self.config.three_islands {
            24.0
        } else if self.glass.is_some() {
            (self.config.icon_size as f32 * 0.35).clamp(8.0, 20.0)
        } else {
            22.0
        }) * self.scale
    }

    fn icon_spacing(&self) -> f32 {
        (if self.glass.is_some() { (self.config.icon_size as f32 * 0.095).clamp(3.0, 7.0) } else { 10.0 }) * self.scale
    }

    fn divider_gap(&self) -> f32 {
        (if self.glass.is_some() { 12.0 } else { 20.0 }) * self.scale
    }

    fn layout(&mut self) {
        if self.config.three_islands {
            self.glass.take();
        } else if let Some((sprite, geometry)) = &self.backdrop {
            self.hyperglass.stop();
            super::glass::Lens::sync(&mut self.glass, sprite, geometry, self.scale);
        }
        let monitors = desktop::monitors();
        if let Some(monitor) = monitors.iter().find(|m| m.device == self.config.monitor).or_else(|| monitors.first()) {
            self.monitor = monitor.clone();
        }
        let area = self.dock_area();
        let icon = self.config.icon_size as f32;
        let count = (self.entries.len() + usize::from(self.config.show_add)).max(1).min(capacity(
            (area.right - area.left) as f32,
            self.scale,
            icon,
            self.config.zoom,
        ));
        let width =
            ((count as f32 * (icon + 12.0) + 40.0 + icon * (self.config.zoom - 1.0) * 3.0) * self.scale).ceil() as i32;
        let height = ((icon * self.config.zoom + 64.0 + self.config.margin as f32) * self.scale).ceil() as i32;
        self.size = (width.min(area.right - area.left).max(1), height);
        if let Some(glass) = &self.glass {
            let _ = glass.resize(self.size);
        }
        let centered = self.monitor.work.left + (self.monitor.work.right - self.monitor.work.left - self.size.0) / 2;
        self.origin = (centered.clamp(area.left, (area.right - self.size.0).max(area.left)), area.bottom - height);
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                self.origin.0,
                self.origin.1,
                self.size.0,
                self.size.1,
                SWP_NOACTIVATE,
            );
        }
        let _ = self.content.resize(self.size);
    }

    fn hit(&self, point: (f32, f32)) -> Option<usize> {
        let padding = (self.icon_spacing() * 0.5).min(4.0 * self.scale);
        self.rects
            .iter()
            .find(|(_, rect)| {
                inside(
                    (rect.0 - padding, rect.1 - 3.0 * self.scale, rect.2 + padding, rect.3 + 6.0 * self.scale),
                    point,
                )
            })
            .map(|(index, _)| *index)
    }

    fn request_frame(&mut self) {
        if !self.frame_pending && !self.suppressed {
            self.frame_pending =
                unsafe { SetTimer(Some(self.hwnd), FRAME, if self.config.economy { 33 } else { 10 }, None) } != 0;
            self.frame_timers.update(FRAME, self.frame_pending && !self.config.economy);
        }
    }

    fn render(&mut self) {
        if self.suppressed {
            self.sync_islands(1.0);
            self.frame_pending = false;
            self.frame_timers.update(FRAME, false);
            unsafe {
                let _ = KillTimer(Some(self.hwnd), FRAME);
            }
            return;
        }
        let s = self.scale;
        let icon = self.config.icon_size as f32 * s;
        let width = self.size.0 as f32;
        let height = self.size.1 as f32;
        let slots = capacity(
            (self.dock_area().right - self.dock_area().left) as f32,
            s,
            self.config.icon_size as f32,
            self.config.zoom,
        )
        .saturating_sub(usize::from(self.config.show_add));
        let count = self.entries.len().saturating_sub(self.offset).min(slots);
        let mut spacing = self.icon_spacing();
        let pitch = icon + spacing;
        let shown = count + usize::from(self.config.show_add || self.entries.is_empty());
        let boundary = (0..count).find(|n| {
            let i = self.offset + n;
            i > 0 && self.entries[i - 1].pinned && !self.entries[i].pinned
        });
        let gap = if self.config.separator && boundary.is_some() { self.divider_gap() } else { 0.0 };
        let base_left = (width - shown as f32 * pitch - gap) / 2.0;
        let hide = self.feedback.follow(10_000, if self.hidden { 1.0 } else { 0.0 }, 0.0, 280).clamp(0.0, 1.0);
        self.reveal = hide;
        let bottom = height - (self.config.margin as f32 + 12.0) * s;
        let shift = hide * (icon * self.config.zoom + (self.config.margin as f32 + 24.0) * s);
        let now = super::dock_hyperglass::now_ms();
        let presence = if self.config.three_islands {
            self.magnification.set_duration(if self.config.animations && motion_allowed() {
                rustyfiles_glass::magnify::FADE_MS
            } else {
                0
            });
            if let Some((x, _)) = self.pointer.filter(|_| self.config.zoom > 1.0 && hide < 0.99) {
                self.magnify_x = x;
                self.magnification.enter(now);
            } else {
                self.magnification.leave(now);
            }
            self.magnification.value(now).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut sizes = Vec::with_capacity(shown);
        for n in 0..shown {
            let center =
                base_left + (n as f32 + 0.5) * pitch + if boundary.is_some_and(|b| n >= b) { gap } else { 0.0 };
            let zoom = if self.config.three_islands {
                super::dock_islands::bell(self.magnify_x - center, pitch) * presence
            } else {
                let strength = self.pointer.filter(|_| self.config.zoom > 1.0).map_or(0.0, |p| {
                    let distance = ((p.0 - center) / (pitch * 1.8)).abs().min(1.0);
                    let horizontal = 0.5 + 0.5 * (std::f32::consts::PI * distance).cos();
                    let vertical = crate::ui::reveal::smooth_range(
                        p.1,
                        bottom - icon * self.config.zoom - 28.0 * s,
                        bottom - icon,
                    );
                    horizontal * vertical
                });
                let i = if n == count { self.entries.len() } else { self.offset + n };
                let id = self.entries.get(i).map_or(i as u64, |entry| motion_key(&entry.pin.target, 1));
                self.feedback.follow(id, strength, 0.0, 180).clamp(0.0, 1.0)
            };
            sizes.push(icon * (1.0 + (self.config.zoom - 1.0) * zoom));
        }
        let (side_pad, vertical_pad) = if self.config.three_islands {
            (12.0 * s, 12.0 * s)
        } else if self.glass.is_some() {
            let inset = (icon * 0.17).clamp(4.0 * s, 9.0 * s);
            (inset, inset)
        } else {
            (14.0 * s, 10.0 * s)
        };
        if self.config.three_islands {
            let gaps = shown.saturating_sub(1) as f32;
            let sum = sizes.iter().sum::<f32>();
            let room = (width - 2.0 * side_pad - gap - 4.0 * s).max(1.0);
            if gaps > 0.0 {
                spacing = ((room - sum) / gaps).clamp(2.0 * s, spacing);
            }
            let factor = ((room - gaps * spacing).max(1.0) / sum.max(1.0)).min(1.0);
            for size in &mut sizes {
                *size *= factor;
            }
        }
        let total = sizes.iter().sum::<f32>() + shown.saturating_sub(1) as f32 * spacing + gap + 2.0 * side_pad;
        let left = (width - total) / 2.0;
        self.panel = (left, bottom - icon - vertical_pad + shift, left + total, bottom + vertical_pad + shift);
        self.rects.clear();
        self.drop_slots.clear();
        let mut x = left + side_pad;
        for (n, side) in sizes.iter().enumerate() {
            let i = if n == count { self.entries.len() } else { self.offset + n };
            if boundary == Some(n) {
                x += gap;
            }
            self.drop_slots.push((i, x + side * 0.5));
            let animated_x = self.entries.get(i).map_or(x, |entry| {
                let rank = self.feedback.follow(motion_key(&entry.pin.target, 2), n as f32, n as f32, 220);
                x + (rank - n as f32) * pitch
            });
            let rect = if self.dragging && self.pressed.is_some_and(|(index, _)| index == i) {
                let point = self.pointer.unwrap_or((animated_x + side * 0.5, bottom - side * 0.5));
                let drag_x = (point.0 - side * 0.5).clamp(2.0 * s, width - side - 2.0 * s);
                (drag_x, bottom - side - 10.0 * s + shift, drag_x + side, bottom - 10.0 * s + shift)
            } else {
                (animated_x, bottom - side + shift, animated_x + side, bottom + shift)
            };
            self.rects.push((i, rect));
            x += side + spacing;
        }
        let hint = self.hover.map(|i| {
            self.entries.get(i).map_or_else(
                || crate::ui::i18n::tr("Drop an app here or right-click to add").into_owned(),
                |entry| entry.pin.name.clone(),
            )
        });
        if let Some(text) = hint.as_ref() {
            self.hint_label = self.hover.map(|index| (index, text.clone()));
        }
        let show_hint =
            hint.is_some() && !self.dragging && hide < 0.01 && !self.preview.as_ref().is_some_and(|p| p.is_open());
        self.hint_alpha = self.feedback.follow(10_001, f32::from(show_hint), 0.0, 160).clamp(0.0, 1.0);
        let label = self.label_rect();
        self.sync_islands(hide);
        self.hyperglass.sync(
            &self.config,
            self.panel,
            self.panel_radius(),
            self.allowed_visible && !self.suppressed && hide < 0.99,
        );
        if let Some((backdrop, geometry)) = &self.backdrop {
            let _ = backdrop
                .SetIsVisible(!self.hyperglass.running() && (self.config.blur || self.glass.is_some()) && hide < 0.99);
            let _ = backdrop.SetOffset(Vector3 { X: self.panel.0, Y: self.panel.1, Z: 0.0 });
            let size = Vector2 { X: self.panel.2 - self.panel.0, Y: self.panel.3 - self.panel.1 };
            let _ = backdrop.SetSize(size);
            let _ = geometry.SetSize(size);
            let radius = self.panel_radius();
            let _ = geometry.SetCornerRadius(Vector2 { X: radius, Y: radius });
        }
        if let Some(lens) = &self.glass {
            lens.point(self.pointer.map(|(x, y)| (x - self.panel.0, y - self.panel.1)));
        }
        let _ = self.content.paint(&self.gpu, |p| self.paint_content(p, hide, !self.hyperglass.running()));
        let padding = 1.0 + s * 0.5;
        let mut shapes = vec![if hide > 0.99 {
            region_shape((0.0, height - 4.0 * s, width, height), 0.0, 0.0)
        } else {
            region_shape(self.panel, self.panel_radius(), padding)
        }];
        if hide <= 0.99 {
            for (_, rect) in &self.rects {
                shapes.push(region_shape(*rect, 6.0 * s, 3.0 * s));
            }
            if self.hint_alpha > 0.001 {
                shapes.push(region_shape(label, 6.0 * s, padding));
            }
        }
        if shapes != self.region_shapes {
            unsafe {
                let [left, top, right, bottom, rx, ry] = shapes[0];
                let region = CreateRoundRectRgn(left, top, right, bottom, rx, ry);
                for &[left, top, right, bottom, rx, ry] in &shapes[1..] {
                    let part = CreateRoundRectRgn(left, top, right, bottom, rx, ry);
                    CombineRgn(Some(region), Some(part), Some(region), RGN_OR);
                    let _ = DeleteObject(part.into());
                }
                if SetWindowRgn(self.hwnd, Some(region), true) == 0 {
                    let _ = DeleteObject(region.into());
                } else {
                    self.region_shapes = shapes;
                }
            }
        }
        if self.transition_icon.as_ref().is_some_and(|(_, at)| at.elapsed() >= Duration::from_millis(200)) {
            self.transition_icon = None;
        }
        if self.feedback.active()
            || self.transition_icon.is_some()
            || (self.config.three_islands && !self.magnification.settled(now))
            || self.hyperglass.animating(self.config.animations && motion_allowed())
        {
            self.request_frame();
        } else {
            self.frame_pending = false;
            self.frame_timers.update(FRAME, false);
            unsafe {
                let _ = KillTimer(Some(self.hwnd), FRAME);
            }
        }
    }

    fn label_rect(&self) -> Rect {
        let s = self.scale;
        let width = self.size.0 as f32;
        let len = self.hint_label.as_ref().map_or(0, |(_, label)| label.chars().count());
        let index = self.hint_label.as_ref().map(|(index, _)| *index);
        let label_width = ((len as f32 * 7.0 + 24.0).clamp(64.0, 280.0) * s).min(width - 8.0 * s);
        let center = self.rects.iter().find(|(i, _)| Some(*i) == index).map_or(width / 2.0, |(_, r)| (r.0 + r.2) / 2.0);
        let left = (center - label_width / 2.0).clamp(4.0 * s, (width - label_width - 4.0 * s).max(4.0 * s));
        (left, 8.0 * s, left + label_width, 34.0 * s)
    }

    fn paint_content(&self, p: &crate::ui::gfx::Painter, hide: f32, background: bool) {
        let s = self.scale;
        let icon = self.config.icon_size as f32 * s;
        let width = self.size.0 as f32;
        let height = self.size.1 as f32;
        let bottom = height - (self.config.margin as f32 + 12.0) * s;
        let shift = hide * (icon * self.config.zoom + (self.config.margin as f32 + 24.0) * s);
        let slots = capacity(
            (self.dock_area().right - self.dock_area().left) as f32,
            s,
            self.config.icon_size as f32,
            self.config.zoom,
        )
        .saturating_sub(usize::from(self.config.show_add));
        let label = self.label_rect();

        if hide > 0.99 {
            let _ = p.fill_round_rect(
                (width / 2.0 - 24.0 * s, height - 3.0 * s, width / 2.0 + 24.0 * s, height),
                1.5 * s,
                rgba(0.7, 0.7, 0.75, 0.45),
            );
            return;
        }
        let palette = self.hyperglass.palette(self.config.animations && motion_allowed());
        if self.config.three_islands {
            if background {
                let _ = palette.fill(p, self.panel, self.panel_radius(), &self.config);
            }
        } else {
            let material = if self.glass.is_some() { Material::ClearGlass } else { Material::Classic };
            let _ = paint_material(p, self.panel, self.panel_radius(), s, &self.config, material);
        }
        let mut draw_order = self.rects.clone();
        if self.dragging {
            draw_order.sort_by_key(|(i, _)| self.pressed.is_some_and(|(pressed, _)| pressed == *i));
        }
        for &(i, rect) in &draw_order {
            let active = self.entries.get(i).is_some_and(|e| e.windows.iter().any(|w| w.active));
            let target = self.entries.get(i).map_or("__add", |entry| entry.pin.target.as_str());
            let glow = self.feedback.sample(
                motion_key(target, 6),
                if self.config.three_islands {
                    if self.hover == Some(i) { 0.8 } else { 0.0 }
                } else if active {
                    1.0
                } else if self.hover == Some(i) {
                    0.5
                } else {
                    0.0
                },
                0.0,
                140,
            );
            if glow > 0.001 {
                let _ = p.fill_round_rect(
                    (rect.0 - 3.0 * s, rect.1 - 3.0 * s, rect.2 + 3.0 * s, rect.3 + 3.0 * s),
                    13.0 * s,
                    if self.config.three_islands {
                        palette.plate(0.10 * glow)
                    } else {
                        rgba(1.0, 1.0, 1.0, 0.12 * glow)
                    },
                );
            }
            if self.dragging && self.pressed.is_some_and(|(index, _)| index == i) {
                let _ = p.line(
                    (rect.0 - 5.0 * s, bottom - icon + shift),
                    (rect.0 - 5.0 * s, bottom + shift),
                    2.0 * s,
                    rgba(0.65, 0.8, 1.0, 0.9),
                );
            }
            let shrink = self.feedback.sample(
                motion_key(target, 4),
                if self.pressed.is_some_and(|(index, _)| index == i) { 2.0 * s } else { 0.0 },
                0.0,
                90,
            );
            let lift = self
                .transition_icon
                .as_ref()
                .and_then(|(handle, started)| {
                    self.entries.get(i).filter(|e| e.windows.iter().any(|w| w.handle == *handle)).map(|_| {
                        let t = (started.elapsed().as_secs_f32() / 0.20).clamp(0.0, 1.0);
                        3.5 * s * (std::f32::consts::PI * t).sin()
                    })
                })
                .unwrap_or(0.0);
            let image = (rect.0 + shrink, rect.1 + shrink - lift, rect.2 - shrink, rect.3 - shrink - lift);
            if let Some(entry) = self.entries.get(i) {
                if let Some(icon) = &entry.icon {
                    let reveal = self.feedback.sample(motion_key(target, 3), 1.0, 0.0, 180);
                    let _ = p.cached_icon(image, icon, &mut self.icon_bitmaps.borrow_mut(), reveal);
                } else {
                    let _ = p.glyph('\u{E8A5}', image, icon * 0.65, rgba(0.85, 0.85, 0.9, 1.0));
                }
                if entry.windows.iter().any(crate::platform::app_capture::marked) {
                    let badge = (rect.2 - 15.0 * s, rect.1 - 2.0 * s, rect.2 + 3.0 * s, rect.1 + 16.0 * s);
                    let _ = p.fill_round_rect(badge, 6.0 * s, rgba(0.08, 0.1, 0.16, 0.98));
                    let _ = p.glyph('\u{E72E}', badge, 11.0 * s, rgba(0.7, 0.8, 1.0, 1.0));
                }
                let running = self.feedback.sample(
                    motion_key(target, 5),
                    if entry.windows.is_empty() { 0.0 } else { 1.0 },
                    0.0,
                    160,
                );
                if running > 0.001 {
                    let cx = (rect.0 + rect.2) / 2.0;
                    let (offset, radius) = if self.config.three_islands {
                        (7.0, 2.0)
                    } else if self.glass.is_some() {
                        (2.7, 1.35)
                    } else {
                        (6.0, 2.0)
                    };
                    let _ = p.fill_ellipse(
                        cx,
                        bottom + shift + offset * s,
                        (if active && self.config.three_islands {
                            7.0
                        } else if active {
                            radius * 1.5
                        } else {
                            radius
                        }) * s,
                        radius * s,
                        if self.config.three_islands {
                            palette.running_dot(active, running)
                        } else {
                            rgba(1.0, 1.0, 1.0, (if active { 0.95 } else { 0.5 }) * running)
                        },
                    );
                }
                if self.config.separator && i > 0 && !entry.pinned && self.entries[i - 1].pinned {
                    let x = rect.0 - (self.divider_gap() + self.icon_spacing()) * 0.5;
                    let (inset, ink) = if self.config.three_islands {
                        (0.15, palette.plate(0.22))
                    } else if self.glass.is_some() {
                        (0.05, rgba(0.08, 0.09, 0.12, 0.42))
                    } else {
                        (0.15, rgba(1.0, 1.0, 1.0, 0.2))
                    };
                    let _ =
                        p.line((x, bottom - icon * (1.0 - inset) + shift), (x, bottom - icon * inset + shift), s, ink);
                }
            } else {
                let _ = p.glyph(
                    if self.entries.is_empty() { '\u{E8B7}' } else { '\u{E710}' },
                    image,
                    icon * 0.42,
                    rgba(0.75, 0.75, 0.8, 0.9),
                );
            }
        }
        if let Some((_, text)) = &self.hint_label
            && self.hint_alpha > 0.001
            && hide < 0.99
        {
            let alpha = self.hint_alpha * (1.0 - hide);
            let _ = p.fill_round_rect(label, 9.0 * s, rgba(0.06, 0.06, 0.07, 0.97 * alpha));
            let _ = p.text(
                text,
                label,
                12.0 * s,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                rgba(0.95, 0.95, 0.97, alpha),
            );
        }
        if self.entries.len() > slots && hide < 0.01 {
            let _ = p.fill_ellipse(
                self.panel.2 - 5.0 * s,
                (self.panel.1 + self.panel.3) / 2.0,
                1.5 * s,
                5.0 * s,
                rgba(1.0, 1.0, 1.0, 0.4),
            );
        }
    }

    fn hide_preview(&mut self) {
        self.actions.clear();
        unsafe {
            let _ = KillTimer(Some(self.hwnd), PREVIEW_HOVER);
        }
        if let Some(preview) = &mut self.preview {
            preview.hide();
        }
        self.preview_candidate = None;
    }

    fn show_preview(&mut self, entry: &Entry) {
        let Some((_, rect)) =
            self.rects.iter().find(|(i, _)| self.entries.get(*i).is_some_and(|e| e.pin.target == entry.pin.target))
        else {
            return;
        };
        let anchor = (
            rect.0 + self.origin.0 as f32,
            rect.1 + self.origin.1 as f32,
            rect.2 + self.origin.0 as f32,
            rect.3 + self.origin.1 as f32,
        );
        if let Some(preview) = &mut self.preview {
            preview.set_capture_hidden(self.capture_hidden.get());
            preview.set_material(&self.config);
            preview.show(entry, anchor, self.monitor.work, self.scale);
        } else {
            self.preview = crate::ui::dock_preview::Preview::new(
                self.parent,
                &self.gpu,
                entry,
                anchor,
                self.monitor.work,
                self.scale,
                crate::ui::dock_preview::Options {
                    capture_hidden: self.capture_hidden.get(),
                    settings: self.config.clone(),
                    actions: self.actions.clone(),
                },
            )
            .ok();
        }
        if let Some(preview) = &self.preview {
            preview.set_capture_hidden(self.capture_hidden.get());
        }
        self.render();
    }

    fn update_preview(&mut self, point: POINT) {
        if self.suppressed
            || self.file_hover.is_some()
            || self.hidden
            || self.pressed.is_some()
            || self.menu_open
            || self.switcher.is_some()
            || !self.allowed_visible
        {
            self.hide_preview();
            return;
        }
        let entry = self.hover.and_then(|i| self.entries.get(i)).filter(|e| !e.windows.is_empty()).cloned();
        if let Some(preview) = &mut self.preview {
            let was_open = preview.is_open();
            preview.tick(point, entry.as_ref().is_some_and(|e| e.pin.target == preview.target()));
            if was_open != preview.is_open() {
                self.render();
            }
        }
        let Some(entry) = entry else {
            if !self.preview.as_ref().is_some_and(|p| p.contains(point)) {
                self.preview_candidate = None;
                if !self.preview.as_ref().is_some_and(|p| p.is_open()) {
                    self.actions.clear();
                }
            }
            return;
        };
        if !self.config.hover_preview {
            return;
        }
        if self.preview_candidate.as_ref().is_none_or(|(target, _)| *target != entry.pin.target) {
            self.preview_candidate = Some((entry.pin.target.clone(), Instant::now()));
            let switching = self.preview.as_ref().is_some_and(|p| p.is_open());
            if let Some(preview) = &mut self.preview {
                preview.allow_reopen();
            }
            if !switching && let Some(window) = entry.windows.first() {
                self.actions.request(&window.path, &entry.windows.iter().map(|w| w.handle).collect::<Vec<_>>());
            }
            unsafe {
                SetTimer(Some(self.hwnd), PREVIEW_HOVER, if switching { 80 } else { 200 }, None);
            }
        }
        let delay = if self.preview.as_ref().is_some_and(|p| p.is_open()) { 70 } else { 180 };
        if self.preview_candidate.as_ref().is_some_and(|(_, at)| at.elapsed() >= Duration::from_millis(delay))
            && !self.preview.as_ref().is_some_and(|p| p.target() == entry.pin.target && (p.is_open() || p.dismissed()))
        {
            self.show_preview(&entry);
        }
    }

    fn open_switcher(
        &mut self,
        windows: Vec<desktop::Window>,
        title: String,
        placement: super::dock_switcher::Placement,
    ) -> bool {
        if (!self.config.window_switcher && !matches!(placement.anchor, super::dock_switcher::Anchor::FileDrag { .. }))
            || (self.suppressed && !matches!(placement.anchor, super::dock_switcher::Anchor::Keyboard(_)))
        {
            return false;
        }
        self.hide_preview();
        self.switcher.take();
        let items = windows
            .into_iter()
            .map(|window| {
                let icon = self
                    .entries
                    .iter()
                    .find(|e| e.windows.iter().any(|w| w.handle == window.handle))
                    .and_then(|e| e.icon.clone());
                super::dock_switcher::Item { window, icon }
            })
            .collect();
        self.switcher =
            super::dock_switcher::Switcher::new(self.hwnd, &self.gpu, items, title, placement, &self.config).ok();
        if let Some(popup) = &self.switcher {
            popup.load_icons(&mut self.icons);
        }
        self.switcher.is_some()
    }

    fn configure_shortcut(&mut self) {
        if !(self.allowed_visible && self.config.window_switcher && self.config.alt_tab) {
            self.shortcut.take();
            self.pending_switch = None;
            return;
        }
        if self.shortcut.is_none() {
            self.shortcut = super::dock_alt_tab::Shortcut::install(self.hwnd);
            if self.shortcut.is_none() {
                crate::log_warn!("could not register Island Alt+Tab");
            }
        }
        self.enable_shortcut();
    }

    fn enable_shortcut(&self) {
        if let Some(shortcut) = &self.shortcut {
            shortcut.update(&self.scan);
            shortcut.enable(
                (!self.fullscreen || self.config.fullscreen_alt_tab) && !self.menu_open && !self.scan.is_empty(),
            );
        }
    }

    fn reveal_keyboard_switcher(&mut self) {
        let Some(cycle) = self.pending_switch.take().filter(|c| c.selected().is_some()) else { return };
        let foreground = unsafe { GetForegroundWindow() };
        use windows::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        };
        use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
        let mut work = self.monitor.work;
        let mut scale = self.scale;
        unsafe {
            let monitor = MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                work = info.rcWork;
            }
            let (mut x, mut y) = (0, 0);
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_ok() && x > 0 {
                scale = x as f32 / 96.0;
            }
        }
        let placement = super::dock_switcher::Placement {
            work,
            scale,
            hidden: self.capture_hidden.get(),
            anchor: super::dock_switcher::Anchor::Keyboard(cycle.clone()),
        };
        self.open_switcher(cycle.windows.to_vec(), crate::ui::i18n::tr("All windows").into_owned(), placement);
    }

    fn sync_keyboard_switcher(&mut self) {
        let cycle = self.shortcut.as_ref().and_then(|shortcut| shortcut.snapshot());
        let popup = self.switcher.as_ref().filter(|s| s.keyboard());
        if let Some(cycle) = cycle {
            if popup.is_some_and(|s| s.sync_selection(&cycle))
                || self.pending_switch.as_ref().is_some_and(|p| p.same(&cycle))
            {
                return;
            }
            self.pending_switch = Some(cycle);
            unsafe {
                SetTimer(Some(self.hwnd), ALT_REVEAL, 100, None);
            }
        } else {
            self.pending_switch = None;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), ALT_REVEAL);
            }
            if let Some(popup) = popup {
                popup.dismiss();
            }
        }
    }

    fn finish_flight(&mut self) {
        self.frame_timers.update(WINDOW_FLIGHT, false);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), WINDOW_FLIGHT);
        }
        if let Some(flight) = self.flight.take() {
            flight.finish();
        }
    }

    fn end_file_hover(&mut self) {
        if self.file_hover.take().is_some_and(|h| h.chooser) {
            self.switcher.take();
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), FILE_HOVER);
        }
    }

    fn file_over(&mut self, x: i32, y: i32) -> bool {
        if self.suppressed || !self.allowed_visible {
            return false;
        }
        if !self.config.drag_to_window {
            return true;
        }
        let surface = unsafe { WindowFromPoint(POINT { x, y }) };
        let over_dock = surface == self.hwnd;
        let index = over_dock.then(|| self.hit(((x - self.origin.0) as f32, (y - self.origin.1) as f32))).flatten();
        let entry = index.and_then(|i| self.entries.get(i)).filter(|e| !e.windows.is_empty());
        let target = if over_dock {
            entry.map(|e| FileTarget::App(e.pin.target.clone()))
        } else {
            self.switcher
                .as_ref()
                .filter(|s| s.hwnd() == surface)
                .and_then(|s| s.drag_window(x, y))
                .map(|w| FileTarget::Window(w.handle))
        };
        let pin = over_dock && target.is_none();
        if self.file_hover.is_none() {
            self.hide_preview();
            self.file_hover = Some(FileHover::default());
            unsafe {
                SetTimer(Some(self.hwnd), FILE_HOVER, 45, None);
            }
        }
        let hover = self.file_hover.as_mut().unwrap();
        hover.surface = surface.0 as isize;
        hover.left = None;
        if hover.candidate.as_ref().map(|(key, _)| key) != target.as_ref() {
            hover.candidate = target.map(|key| (key, Instant::now()));
            hover.handled = None;
        }
        if over_dock && self.hover != index {
            self.hover = index;
            self.request_frame();
        }
        pin
    }

    fn file_hover_tick(&mut self) {
        if self.suppressed {
            return self.end_file_hover();
        }
        let Some(h) = self.file_hover.as_mut() else { return };
        if let Some(left) = h.left {
            if left.elapsed() >= Duration::from_millis(320) {
                self.end_file_hover();
            }
            return;
        }
        let Some((key, since)) = h.candidate.as_ref() else { return };
        if h.handled.as_ref() == Some(key) || since.elapsed() < Duration::from_millis(420) {
            return;
        }
        let key = key.clone();
        h.handled = Some(key.clone());
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        match key {
            FileTarget::App(target) => {
                let point = ((pt.x - self.origin.0) as f32, (pt.y - self.origin.1) as f32);
                let Some(i) = self.hit(point) else { return };
                let Some(entry) = self.entries.get(i).filter(|e| e.pin.target == target).cloned() else { return };
                if entry.windows.len() == 1 {
                    if let Some(h) = self.file_hover.as_mut()
                        && std::mem::take(&mut h.chooser)
                    {
                        self.switcher.take();
                    }
                    desktop::switch_window(&entry.windows[0]);
                } else if !entry.windows.is_empty() {
                    let center = self
                        .rects
                        .iter()
                        .find(|(index, _)| *index == i)
                        .map_or(pt.x, |(_, r)| self.origin.0 + ((r.0 + r.2) * 0.5) as i32);
                    let placement = super::dock_switcher::Placement {
                        work: self.monitor.work,
                        anchor: super::dock_switcher::Anchor::FileDrag {
                            center,
                            above: self.origin.1 + self.panel.1 as i32,
                        },
                        scale: self.scale,
                        hidden: self.capture_hidden.get(),
                    };
                    let opened = self.open_switcher(entry.windows, entry.pin.name, placement);
                    if let Some(h) = self.file_hover.as_mut() {
                        h.chooser = opened;
                    }
                }
            }
            FileTarget::Window(handle) => {
                if let Some(window) =
                    self.switcher.as_ref().and_then(|s| s.drag_window(pt.x, pt.y)).filter(|w| w.handle == handle)
                {
                    self.end_file_hover();
                    desktop::switch_window(&window);
                }
            }
        }
    }

    fn pulse(&mut self) {
        self.sync_islands(self.reveal);
        if self.update_suppression() {
            if self.shortcut.is_some() && (!self.fullscreen || self.config.fullscreen_alt_tab) {
                self.scan = desktop::cached_windows();
                self.enable_shortcut();
                if let Some(popup) = &self.switcher {
                    self.icons.poll();
                    popup.load_icons(&mut self.icons);
                    popup.prune();
                }
            }
            return;
        }
        self.feedback.set_enabled(self.config.animations && motion_allowed());
        if self.hyperglass.poll() {
            self.render();
        }
        if self.scanned_at.elapsed() >= Duration::from_millis(200) {
            self.refresh(false);
        }
        if self.icons.poll() {
            self.load_icons();
            self.render();
        }
        if let Some(popup) = &self.switcher {
            popup.load_icons(&mut self.icons);
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        if self.file_hover.is_none() {
            self.update_preview(pt);
        }
        if let Some(switcher) = &self.switcher {
            switcher.prune();
        }
        let preview_open = self.switcher.is_some()
            || self.preview.as_ref().is_some_and(|p| p.is_open())
            || (self.config.three_islands && crate::platform::system_tray::is_open());
        let point = ((pt.x - self.origin.0) as f32, (pt.y - self.origin.1) as f32);
        let near = self.islands.as_ref().is_some_and(|islands| islands.near(pt))
            || inside(
                (0.0, self.panel.1.min(self.size.1 as f32 - 12.0 * self.scale), self.size.0 as f32, self.size.1 as f32),
                point,
            );
        if near || preview_open || self.menu_open || self.pressed.is_some() {
            self.leave_at = Instant::now();
        }
        let hidden = self.config.auto_hide
            && !near
            && !preview_open
            && !self.menu_open
            && self.pressed.is_none()
            && self.leave_at.elapsed() > Duration::from_millis(650);
        if hidden != self.hidden {
            self.hidden = hidden;
            self.render();
        }
    }
}

extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        if (*ptr).suppressed
            && matches!(msg, WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_MOUSEWHEEL)
        {
            return LRESULT(0);
        }
        match msg {
            m if m == WM_APP + 72 => {
                if GetCapture() == hwnd && (*ptr).pressed.is_none() {
                    let _ = ReleaseCapture();
                }
                LRESULT(0)
            }
            m if m == crate::platform::dock_actions::WM_ACTIONS_READY => {
                if let Some(preview) = &mut (*ptr).preview {
                    preview.refresh_actions();
                }
                LRESULT(0)
            }
            super::dock_alt_tab::MESSAGE => {
                (*ptr).sync_keyboard_switcher();
                LRESULT(0)
            }
            super::dock_switcher::CHOSEN => {
                let state = &mut *ptr;
                if let Some(window) =
                    state.switcher.as_ref().filter(|s| s.hwnd().0 as usize == wparam.0).and_then(|s| s.take_choice())
                {
                    state.post(Request::Activate(window));
                }
                LRESULT(0)
            }
            super::dock_switcher::DONE => {
                let state = &mut *ptr;
                if state.switcher.as_ref().is_some_and(|s| s.hwnd().0 as usize == wparam.0) {
                    state.switcher.take();
                    state.leave_at = Instant::now();
                }
                LRESULT(0)
            }
            WM_MBUTTONUP => {
                let state = &mut *ptr;
                if let Some(switcher) = &state.switcher {
                    switcher.dismiss();
                } else if state.config.window_switcher {
                    state.hide_preview();
                    state.post(Request::AllWindows);
                }
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER if wparam.0 == FILE_HOVER => {
                (*ptr).file_hover_tick();
                LRESULT(0)
            }
            WM_TIMER => {
                let state = &mut *ptr;
                if wparam.0 == ALT_REVEAL {
                    let _ = KillTimer(Some(hwnd), ALT_REVEAL);
                    state.reveal_keyboard_switcher();
                } else if wparam.0 == WINDOW_FLIGHT {
                    if state.flight.as_mut().is_none_or(|f| !f.tick()) {
                        state.finish_flight();
                    }
                } else if wparam.0 == FRAME {
                    let _ = KillTimer(Some(hwnd), FRAME);
                    state.frame_pending = false;
                    state.render();
                } else if wparam.0 == PULSE {
                    state.pulse();
                } else if wparam.0 == BACKDROP_REFRESH {
                    state.refresh_backdrop();
                    if let Some(preview) = &state.preview {
                        preview.refresh_backdrop();
                    }
                } else if wparam.0 == PREVIEW_HOVER {
                    let _ = KillTimer(Some(hwnd), PREVIEW_HOVER);
                    let mut point = POINT::default();
                    let _ = GetCursorPos(&mut point);
                    state.update_preview(point);
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let state = &mut *ptr;
                let point = (lparam.0 as i16 as f32, (lparam.0 >> 16) as i16 as f32);
                state.pointer = Some(point);
                state.hover = state.hit(point);
                state.leave_at = Instant::now();
                state.hidden = false;
                if let Some((from, start)) = state.pressed
                    && from < state.config.pins.len()
                    && !state.config.lock_pins
                {
                    state.dragging |= (point.0 - start).abs() > 7.0 * state.scale;
                    if state.dragging {
                        if state.drag_snapshot.is_none() {
                            state.drag_snapshot = Some(state.config.pins.clone());
                        }
                        let to = state
                            .drop_slots
                            .iter()
                            .filter(|(i, _)| *i < state.config.pins.len())
                            .min_by(|a, b| (a.1 - point.0).abs().total_cmp(&(b.1 - point.0).abs()))
                            .map(|(i, _)| *i)
                            .unwrap_or(from);
                        if from != to {
                            let pin = state.config.pins.remove(from);
                            state.config.pins.insert(to, pin);
                            let entry = state.entries.remove(from);
                            state.entries.insert(to, entry);
                            state.pressed = Some((to, start));
                            state.hover = Some(to);
                        }
                    }
                }
                let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                });
                if state.dragging {
                    state.hide_preview();
                } else {
                    state.update_preview(POINT {
                        x: state.origin.0 + point.0 as i32,
                        y: state.origin.1 + point.1 as i32,
                    });
                }
                state.request_frame();
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                let state = &mut *ptr;
                state.pointer = None;
                state.hover = None;
                state.leave_at = Instant::now();
                state.request_frame();
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let state = &mut *ptr;
                let point = (lparam.0 as i16 as f32, (lparam.0 >> 16) as i16 as f32);
                state.hide_preview();
                state.pressed = state.hit(point).map(|i| (i, point.0));
                state.dragging = false;
                state.render();
                SetCapture(hwnd);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let state = &mut *ptr;
                let point = (lparam.0 as i16 as f32, (lparam.0 >> 16) as i16 as f32);
                let pressed = state.pressed.take();
                let hit = state.hit(point);
                if let Some((from, _)) = pressed {
                    if state.dragging {
                        let changed = state.drag_snapshot.take().is_some_and(|before| before != state.config.pins);
                        if changed {
                            state.post(Request::Save);
                        }
                        state.refresh(true);
                    } else if hit == Some(from) {
                        if let Some(entry) = state.entries.get(from).cloned() {
                            let now = Instant::now();
                            let repeated = state.last_app_click.as_ref().is_some_and(|(target, at)| {
                                target == &entry.pin.target
                                    && now.duration_since(*at) < Duration::from_millis(u64::from(GetDoubleClickTime()))
                            });
                            if !repeated {
                                state.last_app_click = Some((entry.pin.target.clone(), now));
                                state.post(Request::Launch(entry));
                            }
                        } else {
                            state.post(Request::Add);
                        }
                    }
                }
                state.dragging = false;
                state.render();
                let _ = ReleaseCapture();
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                let state = &mut *ptr;
                state.pressed = None;
                state.dragging = false;
                if let Some(before) = state.drag_snapshot.take() {
                    state.config.pins = before;
                    state.refresh(true);
                }
                state.render();
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                let state = &mut *ptr;
                let point = (lparam.0 as i16 as f32, (lparam.0 >> 16) as i16 as f32);
                let entry = state.hit(point).and_then(|i| state.entries.get(i)).cloned();
                state.hide_preview();
                if GetKeyState(VK_MENU.0 as i32) < 0 {
                    if let Some(entry) = entry {
                        state.post(Request::Capture(entry));
                    }
                } else {
                    state.menu_open = true;
                    state.enable_shortcut();
                    state.post(Request::Menu(entry));
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let state = &mut *ptr;
                state.hide_preview();
                let down = ((wparam.0 >> 16) as i16) < 0;
                let slots = capacity(
                    (state.dock_area().right - state.dock_area().left) as f32,
                    state.scale,
                    state.config.icon_size as f32,
                    state.config.zoom,
                )
                .saturating_sub(usize::from(state.config.show_add));
                state.offset = if down {
                    (state.offset + 1).min(state.entries.len().saturating_sub(slots))
                } else {
                    state.offset.saturating_sub(1)
                };
                state.hover = None;
                state.pointer = None;
                state.load_icons();
                state.render();
                LRESULT(0)
            }
            crate::platform::dnd::WM_FILE_OVER => {
                LRESULT(isize::from((*ptr).file_over(wparam.0 as i32, lparam.0 as i32)))
            }
            crate::platform::dnd::WM_FILE_LEAVE => {
                if let Some(h) = (*ptr).file_hover.as_mut()
                    && h.surface == wparam.0 as isize
                {
                    h.left = Some(Instant::now());
                    h.candidate = None;
                }
                LRESULT(0)
            }
            crate::platform::dnd::WM_FILE_PIN => {
                let state = &mut *ptr;
                let mut changed = false;
                for path in crate::platform::dnd::take_pins() {
                    changed |= state.config.add(Pin::from_path(&path.to_string_lossy()));
                }
                state.end_file_hover();
                if changed {
                    state.post(Request::Save);
                    state.refresh(true);
                }
                LRESULT(0)
            }
            WM_DROPFILES => {
                let state = &mut *ptr;
                let drop = HDROP(wparam.0 as *mut _);
                let mut changed = false;
                for i in 0..DragQueryFileW(drop, u32::MAX, None).min(32) {
                    let n = DragQueryFileW(drop, i, None);
                    if n == 0 || n > 2048 {
                        continue;
                    }
                    let mut text = vec![0u16; n as usize + 1];
                    let len = DragQueryFileW(drop, i, Some(&mut text)) as usize;
                    changed |= state.config.add(Pin::from_path(&String::from_utf16_lossy(&text[..len])));
                }
                DragFinish(drop);
                if changed {
                    state.post(Request::Save);
                    state.refresh(true);
                }
                LRESULT(0)
            }
            WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
                let state = &mut *ptr;
                state.layout();
                state.render();
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let _ = PostMessageW(Some(hwnd), WM_APP + 71, WPARAM(0), LPARAM(0));
                LRESULT(0)
            }
            m if m == WM_APP + 71 => {
                let state = &mut *ptr;
                let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
                if (scale - state.scale).abs() > 0.01 {
                    state.scale = scale;
                    state.layout();
                    state.load_icons();
                    state.render();
                }
                LRESULT(0)
            }
            WM_CLOSE => LRESULT(0),
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

impl Dock {
    pub fn snow_ledges(&self) -> Vec<(f32, f32, f32, f32, f32)> {
        let mut roofs: Vec<_> = self.snow_ledge().into_iter().collect();
        if let Some(islands) = &self.state.islands {
            roofs.extend(islands.snow_ledges());
        }
        roofs
    }

    pub fn snow_ledge(&self) -> Option<(f32, f32, f32, f32, f32)> {
        if !unsafe { IsWindowVisible(self.state.hwnd) }.as_bool() {
            return None;
        }
        let (left, top, right, bottom) = self.state.panel;
        Some((
            self.state.origin.0 as f32 + left,
            self.state.origin.1 as f32 + top,
            (right - left).max(1.0),
            bottom - top,
            self.state.panel_radius(),
        ))
    }

    pub fn new(parent: HWND, compositor: &Compositor, gpu: &Gpu, config: &DockSettings) -> Result<Self> {
        Self::create(parent, compositor, gpu, config, true)
    }

    fn create(parent: HWND, compositor: &Compositor, gpu: &Gpu, config: &DockSettings, visible: bool) -> Result<Self> {
        static CLASS: Once = Once::new();
        let instance = unsafe { GetModuleHandleW(None)? };
        CLASS.call_once(|| unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("NightIsland.DesktopDock"),
                ..Default::default()
            });
        });
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("NightIsland.DesktopDock"),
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
        struct Guard(HWND);
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let guard = Guard(hwnd);
        let target = unsafe { compositor.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)? };
        let root = compositor.CreateContainerVisual()?;
        root.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
        let backdrop = create_backdrop(hwnd, compositor, &root);
        let content = gpu.layer(compositor, (1, 1))?;
        root.Children()?.InsertAtTop(&content.sprite)?;
        target.SetRoot(&root)?;
        let monitor = desktop::monitors().into_iter().next().ok_or_else(windows::core::Error::empty)?;
        let mut state = Box::new(State {
            hwnd,
            parent,
            config: config.clone(),
            islands: None,
            gpu: gpu.popup(),
            content,
            backdrop,
            glass: None,
            hyperglass: super::dock_hyperglass::Surface::new(hwnd),
            icon_bitmaps: RefCell::default(),
            icons: apps::DockIconCache::new(),
            _target: target,
            _root: root,
            entries: Vec::new(),
            scan: Vec::new(),
            targets: HashMap::new(),
            monitor,
            scale: unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0,
            size: (1, 1),
            origin: (0, 0),
            rects: Vec::new(),
            panel: (0.0, 0.0, 1.0, 1.0),
            region_shapes: Vec::new(),
            feedback: Feedback::with_capacity(512),
            frame_pending: false,
            frame_timers: Default::default(),
            hint_label: None,
            hint_alpha: 0.0,
            pointer: None,
            magnification: rustyfiles_glass::magnify::Presence::new(0),
            magnify_x: 0.0,
            hover: None,
            pressed: None,
            dragging: false,
            drag_snapshot: None,
            file_hover: None,
            file_registration: None,
            drop_slots: Vec::new(),
            leave_at: Instant::now(),
            scanned_at: Instant::now(),
            hidden: false,
            reveal: 0.0,
            suppressed: false,
            fullscreen: false,
            offset: 0,
            request: None,
            menu_open: false,
            allowed_visible: visible,
            resumed: false,
            preview: None,
            switcher: None,
            pending_switch: None,
            shortcut: None,
            launching: HashMap::new(),
            last_app_click: None,
            transition_icon: None,
            flight: None,
            actions: Arc::new(crate::platform::dock_actions::Client::new()),
            preview_candidate: None,
            capture_hidden: std::cell::Cell::new(false),
        });
        state.actions.set_notify(hwnd);
        state.feedback.set_enabled(state.config.animations && motion_allowed());
        state.update_suppression();
        if state.suppressed {
            state.layout();
        } else {
            state.refresh(true);
        }
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw mut *state) as isize);
            state.file_registration = crate::platform::dnd::FileRegistration::new(hwnd, hwnd);
            if state.file_registration.is_none() {
                DragAcceptFiles(hwnd, true);
            }
            SetTimer(Some(hwnd), PULSE, if state.suppressed { 500 } else { 200 }, None);
            if visible && !state.suppressed {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
        state.configure_shortcut();
        std::mem::forget(guard);
        Ok(Self { state })
    }

    pub fn update(&mut self, config: &DockSettings) {
        let rebuild = self.state.config.pins != config.pins || self.state.config.show_running != config.show_running;
        self.state.end_file_hover();
        self.state.hide_preview();
        self.state.switcher.take();
        self.state.finish_flight();
        self.state.config = config.clone();
        if !config.three_islands || !config.hyperglass_beta {
            self.state.hyperglass.stop();
        }
        self.state.sync_islands(self.state.reveal);
        self.state.pending_switch = None;
        self.state.configure_shortcut();
        self.state.feedback.set_enabled(config.animations && motion_allowed());
        if self.state.update_suppression() {
            return;
        }
        if rebuild {
            self.state.refresh(true);
        } else {
            self.state.layout();
            self.state.load_icons();
            self.state.render();
        }
        self.state.pulse();
    }

    pub fn refresh_windows(&mut self) {
        if !self.state.update_suppression() {
            self.state.refresh(false);
            self.state.schedule_backdrop_refresh();
        }
    }

    pub fn repaint_icons(&mut self) {
        if !self.state.suppressed {
            self.state.render();
            if let Some(preview) = &self.state.preview {
                preview.repaint_icons();
            }
        }
    }

    pub fn show_windows(&mut self, windows: Vec<desktop::Window>, title: String, target: Option<&str>) -> bool {
        let state = &mut self.state;
        let center = target
            .and_then(|target| state.entries.iter().position(|e| e.pin.target == target))
            .and_then(|i| state.rects.iter().find(|(index, _)| *index == i))
            .map_or(state.origin.0 + state.size.0 / 2, |(_, r)| state.origin.0 + ((r.0 + r.2) * 0.5) as i32);
        let placement = super::dock_switcher::Placement {
            work: state.monitor.work,
            anchor: super::dock_switcher::Anchor::Dock { above: state.origin.1 + state.panel.1 as i32, center },
            scale: state.scale,
            hidden: state.capture_hidden.get(),
        };
        state.open_switcher(windows, title, placement)
    }

    pub fn can_launch(&mut self, target: &str) -> bool {
        let now = Instant::now();
        self.state.launching.retain(|_, started| now.duration_since(*started) < Duration::from_millis(1600));
        if let std::collections::hash_map::Entry::Vacant(slot) = self.state.launching.entry(key(target)) {
            slot.insert(now);
            return true;
        }
        false
    }

    pub fn animate_window(&mut self, window: &desktop::Window, restoring: bool) -> bool {
        let state = &mut self.state;
        if !state.config.window_motion
            || !state.config.animations
            || !motion_allowed()
            || state.hidden
            || state.suppressed
        {
            return false;
        }
        let Some((_, r)) = state
            .rects
            .iter()
            .find(|(i, _)| state.entries.get(*i).is_some_and(|e| e.windows.iter().any(|w| w.handle == window.handle)))
        else {
            return false;
        };
        if state.flight.as_ref().is_some_and(|f| f.matches(window, restoring)) {
            return true;
        }
        if super::dock_window_motion::system_animates_windows() {
            state.transition_icon = Some((window.handle, Instant::now()));
            state.request_frame();
            return false;
        }
        let anchor = windows::Win32::Foundation::RECT {
            left: state.origin.0 + r.0 as i32,
            top: state.origin.1 + r.1 as i32,
            right: state.origin.0 + r.2 as i32,
            bottom: state.origin.1 + r.3 as i32,
        };
        state.finish_flight();
        let Some(flight) =
            super::dock_window_motion::Flight::start(window, anchor, restoring, state.capture_hidden.get())
        else {
            return false;
        };
        state.flight = Some(flight);
        unsafe {
            if SetTimer(Some(state.hwnd), WINDOW_FLIGHT, if state.config.economy { 33 } else { 15 }, None) == 0 {
                state.finish_flight();
            } else {
                state.frame_timers.update(WINDOW_FLIGHT, !state.config.economy);
            }
        }
        true
    }

    pub fn take_preview_choice(&mut self) -> Option<desktop::Window> {
        self.state.preview.as_mut()?.take_choice()
    }

    pub fn show_preview(&mut self, entry: &Entry) {
        if !self.state.suppressed {
            self.state.show_preview(entry);
        }
    }

    pub fn set_capture_hidden(&self, hidden: bool) {
        self.state.capture_hidden.set(hidden);
        if let Some(islands) = &self.state.islands {
            islands.set_capture(hidden);
        }
        if let Some(flight) = &self.state.flight {
            flight.set_capture(hidden);
        }
        if let Some(switcher) = &self.state.switcher {
            switcher.set_capture(hidden);
        }
        if let Some(preview) = &self.state.preview {
            preview.set_capture_hidden(hidden);
        }
        let _ = rustyfiles_glass::set_capture_hidden(self.state.hwnd.0 as isize, hidden);
    }

    pub fn scale(&self) -> f32 {
        self.state.scale
    }

    pub fn config(&self) -> DockSettings {
        self.state.config.clone()
    }
    pub fn take_request(&mut self) -> Option<Request> {
        self.state.request.take()
    }
    pub fn close_menu(&mut self) {
        self.state.menu_open = false;
        self.state.enable_shortcut();
        self.state.leave_at = Instant::now();
        self.state.pointer = None;
        self.state.hover = None;
        self.state.render();
    }
}

impl Drop for Dock {
    fn drop(&mut self) {
        self.state.islands.take();
        self.state.hyperglass.stop();
        self.state.file_registration.take();
        self.state.shortcut.take();
        self.state.switcher.take();
        self.state.finish_flight();
        self.state.actions.set_notify(HWND::default());
        self.state.actions.clear();
        self.state.preview.take();
        unsafe {
            let _ = KillTimer(Some(self.state.hwnd), PULSE);
            let _ = KillTimer(Some(self.state.hwnd), FRAME);
            let _ = KillTimer(Some(self.state.hwnd), BACKDROP_REFRESH);
            let _ = KillTimer(Some(self.state.hwnd), PREVIEW_HOVER);
            SetWindowLongPtrW(self.state.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.state.hwnd);
        }
        rustyfiles_glass::forget_capture_policy(self.state.hwnd.0 as isize);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    #[ignore = "Sends the fixture's Alt+Tab input from a separate process"]
    fn native_switcher_input_driver() {
        use std::io::{BufRead, Write};
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        if std::env::var_os("NI_ALT_TAB_TEST_INPUT").is_none() {
            return;
        }
        for line in std::io::stdin().lock().lines().map_while(std::result::Result::ok) {
            let (key, up) = line.split_once(' ').unwrap();
            let key = VIRTUAL_KEY(key.parse().unwrap());
            assert!(matches!(key, VK_LMENU | VK_TAB | VK_LSHIFT | VK_ESCAPE));
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: key,
                        dwFlags: if up == "1" { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                        ..Default::default()
                    },
                },
            };
            assert_eq!(unsafe { SendInput(&[input], size_of::<INPUT>() as i32) }, 1);
            println!("INPUT_ACK");
            std::io::stdout().flush().unwrap();
        }
    }

    pub(in crate::ui) fn exercise_keyboard_switcher(
        dock_owner: HWND,
        compositor: &Compositor,
        gpu: &Gpu,
        windows: &[desktop::Window],
        switcher_style: crate::data::desktop_dock::SwitcherStyle,
    ) -> Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        let config = DockSettings { enabled: true, hide_fullscreen: false, switcher_style, ..Default::default() };
        let mut dock = Dock::create(dock_owner, compositor, gpu, &config, false)?;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "ui::desktop_dock::tests::native_switcher_input_driver",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("NI_ALT_TAB_TEST_INPUT", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .creation_flags(0x08000000)
            .spawn()
            .unwrap();
        let driver =
            std::cell::RefCell::new((child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap())));
        let send = |key: VIRTUAL_KEY, up: bool| {
            let mut io = driver.borrow_mut();
            writeln!(io.0, "{} {}", key.0, u8::from(up)).unwrap();
            io.0.flush().unwrap();
            let mut response = String::new();
            while !response.contains("INPUT_ACK") {
                assert_ne!(io.1.read_line(&mut response).unwrap(), 0);
            }
        };
        fn pump_for(ms: u64) {
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until {
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        struct HeldAlt<'a>(&'a dyn Fn(VIRTUAL_KEY, bool));
        impl Drop for HeldAlt<'_> {
            fn drop(&mut self) {
                (self.0)(VK_LMENU, true);
            }
        }
        let chord = || {
            send(VK_LMENU, false);
            send(VK_TAB, false);
            send(VK_TAB, true);
            HeldAlt(&send)
        };
        unsafe {
            let _ = KillTimer(Some(dock.state.hwnd), PULSE);
        }
        dock.state.scan = windows.to_vec();
        dock.state.suppressed = false;
        dock.state.allowed_visible = true;
        dock.state.configure_shortcut();
        assert!(dock.state.shortcut.is_some());
        assert_eq!(unsafe { GetForegroundWindow() }.0 as isize, windows[1].handle);
        for key in [VK_MENU, VK_CONTROL, VK_SHIFT, VK_LWIN, VK_RWIN] {
            assert!(
                unsafe { GetAsyncKeyState(i32::from(key.0)) } >= 0,
                "Release the modifiers before running the desktop fixture"
            );
        }
        let fullscreen_test = switcher_style == crate::data::desktop_dock::SwitcherStyle::SideRight;
        if fullscreen_test {
            let hwnd = HWND(windows[1].handle as _);
            let bounds = dock.state.monitor.bounds;
            let mut visibility = crate::data::settings::Settings { game_mode: false, ..Default::default() };
            let before = crate::platform::game_mode::foreground(false).unwrap();
            visibility.hide_in_apps.insert(before.path.clone(), crate::data::settings::HideInApp::Fullscreen);
            assert!(!before.excluded(&visibility));
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
                SetWindowPos(
                    hwnd,
                    None,
                    bounds.left,
                    bounds.top,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                    SWP_NOZORDER | SWP_FRAMECHANGED,
                )
                .unwrap();
                windows::Win32::Graphics::Dwm::DwmFlush().unwrap();
            }
            let during = crate::platform::game_mode::foreground(false).unwrap();
            assert!(during.excluded(&visibility));
            dock.state.config.hide_fullscreen = true;
            assert!(dock.state.update_suppression());
            assert!(dock.state.fullscreen);
            unsafe {
                let _ = KillTimer(Some(dock.state.hwnd), PULSE);
            }
        }
        let alt = chord();
        pump_for(220);
        let popup = dock.state.switcher.as_ref().expect("Keyboard overview");
        assert!(popup.keyboard());
        assert_eq!(popup.selected().unwrap().handle, windows[0].handle);
        assert_eq!(
            unsafe { GetForegroundWindow() }.0 as isize,
            windows[1].handle,
            "The preview should not steal focus"
        );
        let mut rect = windows::Win32::Foundation::RECT::default();
        unsafe {
            GetWindowRect(popup.hwnd(), &mut rect).unwrap();
        }
        assert!((rect.top + rect.bottom - dock.state.monitor.work.top - dock.state.monitor.work.bottom).abs() < 4);
        if fullscreen_test {
            assert!(unsafe { IsWindowVisible(popup.hwnd()).as_bool() });
            assert!(!unsafe { IsWindowVisible(dock.state.hwnd).as_bool() });
            assert!(rect.right > dock.state.monitor.work.right - 28);
            let pos = POINT { x: (rect.left + rect.right) / 2, y: (rect.top + rect.bottom) / 2 };
            assert_eq!(unsafe { WindowFromPoint(pos) }, popup.hwnd());
            let original = popup.selected().unwrap().handle;
            let half = WPARAM((u32::from((-60i16) as u16) as usize) << 16);
            unsafe {
                SendMessageW(popup.hwnd(), WM_MOUSEWHEEL, Some(half), None);
            }
            assert_eq!(popup.selected().unwrap().handle, original);
            unsafe {
                SendMessageW(popup.hwnd(), WM_MOUSEWHEEL, Some(half), None);
            }
            assert_ne!(popup.selected().unwrap().handle, original);
        }
        send(VK_ESCAPE, false);
        send(VK_ESCAPE, true);
        drop(alt);
        pump_for(140);
        assert!(dock.state.switcher.is_none());
        assert_eq!(unsafe { GetForegroundWindow() }.0 as isize, windows[1].handle);
        let alt = chord();
        drop(alt);
        let deadline = Instant::now() + Duration::from_secs(1);
        while unsafe { GetForegroundWindow() }.0 as isize != windows[0].handle && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            unsafe { GetForegroundWindow() }.0 as isize,
            windows[0].handle,
            "Quick switch must commit while the dock UI thread is busy"
        );
        pump_for(140);
        assert!(dock.state.switcher.is_none());
        let alt = chord();
        pump_for(200);
        send(VK_LSHIFT, false);
        send(VK_TAB, false);
        send(VK_TAB, true);
        send(VK_LSHIFT, true);
        pump_for(40);
        assert_eq!(dock.state.switcher.as_ref().unwrap().selected().unwrap().handle, windows[0].handle);
        send(VK_TAB, false);
        send(VK_TAB, true);
        drop(alt);
        pump_for(150);
        assert_eq!(unsafe { GetForegroundWindow() }.0 as isize, windows[1].handle);
        let alt = chord();
        let until = Instant::now() + Duration::from_secs(2);
        while dock.state.switcher.as_ref().is_none_or(|s| s.selected().is_none()) && Instant::now() < until {
            pump_for(2);
        }
        let popup = dock.state.switcher.as_ref().expect("overview at the start of its appearance");
        let choice = popup.selected().unwrap().handle;
        let (x, y) = popup.window_point(choice);
        let point = LPARAM(((y as u32) << 16 | x as u32) as isize);
        unsafe {
            SendMessageW(popup.hwnd(), WM_LBUTTONDOWN, Some(WPARAM(1)), Some(point));
            SendMessageW(popup.hwnd(), WM_LBUTTONUP, None, Some(point));
        }
        drop(alt);
        pump_for(150);
        assert_eq!(unsafe { GetForegroundWindow() }.0 as isize, choice);
        assert!(dock.state.switcher.is_none());
        for _ in 0..12 {
            let front = unsafe { GetForegroundWindow() }.0 as isize;
            let target = windows.iter().find(|w| w.handle != front).unwrap().handle;
            drop(chord());
            let deadline = Instant::now() + Duration::from_millis(600);
            while unsafe { GetForegroundWindow() }.0 as isize != target && Instant::now() < deadline {
                pump_for(2);
            }
            assert_eq!(
                unsafe { GetForegroundWindow() }.0 as isize,
                target,
                "Repeated external Alt+Tab must switch on every tap"
            );
            let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
            unsafe {
                GetGUIThreadInfo(0, &mut info).unwrap();
            }
            assert!(!info.flags.contains(GUI_INMENUMODE));
        }
        let alt = chord();
        pump_for(200);
        let popup = dock.state.switcher.as_ref().unwrap();
        let hover_target = popup.selected().unwrap().handle;
        send(VK_TAB, false);
        send(VK_TAB, true);
        pump_for(220);
        let popup = dock.state.switcher.as_ref().unwrap();
        assert_ne!(popup.selected().unwrap().handle, hover_target);
        let (x, y) = popup.window_point(hover_target);
        let point = LPARAM(((y as u32) << 16 | x as u32) as isize);
        unsafe {
            SendMessageW(popup.hwnd(), WM_MOUSEMOVE, None, Some(point));
        }
        assert_eq!(popup.selected().unwrap().handle, hover_target);
        drop(alt);
        pump_for(150);
        assert_eq!(unsafe { GetForegroundWindow() }.0 as isize, hover_target);
        assert!(dock.can_launch("test.exe"));
        assert!(!dock.can_launch("TEST.EXE"));
        dock.state.config.alt_tab = false;
        dock.state.configure_shortcut();
        assert!(dock.state.shortcut.is_none());
        let (input, _output) = driver.into_inner();
        drop(input);
        assert!(child.wait().unwrap().success());
        Ok(())
    }

    fn verify_live_backdrop(dock: &mut Dock, folder: &std::path::Path) -> Result<()> {
        use windows::Win32::Foundation::{COLORREF, RECT};
        use windows::Win32::Graphics::Dwm::DwmFlush;
        use windows::Win32::Graphics::Gdi::*;
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
        struct Fixture(HWND, windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);
        impl Drop for Fixture {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                    SetThreadDpiAwarenessContext(self.1);
                }
            }
        }
        assert!(dock.state.backdrop.is_some(), "Windows host backdrop is unavailable");
        std::fs::create_dir_all(folder).unwrap();
        let old_config = dock.state.config.clone();
        let old_scale = dock.state.scale;
        dock.state.config.icon_size = 32;
        let old_dpi = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        dock.state.scale = unsafe { GetDpiForWindow(dock.state.hwnd) } as f32 / 96.0;
        dock.state.feedback.set_enabled(false);
        dock.state.pointer = None;
        dock.state.hover = None;
        dock.state.layout();
        let (width, height) = dock.state.size;
        let work = dock.state.monitor.work;
        let origin = (dock.state.origin.0, work.top + (work.bottom - work.top - height) / 2);
        dock.state.origin = origin;
        let backdrop = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Night Island blur fixture"),
                WS_POPUP,
                origin.0,
                origin.1,
                width,
                height,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        let _fixture = Fixture(backdrop, old_dpi);
        unsafe {
            let _ = ShowWindow(backdrop, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(backdrop, Some(HWND_TOPMOST), origin.0, origin.1, width, height, SWP_NOACTIVATE);
            let dc = GetDC(Some(backdrop));
            let panel_top = (height as f32
                - (dock.state.config.margin as f32 + 22.0 + dock.state.config.icon_size as f32) * dock.state.scale)
                as i32;
            for y in 0..height {
                let tone = (70 + (y - panel_top) * 3).clamp(0, 140) as u32;
                for x in (0..width).step_by(6) {
                    let c = if (x / 6) % 2 == 0 { 112 } else { 0 };
                    let brush = CreateSolidBrush(COLORREF((tone + c) | (c << 8) | ((140 - tone + c) << 16)));
                    FillRect(dc, &RECT { left: x, top: y, right: (x + 6).min(width), bottom: y + 1 }, brush);
                    let _ = DeleteObject(brush.into());
                }
            }
            ReleaseDC(Some(backdrop), dc);
            let _ = ValidateRect(Some(backdrop), None);
            let _ =
                SetWindowPos(dock.state.hwnd, Some(HWND_TOPMOST), origin.0, origin.1, width, height, SWP_NOACTIVATE);
            let _ = ShowWindow(dock.state.hwnd, SW_SHOWNOACTIVATE);
            let _ = KillTimer(Some(dock.state.hwnd), PULSE);
        }
        let read_pixels = || -> Result<Vec<u8>> {
            let mut pixels = vec![0u8; (width * height * 4) as usize];
            unsafe {
                let screen = GetDC(None);
                let mem = CreateCompatibleDC(Some(screen));
                let mut bitmap = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits = std::ptr::null_mut();
                let image = CreateDIBSection(Some(mem), &bitmap, DIB_RGB_COLORS, &mut bits, None, 0)?;
                let previous = SelectObject(mem, image.into());
                BitBlt(mem, 0, 0, width, height, Some(screen), origin.0, origin.1, SRCCOPY | CAPTUREBLT)?;
                SelectObject(mem, previous);
                GetDIBits(mem, image, 0, height as u32, Some(pixels.as_mut_ptr().cast()), &mut bitmap, DIB_RGB_COLORS);
                let _ = DeleteObject(image.into());
                let _ = DeleteDC(mem);
                ReleaseDC(None, screen);
            }
            Ok(pixels)
        };
        let mut energies = Vec::new();
        let mut top_chroma = Vec::new();
        let mut diagonal_peaks = Vec::new();
        let fixture_scale = dock.state.scale;
        let tail_pinned = dock.state.entries.last().is_some_and(|entry| entry.pinned);
        for (blur, glass, name) in [
            (false, false, "blur-off"),
            (true, false, "blur-on"),
            (true, true, "liquid-glass"),
            (true, true, "light-only"),
            (true, false, "classic-restored"),
            (true, false, "dock-classic"),
            (true, true, "dock-glass"),
            (true, true, "line-straight"),
            (true, true, "line-refracted"),
        ] {
            dock.state.glass.take();
            if glass {
                let (parent, contour) = dock.state.backdrop.as_ref().unwrap();
                dock.state.glass = Some(super::super::glass::Lens::attach(parent, contour, dock.state.scale)?);
            }
            if let Some(glass) = &dock.state.glass {
                glass.resize(dock.state.size)?;
                glass.show_refraction(!matches!(name, "light-only" | "line-straight"))?;
            }
            dock.state.config.blur = blur;
            dock.state.config.opacity = 0.0;
            dock.state.config.blur_opacity = 0.0;
            if name.starts_with("dock-") {
                if let Some(entry) = dock.state.entries.last_mut() {
                    entry.pinned = false;
                }
                dock.state.load_icons();
                let deadline = Instant::now() + Duration::from_secs(5);
                while dock.state.icons.pending() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                    dock.state.icons.poll();
                }
                dock.state.load_icons();
                dock.state.config.blur_opacity = DockSettings::default().blur_opacity;
                if name == "dock-classic" {
                    let mut wallpaper = Vec::with_capacity((width * height) as usize * 4);
                    for y in 0..height {
                        for x in 0..width {
                            let u = x as f32 / width as f32;
                            let v = y as f32 / height as f32;
                            let d = u - 0.32 + 0.075 * v;
                            let fold = u - 0.74 + 0.025 * v;
                            let mix = (0.5 + d * width as f32 * 0.48).clamp(0.0, 1.0);
                            let rim = (-d.abs() * width as f32 * 0.66).exp() * 0.21
                                + (-fold.abs() * width as f32 * 0.46).exp() * 0.17;
                            let warm = (0.48 + 0.16 * (u * 8.0).sin()) - v * 0.07;
                            let sand = [warm + 0.055, warm, warm - 0.035];
                            let cool = if fold < 0.0 { (u - 0.24).max(0.0) } else { 0.20 + (u - 0.74) * 1.2 };
                            let blue = [0.18 + 0.63 * cool, 0.17 + 0.80 * cool, 0.25 + 0.85 * cool];
                            for i in [2, 1, 0] {
                                wallpaper.push(((sand[i] * (1.0 - mix) + blue[i] * mix + rim).min(1.0) * 255.0) as u8);
                            }
                            wallpaper.push(255);
                        }
                    }
                    let info = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: width,
                            biHeight: -height,
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    unsafe {
                        let dc = GetDC(Some(backdrop));
                        SetDIBitsToDevice(
                            dc,
                            0,
                            0,
                            width as u32,
                            height as u32,
                            0,
                            0,
                            0,
                            height as u32,
                            wallpaper.as_ptr().cast(),
                            &info,
                            DIB_RGB_COLORS,
                        );
                        ReleaseDC(Some(backdrop), dc);
                    }
                }
                dock.state.refresh_backdrop();
            }
            if name.starts_with("line-") {
                dock.state.config.blur_opacity = DockSettings::default().blur_opacity;
                if name == "line-straight" {
                    unsafe {
                        let dc = GetDC(Some(backdrop));
                        let dark = CreateSolidBrush(COLORREF(0x000c0c0c));
                        let white = CreateSolidBrush(COLORREF(0x00ffffff));
                        FillRect(dc, &RECT { left: 0, top: 0, right: width, bottom: height }, dark);
                        let center = width / 2;
                        let top = dock.state.panel.1.round() as i32;
                        for y in 0..height {
                            for (x, half_width) in
                                [(center + y - top, 15), (center / 2 + top - y, 4), (center + center / 2 + top - y, 24)]
                            {
                                FillRect(
                                    dc,
                                    &RECT { left: x - half_width, top: y, right: x + half_width + 1, bottom: y + 1 },
                                    white,
                                );
                            }
                        }
                        let _ = DeleteObject(dark.into());
                        let _ = DeleteObject(white.into());
                        ReleaseDC(Some(backdrop), dc);
                        let _ = ValidateRect(Some(backdrop), None);
                    }
                }
                dock.state.refresh_backdrop();
            }
            dock.state.render();
            let until = Instant::now() + Duration::from_millis(250);
            while Instant::now() < until {
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = DwmFlush();
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let mut pixels = read_pixels()?;
            let y = (dock.state.panel.3 - 8.0 * dock.state.scale) as usize;
            let x0 = (dock.state.panel.0 + 26.0 * dock.state.scale) as usize;
            let x1 = (dock.state.panel.2 - 26.0 * dock.state.scale) as usize;
            let lum = |x: usize| {
                let i = (y * width as usize + x) * 4;
                (pixels[i] as f32 + pixels[i + 1] as f32 + pixels[i + 2] as f32) / 3.0
            };
            let energy: f32 = (x0 + 1..x1).map(|x| (lum(x) - lum(x - 1)).abs()).sum::<f32>() / (x1 - x0 - 1) as f32;
            energies.push(energy);
            let y = (dock.state.panel.1 + dock.state.scale).round() as usize;
            let chroma = (x0..x1)
                .map(|x| {
                    let i = (y * width as usize + x) * 4;
                    pixels[i + 2] as f32 - pixels[i] as f32
                })
                .sum::<f32>()
                / (x1 - x0) as f32;
            top_chroma.push(chroma);
            if name.starts_with("line-") {
                let row = y;
                let center = width as usize / 2;
                let strip = center.saturating_sub(66)..(center + 67).min(width as usize);
                let sample = |x| pixels[(row * width as usize + x) * 4] as f32;
                let low = strip.clone().map(sample).fold(f32::MAX, f32::min);
                let high = strip.clone().map(sample).fold(f32::MIN, f32::max);
                assert!(high - low >= 20.0, "The diagonal must remain visible with {name}: {low}..{high}");
                let threshold = (low + high) * 0.5;
                let mut mass = 0.0;
                let mut moment = 0.0;
                for x in strip {
                    let weight = (sample(x) - threshold).max(0.0);
                    mass += weight;
                    moment += x as f32 * weight;
                }
                diagonal_peaks.push(moment / mass);
            }
            for px in pixels.chunks_exact_mut(4) {
                px.swap(0, 2);
                px[3] = 255;
            }
            let mut encoder = png::Encoder::new(
                std::fs::File::create(folder.join(format!("{name}.png"))).unwrap(),
                width as u32,
                height as u32,
            );
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
        }
        unsafe {
            let dc = GetDC(Some(backdrop));
            let brush = CreateSolidBrush(COLORREF(0x00808080));
            FillRect(dc, &RECT { left: 0, top: 0, right: width, bottom: height }, brush);
            let _ = DeleteObject(brush.into());
            ReleaseDC(Some(backdrop), dc);
        }
        if let Some(entry) = dock.state.entries.last_mut() {
            entry.pinned = tail_pinned;
        }
        dock.state.config.blur_opacity = 0.0;
        dock.state.render();
        let foreground = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Night Island moving backdrop fixture"),
                WS_POPUP | WS_MINIMIZEBOX,
                origin.0,
                origin.1,
                width,
                height,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        struct Foreground(HWND);
        impl Drop for Foreground {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let _foreground = Foreground(foreground);
        let settle = || {
            let until = Instant::now() + Duration::from_millis(500);
            while Instant::now() < until {
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = DwmFlush();
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        };
        let panel_sample =
            ((dock.state.panel.0 + dock.state.panel.2) / 2.0, dock.state.panel.3 - 8.0 * dock.state.scale);
        let sample = || unsafe {
            let screen = GetDC(None);
            let color = GetPixel(screen, origin.0 + panel_sample.0 as i32, origin.1 + panel_sample.1 as i32).0;
            ReleaseDC(None, screen);
            [color & 255, (color >> 8) & 255, (color >> 16) & 255]
        };
        let mut colors = Vec::new();
        unsafe {
            let _ = ShowWindow(foreground, SW_SHOWNOACTIVATE);
            let _ =
                SetWindowPos(dock.state.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
            let _ = KillTimer(Some(dock.state.hwnd), FRAME);
        }
        settle();
        let mut light_levels = Vec::new();
        assert!(dock.state.glass.is_some());
        for tone in [32_u32, 224, 32, 224, 32, 224] {
            unsafe {
                let dc = GetDC(Some(foreground));
                let brush = CreateSolidBrush(COLORREF(tone * 0x010101));
                FillRect(dc, &RECT { left: 0, top: 0, right: width, bottom: height }, brush);
                let _ = DeleteObject(brush.into());
                ReleaseDC(Some(foreground), dc);
                let _ = ValidateRect(Some(foreground), None);
            }
            for _ in 0..5 {
                unsafe { DwmFlush()? };
                let frame = read_pixels()?;
                let (left, top, right, bottom) = dock.state.panel;
                let y = ((top + bottom) * 0.5) as usize;
                let pixel = |x: f32| frame[(y * width as usize + x.floor() as usize) * 4 + 1];
                let s = dock.state.scale;
                let edge = pixel(left + 2.0 * s);
                let face = pixel(left + 6.0 * s);
                let other = pixel(right - 2.0 * s);
                assert!(
                    edge.abs_diff(face) < 16 && edge.abs_diff(other) < 16,
                    "Glass lighting must match across a single frame: {edge}, {face}, {other} on {tone}"
                );
                light_levels.push(face);
            }
        }
        assert!(light_levels.iter().max().unwrap().abs_diff(*light_levels.iter().min().unwrap()) > 100);
        dock.state.glass.take();
        dock.state.render();
        settle();
        for color in [0x000000ff, 0x00ff0000] {
            unsafe {
                let dc = GetDC(Some(foreground));
                let brush = CreateSolidBrush(COLORREF(color));
                FillRect(dc, &RECT { left: 0, top: 0, right: width, bottom: height }, brush);
                let _ = DeleteObject(brush.into());
                ReleaseDC(Some(foreground), dc);
                let _ = ValidateRect(Some(foreground), None);
            }
            settle();
            colors.push(sample());
        }
        let previous_brush = dock.state.backdrop.as_ref().unwrap().0.Brush()?;
        unsafe {
            let _ = ShowWindow(foreground, SW_MINIMIZE);
        }
        dock.refresh_windows();
        dock.refresh_windows();
        settle();
        colors.push(sample());
        let refreshed_brush = dock.state.backdrop.as_ref().unwrap().0.Brush()?;
        assert_ne!(
            previous_brush.as_raw(),
            refreshed_brush.as_raw(),
            "Scene change must replace cached backdrop sample"
        );
        settle();
        assert_eq!(
            refreshed_brush.as_raw(),
            dock.state.backdrop.as_ref().unwrap().0.Brush()?.as_raw(),
            "Backdrop refresh must stop after one update"
        );
        unsafe {
            let _ = ShowWindow(dock.state.hwnd, SW_HIDE);
            SetTimer(Some(dock.state.hwnd), PULSE, 200, None);
        }
        dock.state.config = old_config;
        dock.state.scale = old_scale;
        dock.state.layout();
        dock.state.render();
        assert!(colors[0][0] > colors[0][2] + 80, "Red scene must reach live backdrop: {colors:?}");
        assert!(colors[1][2] > colors[1][0] + 80, "Changed blue scene must refresh without dock drawing: {colors:?}");
        assert!(colors[2][0].abs_diff(colors[2][2]) < 30, "Minimized scene must reveal neutral background: {colors:?}");
        assert!(
            top_chroma[2] > top_chroma[3] + 1.0,
            "Refraction should bring the warmer background into the top edge: {top_chroma:?}"
        );
        assert!(
            (top_chroma[1] - top_chroma[4]).abs() < 1.0,
            "Disabling glass should restore the original backdrop: {top_chroma:?}"
        );
        assert!(
            diagonal_peaks[1] > diagonal_peaks[0] + fixture_scale,
            "A diagonal must move at the rim, peaks {diagonal_peaks:?}"
        );
        assert!(energies[0] > 15.0, "Backdrop fixture must be visible: {energies:?}");
        assert!(energies[1] < energies[0] * 0.6, "Host backdrop must reduce stripe detail: {energies:?}");
        Ok(())
    }

    #[test]
    #[ignore = "Creates isolated three-island Dock windows and exports a native preview"]
    fn native_three_island_dock_layout_capture_and_cleanup() -> Result<()> {
        use windows::Win32::Graphics::Gdi::{CreateRectRgn, GetWindowRgn, PtInRegion};
        use windows::Win32::System::WinRT::*;
        unsafe {
            RoInitialize(RO_INIT_SINGLETHREADED)?;
        }
        struct Runtime;
        impl Drop for Runtime {
            fn drop(&mut self) {
                unsafe {
                    RoUninitialize();
                }
            }
        }
        let _runtime = Runtime;
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })?
        };
        let compositor = Compositor::new()?;
        let gpu = Gpu::new(&compositor)?;
        let parent = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Three-island test owner"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        struct Owner(HWND);
        impl Drop for Owner {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let _owner = Owner(parent);
        let mut config = DockSettings {
            enabled: true,
            three_islands: true,
            animations: false,
            show_running: false,
            hide_fullscreen: false,
            zoom: 1.55,
            ..Default::default()
        };
        for path in [
            r"C:\Windows\System32\cmd.exe",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            r"C:\Windows\System32\Taskmgr.exe",
        ] {
            config.add(Pin::from_path(path));
        }
        let mut dock = Dock::create(parent, &compositor, &gpu, &config, false)?;
        let handles = dock.state.islands.as_ref().unwrap().handles();
        for scale in [1.0, 1.25, 1.5, 2.0] {
            dock.state.scale = scale;
            dock.state.layout();
            dock.state.render();
            let area = dock.state.dock_area();
            let panel = dock.state.panel;
            assert!(dock.state.origin.0 as f32 + panel.0 >= area.left as f32);
            assert!(dock.state.origin.0 as f32 + panel.2 <= area.right as f32);
            for hwnd in handles {
                let rgn = unsafe { CreateRectRgn(0, 0, 0, 0) };
                assert_ne!(unsafe { GetWindowRgn(hwnd, rgn) }.0, 0);
                assert!(!unsafe { PtInRegion(rgn, 0, 0) }.as_bool(), "Transparent corners must not take clicks");
                unsafe {
                    let _ = DeleteObject(rgn.into());
                }
            }
        }
        dock.set_capture_hidden(true);
        for hwnd in handles {
            let mut affinity = 0;
            unsafe {
                GetWindowDisplayAffinity(hwnd, &mut affinity)?;
            }
            assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
        }
        dock.set_capture_hidden(false);
        dock.state.scale = 1.0;
        dock.state.layout();
        let deadline = Instant::now() + Duration::from_secs(8);
        while dock.state.icons.pending() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            dock.state.icons.poll();
        }
        dock.state.load_icons();
        dock.state.render();
        if let Some(folder) = std::env::var_os("NI_THREE_DOCK_PREVIEW") {
            let folder = std::path::PathBuf::from(folder);
            std::fs::create_dir_all(&folder).unwrap();
            let surface = crate::ui::popup::PopupSurface::new((1920, 180))?;
            let plan = super::super::dock_islands::plan(
                windows::Win32::Foundation::RECT { left: 0, top: 0, right: 1920, bottom: 180 },
                1.0,
                48,
                8,
            );
            let width = dock.state.size.0 as f32;
            let panel = dock.state.panel;
            let offset = ((1920.0 - width) * 0.5, 172.0 - panel.3);
            let centre = (panel.0 + offset.0, panel.1 + offset.1, panel.2 + offset.0, panel.3 + offset.1);
            let sides = [plan.left, plan.right].map(|r| (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32));
            let bounds = (0.0, 0.0, 1920.0, 180.0);
            let mut backdrop = Vec::with_capacity(1920 * 180 * 4);
            for y in 0..180 {
                for x in 0..1920 {
                    let bend = (x as f32 * 0.008 + y as f32 * 0.038).sin();
                    let band = (bend.abs().powi(8) * 108.0) as u8;
                    backdrop.extend_from_slice(&[80 + band, 38 + band / 2, 20 + band / 4, 255]);
                }
            }
            let glass: Vec<_> = [sides[0], centre, sides[1]]
                .into_iter()
                .map(|r| {
                    let w = (r.2 - r.0).round() as u32;
                    let h = (r.3 - r.1).round() as u32;
                    let image = rustyfiles_glass::render_offscreen(
                        &backdrop,
                        1920,
                        180,
                        (r.0.round() as i32, r.1.round() as i32, w, h),
                        24.0,
                        1.0,
                        true,
                    )
                    .unwrap();
                    (r, w, h, image)
                })
                .collect();
            surface.paint(&gpu, |p| {
                p.image_wh(bounds, bounds, 0.0, 1920, 180, &backdrop)?;
                for (rect, w, h, image) in &glass {
                    p.image_wh(*rect, *rect, 0.0, *w, *h, image)?;
                }
                dock.state.islands.as_ref().unwrap().paint_preview(p, &plan, false)?;
                let old = p.push_offset(offset.0, offset.1);
                dock.state.paint_content(p, 0.0, false);
                p.set_transform(&old);
                Ok(())
            })?;
            let mut pixels = surface.pixels();
            for px in pixels.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            let mut png =
                png::Encoder::new(std::fs::File::create(folder.join("three-islands.png")).unwrap(), 1920, 180);
            png.set_color(png::ColorType::Rgba);
            png.set_depth(png::BitDepth::Eight);
            png.write_header().unwrap().write_image_data(&pixels).unwrap();
        }
        if std::env::var_os("NI_THREE_DOCK_LIVE_GLASS").is_some() {
            let ids = [dock.state.hwnd, handles[0], handles[1]].map(|h| h.0 as isize);
            dock.state.allowed_visible = true;
            unsafe {
                let _ = ShowWindow(dock.state.hwnd, SW_SHOWNOACTIVATE);
            }
            config.hyperglass_beta = true;
            dock.update(&config);
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                use rustyfiles_glass::GlassState;
                let states = ids.map(rustyfiles_glass::state);
                if states.iter().all(|s| *s == GlassState::Running) {
                    eprintln!(
                        "HyperGlass captured and presented all three islands with {:?}",
                        rustyfiles_glass::capture_mode()
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline && !states.iter().any(|s| matches!(s, GlassState::Failed(_))),
                    "{states:?}"
                );
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(16));
            }
            dock.set_capture_hidden(true);
            config.hyperglass_beta = false;
            dock.update(&config);
            std::thread::sleep(Duration::from_millis(250));
            for id in ids {
                assert_eq!(rustyfiles_glass::state(id), rustyfiles_glass::GlassState::Off);
                let mut affinity = 0;
                unsafe { GetWindowDisplayAffinity(HWND(id as *mut _), &mut affinity)? };
                assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
            }
            dock.set_capture_hidden(false);
            dock.state.allowed_visible = false;
            unsafe {
                let _ = ShowWindow(dock.state.hwnd, SW_HIDE);
            }
            dock.state.sync_islands(0.0);
        }
        let entries = dock.state.entries.clone();
        dock.state.entries = (0..32)
            .map(|i| Entry {
                pin: Pin { name: format!("App {i}"), target: format!("test-app-{i}.exe"), icon: String::new() },
                pinned: true,
                windows: Vec::new(),
                icon: None,
            })
            .collect();
        for scale in [1.0, 1.5, 2.0] {
            dock.state.scale = scale;
            dock.state.layout();
            dock.state.render();
            let rects = dock.state.rects.clone();
            for (_, r) in rects {
                dock.state.pointer = Some(((r.0 + r.2) * 0.5, r.3 - scale));
                dock.state.render();
                assert!(dock.state.panel.0 >= 0.0 && dock.state.panel.2 <= dock.state.size.0 as f32);
                for pair in dock.state.rects.windows(2) {
                    assert!(pair[0].1.2 <= pair[1].1.0 + 0.01);
                }
            }
        }
        dock.state.entries = entries;
        config.three_islands = false;
        dock.update(&config);
        assert!(dock.state.islands.is_none());
        for hwnd in handles {
            assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        }
        drop(dock);
        Ok(())
    }

    #[test]
    #[ignore = "Requires an isolated Windows Composition runtime"]
    fn native_dock_regions_dpi_reorder_import_and_cleanup() -> Result<()> {
        use windows::Win32::Graphics::Gdi::{CreateRectRgn, GetWindowRgn, PtInRegion};
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
            RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize,
        };
        unsafe {
            RoInitialize(RO_INIT_SINGLETHREADED)?;
        }
        struct Runtime;
        impl Drop for Runtime {
            fn drop(&mut self) {
                unsafe {
                    RoUninitialize();
                }
            }
        }
        let _runtime = Runtime;
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })?
        };
        let compositor = Compositor::new()?;
        let gpu = Gpu::new(&compositor)?;
        let parent = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Dock test owner"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        let mut config =
            DockSettings { enabled: true, show_running: false, hide_fullscreen: false, ..Default::default() };
        if let Some(path) = std::env::var_os("NI_DOCK_IMPORT_FILE") {
            config.pins = crate::data::desktop_dock::import_mydock(&std::fs::read(path).unwrap()).unwrap();
            assert!(config.pins.len() >= 2);
        } else {
            config.add(Pin::from_path(r"C:\Windows\System32\notepad.exe"));
            config.add(Pin::from_path(r"C:\Windows\System32\calc.exe"));
        }
        let mut dock = Dock::create(parent, &compositor, &gpu, &config, false)?;
        let hwnd = dock.state.hwnd;
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            dock.state.scale = scale;
            dock.state.feedback.set_enabled(false);
            dock.state.layout();
            dock.state.load_icons();
            let deadline = Instant::now() + Duration::from_secs(5);
            while dock.state.icons.pending() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                dock.state.icons.poll();
            }
            dock.state.load_icons();
            dock.state.render();
            let panel = dock.state.panel;
            let bitmaps = dock.state.icon_bitmaps.borrow().identities();
            assert!(!bitmaps.is_empty(), "Native icons should be uploaded after loading");
            for _ in 0..4 {
                dock.state.render();
                assert_eq!(
                    dock.state.icon_bitmaps.borrow().identities(),
                    bitmaps,
                    "Settled rendering must reuse native bitmap uploads"
                );
            }
            unsafe {
                let region = CreateRectRgn(0, 0, 0, 0);
                assert!(GetWindowRgn(hwnd, region).0 > 0);
                assert!(!PtInRegion(region, 0, 0).as_bool());
                assert!(
                    PtInRegion(region, ((panel.0 + panel.2) / 2.0) as i32, (panel.3 - 4.0 * scale) as i32).as_bool()
                );
                let surface = crate::ui::popup::PopupSurface::new(dock.state.size)?;
                surface.paint(&gpu, |p| {
                    dock.state.paint_content(p, 0.0, true);
                    Ok(())
                })?;
                for (index, pixel) in surface.pixels().chunks_exact(4).enumerate() {
                    if pixel[3] >= 8 {
                        let x = index as i32 % dock.state.size.0;
                        let y = index as i32 / dock.state.size.0;
                        assert!(
                            PtInRegion(region, x, y).as_bool(),
                            "Native region clips visible edge at {x},{y}, scale={scale}, alpha={}",
                            pixel[3]
                        );
                    }
                }
                let _ = DeleteObject(region.into());
            }
            let rect = dock.state.rects[0].1;
            let x = (rect.0 + rect.2) / 2.0;
            let y = (rect.1 + rect.3) / 2.0;
            dock.state.pointer = Some((x, y));
            dock.state.hover = Some(0);
            dock.state.render();
            assert!(dock.state.rects[0].1.2 - dock.state.rects[0].1.0 > config.icon_size as f32 * scale);
            if let Some(folder) = std::env::var_os("NI_DOCK_PREVIEW") {
                let folder = std::path::PathBuf::from(folder);
                std::fs::create_dir_all(&folder).unwrap();
                let surface = crate::ui::popup::PopupSurface::new(dock.state.size)?;
                surface.paint(&gpu, |p| {
                    p.fill_rect(
                        (0.0, 0.0, dock.state.size.0 as f32, dock.state.size.1 as f32),
                        rgba(0.025, 0.06, 0.12, 1.0),
                    )?;
                    dock.state.paint_content(p, 0.0, true);
                    Ok(())
                })?;
                let mut pixels = surface.pixels();
                for px in pixels.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                let mut encoder = png::Encoder::new(
                    std::fs::File::create(folder.join(format!("dock-{scale:.1}.png"))).unwrap(),
                    dock.state.size.0 as u32,
                    dock.state.size.1 as u32,
                );
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
            }
            dock.state.pointer = None;
            dock.state.hover = None;
            dock.state.hidden = true;
            dock.state.render();
            unsafe {
                let region = CreateRectRgn(0, 0, 0, 0);
                assert!(GetWindowRgn(hwnd, region).0 > 0);
                assert!(!PtInRegion(region, dock.state.size.0 / 2, dock.state.size.1 - 20).as_bool());
                let mut bounds = windows::Win32::Foundation::RECT::default();
                windows::Win32::Graphics::Gdi::GetRgnBox(region, &mut bounds);
                assert!(
                    PtInRegion(region, dock.state.size.0 / 2, dock.state.size.1 - 2).as_bool(),
                    "scale={scale} size={:?} region={bounds:?}",
                    dock.state.size
                );
                let _ = DeleteObject(region.into());
            }
            assert!(!dock.state.feedback.active());
            if let Some((backdrop, _)) = &dock.state.backdrop {
                assert!(!backdrop.IsVisible()?);
            }
            dock.state.hidden = false;
            dock.state.render();
        }
        if let Some(folder) = std::env::var_os("NI_DOCK_PREVIEW") {
            let mut ui = crate::view::UiState::new();
            ui.cfg.desktop_dock = config.clone();
            ui.sw.group = crate::view::GROUPS.iter().position(|g| g.name == "Desktop dock").unwrap();
            let size = crate::view::SW_SIZE;
            for (name, scroll) in [("settings", 0.0), ("settings-bottom", crate::view::max_scroll(size, 1.0, &ui))] {
                ui.sw.scroll = scroll;
                let surface = crate::ui::popup::PopupSurface::new((size.0 as i32, size.1 as i32))?;
                surface.paint(&gpu, |p| crate::view::paint_settings_window(p, size, 1.0, &ui))?;
                let mut pixels = surface.pixels();
                for px in pixels.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                let file = std::path::PathBuf::from(&folder).join(format!("{name}.png"));
                let mut encoder = png::Encoder::new(std::fs::File::create(file).unwrap(), size.0 as u32, size.1 as u32);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
            }
        }
        dock.state.hover = Some(0);
        dock.state.pressed = Some((0, 10.0));
        unsafe {
            SetCapture(hwnd);
        }
        dock.state.set_suppressed(true);
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(LPARAM(0)));
            SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(LPARAM(0)));
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            assert_ne!(GetCapture(), hwnd);
            assert!(!IsWindowVisible(hwnd).as_bool());
        }
        assert!(dock.state.request.is_none());
        assert!(dock.state.hover.is_none() && dock.state.pressed.is_none());
        dock.state.set_suppressed(false);
        assert!(dock.state.resumed);
        dock.state.refresh(false);
        assert!(!dock.state.resumed);
        assert!(dock.state.hover.is_none());
        if let Some(folder) = std::env::var_os("NI_DOCK_LIVE_PREVIEW") {
            verify_live_backdrop(&mut dock, std::path::Path::new(&folder))?;
        }
        let before = dock.config().pins;
        let a = dock.state.rects[0].1;
        let b = dock.state.rects[1].1;
        let pack = |r: Rect| {
            LPARAM(((((r.1 + r.3) / 2.0) as i32 as u32) << 16 | (((r.0 + r.2) / 2.0) as i32 as u32 & 0xffff)) as isize)
        };
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(pack(a)));
            SendMessageW(hwnd, WM_MOUSEMOVE, Some(WPARAM(0)), Some(pack(b)));
            assert_eq!(dock.config().pins[1], before[0], "Pinned entries must move before mouse release");
            SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(pack(b)));
        }
        assert!(matches!(dock.take_request(), Some(Request::Save)));
        assert_eq!(dock.config().pins[1], before[0]);
        assert_eq!(dock.config().pins[0], before[1]);
        let stable = dock.config().pins;
        dock.state.feedback.set_enabled(false);
        dock.state.render();
        let a = dock.state.rects[0].1;
        let b = dock.state.rects[1].1;
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(pack(a)));
            SendMessageW(hwnd, WM_MOUSEMOVE, Some(WPARAM(0)), Some(pack(b)));
            SendMessageW(hwnd, WM_CAPTURECHANGED, Some(WPARAM(0)), Some(LPARAM(0)));
            let _ = ReleaseCapture();
        }
        assert_eq!(dock.config().pins, stable, "Cancelling a drag must restore the previous order");
        assert!(dock.take_request().is_none());
        dock.state.config.lock_pins = true;
        dock.state.render();
        let a = dock.state.rects[0].1;
        let b = dock.state.rects[1].1;
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(pack(a)));
            SendMessageW(hwnd, WM_MOUSEMOVE, Some(WPARAM(0)), Some(pack(b)));
            SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(pack(b)));
        }
        assert_eq!(dock.config().pins, stable);
        assert!(dock.take_request().is_none());
        dock.state.scale = 1.0;
        dock.state.layout();
        dock.state.feedback.set_enabled(true);
        dock.state.pointer = None;
        dock.state.render();
        let left = dock.state.rects.first().unwrap().1.0;
        let right = dock.state.rects.last().unwrap().1.2;
        for frame in 0..90 {
            let x = left + (right - left) * frame as f32 / 89.0;
            dock.state.pointer = Some((x, dock.state.panel.3 - 20.0));
            dock.state.render();
            for pair in dock.state.rects.windows(2) {
                assert!(
                    pair[1].1.0 - pair[0].1.2 >= dock.state.icon_spacing() - 1.0,
                    "Magnification must not overlap neighboring icons"
                );
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        dock.state.pointer = None;
        dock.state.hover = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while dock.state.feedback.active() && Instant::now() < deadline {
            dock.state.render();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!dock.state.feedback.active());
        assert!(!dock.state.frame_pending);
        let mut config = dock.config();
        config.pins.clear();
        config.monitor = "disconnected-monitor".into();
        dock.update(&config);
        assert_eq!(dock.state.rects.len(), 1);
        assert!(dock.state.monitor.primary);
        drop(dock);
        unsafe {
            assert!(!IsWindow(Some(hwnd)).as_bool());
            DestroyWindow(parent)?;
        }
        Ok(())
    }

    #[test]
    fn overflow_capacity_leaves_room_for_magnification_and_add_button() {
        for scale in [1.0, 1.5, 2.0] {
            for icon in [32.0, 48.0, 72.0] {
                let count = capacity(1280.0, scale, icon, 1.7);
                let width = (count as f32 * (icon + 12.0) + 40.0 + icon * 0.7 * 3.0) * scale;
                assert!(width <= 1280.0);
                assert!(count >= 2);
            }
        }
    }
}

#[cfg(test)]
#[path = "dock_file_drag_tests.rs"]
mod file_drag_tests;
