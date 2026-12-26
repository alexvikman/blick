//! Dedicated secondary GPUI window for Virtual Display #2 (`video2_port`).
//!
//! Shares the primary session's active `RfbSession` and `MediaDecodeWorker` (`display_index = 1`)
//! with zero duplicate RFB connections, mapping all pointer/scroll/pinch coordinates using
//! Display #2's virtual-desktop origin offset (`screens[1].x, screens[1].y`).

#[cfg(not(target_os = "macos"))]
use std::collections::HashMap;
#[cfg(not(target_os = "macos"))]
use std::sync::Arc;
use std::time::{Duration, Instant};

use blick_rfb::{
    RemoteScreen,
    apple_proto::{gesture_phase, scroll_phase},
};
#[cfg(not(target_os = "macos"))]
use gpui::{Corners, RenderImage};
use gpui::{
    App, Bounds, Context, CursorStyle, Element, ElementId, Entity, FocusHandle, Focusable,
    GlobalElementId, Hitbox, HitboxBehavior, KeyDownEvent, KeyUpEvent, LayoutId,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PinchEvent,
    Pixels, Point, ScrollDelta, ScrollEvent, SharedString, Style, Task, TouchPhase, WeakEntity,
    Window, WindowBounds, WindowControlArea, WindowOptions, div, fill, point, prelude::*, px,
    relative, size,
};
#[cfg(target_os = "macos")]
use objc2_core_foundation::CFRetained;
#[cfg(target_os = "macos")]
use objc2_core_video::CVPixelBuffer;

#[cfg(target_os = "macos")]
use crate::macos_surface::MetalSurface;
use crate::screen_view::ScreenView;
use crate::theme::Theme;

#[cfg(not(target_os = "macos"))]
struct SecondaryTileTexture {
    pixel_x: u32,
    pixel_y: u32,
    width: u32,
    height: u32,
    border: u32,
    image: Arc<RenderImage>,
}

/// Resolve Display #2's source rectangle `(x, y, width, height)` inside the remote Mac's
/// composite virtual framebuffer.
pub fn resolve_secondary_display_rect(
    screens: &[RemoteScreen],
    fb_width: u32,
    fb_height: u32,
) -> (f32, f32, f32, f32) {
    if let Some(s) = screens.get(1)
        && s.width > 0
        && s.height > 0
    {
        return (
            f32::from(s.x),
            f32::from(s.y),
            f32::from(s.width),
            f32::from(s.height),
        );
    }
    if fb_width == 0 || fb_height == 0 {
        return (0.0, 0.0, 1.0, 1.0);
    }
    // Fallback before DisplayLayout arrives: assume Display #2 sits on the right half if wide.
    if fb_width >= fb_height.saturating_mul(2) {
        let half = (fb_width / 2) as f32;
        (half, 0.0, (fb_width as f32 - half).max(1.0), fb_height as f32)
    } else {
        (0.0, 0.0, fb_width as f32, fb_height as f32)
    }
}

/// Map a local cursor point inside the Virtual Display #2 viewport to absolute remote
/// framebuffer coordinates using Display #2's virtual desktop origin offset.
pub fn map_secondary_viewport_point(
    pos: Point<Pixels>,
    viewport: Bounds<Pixels>,
    display_rect: (f32, f32, f32, f32),
    fb_width: u32,
    fb_height: u32,
) -> Option<(u16, u16)> {
    if fb_width == 0 || fb_height == 0 {
        return None;
    }
    let vw = f32::from(viewport.size.width);
    let vh = f32::from(viewport.size.height);
    if vw <= 1.0 || vh <= 1.0 {
        return None;
    }
    let rel_x = ((f32::from(pos.x) - f32::from(viewport.origin.x)) / vw).clamp(0.0, 1.0);
    let rel_y = ((f32::from(pos.y) - f32::from(viewport.origin.y)) / vh).clamp(0.0, 1.0);
    let (sx, sy, sw, sh) = display_rect;
    let rx = (sx + rel_x * (sw - 1.0).max(0.0))
        .clamp(0.0, fb_width.saturating_sub(1) as f32)
        .round() as u16;
    let ry = (sy + rel_y * (sh - 1.0).max(0.0))
        .clamp(0.0, fb_height.saturating_sub(1) as f32)
        .round() as u16;
    Some((rx, ry))
}

