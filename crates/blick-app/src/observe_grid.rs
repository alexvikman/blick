//! Live multi-Mac Observe Grid (low-bandwidth read-only thumbnails with 1-click Take Control).

use std::collections::HashMap;
use std::sync::Arc;

use blick_rfb::{ConnectionConfig, QualityProfile, RfbEvent, RfbSession};
use blick_vault::MacHost;
use gpui::{
    App, Bounds, Context, Corners, Element, ElementId, Entity, EventEmitter, GlobalElementId,
    LayoutId, Pixels, RenderImage, SharedString, Style, Task, Window, div, fill, point, prelude::*,
    px, relative, size,
};
use uuid::Uuid;

use crate::theme::Theme;

/// Events emitted from [`ObserveGridView`] to [`Workspace`].
#[derive(Debug, Clone)]
pub enum ObserveGridEvent {
    TakeControl { host_id: Uuid, pop_out: bool },
    WakeHost(Uuid),
}

struct ThumbTexture {
    generation: u64,
    width: u32,
    height: u32,
    image: Arc<RenderImage>,
}

struct ObservedSlot {
    host: MacHost,
    session: Option<RfbSession>,
    _task: Option<Task<()>>,
    status: String,
    connected: bool,
    error: Option<String>,
    fps: u32,
    resolution: (u32, u32),
    thumb: Option<ThumbTexture>,
}

/// Live Observe Grid hosting throttled read-only sessions for pinned (or all) saved Macs.
pub struct ObserveGridView {
    theme: Theme,
    hosts: Vec<MacHost>,
    slots: HashMap<Uuid, ObservedSlot>,
    running: bool,
    include_all_saved: bool,
}

impl EventEmitter<ObserveGridEvent> for ObserveGridView {}

