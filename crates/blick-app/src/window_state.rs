//! Persisted main window geometry (display UUID, size, position, windowed/maximized/fullscreen)
//! restored cleanly on startup and clamped inside the target monitor's visible bounds.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use gpui::{App, Bounds, DisplayId, Pixels, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};
use tracing::warn;

const MIN_WINDOW_WIDTH: f32 = 680.0;
const MIN_WINDOW_HEIGHT: f32 = 440.0;
const MAX_WINDOW_DIM: f32 = 8192.0;
const DEFAULT_WINDOW_WIDTH: f32 = 1260.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 800.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SavedWindowMode {
    #[default]
    Windowed,
    Maximized,
    Fullscreen,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedWindowPlacement {
    #[serde(default)]
    pub display_uuid: Option<String>,
    #[serde(default)]
    pub mode: SavedWindowMode,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl SavedWindowPlacement {
    pub fn from_window_bounds(display_uuid: Option<String>, wb: WindowBounds) -> Self {
        let (mode, bounds) = match wb {
            WindowBounds::Windowed(b) => (SavedWindowMode::Windowed, b),
            WindowBounds::Maximized(b) => (SavedWindowMode::Maximized, b),
            WindowBounds::Fullscreen(b) => (SavedWindowMode::Fullscreen, b),
        };
        Self {
            display_uuid,
            mode,
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
        }
    }

    fn is_sane(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= MIN_WINDOW_WIDTH
            && self.height >= MIN_WINDOW_HEIGHT
            && self.width <= MAX_WINDOW_DIM
            && self.height <= MAX_WINDOW_DIM
    }
}

pub struct ResolvedPlacement {
    pub window_bounds: WindowBounds,
    pub display_id: Option<DisplayId>,
}

fn state_file_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("Blick").join("window_state.json"))
}

pub fn load_saved_placement() -> Option<SavedWindowPlacement> {
    let path = state_file_path()?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let text = fs::read_to_string(&path).ok()?;
    let parsed: SavedWindowPlacement = serde_json::from_str(&text).ok()?;
    parsed.is_sane().then_some(parsed)
}

pub fn save_window_placement(placement: &SavedWindowPlacement) {
    if !placement.is_sane() {
        return;
    }
    let Some(path) = state_file_path() else {
        return;
    };
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.file_type().is_symlink()
    {
        return;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    if let Err(err) = fs::create_dir_all(parent) {
        warn!(%err, "Failed creating config dir for window_state.json");
        return;
    }
    let Ok(json) = serde_json::to_vec_pretty(placement) else {
        return;
    };
    let tmp = parent.join(format!(".window_state.{}.tmp", uuid::Uuid::new_v4()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()?;
        Ok(())
    })();
    if write_res.is_ok() {
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

/// Resolve startup bounds & display from saved placement, clamping cleanly inside visible bounds.
pub fn resolve_startup_placement(cx: &App) -> ResolvedPlacement {
    let Some(saved) = load_saved_placement() else {
        let bounds = Bounds::centered(
            None,
            size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
            cx,
        );
        return ResolvedPlacement {
            window_bounds: WindowBounds::Windowed(bounds),
            display_id: None,
        };
    };

    let displays = cx.displays();
    let matched_display = saved.display_uuid.as_deref().and_then(|wanted| {
        displays.iter().find(|d| {
            d.uuid()
                .ok()
                .map(|u| u.to_string())
                .as_deref()
                == Some(wanted)
        })
    });
    let target_display = matched_display.or_else(|| cx.primary_display().as_ref().and_then(|p| {
        displays.iter().find(|d| d.id() == p.id())
    }));

    let display_id = target_display.map(|d| d.id());
    let clamped = if let Some(disp) = target_display {
        clamp_bounds_to_visible(saved.x, saved.y, saved.width, saved.height, disp.visible_bounds())
    } else {
        Bounds::new(
            point(px(saved.x), px(saved.y)),
            size(px(saved.width), px(saved.height)),
        )
    };

    let window_bounds = match saved.mode {
        SavedWindowMode::Windowed => WindowBounds::Windowed(clamped),
        SavedWindowMode::Maximized => WindowBounds::Maximized(clamped),
        SavedWindowMode::Fullscreen => WindowBounds::Fullscreen(clamped),
    };

    ResolvedPlacement {
        window_bounds,
        display_id,
    }
}

fn clamp_bounds_to_visible(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    visible: Bounds<Pixels>,
) -> Bounds<Pixels> {
    let vx = f32::from(visible.origin.x);
    let vy = f32::from(visible.origin.y);
    let vw = f32::from(visible.size.width).max(MIN_WINDOW_WIDTH);
    let vh = f32::from(visible.size.height).max(MIN_WINDOW_HEIGHT);

    let w = width.clamp(MIN_WINDOW_WIDTH, vw);
    let h = height.clamp(MIN_WINDOW_HEIGHT, vh);
    let cx = x.clamp(vx, (vx + vw - w).max(vx));
    let cy = y.clamp(vy, (vy + vh - h).max(vy));

    Bounds::new(point(px(cx), px(cy)), size(px(w), px(h)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_offscreen_window_into_visible_display_bounds() {
        let vis = Bounds::new(point(px(0.0), px(0.0)), size(px(1920.0), px(1040.0)));
        let b = clamp_bounds_to_visible(3000.0, -200.0, 2400.0, 1200.0, vis);
        assert_eq!(f32::from(b.origin.x), 0.0);
        assert_eq!(f32::from(b.origin.y), 0.0);
        assert_eq!(f32::from(b.size.width), 1920.0);
        assert_eq!(f32::from(b.size.height), 1040.0);
    }

    #[test]
    fn placement_roundtrips_json() {
        let p = SavedWindowPlacement {
            display_uuid: Some("abc-123".to_string()),
            mode: SavedWindowMode::Maximized,
            x: 100.0,
            y: 50.0,
            width: 1440.0,
            height: 900.0,
        };
        let json = serde_json::to_string(&p).unwrap();
        let parsed: SavedWindowPlacement = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, p);
        assert!(parsed.is_sane());
    }
}