fn mouse_button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1 << 0,
        MouseButton::Middle => 1 << 1,
        MouseButton::Right => 1 << 2,
        MouseButton::Navigate(_) => 0,
    }
}

/// Dedicated GPUI view presenting Virtual Display #2 (`display_index = 1`) in its own window.
pub struct VirtualDisplayWindow {
    primary: WeakEntity<ScreenView>,
    focus_handle: FocusHandle,
    theme: Theme,
    desktop_name: String,
    viewport_bounds: Bounds<Pixels>,
    mouse_buttons: u8,
    last_pointer_sent: Instant,
    pending_pointer: Option<(u16, u16)>,
    _pointer_flush_task: Option<Task<()>>,
    macos_hotkey_owner_id: u64,
    win_hook_owner_id: u64,
    #[cfg(target_os = "macos")]
    metal_surface: MetalSurface,
    #[cfg(target_os = "macos")]
    last_rfb_gen: u64,
    #[cfg(not(target_os = "macos"))]
    gpu_tiles: HashMap<(u32, u32), SecondaryTileTexture>,
    #[cfg(not(target_os = "macos"))]
    last_sec_gen: u64,
    #[cfg(not(target_os = "macos"))]
    sec_fb_w: u32,
    #[cfg(not(target_os = "macos"))]
    sec_fb_h: u32,
}

impl Drop for VirtualDisplayWindow {
    fn drop(&mut self) {
        crate::macos_hotkeys::deactivate_if_owner(self.macos_hotkey_owner_id);
        crate::windows_keyboard_hook::deactivate_if_owner(self.win_hook_owner_id);
    }
}