impl ObserveGridView {
    pub fn new(hosts: Vec<MacHost>, theme: Theme, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            theme,
            hosts: Vec::new(),
            slots: HashMap::new(),
            running: true,
            include_all_saved: false,
        };
        view.sync_hosts(hosts, cx);
        view
    }

    pub fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }

    pub fn sync_hosts(&mut self, hosts: Vec<MacHost>, cx: &mut Context<Self>) {
        self.hosts = hosts;
        let target_ids: Vec<Uuid> = self
            .visible_hosts()
            .iter()
            .map(|h| h.id)
            .collect();

        // Disconnect any slots no longer in target set
        let stale: Vec<Uuid> = self
            .slots
            .keys()
            .copied()
            .filter(|id| !target_ids.contains(id))
            .collect();
        for id in stale {
            if let Some(mut slot) = self.slots.remove(&id)
                && let Some(s) = slot.session.take()
            {
                s.disconnect();
            }
        }

        for host in self.visible_hosts() {
            let id = host.id;
            if let Some(slot) = self.slots.get_mut(&id) {
                slot.host = host;
            } else {
                self.slots.insert(
                    id,
                    ObservedSlot {
                        host,
                        session: None,
                        _task: None,
                        status: "Idle".to_string(),
                        connected: false,
                        error: None,
                        fps: 0,
                        resolution: (0, 0),
                        thumb: None,
                    },
                );
            }
        }

        if self.running {
            self.start_all(cx);
        }
        cx.notify();
    }

    fn visible_hosts(&self) -> Vec<MacHost> {
        if self.include_all_saved {
            self.hosts.clone()
        } else {
            let pinned: Vec<MacHost> = self
                .hosts
                .iter()
                .filter(|h| h.pinned_observe)
                .cloned()
                .collect();
            if pinned.is_empty() {
                self.hosts.iter().take(6).cloned().collect()
            } else {
                pinned
            }
        }
    }

    pub fn start_all(&mut self, cx: &mut Context<Self>) {
        self.running = true;
        let ids: Vec<Uuid> = self.slots.keys().copied().collect();
        for id in ids {
            self.connect_slot(id, cx);
        }
        cx.notify();
    }

    pub fn pause_all(&mut self, cx: &mut Context<Self>) {
        self.running = false;
        for slot in self.slots.values_mut() {
            if let Some(s) = slot.session.take() {
                s.disconnect();
            }
            slot._task = None;
            slot.connected = false;
            slot.status = "Paused".to_string();
        }
        cx.notify();
    }

    /// Release all GPU thumbnail textures cleanly from the window sprite atlas.
    pub fn release_gpu_textures(&mut self, window: &mut Window) {
        for slot in self.slots.values_mut() {
            if let Some(t) = slot.thumb.take() {
                let _ = window.drop_image(t.image);
            }
            if let Some(s) = slot.session.take() {
                s.disconnect();
            }
            slot._task = None;
        }
    }

    fn connect_slot(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(slot) = self.slots.get_mut(&id) else {
            return;
        };
        if slot.session.is_some() {
            return;
        }
        let mut cfg = ConnectionConfig::new(
            slot.host.hostname.clone(),
            slot.host.port,
            slot.host.username.clone(),
            slot.host.password.clone(),
        );
        cfg.quality = QualityProfile::LowBandwidth;
        cfg.observe_only = true;
        cfg.ask_for_permission = slot.host.ask_for_permission;
        cfg.expected_rsa_fingerprint = slot.host.rsa_host_fingerprint.clone();
        if slot.host.ask_for_permission {
            cfg.requester_name = slot.host.username.clone();
        }

        let (session, mut rx) = RfbSession::connect(cfg);
        slot.session = Some(session);
        slot.status = "Connecting…".to_string();
        slot.error = None;
        slot.connected = false;

        let task = cx.spawn(async move |weak, cx| {
            while let Some(ev) = rx.recv().await {
                let keep = cx.update(|cx| {
                    let Some(entity) = weak.upgrade() else {
                        return false;
                    };
                    entity.update(cx, |this, cx| {
                        this.handle_slot_event(id, ev, cx);
                    });
                    true
                });
                if !keep {
                    break;
                }
            }
        });
        slot._task = Some(task);
    }

    fn handle_slot_event(&mut self, id: Uuid, ev: RfbEvent, cx: &mut Context<Self>) {
        let Some(slot) = self.slots.get_mut(&id) else {
            return;
        };
        match ev {
            RfbEvent::Status(s) => {
                slot.status = s;
                cx.notify();
            }
            RfbEvent::Connected { width, height, .. } => {
                slot.connected = true;
                slot.error = None;
                slot.status = "Live".to_string();
                slot.resolution = (width, height);
                cx.notify();
            }
            RfbEvent::DesktopResized { width, height } => {
                slot.resolution = (width, height);
                cx.notify();
            }
            RfbEvent::FrameUpdated => {
                cx.notify();
            }
            RfbEvent::Stats(st) => {
                slot.fps = st.fps;
                cx.notify();
            }
            RfbEvent::HostKeyMismatch { .. } => {
                slot.connected = false;
                slot.session = None;
                slot.status = "Key Changed".to_string();
                slot.error = Some("RSA host key changed — open session to verify.".to_string());
                cx.notify();
            }
            RfbEvent::Error(err) => {
                slot.connected = false;
                slot.session = None;
                slot.status = "Offline".to_string();
                slot.error = Some(err);
                cx.notify();
            }
            RfbEvent::Disconnected => {
                slot.connected = false;
                slot.session = None;
                if slot.error.is_none() {
                    slot.status = "Disconnected".to_string();
                }
                cx.notify();
            }
            RfbEvent::ScreensChanged(_)
            | RfbEvent::DisplayModeChanged { .. }
            | RfbEvent::KeyboardInputSourceChanged { .. }
            | RfbEvent::ClipboardText(_)
            | RfbEvent::ClipboardImagePng(_)
            | RfbEvent::FileTransferProgress { .. }
            | RfbEvent::FileTransferCompleted { .. }
            | RfbEvent::RemoteDragReceived(_)
            | RfbEvent::RemoteDropDestination { .. }
            | RfbEvent::Bell
            | RfbEvent::MediaStreamActive { .. }
            | RfbEvent::MediaVideoFrame(_)
            | RfbEvent::MediaAudioFrame(_)
            | RfbEvent::MediaStreamFallback(_) => {}
        }
    }
}

