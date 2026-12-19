//! Remote desktop resolution and how it is shown in the Linux window.

use serde::{Deserialize, Serialize};

pub const PRESET_1080P: (u16, u16) = (1920, 1080);
pub const PRESET_1200P: (u16, u16) = (1920, 1200);
pub const PRESET_2K: (u16, u16) = (2560, 1440);
pub const PRESET_4K: (u16, u16) = (3840, 2160);
pub const PRESET_NATIVE: (u16, u16) = (3840, 2400);

pub const PRESETS: &[(&str, (u16, u16))] = &[
    ("1080p", PRESET_1080P),
    ("1920x1200", PRESET_1200P),
    ("2K", PRESET_2K),
    ("4K", PRESET_4K),
    ("Native 3840x2400", PRESET_NATIVE),
];

fn default_width() -> u16 {
    PRESET_1080P.0
}

fn default_height() -> u16 {
    PRESET_1080P.1
}

/// How the Windows session resolution relates to the Linux window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostResizeMode {
    /// Tell the remote PC to match the Linux content area size (default).
    #[default]
    MatchWindow,
    /// Keep a fixed resolution on the remote PC; scale only in Linux.
    Fixed,
}

/// When aspect ratios differ, how to fit the remote image in the content area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewAspect {
    /// Uniform scale with bars (letterbox / pillarbox).
    #[default]
    Letterbox,
    /// Stretch to fill the entire content area.
    Fill,
}

/// Network / encode quality hint advertised to Windows as RDP connection type.
///
/// There is no client-side Mbps encoder cap; these tiers map to IronRDP
/// `ConnectionType` values that steer Windows H.264 rate control.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPreset {
    /// Windows adapts after bandwidth detection (`Autodetect`).
    #[default]
    Auto,
    /// Highest quality hint for LAN / local use (`Lan`).
    Best,
    /// High-bandwidth broadband class (`BroadbandHigh`).
    High,
    /// Typical WAN / VPN class (`Wan`).
    Balanced,
    /// Conserve bandwidth (`BroadbandLow`).
    Low,
}

pub const QUALITY_PRESETS: &[(&str, QualityPreset)] = &[
    ("Auto", QualityPreset::Auto),
    ("Best", QualityPreset::Best),
    ("High", QualityPreset::High),
    ("Balanced", QualityPreset::Balanced),
    ("Low", QualityPreset::Low),
];

impl QualityPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Best => "Best",
            Self::High => "High",
            Self::Balanced => "Balanced",
            Self::Low => "Low",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplaySettings {
    pub width: u16,
    pub height: u16,
    #[serde(default)]
    pub host_resize: HostResizeMode,
    #[serde(default)]
    pub view_aspect: ViewAspect,
    #[serde(default)]
    pub quality: QualityPreset,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            width: default_width(),
            height: default_height(),
            host_resize: HostResizeMode::default(),
            view_aspect: ViewAspect::default(),
            quality: QualityPreset::default(),
        }
    }
}

impl DisplaySettings {
    pub fn clamped(self) -> Self {
        Self {
            width: self.width.clamp(640, 8192),
            height: self.height.clamp(480, 8192),
            ..self
        }
    }

    pub fn resolution(self) -> (u16, u16) {
        let s = self.clamped();
        (s.width, s.height)
    }

    pub fn set_preset(&mut self, preset: (u16, u16)) {
        self.width = preset.0;
        self.height = preset.1;
    }

    pub fn label(self) -> String {
        let (w, h) = self.resolution();
        let mode = match self.host_resize {
            HostResizeMode::MatchWindow => "window",
            HostResizeMode::Fixed => "fixed",
        };
        let aspect = match self.view_aspect {
            ViewAspect::Letterbox => "boxed",
            ViewAspect::Fill => "fill",
        };
        format!("{w} x {h} ({mode}, {aspect}, {})", self.quality.label())
    }
}