impl Focusable for VirtualDisplayWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl VirtualDisplayWindow {
    pub fn open(
        primary: Entity<ScreenView>,
        desktop_name: String,
        theme: Theme,
        cx: &mut App,
    ) {
        let title = format!("Blick — {desktop_name} · Display 2");
        let bounds = Bounds::centered(None, size(px(1200.0), px(760.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(480.0), px(320.0))),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some(title.into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(13.0), px(10.0))),
            }),
            app_owns_titlebar_drag: true,
            focus: true,
            show: true,
            ..Default::default()
        };

        let weak = primary.downgrade();
        let weak_attach = primary.downgrade();
        let open_task = cx.open_window(options, move |window, cx| {
            let weak_for_release = weak.clone();
            let view = cx.new(|cx| {
                let focus_handle = cx.focus_handle();
                focus_handle.focus(window, cx);
                let macos_hotkey_owner_id = crate::macos_hotkeys::next_owner_id();
                let win_hook_owner_id = crate::windows_keyboard_hook::next_owner_id();

                cx.on_blur(&focus_handle, window, |this: &mut Self, _window, cx| {
                    crate::macos_hotkeys::deactivate_if_owner(this.macos_hotkey_owner_id);
                    crate::windows_keyboard_hook::deactivate_if_owner(this.win_hook_owner_id);
                    if let Some(primary) = this.primary.upgrade() {
                        primary.update(cx, |screen, _cx| screen.release_all_input());
                    }
                })
                .detach();

                cx.on_focus(&focus_handle, window, |this: &mut Self, window, cx| {
                    this.sync_key_capture(window, cx);
                })
                .detach();

                cx.observe_window_activation(window, |this: &mut Self, window, cx| {
                    if window.is_window_active() {
                        this.sync_key_capture(window, cx);
                    } else {
                        crate::macos_hotkeys::deactivate_if_owner(this.macos_hotkey_owner_id);
                        crate::windows_keyboard_hook::deactivate_if_owner(this.win_hook_owner_id);
                        if let Some(primary) = this.primary.upgrade() {
                            primary.update(cx, |screen, _cx| screen.release_all_input());
                        }
                    }
                })
                .detach();

                Self {
                    primary: weak.clone(),
                    focus_handle,
                    theme: theme.clone(),
                    desktop_name: desktop_name.clone(),
                    viewport_bounds: Bounds::default(),
                    mouse_buttons: 0,
                    last_pointer_sent: Instant::now() - Duration::from_secs(1),
                    pending_pointer: None,
                    _pointer_flush_task: None,
                    macos_hotkey_owner_id,
                    win_hook_owner_id,
                    #[cfg(target_os = "macos")]
                    metal_surface: MetalSurface::new(),
                    #[cfg(target_os = "macos")]
                    last_rfb_gen: 0,
                    #[cfg(not(target_os = "macos"))]
                    gpu_tiles: HashMap::new(),
                    #[cfg(not(target_os = "macos"))]
                    last_sec_gen: u64::MAX,
                    #[cfg(not(target_os = "macos"))]
                    sec_fb_w: 0,
                    #[cfg(not(target_os = "macos"))]
                    sec_fb_h: 0,
                }
            });
            let view_for_close = view.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                #[cfg(not(target_os = "macos"))]
                if let Some(v) = view_for_close.upgrade() {
                    v.update(cx, |this, _cx| {
                        crate::macos_hotkeys::deactivate_if_owner(this.macos_hotkey_owner_id);
                        crate::windows_keyboard_hook::deactivate_if_owner(this.win_hook_owner_id);
                        for (_, tile) in this.gpu_tiles.drain() {
                            let _ = window.drop_image(tile.image);
                        }
                    });
                }
                #[cfg(target_os = "macos")]
                {
                    let _ = window;
                    if let Some(v) = view_for_close.upgrade() {
                        v.update(cx, |this, _cx| {
                            crate::macos_hotkeys::deactivate_if_owner(this.macos_hotkey_owner_id);
                            crate::windows_keyboard_hook::deactivate_if_owner(
                                this.win_hook_owner_id,
                            );
                        });
                    }
                }
                if let Some(primary) = weak_for_release.upgrade() {
                    primary.update(cx, |screen, _cx| {
                        screen.on_secondary_window_closed();
                    });
                }
                true
            });
            view
        });
        cx.spawn(async move |cx| {
            if let Ok(handle) = open_task.await {
                cx.update(|cx| {
                    if let Some(primary) = weak_attach.upgrade() {
                        primary.update(cx, |screen, cx| {
                            screen.attach_secondary_window(handle, cx);
                        });
                    }
                });
            }
        })
        .detach();
    }

    fn sync_key_capture(&self, window: &Window, cx: &App) {
        if let Some(primary) = self.primary.upgrade() {
            let focused = self.focus_handle.is_focused(window);
            primary.read(cx).sync_secondary_key_capture(
                self.macos_hotkey_owner_id,
                self.win_hook_owner_id,
                window,
                focused,
            );
        } else {
            crate::macos_hotkeys::deactivate_if_owner(self.macos_hotkey_owner_id);
            crate::windows_keyboard_hook::deactivate_if_owner(self.win_hook_owner_id);
        }
    }

    pub fn mark_frame_ready(&mut self, cx: &mut Context<Self>) {
        if let Some(primary) = self.primary.upgrade() {
            let name = primary.read(cx).desktop_name_snapshot();
            if name != self.desktop_name {
                self.desktop_name = name;
            }
        }
        cx.notify();
    }

    fn map_point(&self, pos: Point<Pixels>, allow_outside: bool, cx: &App) -> Option<(u16, u16)> {
        if !allow_outside && !self.viewport_bounds.contains(&pos) {
            return None;
        }
        let primary = self.primary.upgrade()?;
        let (fb_w, fb_h, screens, _, _) = primary.read(cx).secondary_display_info();
        let rect = resolve_secondary_display_rect(&screens, fb_w, fb_h);
        map_secondary_viewport_point(pos, self.viewport_bounds, rect, fb_w, fb_h)
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const POINTER_INTERVAL: Duration = Duration::from_millis(8);
        let Some((rx, ry)) = self.map_point(event.position, self.mouse_buttons != 0, cx) else {
            self.pending_pointer = None;
            self._pointer_flush_task = None;
            return;
        };
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_pointer_sent);
        if elapsed >= POINTER_INTERVAL {
            self.pending_pointer = None;
            self._pointer_flush_task = None;
            if let Some(primary) = self.primary.upgrade() {
                self.last_pointer_sent = now;
                let buttons = self.mouse_buttons;
                primary.update(cx, |screen, _cx| {
                    screen.forward_secondary_pointer(rx, ry, buttons);
                });
            }
        } else {
            self.pending_pointer = Some((rx, ry));
            if self._pointer_flush_task.is_none() {
                let remaining = POINTER_INTERVAL - elapsed;
                self._pointer_flush_task = Some(cx.spawn(async move |weak, cx| {
                    cx.background_executor().timer(remaining).await;
                    cx.update(|cx| {
                        if let Some(entity) = weak.upgrade() {
                            entity.update(cx, |this, cx| {
                                this._pointer_flush_task = None;
                                if let Some((fx, fy)) = this.pending_pointer.take()
                                    && let Some(primary) = this.primary.upgrade()
                                {
                                    this.last_pointer_sent = Instant::now();
                                    let buttons = this.mouse_buttons;
                                    primary.update(cx, |screen, _cx| {
                                        screen.forward_secondary_pointer(fx, fy, buttons);
                                    });
                                }
                            });
                        }
                    });
                }));
            }
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        let Some((rx, ry)) = self.map_point(event.position, false, cx) else {
            return;
        };
        self.pending_pointer = None;
        self._pointer_flush_task = None;
        let bit = mouse_button_bit(event.button);
        self.mouse_buttons |= bit;
        if let Some(primary) = self.primary.upgrade() {
            self.last_pointer_sent = Instant::now();
            let buttons = self.mouse_buttons;
            primary.update(cx, |screen, _cx| {
                screen.forward_secondary_pointer(rx, ry, buttons);
            });
        }
    }

    fn on_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_pointer = None;
        self._pointer_flush_task = None;
        let bit = mouse_button_bit(event.button);
        if (self.mouse_buttons & bit) == 0 {
            return;
        }
        self.mouse_buttons &= !bit;
        let Some((rx, ry)) = self.map_point(event.position, true, cx) else {
            return;
        };
        if let Some(primary) = self.primary.upgrade() {
            self.last_pointer_sent = Instant::now();
            let buttons = self.mouse_buttons;
            primary.update(cx, |screen, _cx| {
                screen.forward_secondary_pointer(rx, ry, buttons);
            });
        }
    }

    fn on_scroll(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((rx, ry)) = self.map_point(event.position, false, cx) else {
            return;
        };
        let (dx_pts, dy_pts, continuous) = match event.delta {
            ScrollDelta::Pixels(p) => (
                f32::from(p.x).round() as i32,
                f32::from(p.y).round() as i32,
                true,
            ),
            ScrollDelta::Lines(l) => (
                (l.x * 24.0).round() as i32,
                (l.y * 24.0).round() as i32,
                false,
            ),
        };
        let phase = if continuous {
            match event.touch_phase {
                TouchPhase::Started => scroll_phase::BEGAN,
                TouchPhase::Moved => scroll_phase::CHANGED,
                TouchPhase::Ended => scroll_phase::ENDED,
                TouchPhase::Cancelled => scroll_phase::CANCELLED,
            }
        } else {
            scroll_phase::NONE
        };
        if (dx_pts != 0 || dy_pts != 0 || phase != scroll_phase::NONE)
            && let Some(primary) = self.primary.upgrade()
        {
            primary.update(cx, |screen, _cx| {
                screen.forward_secondary_scroll(dx_pts, dy_pts, rx, ry, continuous, phase);
            });
        }
    }

    fn on_pinch(
        &mut self,
        event: &PinchEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((rx, ry)) = self.map_point(event.position, false, cx) else {
            return;
        };
        let phase = match event.phase {
            TouchPhase::Started => gesture_phase::BEGAN,
            TouchPhase::Moved => gesture_phase::CHANGED,
            TouchPhase::Ended => gesture_phase::ENDED,
            TouchPhase::Cancelled => gesture_phase::CANCELLED,
        };
        if let Some(primary) = self.primary.upgrade() {
            primary.update(cx, |screen, _cx| {
                screen.forward_secondary_pinch(f64::from(event.delta), rx, ry, phase);
            });
            cx.stop_propagation();
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(primary) = self.primary.upgrade() {
            primary.update(cx, |screen, cx| {
                screen.forward_secondary_key_down(event, window, cx);
            });
            cx.stop_propagation();
        }
    }

    fn on_key_up(&mut self, event: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(primary) = self.primary.upgrade() {
            primary.update(cx, |screen, cx| {
                screen.forward_secondary_key_up(event, window, cx);
            });
            cx.stop_propagation();
        }
    }

    fn on_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(primary) = self.primary.upgrade() {
            primary.update(cx, |screen, cx| {
                screen.forward_secondary_modifiers(event, window, cx);
            });
        }
    }
}