impl Render for ObserveGridView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let entity = cx.entity().clone();
        let ordered_hosts = self.visible_hosts();

        div()
            .id("observe-grid-root")
            .size_full()
            .bg(theme.surface_bg)
            .p(px(24.0))
            .flex()
            .flex_col()
            .gap(px(18.0))
            .overflow_hidden()
            // Top bar
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(18.0))
                                    .text_color(theme.text_primary)
                                    .child("Live Observe Grid"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child("Monitor multiple Macs simultaneously in low-bandwidth read-only mode. Click any preview to take control."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("obs-scope-toggle")
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .rounded(px(7.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_size(px(12.0))
                                    .text_color(theme.text_secondary)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.include_all_saved = !this.include_all_saved;
                                        let all = this.hosts.clone();
                                        this.sync_hosts(all, cx);
                                    }))
                                    .child(if self.include_all_saved {
                                        "Showing: All Saved Macs"
                                    } else {
                                        "Showing: Pinned Macs"
                                    }),
                            )
                            .child(
                                div()
                                    .id("obs-run-toggle")
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .rounded(px(7.0))
                                    .bg(if self.running {
                                        theme.accent_soft
                                    } else {
                                        theme.accent
                                    })
                                    .border_1()
                                    .border_color(theme.accent)
                                    .text_size(px(12.0))
                                    .text_color(if self.running {
                                        theme.accent
                                    } else {
                                        theme.accent_fg
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.running {
                                            this.pause_all(cx);
                                        } else {
                                            this.start_all(cx);
                                        }
                                    }))
                                    .child(if self.running { "Pause All" } else { "Start Live" }),
                            ),
                    ),
            )
            // Grid body
            .child(if ordered_hosts.is_empty() {
                div()
                    .p(px(24.0))
                    .rounded(px(12.0))
                    .bg(theme.card_bg)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(px(13.0))
                    .text_color(theme.text_muted)
                    .child("Unlock your encrypted vault and save Macs (or pin Macs for Observe) to monitor them live here.")
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(14.0))
                    .children(ordered_hosts.into_iter().map(|host| {
                        let id = host.id;
                        let id_u64 = id.as_u128() as u64;
                        let has_mac = host
                            .mac_address
                            .as_deref()
                            .is_some_and(|m| !m.trim().is_empty());
                        let (connected, status, fps, err_text) = self
                            .slots
                            .get(&id)
                            .map(|s| (s.connected, s.status.clone(), s.fps, s.error.clone()))
                            .unwrap_or((false, "Idle".to_string(), 0, None));
                        let dot_color = if connected {
                            theme.status_connected
                        } else if err_text.is_some() {
                            theme.status_error
                        } else {
                            theme.status_connecting
                        };
                        let meta = if connected {
                            format!("{status} · {fps} fps")
                        } else {
                            status
                        };

                        div()
                            .id(("obs-card", id_u64))
                            .w(px(340.0))
                            .rounded(px(12.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            // Live thumbnail preview (click to take control)
                            .child(
                                div()
                                    .id(("obs-preview", id_u64))
                                    .w_full()
                                    .h(px(192.0))
                                    .bg(theme.canvas_bg)
                                    .relative()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(ObserveGridEvent::TakeControl {
                                            host_id: id,
                                            pop_out: false,
                                        });
                                    }))
                                    .child(ObservePreviewElement {
                                        view: entity.clone(),
                                        host_id: id,
                                    })
                                    .when_some(err_text, |el, err| {
                                        el.child(
                                            div()
                                                .absolute()
                                                .inset_0()
                                                .p(px(12.0))
                                                .bg(theme.overlay_backdrop)
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(11.0))
                                                .text_color(theme.text_secondary)
                                                .child(SharedString::from(err)),
                                        )
                                    }),
                            )
                            // Card footer
                            .child(
                                div()
                                    .p(px(10.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(7.0))
                                            .child(
                                                div()
                                                    .w(px(7.0))
                                                    .h(px(7.0))
                                                    .rounded_full()
                                                    .bg(dot_color),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .child(
                                                        div()
                                                            .text_size(px(12.0))
                                                            .text_color(theme.text_primary)
                                                            .child(SharedString::from(
                                                                host.name.clone(),
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(theme.text_muted)
                                                            .child(SharedString::from(meta)),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(5.0))
                                            .when(has_mac, |el| {
                                                el.child(
                                                    div()
                                                        .id(("obs-wake", id_u64))
                                                        .px(px(7.0))
                                                        .py(px(3.0))
                                                        .rounded(px(5.0))
                                                        .bg(theme.tab_hover_bg)
                                                        .text_size(px(10.0))
                                                        .text_color(theme.text_secondary)
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(
                                                            move |_, _, _, cx| {
                                                                cx.emit(
                                                                    ObserveGridEvent::WakeHost(id),
                                                                );
                                                            },
                                                        ))
                                                        .child("Wake"),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id(("obs-pop", id_u64))
                                                    .px(px(7.0))
                                                    .py(px(3.0))
                                                    .rounded(px(5.0))
                                                    .bg(theme.tab_hover_bg)
                                                    .text_size(px(10.0))
                                                    .text_color(theme.text_secondary)
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                        cx.emit(ObserveGridEvent::TakeControl {
                                                            host_id: id,
                                                            pop_out: true,
                                                        });
                                                    }))
                                                    .child("Window"),
                                            )
                                            .child(
                                                div()
                                                    .id(("obs-ctrl", id_u64))
                                                    .px(px(8.0))
                                                    .py(px(3.0))
                                                    .rounded(px(5.0))
                                                    .bg(theme.accent)
                                                    .text_size(px(10.0))
                                                    .text_color(theme.accent_fg)
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                        cx.emit(ObserveGridEvent::TakeControl {
                                                            host_id: id,
                                                            pop_out: false,
                                                        });
                                                    }))
                                                    .child("Control"),
                                            ),
                                    ),
                            )
                    }))
                    .into_any_element()
            })
    }
}