/// Region where the remote framebuffer is drawn inside the content area.
#[derive(Clone, Copy, Debug)]
pub struct Viewport {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Viewport {
    pub fn contains(self, x: f64, y: f64) -> bool {
        x >= f64::from(self.x)
            && y >= f64::from(self.y)
            && x < f64::from(self.x + self.w)
            && y < f64::from(self.y + self.h)
    }
}

pub fn viewport(
    content_x: i32,
    content_y: i32,
    content_w: i32,
    content_h: i32,
    session_w: u16,
    session_h: u16,
    display: DisplaySettings,
) -> Option<Viewport> {
    if content_w <= 0 || content_h <= 0 || session_w == 0 || session_h == 0 {
        return None;
    }
    let sw = i32::from(session_w);
    let sh = i32::from(session_h);
    if display.view_aspect == ViewAspect::Fill {
        return Some(Viewport {
            x: content_x,
            y: content_y,
            w: content_w,
            h: content_h,
        });
    }
    if display.host_resize == HostResizeMode::MatchWindow && sw == content_w && sh == content_h {
        return Some(Viewport {
            x: content_x,
            y: content_y,
            w: content_w,
            h: content_h,
        });
    }
    let scale_x = f64::from(content_w) / f64::from(sw);
    let scale_y = f64::from(content_h) / f64::from(sh);
    let scale = scale_x.min(scale_y);
    let dw = (f64::from(sw) * scale).round().max(1.0) as i32;
    let dh = (f64::from(sh) * scale).round().max(1.0) as i32;
    Some(Viewport {
        x: content_x + (content_w - dw) / 2,
        y: content_y + (content_h - dh) / 2,
        w: dw,
        h: dh,
    })
}

/// Map a window pointer position into remote desktop coordinates.
pub fn pointer_to_desktop(
    viewport: Viewport,
    session_w: u16,
    session_h: u16,
    x: f64,
    y: f64,
) -> Option<(u16, u16)> {
    if !viewport.contains(x, y) || session_w == 0 || session_h == 0 {
        return None;
    }
    let local_x = x - f64::from(viewport.x);
    let local_y = y - f64::from(viewport.y);
    let rx = (local_x / f64::from(viewport.w.max(1)) * f64::from(session_w))
        .clamp(0.0, f64::from(session_w.saturating_sub(1))) as u16;
    let ry = (local_y / f64::from(viewport.h.max(1)) * f64::from(session_h))
        .clamp(0.0, f64::from(session_h.saturating_sub(1))) as u16;
    Some((rx, ry))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_centers_when_aspect_differs() {
        let vp = viewport(0, 0, 1920, 1080, 1920, 1200, DisplaySettings {
            host_resize: HostResizeMode::Fixed,
            view_aspect: ViewAspect::Letterbox,
            ..Default::default()
        })
        .expect("viewport");
        assert_eq!(vp.w, 1728);
        assert_eq!(vp.h, 1080);
        assert_eq!(vp.x, 96);
        assert_eq!(vp.y, 0);
    }

    #[test]
    fn quality_defaults_to_auto_and_round_trips() {
        let defaults = DisplaySettings::default();
        assert_eq!(defaults.quality, QualityPreset::Auto);
        assert!(defaults.label().contains("Auto"));

        let legacy = serde_json::json!({
            "width": 2560,
            "height": 1440
        });
        let parsed: DisplaySettings = serde_json::from_value(legacy).expect("legacy display json");
        assert_eq!(parsed.quality, QualityPreset::Auto);
        assert_eq!(parsed.resolution(), (2560, 1440));

        let mut best = DisplaySettings::default();
        best.quality = QualityPreset::Best;
        let encoded = serde_json::to_value(best).expect("encode");
        assert_eq!(encoded["quality"], "best");
        let decoded: DisplaySettings = serde_json::from_value(encoded).expect("decode");
        assert_eq!(decoded.quality, QualityPreset::Best);
        assert!(decoded.label().contains("Best"));
    }
}