impl Render for VirtualDisplayWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_key_capture(window, cx);
        let theme = &self.theme;
        let is_fullscreen = window.is_fullscreen();
        let left_inset = if cfg!(target_os = "macos") && !is_fullscreen {
            px(76.0)
        } else {
            px(12.0)
        };
        let title = format!("{} · Virtual Display 2", self.desktop_name);

        div()
            .id("vd2-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.canvas_bg)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_key_up(cx.listener(Self::on_key_up))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
            .when(!is_fullscreen, |el| {
                el.child(
                    div()
                        .id("vd2-titlebar")
                        .h(px(34.0))
                        .w_full()
                        .pl(left_inset)
                        .pr(px(12.0))
                        .bg(theme.chrome_bg)
                        .border_b_1()
                        .border_color(theme.border_subtle)
                        .flex()
                        .items_center()
                        .justify_between()
                        .window_control_area(WindowControlArea::Drag)
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.text_primary)
                                .child(SharedString::from(title)),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("Shared RFB Session"),
                        ),
                )
            })
            .child(
                div()
                    .id("vd2-canvas-wrap")
                    .relative()
                    .flex_1()
                    .size_full()
                    .overflow_hidden()
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
                    .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
                    .on_scroll(cx.listener(Self::on_scroll))
                    .on_pinch(cx.listener(Self::on_pinch))
                    .child(VirtualDisplayCanvasElement { view: cx.entity() }),
            )
    }
}