/// Custom GPUI `Element` rendering a single downscaled Observe thumbnail with zero VRAM leaks.
struct ObservePreviewElement {
    view: Entity<ObserveGridView>,
    host_id: Uuid,
}

struct ObservePreviewPrepaint {
    bg: gpui::Hsla,
    image: Option<(Bounds<Pixels>, Arc<RenderImage>)>,
}

impl Element for ObservePreviewElement {
    type RequestLayoutState = ();
    type PrepaintState = ObservePreviewPrepaint;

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
        let host_id = self.host_id;
        self.view.update(cx, |view, _| {
            let bg = view.theme.canvas_bg;
            let Some(slot) = view.slots.get_mut(&host_id) else {
                return ObservePreviewPrepaint { bg, image: None };
            };

            if let Some(ref session) = slot.session
                && let Some((tw, th, bytes, frame_gen)) = session.thumbnail_bgra(480, 270)
            {
                let needs_upload = slot.thumb.as_ref().is_none_or(|t| t.generation != frame_gen);
                if needs_upload && let Some(buf) = image::RgbaImage::from_raw(tw, th, bytes) {
                    let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                    if let Some(old) = slot.thumb.replace(ThumbTexture {
                        generation: frame_gen,
                        width: tw,
                        height: th,
                        image: img,
                    }) {
                        let _ = window.drop_image(old.image);
                    }
                }
            }

            let image = slot.thumb.as_ref().map(|t| {
                let avail_w = f32::from(bounds.size.width).max(1.0);
                let avail_h = f32::from(bounds.size.height).max(1.0);
                let scale = (avail_w / t.width.max(1) as f32).min(avail_h / t.height.max(1) as f32);
                let dw = t.width as f32 * scale;
                let dh = t.height as f32 * scale;
                let ox = f32::from(bounds.origin.x) + (avail_w - dw) * 0.5;
                let oy = f32::from(bounds.origin.y) + (avail_h - dh) * 0.5;
                (
                    Bounds::new(point(px(ox), px(oy)), size(px(dw), px(dh))),
                    Arc::clone(&t.image),
                )
            });

            ObservePreviewPrepaint { bg, image }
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
        window.paint_quad(fill(bounds, prepaint.bg));
        if let Some((img_bounds, ref img)) = prepaint.image {
            let _ = window.paint_image(
                bounds,
                img_bounds,
                Corners::default(),
                Arc::clone(img),
                0,
                false,
            );
        }
    }
}
