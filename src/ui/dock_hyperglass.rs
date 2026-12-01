use std::sync::LazyLock;
use std::time::{Duration, Instant};

use rustyfiles_glass::tone::Tone;
use rustyfiles_glass::{GlassOptions, GlassState};
use windows::UI::ViewManagement::{AccessibilitySettings, UIColorType, UISettings};
use windows::Win32::Foundation::HWND;

use crate::data::desktop_dock::DockSettings;
use crate::ui::gfx::{Painter, rgba};
use crate::view::Rect;

pub(super) fn now_ms() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as u64
}

fn system_dark() -> bool {
    UISettings::new()
        .and_then(|settings| settings.GetColorValue(UIColorType::Background))
        .map_or(true, |color| u32::from(color.R) + u32::from(color.G) + u32::from(color.B) < 384)
}

fn materials_allowed() -> bool {
    UISettings::new().and_then(|s| s.AdvancedEffectsEnabled()).unwrap_or(false)
        && AccessibilitySettings::new().and_then(|s| s.HighContrast()).is_ok_and(|high| !high)
}

pub(super) struct Surface {
    hwnd: isize,
    options: Option<GlassOptions>,
    tone: Tone,
    running: bool,
    retry_at: Option<Instant>,
    checked_at: Option<Instant>,
    allowed: bool,
}

impl Surface {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd: hwnd.0 as isize,
            options: None,
            tone: Tone::new(true),
            running: false,
            retry_at: None,
            checked_at: None,
            allowed: false,
        }
    }

    pub fn sync(&mut self, config: &DockSettings, panel: Rect, radius: f32, visible: bool) {
        if !config.three_islands || !config.hyperglass_beta {
            self.stop();
            return;
        }
        let now = Instant::now();
        if self.checked_at.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(2)) {
            self.allowed = materials_allowed();
            self.checked_at = Some(now);
        }
        if !self.allowed {
            self.detach();
            return;
        }
        let options = GlassOptions {
            dark: self.tone.glass_dark(),
            radius_px: Some(radius),
            cut_corners: true,
            shape: Some(if visible { [panel.0, panel.1, panel.2 - panel.0, panel.3 - panel.1] } else { [0.0; 4] }),
            shadow: None,
        };
        if self.options.is_none() {
            if visible && self.retry_at.is_none_or(|t| now >= t) {
                self.tone = Tone::new(system_dark());
                let options = GlassOptions { dark: self.tone.glass_dark(), ..options };
                self.retry_at = None;
                rustyfiles_glass::attach_with(self.hwnd, options);
                self.options = Some(options);
            }
        } else if self.options != Some(options) {
            rustyfiles_glass::set_options(self.hwnd, options);
            self.options = Some(options);
        }
    }

    pub fn poll(&mut self) -> bool {
        let Some(options) = self.options else {
            return self.retry_at.is_some_and(|t| Instant::now() >= t);
        };
        let status = rustyfiles_glass::state(self.hwnd);
        if let GlassState::Failed(reason) = status {
            crate::log_warn!("RustyFiles HyperGlass unavailable: {reason}");
            self.detach();
            self.retry_at = Some(Instant::now() + Duration::from_secs(30));
            return true;
        }
        let running = status == GlassState::Running;
        let repaint = self.running != running;
        if repaint {
            crate::island::appearance::set_host_backdrop(HWND(self.hwnd as *mut _), !running);
            self.running = running;
        }
        if options.shape == Some([0.0; 4]) {
            return repaint;
        }
        running && self.tone.feed(rustyfiles_glass::backdrop_luma(self.hwnd), now_ms()) || repaint
    }

    pub fn running(&self) -> bool {
        self.running
    }

    pub fn animating(&self, motion: bool) -> bool {
        self.running && motion && !self.tone.settled(now_ms())
    }

    pub fn palette(&self, motion: bool) -> Palette {
        Palette(if motion { self.tone.mix(now_ms()) } else { f32::from(!self.tone.glass_dark()) })
    }

    pub fn stop(&mut self) {
        self.detach();
        self.retry_at = None;
        self.checked_at = None;
    }

    fn detach(&mut self) {
        if self.options.take().is_some() {
            rustyfiles_glass::detach(self.hwnd);
        }
        if self.running {
            crate::island::appearance::set_host_backdrop(HWND(self.hwnd as *mut _), true);
            self.running = false;
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.detach();
    }
}

#[derive(Clone, Copy)]
pub(super) struct Palette(f32);

impl Palette {
    fn ink(self, dark: f32, light: f32) -> f32 {
        dark + (light - dark) * self.0
    }

    pub fn text(self) -> windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
        let ink = self.ink(1.0, 0.102);
        rgba(ink, ink, ink, self.ink(0.94, 0.92))
    }

    pub fn secondary(self) -> windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
        self.plate(self.ink(0.70, 0.62))
    }

    pub fn plate(self, opacity: f32) -> windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
        let ink = self.ink(1.0, 0.0);
        rgba(ink, ink, ink, opacity)
    }

    pub fn running_dot(self, active: bool, opacity: f32) -> windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
        self.plate(opacity * if active { self.ink(0.95, 0.85) } else { self.ink(0.60, 0.50) })
    }

    pub fn fill(self, p: &Painter, panel: Rect, radius: f32, config: &DockSettings) -> windows::core::Result<()> {
        let opacity = if config.blur {
            (self.ink(0.72, 0.78) + config.blur_opacity - 0.58).clamp(0.0, 1.0)
        } else {
            config.opacity
        };
        let rg = self.ink(28.0, 245.0) / 255.0;
        let b = self.ink(30.0, 247.0) / 255.0;
        p.fill_round_rect(panel, radius, rgba(rg, rg, b, opacity))
    }
}