struct VirtualDisplayCanvasElement {
    view: Entity<VirtualDisplayWindow>,
}

struct VirtualDisplayCanvasPrepaint {
    #[cfg(target_os = "macos")]
    viewport: Bounds<Pixels>,
    hitbox: Hitbox,
    cursor_style: CursorStyle,
    #[cfg(target_os = "macos")]
    surface: Option<CFRetained<CVPixelBuffer>>,
    #[cfg(not(target_os = "macos"))]
    tiles: Vec<(Bounds<Pixels>, Bounds<Pixels>, Arc<RenderImage>)>,
    bg_color: gpui::Hsla,
}

impl Element for VirtualDisplayCanvasElement {
    type RequestLayoutState = ();
    type PrepaintState = VirtualDisplayCanvasPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.view.update(cx, |this, cx| {
            let primary_opt = this.primary.upgrade();
            let (fb_w, fb_h, screens, _hp_active, cursor_style) = primary_opt
                .as_ref()
                .map(|p| p.read(cx).secondary_display_info())
                .unwrap_or((0, 0, Vec::new(), false, CursorStyle::Arrow));
            let (_sx, _sy, sw, sh) = resolve_secondary_display_rect(&screens, fb_w, fb_h);

            #[cfg(target_os = "macos")]
            let surface = {
                let hp_surf = primary_opt
                    .as_ref()
                    .and_then(|p| p.read(cx).secondary_hp_surface());
                if hp_surf.is_some() {
                    hp_surf
                } else if let Some(ref primary) = primary_opt
                    && let Some(session) = primary.read(cx).session_ref()
                    && fb_w > 1
                    && fb_h > 1
                {
                    let gen_now = session.generation();
                    if gen_now != this.last_rfb_gen {
                        this.last_rfb_gen = gen_now;
                        this.metal_surface.update_from_session(
                            session,
                            _sx as u32,
                            _sy as u32,
                            sw as u32,
                            sh as u32,
                        );
                    }
                    this.metal_surface.current()
                } else {
                    None
                }
            };

            #[cfg(target_os = "windows")]
            if let Some(ref primary) = primary_opt {
                let cur_gen = primary.read(cx).secondary_generation();
                if cur_gen != 0 && cur_gen != this.last_sec_gen {
                    this.last_sec_gen = cur_gen;
                    if let Some(delta) = primary.read(cx).pull_secondary_delta() {
                        if delta.resized {
                            for (_, old) in this.gpu_tiles.drain() {
                                let _ = window.drop_image(old.image);
                            }
                            this.sec_fb_w = delta.fb_width;
                            this.sec_fb_h = delta.fb_height;
                        }
                        for tile in delta.dirty_tiles {
                            let padded_w = tile.width + tile.border * 2;
                            let padded_h = tile.height + tile.border * 2;
                            if let Some(buf) =
                                image::RgbaImage::from_raw(padded_w, padded_h, tile.bgra)
                            {
                                let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                                if let Some(old) = this.gpu_tiles.insert(
                                    (tile.tile_x, tile.tile_y),
                                    SecondaryTileTexture {
                                        pixel_x: tile.pixel_x,
                                        pixel_y: tile.pixel_y,
                                        width: tile.width,
                                        height: tile.height,
                                        border: tile.border,
                                        image: img,
                                    },
                                ) {
                                    let _ = window.drop_image(old.image);
                                }
                            }
                        }
                    }
                }
            }

            #[cfg(target_os = "macos")]
            let (src_w, src_h) = (sw.max(1.0), sh.max(1.0));
            #[cfg(not(target_os = "macos"))]
            let (src_w, src_h) = if this.sec_fb_w > 1 && this.sec_fb_h > 1 {
                (this.sec_fb_w as f32, this.sec_fb_h as f32)
            } else {
                (sw.max(1.0), sh.max(1.0))
            };

            let avail_w = f32::from(bounds.size.width).max(1.0);
            let avail_h = f32::from(bounds.size.height).max(1.0);
            let scale = (avail_w / src_w).min(avail_h / src_h).max(0.05);
            let draw_w = src_w * scale;
            let draw_h = src_h * scale;
            let off_x = f32::from(bounds.origin.x) + ((avail_w - draw_w) * 0.5).max(0.0);
            let off_y = f32::from(bounds.origin.y) + ((avail_h - draw_h) * 0.5).max(0.0);
            let viewport = Bounds {
                origin: point(px(off_x), px(off_y)),
                size: size(px(draw_w), px(draw_h)),
            };
            this.viewport_bounds = viewport;
            let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);

            #[cfg(not(target_os = "macos"))]
            let tiles = {
                let sf = window.scale_factor().max(1.0);
                let visible_clip = viewport.intersect(&bounds);
                let mut tiles = Vec::with_capacity(this.gpu_tiles.len());
                for tile in this.gpu_tiles.values() {
                    let x0 = ((off_x + (tile.pixel_x as f32) * scale) * sf).round() / sf;
                    let y0 = ((off_y + (tile.pixel_y as f32) * scale) * sf).round() / sf;
                    let x1 =
                        ((off_x + ((tile.pixel_x + tile.width) as f32) * scale) * sf).round() / sf;
                    let y1 =
                        ((off_y + ((tile.pixel_y + tile.height) as f32) * scale) * sf).round() / sf;
                    let tw = (x1 - x0).max(0.0);
                    let th = (y1 - y0).max(0.0);
                    let tile_bounds = Bounds::new(point(px(x0), px(y0)), size(px(tw), px(th)));
                    let tile_clip = tile_bounds.intersect(&visible_clip);
                    if tile_clip.size.width <= px(0.0) || tile_clip.size.height <= px(0.0) {
                        continue;
                    }
                    let pad = (tile.border as f32) * scale;
                    let image_bounds = Bounds::new(
                        point(px(x0 - pad), px(y0 - pad)),
                        size(px(tw + 2.0 * pad), px(th + 2.0 * pad)),
                    );
                    tiles.push((tile_clip, image_bounds, Arc::clone(&tile.image)));
                }
                tiles
            };

            VirtualDisplayCanvasPrepaint {
                #[cfg(target_os = "macos")]
                viewport,
                hitbox,
                cursor_style,
                #[cfg(target_os = "macos")]
                surface,
                #[cfg(not(target_os = "macos"))]
                tiles,
                bg_color: this.theme.canvas_bg,
            }
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        window.set_cursor_style(prepaint.cursor_style, &prepaint.hitbox);
        window.paint_quad(fill(bounds, prepaint.bg_color));

        #[cfg(target_os = "macos")]
        if let Some(ref surface) = prepaint.surface
            && crate::macos_video_decoder::is_sdr_nv12_full_range(surface)
        {
            window.paint_surface(prepaint.viewport, surface.clone());
        }

        #[cfg(not(target_os = "macos"))]
        for (tile_clip, image_bounds, img) in &prepaint.tiles {
            let _ = window.paint_image(
                *tile_clip,
                *image_bounds,
                Corners::default(),
                Arc::clone(img),
                0,
                false,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: u32, x: u16, y: u16, width: u16, height: u16) -> RemoteScreen {
        RemoteScreen {
            id,
            x,
            y,
            width,
            height,
            flags: 0,
        }
    }

    #[test]
    fn maps_horizontal_and_vertical_and_asymmetric_dual_display_offsets() {
        let vp = Bounds {
            origin: point(px(10.0), px(20.0)),
            size: size(px(1000.0), px(500.0)),
        };

        // Horizontal dual 1920x1080 side-by-side: Display 2 starts at x = 1920.
        let horiz = vec![
            screen(1, 0, 0, 1920, 1080),
            screen(2, 1920, 0, 1920, 1080),
        ];
        let rect = resolve_secondary_display_rect(&horiz, 3840, 1080);
        assert_eq!(rect, (1920.0, 0.0, 1920.0, 1080.0));
        assert_eq!(
            map_secondary_viewport_point(point(px(10.0), px(20.0)), vp, rect, 3840, 1080),
            Some((1920, 0))
        );
        assert_eq!(
            map_secondary_viewport_point(point(px(1010.0), px(520.0)), vp, rect, 3840, 1080),
            Some((3839, 1079))
        );

        // Vertical stacked displays: Display 2 starts at y = 1080.
        let vert = vec![
            screen(1, 0, 0, 1920, 1080),
            screen(2, 0, 1080, 1920, 1080),
        ];
        let vrect = resolve_secondary_display_rect(&vert, 1920, 2160);
        assert_eq!(
            map_secondary_viewport_point(point(px(510.0), px(270.0)), vp, vrect, 1920, 2160),
            Some((960, 1620))
        );

        // Asymmetric Retina + FHD display with out-of-bounds clamping.
        let asym = vec![
            screen(1, 0, 0, 2880, 1800),
            screen(2, 2880, 360, 1920, 1080),
        ];
        let arect = resolve_secondary_display_rect(&asym, 4800, 1800);
        assert_eq!(
            map_secondary_viewport_point(point(px(-50.0), px(-50.0)), vp, arect, 4800, 1800),
            Some((2880, 360))
        );
        assert_eq!(
            map_secondary_viewport_point(point(px(9999.0), px(9999.0)), vp, arect, 4800, 1800),
            Some((4799, 1439))
        );

        // Fallback when DisplayLayout has not arrived yet on a wide dual framebuffer.
        let fallback = resolve_secondary_display_rect(&[], 3840, 1080);
        assert_eq!(fallback, (1920.0, 0.0, 1920.0, 1080.0));
    }
}
