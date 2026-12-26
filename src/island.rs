use std::cell::{Cell, Ref, RefCell, RefMut};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::f64::consts::TAU;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::Instant;

use anyhow::Result;
use gtk::cairo::{self, Context, Format, ImageSurface, LineCap, LineJoin};
use gtk::gdk::prelude::GdkContextExt;
use gtk::gdk_pixbuf::Pixbuf;
use gtk::pango::{
    Alignment, AttrFontFeatures, AttrList, EllipsizeMode, FontDescription, Layout as PangoLayout,
    Weight, WrapMode, SCALE,
};
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use reko_lib::appearance::{lerp_rgb, AppearanceConfig, Palette, Rgb};
use reko_lib::island_peer::{compute_multi_placement, IslandRole, IslandSlotState, PeerSlot, PlacementConfig};
use reko_lib::lens::{self, Glass};
use reko_lib::silk_progress::SilkBar;
use reko_lib::wayland_blur::{Blur, RegionScratch};

use crate::body::{Link, Part};
use crate::inbox::{Action, BodySegment, Inbox, Notice, Stage};
use crate::motion::{
    color, rounded_rect, smoothstep, ControlId, Face, IconPose, Material, Motion, TargetLayout,
    CARD_ICON_SIZE, CARD_ICON_X, CARD_ICON_Y, CIRCLE_SIZE, ISLAND_GAP, PILL_ICON_PAD,
    PILL_ICON_SIZE, UNDER_MINIMIZED_TOP,
};

mod rich;
use rich::RichLayout;

const BASE_PANEL_WIDTH: f64 = 380.0;
const MIN_PANEL_WIDTH: f64 = 248.0;
const MIN_PILL_WIDTH: f64 = 138.0;
const MAX_CARD_HEIGHT: f64 = 312.0;
const SHADOW_GUTTER: f64 = 14.0;
const PAD_X: f64 = 16.0;
const PAD_Y: f64 = 14.0;
const HEADER_H: f64 = 36.0;
const HEADER_BTN: f64 = 28.0;
const ACTION_H: f64 = 30.0;
const MAX_BODY_HEIGHT: f64 = 96.0;
const BODY_SEGMENT_GAP: f64 = 2.0;
const PILL_TEXT_X: f64 = PILL_ICON_PAD + PILL_ICON_SIZE + 10.0;
const PILL_RIGHT_PAD: f64 = 20.0;
const MIN_PILL_PROGRESS_W: f64 = 72.0;
const PROGRESS_LABEL_SIZE: f64 = 10.5;
const PROGRESS_LABEL_GAP: f64 = 8.0;
const MAX_TICK_DT: f64 = 1.0 / 30.0;
const INTERACTIVE_OPEN_THRESHOLD: f64 = 0.12;

pub enum Input {
    Expand,
    SelectPrev,
    SelectNext,
    Dismiss,
    Hover(bool),
    Invoke { id: u32, revision: u64, key: String },
    PreviewReady,
    SlotChanged(IslandSlotState),
    ExitFinished,
}

type Handler = Rc<dyn Fn(Input)>;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    const fn square(x: f64, y: f64, size: f64) -> Self {
        Self {
            x,
            y,
            w: size,
            h: size,
        }
    }

    fn contains(self, px: f64, py: f64, pad: f64) -> bool {
        px >= self.x - pad
            && px <= self.x + self.w + pad
            && py >= self.y - pad
            && py <= self.y + self.h + pad
    }

    fn center(self) -> (f64, f64) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

#[derive(Clone)]
struct SegmentMetrics {
    height: f64,
    rich: Option<Rc<RichLayout>>,
}

#[derive(Clone)]
struct CardMetrics {
    pill_width: f64,
    pill_text_width: f64,
    pill_badge_width: Option<f64>,
    width: f64,
    height: f64,
    dismiss_rect: Rect,
    stepper_rect: Option<Rect>,
    prev_rect: Option<Rect>,
    counter_rect: Option<Rect>,
    next_rect: Option<Rect>,
    critical_rect: Option<Rect>,
    app_rect: Rect,
    summary_rect: Option<Rect>,
    body_rect: Option<Rect>,
    body_segments: Vec<SegmentMetrics>,
    body_full_height: f64,
    body_scrollable: bool,
    body_text_width: f64,
    progress_rect: Option<Rect>,
    progress_label_width: f64,
    actions_viewport: Option<Rect>,
    action_rects: Vec<Rect>,
    actions_total_width: f64,
}

#[derive(Clone)]
struct CardView {
    id: u32,
    revision: u64,
    stack_pos: (usize, usize),
    critical: bool,
    /// Persistent progress cards cannot be dismissed until the client completes them.
    locked: bool,
    rich_images_loaded: u32,
    font_gen: u64,
    app: String,
    pill_title: String,
    summary: String,
    body_segments: Vec<BodySegment>,
    icon: Option<Pixbuf>,
    actions: Vec<Action>,
    progress: Option<u8>,
    metrics: CardMetrics,
}

fn loaded_rich_images(segments: &[BodySegment]) -> u32 {
    let mut count = 0u32;
    for seg in segments {
        if let Some(rich) = &seg.rich {
            for part in &rich.parts {
                if matches!(part, Part::Image { preview, .. } if preview.pixbuf().is_some()) {
                    count += 1;
                }
            }
        }
    }
    count
}

impl CardView {
    fn same_id(&self, other: &Self) -> bool {
        self.id == other.id
    }

    fn is_stacked(&self) -> bool {
        self.stack_pos.1 > 1
    }

    fn prev_enabled(&self) -> bool {
        self.is_stacked() && self.stack_pos.0 > 0
    }

    fn next_enabled(&self) -> bool {
        self.is_stacked() && self.stack_pos.0 + 1 < self.stack_pos.1
    }

    fn counter_label(&self) -> Option<String> {
        self.is_stacked()
            .then(|| format!("{}/{}", self.stack_pos.0 + 1, self.stack_pos.1))
    }

    fn link(&self, seq: u64, index: usize) -> Option<&Link> {
        self.body_segments.iter().find(|seg| seg.seq == seq)?.rich.as_ref()?.links.get(index)
    }
}

/// A persistent progress notification rendered as its own shell, independent of the normal
/// burst stack. `closing` animations stay around briefly after completion.
struct ProgressBubble {
    id: u32,
    motion: Motion<CardView>,
    closing: bool,
}

struct ProgressRow {
    slot: IslandSlotState,
    scale: f64,
    left: f64,
    top: f64,
}

impl ProgressRow {
    /// Place the whole JANODI row as one peer. Estimate the maximum width with
    /// any one card expanded, so hovering does not change the row's scale.
    fn measure(
        shells: impl Iterator<Item = (IslandSlotState, f64, f64)>,
        peers: &[PeerSlot],
        span: f64,
        previous: IslandSlotState,
    ) -> Option<Self> {
        let mut width = 0.0;
        let mut compact_span = 0.0;
        let mut widest_growth = 0.0_f64;
        let mut first = u64::MAX;
        for (slot, pill_width, card_width) in shells.filter(|(slot, _, _)| slot.visible) {
            first = first.min(slot.shown_at_us);
            let gap = if width > 0.0 { ISLAND_GAP } else { 0.0 };
            width += gap + slot.target_width;
            compact_span += gap + pill_width;
            widest_growth = widest_growth.max(card_width - pill_width);
        }
        if width == 0.0 {
            return None;
        }
        let mut horizontal = peers.iter().filter(|p| p.state.occupies_horizontal_row());
        let available = match (horizontal.next(), horizontal.next()) {
            (Some(a), Some(b)) => {
                // In a three-app row ReIsland stays pinned at display center.
                let center = if a.role == IslandRole::Reisland { a } else { b };
                (span - center.state.target_width) * 0.5 - ISLAND_GAP
            }
            (Some(peer), None) => span - peer.state.target_width - ISLAND_GAP,
            _ => span,
        };
        // ReLib's interoperable width range for a visible peer ends at 600.
        let scale = (available.clamp(CIRCLE_SIZE, 600.0) / width.max(compact_span + widest_growth))
            .min(1.0);
        let slot = IslandSlotState {
            visible: true,
            shown_at_us: if previous.visible {
                previous.shown_at_us
            } else {
                first
            },
            target_width: width * scale,
            minimized: false,
        };
        let role = IslandRole::Janodi;
        let placement = compute_multi_placement(
            role,
            slot,
            peers,
            PlacementConfig::for_role(role, span * 0.5),
        );
        Some(Self {
            slot,
            scale,
            left: placement.x_offset / scale - width * 0.5,
            top: placement.top_y / scale,
        })
    }
}

#[derive(Clone, Copy)]
struct AppearanceFlags {
    animate: bool,
    high_contrast: bool,
    translucency: u8,
    blur_enabled: bool,
    ui_scale: f64,
}

fn compute_appearance_flags(appearance: &AppearanceConfig, cli_animation: bool) -> AppearanceFlags {
    let settings = gtk::Settings::default();
    let animate = cli_animation
        && appearance.animations
        && settings
            .as_ref()
            .is_none_or(|s| s.is_gtk_enable_animations())
        && std::env::var_os("RECIRCLES_REDUCED_MOTION").is_none();
    let high_contrast = appearance.high_contrast
        || settings
            .and_then(|s| s.gtk_theme_name())
            .is_some_and(|s| s.to_ascii_lowercase().contains("highcontrast"));
    let solid = appearance.translucency == 0
        || high_contrast
        || std::env::var_os("RECIRCLES_REDUCED_TRANSPARENCY").is_some();
    let translucency = if solid {
        0
    } else {
        appearance.translucency.min(100)
    };
    let blur_enabled = appearance.blur && !solid;
    let ui_scale = if appearance.scale.is_finite() {
        appearance.scale.clamp(0.6, 2.0)
    } else {
        1.0
    };
    AppearanceFlags {
        animate,
        high_contrast,
        translucency,
        blur_enabled,
        ui_scale,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct InputShapeKey {
    active: bool,
    surface_w: i32,
    x_q: i32,
    w_q: i32,
    h_q: i32,
    r_q: i32,
    y_q: i32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccessibleStateKey {
    Empty,
    Card {
        ctrl: Option<ControlId>,
        progress: Option<usize>,
        id: u32,
        revision: u64,
        stack_pos: (usize, usize),
        card_progress: Option<u8>,
    },
}

pub struct Island {
    window: gtk::Window,
    canvas: gtk::DrawingArea,
    tooltip_provider: gtk::CssProvider,
    cli_animation: bool,
    flags: Cell<AppearanceFlags>,
    palette: Cell<Palette>,
    font_family: RefCell<String>,
    font_gen: Cell<u64>,
    panel_width: Cell<f64>,
    dual_logical_width: Cell<f64>,
    eff_scale: Cell<f64>,
    peers: RefCell<Vec<PeerSlot>>,
    row_scale: Cell<f64>,
    hovered_progress: Cell<Option<u32>>,
    motion: RefCell<Motion<CardView>>,
    /// Independent persistent progress bubbles rendered beside the normal stack.
    progress_motions: RefCell<Vec<ProgressBubble>>,
    last_emitted_slot: Cell<IslandSlotState>,
    blur: RefCell<Option<Option<Blur>>>,
    last_input_shape: RefCell<Vec<InputShapeKey>>,
    last_accessible: Cell<Option<AccessibleStateKey>>,
    revivable_exit: Cell<bool>,
    ticking: Cell<bool>,
    pointer_inside: Cell<bool>,
    pointer_pos: Cell<Option<(f64, f64)>>,
    pointer_cursor_active: Cell<bool>,
    last_surface_press: Cell<Option<Instant>>,
    demo_scroll: Option<Cell<f64>>,
    keyboard_supported: bool,
    keyboard_link: Cell<Option<ControlId>>,
    input: Handler,
}

impl Island {
    pub fn new(
        screen: &gdk::Screen,
        cli_animation: bool,
        appearance: &AppearanceConfig,
        palette: Palette,
        demo: bool,
        input: Handler,
    ) -> Result<Rc<Self>> {
        let base_provider = gtk::CssProvider::new();
        base_provider.load_from_data(include_bytes!("style.css"))?;
        gtk::StyleContext::add_provider_for_screen(
            screen,
            &base_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let tooltip_provider = gtk::CssProvider::new();
        gtk::StyleContext::add_provider_for_screen(
            screen,
            &tooltip_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );

        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title("JANODI");
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_app_paintable(true);
        window.set_visual(screen.rgba_visual().as_ref());
        window.style_context().add_class("janodi");
        window.init_layer_shell();
        window.set_namespace("janodi");
        window.set_layer(Layer::Top);
        window.set_anchor(Edge::Top, true);
        window.set_layer_shell_margin(Edge::Top, 0);
        window.set_exclusive_zone(0);
        window.set_keyboard_mode(KeyboardMode::None);

        let canvas = gtk::DrawingArea::new();
        canvas.set_can_focus(true);
        canvas.set_has_tooltip(true);
        if let Some(accessible) = canvas.accessible() {
            accessible.set_name("JANODI Notification Island");
        }
        canvas.add_events(
            gdk::EventMask::ENTER_NOTIFY_MASK
                | gdk::EventMask::LEAVE_NOTIFY_MASK
                | gdk::EventMask::POINTER_MOTION_MASK
                | gdk::EventMask::BUTTON_PRESS_MASK
                | gdk::EventMask::BUTTON_RELEASE_MASK
                | gdk::EventMask::SCROLL_MASK
                | gdk::EventMask::SMOOTH_SCROLL_MASK,
        );
        window.add(&canvas);
        canvas.show();

        window.connect_realize(|widget| {
            if let Some(window) = widget.window() {
                window.input_shape_combine_region(&cairo::Region::create(), 0, 0);
            }
        });

        let flags = compute_appearance_flags(appearance, cli_animation);
        let font_name = normalized_font_family(&appearance.font);
        let island = Rc::new(Self {
            window,
            canvas,
            tooltip_provider,
            cli_animation,
            flags: Cell::new(flags),
            palette: Cell::new(palette),
            font_family: RefCell::new(font_name),
            font_gen: Cell::new(1),
            panel_width: Cell::new(BASE_PANEL_WIDTH),
            dual_logical_width: Cell::new(BASE_PANEL_WIDTH * 2.0 + ISLAND_GAP + 48.0),
            eff_scale: Cell::new(1.0),
            peers: RefCell::new(Vec::new()),
            row_scale: Cell::new(1.0),
            hovered_progress: Cell::new(None),
            motion: RefCell::new(Motion::default()),
            progress_motions: RefCell::new(Vec::new()),
            last_emitted_slot: Cell::new(IslandSlotState::HIDDEN),
            blur: RefCell::new(None),
            last_input_shape: RefCell::new(Vec::new()),
            last_accessible: Cell::new(None),
            revivable_exit: Cell::new(false),
            ticking: Cell::new(false),
            pointer_inside: Cell::new(false),
            pointer_pos: Cell::new(None),
            pointer_cursor_active: Cell::new(false),
            last_surface_press: Cell::new(None),
            demo_scroll: demo.then(Cell::default),
            keyboard_supported: gtk_layer_shell::protocol_version() >= 4,
            keyboard_link: Cell::new(None),
            input,
        });

        island.update_surface_metrics();
        island.update_tooltip_css(&palette, flags.high_contrast);
        island.connect_events(screen);
        Ok(island)
    }

    pub fn is_hidden_at_rest(&self) -> bool {
        self.motion.borrow().is_hidden_at_rest()
            && self
                .progress_motions
                .borrow()
                .iter()
                .all(|bubble| bubble.motion.is_hidden_at_rest())
    }

    /// True when the normal notification stack has fully collapsed, regardless of persistent
    /// progress bubbles that may still be visible beside it.
    pub fn is_primary_hidden_at_rest(&self) -> bool {
        self.motion.borrow().is_hidden_at_rest()
    }

    fn is_interactive(&self, motion: &Motion<CardView>) -> bool {
        motion.is_open_goal() || (self.revivable_exit.get() && motion.is_closing())
    }

    pub fn is_pointer_inside(&self) -> bool {
        let Some(pos) = self.pointer_pos.get() else {
            return false;
        };
        if self.progress_at(pos).is_some() {
            return true;
        }
        let motion = self.motion.borrow();
        let pose = motion.pose();
        if pose.open < INTERACTIVE_OPEN_THRESHOLD {
            return false;
        }
        let (lx, ly) = self.shell_local_coords(pos, pose.x_offset, pose.width, pose.top_y);
        lx >= -2.0 && lx <= pose.width + 2.0 && ly >= -2.0 && ly <= pose.height + 2.0
    }

    pub fn slot_state(&self) -> IslandSlotState {
        self.last_emitted_slot.get()
    }

    pub fn set_peers(self: &Rc<Self>, peers: &[PeerSlot]) {
        self.peers.replace(peers.to_vec());
        let animate = self.flags.get().animate;
        let moving = self.motion.borrow_mut().set_peers(peers, animate);
        let placement_moving = self.layout_row(animate);
        self.sync_surface_and_redraw(moving || placement_moving);
    }

    /// The peer protocol describes one slot per application. Pack all of our shells
    /// into that slot, using the same placement and timestamp as our peers.
    fn layout_row(&self, animate: bool) -> bool {
        let mut primary = self.motion.borrow_mut();
        let mut bubbles = self.progress_motions.borrow_mut();
        bubbles.retain(|bubble| !(bubble.closing && bubble.motion.is_hidden_at_rest()));
        let mut moving = false;
        let mut state = primary.slot_state();
        if bubbles.is_empty() {
            self.row_scale.set(1.0);
            moving |= primary.leave_row(self.last_emitted_slot.get(), animate);
            state = primary.slot_state();
        } else {
            let shells = std::iter::once(&*primary).chain(bubbles.iter().map(|b| &b.motion));
            let sizes = shells.filter_map(|shell| {
                let metrics = &shell.faces.last()?.card.metrics;
                Some((shell.slot_state(), metrics.pill_width, metrics.width))
            });
            if let Some(row) = ProgressRow::measure(
                sizes,
                &self.peers.borrow(),
                self.dual_logical_width.get(),
                self.last_emitted_slot.get(),
            ) {
                self.row_scale.set(row.scale);
                state = row.slot;
                let mut left = row.left;
                for shell in
                    std::iter::once(&mut *primary).chain(bubbles.iter_mut().map(|b| &mut b.motion))
                {
                    let slot = shell.slot_state();
                    if slot.visible {
                        let center = left + slot.target_width * 0.5;
                        moving |= shell.set_row_position((center, row.top), animate);
                        left += slot.target_width + ISLAND_GAP;
                    }
                }
            }
        }
        drop(bubbles);
        drop(primary);
        self.notify_slot_if_changed(state);
        moving
    }

    fn content_scale(&self) -> f64 {
        self.eff_scale.get() * self.row_scale.get()
    }

    fn notify_slot_if_changed(&self, next: IslandSlotState) {
        let prev = self.last_emitted_slot.get();
        if !prev.approx_eq(next) {
            self.last_emitted_slot.set(next);
            (self.input)(Input::SlotChanged(next));
        }
    }

    pub fn last_surface_press(&self) -> Option<Instant> {
        self.last_surface_press.get()
    }

    pub fn notify_outside_click(&self) {
        self.pointer_pos.set(None);
        self.set_pointer_inside(false);
        self.sync_cursor(false);
    }

    pub fn apply_config(
        self: &Rc<Self>,
        appearance: &AppearanceConfig,
        palette: Palette,
        inbox: &Inbox,
    ) {
        let flags = compute_appearance_flags(appearance, self.cli_animation);
        self.flags.set(flags);
        self.palette.set(palette);
        *self.font_family.borrow_mut() = normalized_font_family(&appearance.font);
        self.font_gen.set(self.font_gen.get().wrapping_add(1));
        clear_text_cache();
        self.last_input_shape.borrow_mut().clear();
        self.last_accessible.set(None);
        LAST_DRAWN_RECTS.with(|cell| {
            cell.borrow_mut().remove(&(self.canvas.as_ptr() as usize));
        });
        self.update_tooltip_css(&palette, flags.high_contrast);
        self.update_surface_metrics();
        {
            let mut motion = self.motion.borrow_mut();
            let font = self.font_family.borrow();
            let pw = self.panel_width.get();
            let fg = self.font_gen.get();
            for face in &mut motion.faces {
                face.card.font_gen = fg;
                face.card.metrics = measure_card(&face.card, pw, &font);
            }
        }
        {
            let mut bubbles = self.progress_motions.borrow_mut();
            let font = self.font_family.borrow();
            let pw = self.panel_width.get();
            let fg = self.font_gen.get();
            for bubble in bubbles.iter_mut() {
                for face in &mut bubble.motion.faces {
                    face.card.font_gen = fg;
                    face.card.metrics = measure_card(&face.card, pw, &font);
                }
            }
        }
        self.render(inbox);
        self.canvas.queue_draw();
    }

    fn update_surface_metrics(&self) {
        let display = self.window.display();
        let monitor = display
            .primary_monitor()
            // Wayland may leave the primary monitor unset. Use the layout origin.
            .or_else(|| display.monitor_at_point(0, 0));
        let (mon_w, mon_h) = monitor.map_or((1920, 1080), |monitor| {
            if self.window.monitor().as_ref() != Some(&monitor) {
                self.window.set_monitor(&monitor);
            }
            let geom = monitor.geometry();
            (geom.width().max(320), geom.height().max(320))
        });
        let user_scale = self.flags.get().ui_scale;
        let fit_w = f64::from(mon_w - 16) / (BASE_PANEL_WIDTH + SHADOW_GUTTER * 2.0);
        let fit_h =
            f64::from(mon_h - 24) / (MAX_CARD_HEIGHT + SHADOW_GUTTER * 2.0 + UNDER_MINIMIZED_TOP);
        let eff_scale = user_scale.min(fit_w).min(fit_h).max(0.5);
        let max_logical_w = ((f64::from(mon_w - 16) / eff_scale) - SHADOW_GUTTER * 2.0)
            .max(MIN_PANEL_WIDTH);
        let panel_w = max_logical_w.clamp(MIN_PANEL_WIDTH, BASE_PANEL_WIDTH);
        let dual_logical_w = (panel_w * 3.0 + ISLAND_GAP * 2.0 + 48.0).min(max_logical_w);

        self.panel_width.set(panel_w);
        self.dual_logical_width.set(dual_logical_w);
        self.eff_scale.set(eff_scale);
        let _ = self
            .motion
            .borrow_mut()
            .set_max_half_span(dual_logical_w * 0.5, false);

        self.apply_surface_size();
    }

    fn apply_surface_size(&self) {
        let scale = self.eff_scale.get();
        let surface_w = ((self.dual_logical_width.get() + SHADOW_GUTTER * 2.0) * scale).ceil() as i32;
        let surface_h =
            ((MAX_CARD_HEIGHT + SHADOW_GUTTER * 2.0 + UNDER_MINIMIZED_TOP) * scale).ceil() as i32;
        self.canvas.set_size_request(surface_w, surface_h);
    }

    fn update_tooltip_css(&self, palette: &Palette, high_contrast: bool) {
        let fill = palette.capsule_fill();
        let border = palette.capsule_rim();
        let text = palette.text_capsule;
        let to_u8 = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let (fr, fg, fb) = (to_u8(fill.0), to_u8(fill.1), to_u8(fill.2));
        let (br, bg, bb) = (to_u8(border.0), to_u8(border.1), to_u8(border.2));
        let (tr, tg, tb) = (to_u8(text.0), to_u8(text.1), to_u8(text.2));
        let border_a = if high_contrast { 0.95 } else { 0.48 };
        let font = self.font_family.borrow().replace(['"', '\\'], "");
        let css = format!(
            "tooltip, tooltip.background {{\
                background-color: rgba({fr}, {fg}, {fb}, 0.95);\
                background-image: none;\
                border: 1px solid rgba({br}, {bg}, {bb}, {border_a:.2});\
                border-radius: 10px;\
                box-shadow: none;\
                color: rgb({tr}, {tg}, {tb});\
                font-family: \"{font}\", Sans;\
            }}\
            tooltip label {{\
                color: rgb({tr}, {tg}, {tb});\
                font-family: \"{font}\", Sans;\
                font-size: 12px;\
            }}"
        );
        let _ = self.tooltip_provider.load_from_data(css.as_bytes());
    }

    /// Creates/updates/closes one independent shell per live progress notification and places
    /// them in a lane beside the normal stack (or centered when the stack is hidden).
    fn sync_progress_bubbles(&self, inbox: &Inbox, now_us: u64, animate: bool) -> bool {
        let mut moving = false;
        let mut bubbles = self.progress_motions.borrow_mut();
        for bubble in bubbles.iter_mut() {
            if inbox.progress_notice(bubble.id).is_none() && !bubble.closing {
                bubble.closing = true;
                moving |= bubble.motion.close(animate);
            }
        }
        for notice in inbox.progress_notices() {
            let index = bubbles.iter().position(|b| b.id == notice.id);
            let existing = index.and_then(|i| bubbles[i].motion.faces.last().map(|f| &f.card));
            let card = self.build_or_reuse_card(existing, notice, (0, 1), true);
            let seqs: Vec<_> = card.body_segments.iter().map(|s| s.seq).collect();
            let layout = TargetLayout {
                action_count: card.actions.len(),
                pill_width: card.metrics.pill_width,
                card_size: (card.metrics.width, card.metrics.height),
                critical: card.critical,
                stacked: false,
                progress: card.progress,
            };
            let bubble = match index {
                Some(index) => &mut bubbles[index],
                None => {
                    bubbles.push(ProgressBubble {
                        id: notice.id,
                        motion: Motion::default(),
                        closing: false,
                    });
                    bubbles.last_mut().unwrap()
                }
            };
            if bubble
                .motion
                .faces
                .last()
                .is_some_and(|face| face.card.actions != card.actions)
            {
                bubble.motion.set_pressed(None);
            }
            bubble.closing = false;
            let stage = if self.hovered_progress.get() == Some(notice.id) {
                Stage::Expanded
            } else {
                Stage::Compact
            };
            bubble.motion.plain_progress = self.flags.get().high_contrast;
            moving |= bubble
                .motion
                .show(card, stage, layout, now_us, animate, CardView::same_id);
            moving |= bubble.motion.sync_body_segments(&seqs, animate);
        }
        moving
    }

    pub fn render(self: &Rc<Self>, inbox: &Inbox) {
        let animate = self.flags.get().animate;
        let now_us = glib::monotonic_time().max(0) as u64;

        let mut moving = if let Some(notice) = inbox.active() {
            self.revivable_exit.set(false);
            for segment in &notice.body_segments {
                if let Some(rich) = &segment.rich {
                    for part in &rich.parts {
                        if let Part::Image { preview, .. } = part {
                            let input = self.input.clone();
                            preview.load(move || input(Input::PreviewReady));
                        }
                    }
                }
            }
            let stack_pos = inbox.stack_position().unwrap_or((0, 1));
            let mut motion = self.motion.borrow_mut();
            motion.plain_progress = self.flags.get().high_contrast;
            let card = self.build_or_reuse_card(
                motion.faces.last().map(|f| &f.card),
                notice,
                stack_pos,
                false,
            );
            let card_id = card.id;
            let seg_seqs: Vec<u64> = card.body_segments.iter().map(|s| s.seq).collect();
            let layout = TargetLayout {
                action_count: card.actions.len(),
                pill_width: card.metrics.pill_width,
                card_size: (card.metrics.width, card.metrics.height),
                critical: card.critical,
                stacked: card.is_stacked(),
                progress: card.progress,
            };
            let max_body = (card.metrics.body_full_height - MAX_BODY_HEIGHT).max(0.0);
            let max_actions = card
                .metrics
                .actions_viewport
                .map_or(0.0, |vp| (card.metrics.actions_total_width - vp.w).max(0.0));
            let prev_body_info = motion.faces.last().map(|f| {
                let prev_max = (f.card.metrics.body_full_height - MAX_BODY_HEIGHT).max(0.0);
                let near_bottom = !f.card.metrics.body_scrollable
                    || (prev_max - motion.body_scroll()) <= 24.0;
                (f.card.id, f.card.body_segments.len(), near_bottom)
            });
            let mut moving = motion.show(
                card,
                inbox.stage(),
                layout,
                now_us,
                animate,
                CardView::same_id,
            );
            moving |= motion.sync_body_segments(&seg_seqs, animate);
            let appended_while_same = prev_body_info.is_some_and(|(prev_id, prev_len, near_bottom)| {
                prev_id == card_id && seg_seqs.len() > prev_len && near_bottom
            });
            if appended_while_same && max_body > 0.0 {
                moving |= motion.scroll_body_for_roll(max_body, max_body, animate);
            }
            motion.clamp_scroll_limits(max_body, max_actions);
            moving
        } else {
            self.revivable_exit.set(inbox.is_leaving());
            self.motion.borrow_mut().close(animate)
        };

        moving |= self.sync_progress_bubbles(inbox, now_us, animate);
        self.sync_link_keyboard_mode();
        moving |= self.layout_row(animate);

        let hover_moving = if let Some(pos) = self.pointer_pos.get() {
            let inside = self.pos_inside_pose(pos);
            self.set_pointer_inside(inside);
            self.apply_pointer_hover(pos, animate)
        } else {
            self.sync_cursor(false);
            self.sync_accessible_control(None, None);
            self.clear_hover(animate)
        };

        self.sync_surface_and_redraw(moving || hover_moving);
    }

    /// Routes hover state to the normal stack or a progress bubble under the pointer.
    fn apply_pointer_hover(&self, pos: (f64, f64), animate: bool) -> bool {
        let progress = self.progress_at(pos);
        let hit = self.hit_control(pos, progress);
        let primary_hit = hit.filter(|_| progress.is_none());
        let progress_hit = progress.zip(hit);
        let mut moving = false;
        let mut hover_changed = false;
        {
            let mut motion = self.motion.borrow_mut();
            let target = if progress_hit.is_none() {
                primary_hit
            } else {
                None
            };
            hover_changed |= motion.hovered() != target;
            moving |= motion.set_hovered(target, animate);
        }
        {
            let mut bubbles = self.progress_motions.borrow_mut();
            for (index, bubble) in bubbles.iter_mut().enumerate() {
                let target = progress_hit
                    .filter(|(hit_index, _)| *hit_index == index)
                    .map(|(_, ctrl)| ctrl);
                hover_changed |= bubble.motion.hovered() != target;
                moving |= bubble.motion.set_hovered(target, animate);
            }
        }
        let clickable = primary_hit.is_some() || progress_hit.is_some();
        self.sync_cursor(clickable);
        self.sync_accessible_control(hit, progress);
        moving || hover_changed
    }

    /// Pointer movement: updates `pointer_inside`, then routes hover feedback to either the
    /// normal stack or the progress bubble under the cursor.
    fn handle_pointer_move(&self, pos: (f64, f64), animate: bool) -> bool {
        self.pointer_pos.set(Some(pos));
        let inside = self.pos_inside_pose(pos);
        self.set_pointer_inside(inside);
        self.apply_pointer_hover(pos, animate)
    }

    fn handle_press(&self, pos: (f64, f64), animate: bool) -> bool {
        self.pointer_pos.set(Some(pos));
        let inside = self.pos_inside_pose(pos);
        self.set_pointer_inside(inside);

        let progress = self.progress_at(pos);
        let hit = self.hit_control(pos, progress);
        let primary_hit = hit.filter(|_| progress.is_none());
        let progress_hit = progress.zip(hit);
        let primary_target = primary_hit.filter(|_| progress_hit.is_none());
        let mut moving = {
            let mut motion = self.motion.borrow_mut();
            let _ = motion.set_pressed(primary_target);
            motion.set_hovered(primary_target, animate)
        };
        {
            let mut bubbles = self.progress_motions.borrow_mut();
            for (index, bubble) in bubbles.iter_mut().enumerate() {
                let target = progress_hit
                    .filter(|(hit_index, _)| *hit_index == index)
                    .map(|(_, ctrl)| ctrl);
                let _ = bubble.motion.set_pressed(target);
                moving |= bubble.motion.set_hovered(target, animate);
            }
        }
        self.sync_cursor(primary_hit.is_some() || progress_hit.is_some());
        self.sync_accessible_control(hit, progress);
        moving
    }

    fn handle_release(&self, pos: (f64, f64)) {
        let progress = self.progress_at(pos);
        let hit = self.hit_control(pos, progress);
        let primary_hit = hit.filter(|_| progress.is_none());
        let progress_hit = progress.zip(hit);

        let pressed_primary = self.motion.borrow_mut().take_pressed();
        let activated_primary = pressed_primary.filter(|ctrl| Some(*ctrl) == primary_hit);

        let mut activated_progress = None;
        {
            let mut bubbles = self.progress_motions.borrow_mut();
            for (index, bubble) in bubbles.iter_mut().enumerate() {
                let pressed = bubble.motion.take_pressed();
                if let Some(ctrl) = pressed {
                    if progress_hit == Some((index, ctrl)) {
                        activated_progress = Some((index, ctrl));
                    }
                }
            }
        }

        if let Some(ctrl) = activated_primary {
            self.activate_control(ctrl, None);
        }
        if let Some((index, ctrl)) = activated_progress {
            self.activate_control(ctrl, Some(index));
        }
    }

    fn clear_hover(&self, animate: bool) -> bool {
        let mut moving = self.motion.borrow_mut().set_hovered(None, animate);
        let mut bubbles = self.progress_motions.borrow_mut();
        for bubble in bubbles.iter_mut() {
            moving |= bubble.motion.set_hovered(None, animate);
            let _ = bubble.motion.set_pressed(None);
        }
        moving
    }

    fn sync_cursor(&self, clickable: bool) {
        if self.pointer_cursor_active.replace(clickable) == clickable {
            return;
        }
        let Some(gdk_win) = self.canvas.window() else {
            return;
        };
        if clickable {
            let cursor = gdk::Cursor::from_name(&gdk_win.display(), "pointer");
            gdk_win.set_cursor(cursor.as_ref());
        } else {
            gdk_win.set_cursor(None);
        }
    }

    fn sync_accessible_control(&self, ctrl: Option<ControlId>, progress: Option<usize>) {
        let Some(accessible) = self.canvas.accessible() else {
            return;
        };
        let motion = self.shell_motion(progress);
        let Some(face) = motion.faces.last() else {
            if self.last_accessible.replace(Some(AccessibleStateKey::Empty))
                == Some(AccessibleStateKey::Empty)
            {
                return;
            }
            accessible.set_name("JANODI Notification Island");
            accessible.set_description("");
            return;
        };
        let resolved_ctrl = self.keyboard_link.get().or(ctrl);
        let key = AccessibleStateKey::Card {
            ctrl: resolved_ctrl,
            progress,
            id: face.card.id,
            revision: face.card.revision,
            stack_pos: face.card.stack_pos,
            card_progress: face.card.progress,
        };
        if self.last_accessible.get() == Some(key) {
            return;
        }
        self.last_accessible.set(Some(key));
        let control_label = resolved_ctrl.and_then(|c| self.control_label(c, &face.card));
        if let Some(label) = control_label {
            accessible.set_name(&label);
        } else {
            accessible.set_name("JANODI Notification Island");
        }
        let base_desc = if face.card.summary.is_empty() {
            face.card.app.clone()
        } else {
            format!("{}: {}", face.card.app, face.card.summary)
        };
        let mut desc = if let Some(counter) = face.card.counter_label() {
            format!("({counter}) {base_desc}")
        } else {
            base_desc
        };
        if let Some(progress) = face.card.progress {
            desc.push_str(&format!(", {progress}%"));
        }
        for segment in &face.card.body_segments {
            if segment.rich.is_some() && !segment.text.is_empty() {
                desc.push('\n');
                desc.push_str(&segment.text);
            }
        }
        accessible.set_description(&desc);
    }

    fn control_label(&self, ctrl: ControlId, card: &CardView) -> Option<String> {
        match ctrl {
            ControlId::Pill => Some(String::from("Open notification")),
            ControlId::Prev => Some(String::from("Newer notification")),
            ControlId::Next => Some(String::from("Older notification")),
            ControlId::Dismiss => Some(String::from("Dismiss notification")),
            ControlId::Action(i) => card.actions.get(i).map(|a| a.label.clone()),
            ControlId::BodyLink(seq, index) => {
                let link = card.link(seq, index)?;
                Some(if link.label.trim().is_empty() {
                    link.uri.clone()
                } else {
                    link.label.trim().to_owned()
                })
            }
        }
    }

    fn build_or_reuse_card(
        &self,
        existing: Option<&CardView>,
        notice: &Notice,
        stack_pos: (usize, usize),
        locked: bool,
    ) -> CardView {
        let rich_images_loaded = loaded_rich_images(&notice.body_segments);
        let width = self.panel_width.get();
        let font_gen = self.font_gen.get();
        if let Some(prev) = existing {
            if prev.id == notice.id
                && prev.revision == notice.revision
                && prev.stack_pos == stack_pos
                && prev.locked == locked
                && prev.rich_images_loaded == rich_images_loaded
                && prev.font_gen == font_gen
                && (prev.metrics.width - width).abs() < 1e-6
            {
                return prev.clone();
            }
        }
        self.build_card_view(notice, stack_pos, locked, rich_images_loaded, font_gen)
    }

    fn build_card_view(
        &self,
        notice: &Notice,
        stack_pos: (usize, usize),
        locked: bool,
        rich_images_loaded: u32,
        font_gen: u64,
    ) -> CardView {
        let message = &notice.message;
        let app = if message.app.trim().is_empty() {
            String::from("Notification")
        } else {
            message.app.trim().to_owned()
        };
        let summary = message.summary.trim().to_owned();
        let body = message.body.trim();
        let pill_title = if !summary.is_empty() {
            summary.clone()
        } else {
            body.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let mut view = CardView {
            id: notice.id,
            revision: notice.revision,
            stack_pos,
            critical: message.critical,
            locked,
            rich_images_loaded,
            font_gen,
            app,
            pill_title,
            summary,
            body_segments: notice.body_segments.clone(),
            icon: message.icon.clone(),
            actions: message.actions.clone(),
            progress: message.progress,
            metrics: CardMetrics {
                pill_width: MIN_PILL_WIDTH,
                pill_text_width: 120.0,
                pill_badge_width: None,
                width: self.panel_width.get(),
                height: 84.0,
                dismiss_rect: Rect::default(),
                stepper_rect: None,
                prev_rect: None,
                counter_rect: None,
                next_rect: None,
                critical_rect: None,
                app_rect: Rect::default(),
                summary_rect: None,
                body_rect: None,
                body_segments: Vec::new(),
                body_full_height: 0.0,
                body_scrollable: false,
                body_text_width: 0.0,
                progress_rect: None,
                progress_label_width: 0.0,
                actions_viewport: None,
                action_rects: Vec::new(),
                actions_total_width: 0.0,
            },
        };
        let font = self.font_family.borrow();
        view.metrics = measure_card(&view, self.panel_width.get(), &font);
        view
    }

    fn update_input_shape(&self) {
        let Some(gdk_win) = self.window.window() else {
            return;
        };
        let scale = self.content_scale();
        let surface_w = self.surface_width();
        let key_for = |pose: &crate::motion::ShellPose| InputShapeKey {
            active: true,
            surface_w,
            x_q: (pose.x_offset * scale * 2.0).round() as i32,
            w_q: (pose.width * scale * 2.0).round() as i32,
            h_q: (pose.height * scale * 2.0).round() as i32,
            r_q: (pose.radius * scale * 2.0).round() as i32,
            y_q: (pose.top_y * scale * 2.0).round() as i32,
        };
        let mut keys = Vec::new();
        let mut active_poses = Vec::new();

        {
            let motion = self.motion.borrow();
            if self.is_interactive(&motion) {
                let pose = motion.pose();
                if pose.open >= INTERACTIVE_OPEN_THRESHOLD {
                    keys.push(key_for(&pose));
                    active_poses.push(pose);
                }
            }
        }
        {
            let bubbles = self.progress_motions.borrow();
            for bubble in bubbles.iter() {
                if bubble.closing || !bubble.motion.is_open_goal() {
                    continue;
                }
                let pose = bubble.motion.pose();
                if pose.open < INTERACTIVE_OPEN_THRESHOLD {
                    continue;
                }
                keys.push(key_for(&pose));
                active_poses.push(pose);
            }
        }

        {
            let mut last = self.last_input_shape.borrow_mut();
            if *last == keys {
                return;
            }
            *last = keys;
        }

        if active_poses.is_empty() {
            gdk_win.input_shape_combine_region(&cairo::Region::create(), 0, 0);
            return;
        }
        thread_local! {
            static INPUT_SCRATCH: RefCell<RegionScratch> = RefCell::new(RegionScratch::new());
        }
        INPUT_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            scratch.clear();
            for pose in &active_poses {
                pose.append_surface_region(&mut scratch, surface_w, scale);
            }
            let region = scratch.to_region();
            gdk_win.input_shape_combine_region(&region, 0, 0);
        });
    }

    fn all_shells_widget_rect(
        primary: &Motion<CardView>,
        bubbles: &[ProgressBubble],
        surface_w: i32,
        surface_h: i32,
        scale: f64,
    ) -> Option<(i32, i32, i32, i32)> {
        if scale <= 0.0 || surface_w <= 0 || surface_h <= 0 {
            return None;
        }
        let logical_center_x = (f64::from(surface_w) / scale) * 0.5;
        let mut union: Option<(i32, i32, i32, i32)> = None;
        let add_shell = |acc: &mut Option<(i32, i32, i32, i32)>, motion: &Motion<CardView>| {
            let pose = motion.pose();
            if pose.open <= 0.002 {
                return;
            }
            let (x, y, w, h) = if motion.lift() > 0.0 {
                motion.lens_shape(logical_center_x).bounds()
            } else {
                let pad = SHADOW_GUTTER + 2.0;
                (
                    logical_center_x + pose.x_offset - pose.width * 0.5 - pad,
                    pose.top_y - pad,
                    pose.width + pad * 2.0,
                    pose.height + pad * 2.0 + 4.0,
                )
            };
            let x0 = (x * scale).floor() as i32 - 1;
            let y0 = (y * scale).floor() as i32 - 1;
            let x1 = ((x + w) * scale).ceil() as i32 + 1;
            let y1 = ((y + h) * scale).ceil() as i32 + 1;
            let cx0 = x0.clamp(0, surface_w);
            let cy0 = y0.clamp(0, surface_h);
            let cx1 = x1.clamp(0, surface_w);
            let cy1 = y1.clamp(0, surface_h);
            if cx1 > cx0 && cy1 > cy0 {
                *acc = Some(match *acc {
                    None => (cx0, cy0, cx1, cy1),
                    Some(prev) => (prev.0.min(cx0), prev.1.min(cy0), prev.2.max(cx1), prev.3.max(cy1)),
                });
            }
        };
        add_shell(&mut union, primary);
        for bubble in bubbles {
            add_shell(&mut union, &bubble.motion);
        }
        union
    }

    fn queue_island_draw(&self) {
        let alloc_w = self.canvas.allocated_width();
        let alloc_h = self.canvas.allocated_height();
        if alloc_w <= 1 || alloc_h <= 1 {
            self.canvas.queue_draw();
            return;
        }
        let primary = self.motion.borrow();
        let bubbles = self.progress_motions.borrow();
        let cur = Self::all_shells_widget_rect(
            &primary,
            &bubbles,
            alloc_w,
            alloc_h,
            self.content_scale(),
        );
        let key = self.canvas.as_ptr() as usize;
        let prev_entry = LAST_DRAWN_RECTS.with(|cell| cell.borrow().get(&key).copied());
        let Some(prev) = prev_entry else {
            self.canvas.queue_draw();
            return;
        };
        let dirty = match (prev, cur) {
            (None, None) => return,
            (Some(r), None) | (None, Some(r)) => r,
            (Some(a), Some(b)) => (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
        };
        if dirty.2 > dirty.0 && dirty.3 > dirty.1 {
            self.canvas
                .queue_draw_area(dirty.0, dirty.1, dirty.2 - dirty.0, dirty.3 - dirty.1);
        }
    }

    fn hide_island_at_rest(&self) {
        self.last_input_shape.borrow_mut().clear();
        self.last_accessible.set(None);
        LAST_DRAWN_RECTS.with(|cell| {
            cell.borrow_mut().remove(&(self.canvas.as_ptr() as usize));
        });
        trim_text_cache(32);
        self.window.hide();
    }

    fn sync_surface_and_redraw(self: &Rc<Self>, moving: bool) {
        let hidden_at_rest = self.is_hidden_at_rest();
        if !moving && hidden_at_rest {
            self.hide_island_at_rest();
            // App::refresh finalizes an immediate exit after releasing its inbox borrow.
            self.revivable_exit.set(false);
            return;
        }
        self.window.show();
        self.update_input_shape();
        self.queue_island_draw();

        if moving && !self.ticking.replace(true) {
            let weak = Rc::downgrade(self);
            let previous = Cell::new(None);
            let started = glib::monotonic_time();
            let mapped_at_start = self.window.is_mapped();
            self.canvas.add_tick_callback(move |_, clock| {
                let Some(island) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let now = clock.frame_time();
                let refresh_us = clock
                    .current_timings()
                    .and_then(|timings| timings.refresh_interval())
                    .map_or(0, |interval| interval.get() as i64);
                let dt = tick_dt(&previous, now, started, mapped_at_start, refresh_us);

                let animate = island.flags.get().animate;
                let mut still_moving = false;
                if animate {
                    let mut layout_changed = false;
                    {
                        let mut primary = island.motion.borrow_mut();
                        let mut bubbles = island.progress_motions.borrow_mut();
                        for shell in std::iter::once(&mut *primary)
                            .chain(bubbles.iter_mut().map(|b| &mut b.motion))
                        {
                            let slot = shell.slot_state();
                            let hidden = shell.is_hidden_at_rest();
                            still_moving |= shell.advance(dt);
                            layout_changed |= !slot.approx_eq(shell.slot_state())
                                || hidden != shell.is_hidden_at_rest();
                        }
                    }
                    if layout_changed {
                        still_moving |= island.layout_row(true);
                    }
                }
                if island.is_primary_hidden_at_rest() && island.revivable_exit.replace(false) {
                    (island.input)(Input::ExitFinished);
                }
                if let Some(pos) = island.pointer_pos.get() {
                    let inside = island.pos_inside_pose(pos);
                    island.set_pointer_inside(inside);
                    still_moving |= island.apply_pointer_hover(pos, animate);
                }

                let hidden_at_rest = island.is_hidden_at_rest();
                if !still_moving && hidden_at_rest {
                    island.ticking.set(false);
                    island.hide_island_at_rest();
                    if island.revivable_exit.replace(false) {
                        (island.input)(Input::ExitFinished);
                    }
                    return glib::ControlFlow::Break;
                }
                island.update_input_shape();
                island.queue_island_draw();
                if still_moving {
                    glib::ControlFlow::Continue
                } else {
                    island.ticking.set(false);
                    glib::ControlFlow::Break
                }
            });
        }
    }

    fn surface_width(&self) -> i32 {
        let min_w = ((self.dual_logical_width.get() + SHADOW_GUTTER * 2.0) * self.eff_scale.get())
            .ceil() as i32;
        self.canvas.allocated_width().max(min_w)
    }

    fn logical_center_x(&self) -> f64 {
        (f64::from(self.surface_width()) / self.content_scale()) * 0.5
    }

    fn shell_local_coords(
        &self,
        (sx, sy): (f64, f64),
        x_offset: f64,
        shell_w: f64,
        top_y: f64,
    ) -> (f64, f64) {
        let scale = self.content_scale();
        let cx = self.logical_center_x() + x_offset;
        let left = cx - shell_w * 0.5;
        (sx / scale - left, sy / scale - top_y)
    }

    fn pos_inside_pose(&self, pos: (f64, f64)) -> bool {
        let motion = self.motion.borrow();
        if !self.is_interactive(&motion) {
            return false;
        }
        let pose = motion.pose();
        if pose.open < INTERACTIVE_OPEN_THRESHOLD {
            return false;
        }
        let (lx, ly) = self.shell_local_coords(pos, pose.x_offset, pose.width, pose.top_y);
        lx >= -1.0 && lx <= pose.width + 1.0 && ly >= -1.0 && ly <= pose.height + 1.0
    }

    fn shell_motion(&self, progress: Option<usize>) -> Ref<'_, Motion<CardView>> {
        match progress {
            Some(i) => Ref::map(self.progress_motions.borrow(), |b| &b[i].motion),
            None => self.motion.borrow(),
        }
    }

    fn shell_motion_mut(&self, progress: Option<usize>) -> RefMut<'_, Motion<CardView>> {
        match progress {
            Some(i) => RefMut::map(self.progress_motions.borrow_mut(), |b| &mut b[i].motion),
            None => self.motion.borrow_mut(),
        }
    }

    fn hit_control(&self, pos: (f64, f64), progress: Option<usize>) -> Option<ControlId> {
        let motion = self.shell_motion(progress);
        if !self.is_interactive(&motion) {
            return None;
        }
        let pose = motion.pose();
        if pose.open < INTERACTIVE_OPEN_THRESHOLD {
            return None;
        }
        let active = motion.faces.last()?;

        match motion.stage_goal() {
            Some(Stage::Compact) | None => {
                let (lx, ly) = self.shell_local_coords(pos, pose.x_offset, pose.width, pose.top_y);
                if lx >= -1.0 && lx <= pose.width + 1.0 && ly >= -1.0 && ly <= pose.height + 1.0 {
                    Some(ControlId::Pill)
                } else {
                    None
                }
            }
            Some(Stage::Expanded) => {
                if motion.expand_value() < 0.45 {
                    return None;
                }
                let m = &active.card.metrics;
                let (lx, ly) = self.shell_local_coords(pos, pose.x_offset, m.width, pose.top_y);
                if lx < 0.0 || lx > m.width || ly < 0.0 || ly > pose.height {
                    return None;
                }
                if !active.card.locked && m.dismiss_rect.contains(lx, ly, 2.0) {
                    return Some(ControlId::Dismiss);
                }
                if active.card.prev_enabled()
                    && m.prev_rect.is_some_and(|r| r.contains(lx, ly, 2.0))
                {
                    return Some(ControlId::Prev);
                }
                if active.card.next_enabled()
                    && m.next_rect.is_some_and(|r| r.contains(lx, ly, 2.0))
                {
                    return Some(ControlId::Next);
                }
                if active.opacity >= 0.35 {
                    if let Some((link, _)) = body_link_at(active, motion.body_scroll(), lx, ly) {
                        return Some(link);
                    }
                    if let Some(vp) = m.actions_viewport {
                        if vp.contains(lx, ly, 1.0) {
                            let scroll_x = motion.action_scroll();
                            for (i, rect) in m.action_rects.iter().enumerate() {
                                let shifted = Rect {
                                    x: rect.x - scroll_x,
                                    ..*rect
                                };
                                if shifted.contains(lx, ly, 1.0) {
                                    return Some(ControlId::Action(i));
                                }
                            }
                        }
                    }
                }
                None
            }
        }
    }

    /// Returns the progress bubble under the pointer (used to keep scroll/hover separate from
    /// the normal notification stack).
    fn progress_at(&self, pos: (f64, f64)) -> Option<usize> {
        let bubbles = self.progress_motions.borrow();
        for (index, bubble) in bubbles.iter().enumerate().rev() {
            if bubble.closing {
                continue;
            }
            let pose = bubble.motion.pose();
            if pose.open < INTERACTIVE_OPEN_THRESHOLD || bubble.motion.faces.last().is_none() {
                continue;
            }
            let (lx, ly) = self.shell_local_coords(pos, pose.x_offset, pose.width, pose.top_y);
            if lx >= -1.0 && lx <= pose.width + 1.0 && ly >= -1.0 && ly <= pose.height + 1.0 {
                return Some(index);
            }
        }
        None
    }

    fn set_pointer_inside(&self, inside: bool) {
        let progress = self.pointer_pos.get().and_then(|pos| {
            let index = self.progress_at(pos)?;
            Some(self.progress_motions.borrow()[index].id)
        });
        let progress_changed = self.hovered_progress.replace(progress) != progress;
        if self.pointer_inside.replace(inside) != inside || progress_changed {
            (self.input)(Input::Hover(inside));
        }
    }

    fn activate_control(&self, ctrl: ControlId, progress: Option<usize>) {
        match ctrl {
            ControlId::Pill if progress.is_none() => (self.input)(Input::Expand),
            ControlId::Pill => {}
            ControlId::Prev => (self.input)(Input::SelectPrev),
            ControlId::Next => (self.input)(Input::SelectNext),
            ControlId::Dismiss => (self.input)(Input::Dismiss),
            ControlId::Action(idx) => {
                let invoke = {
                    let motion = self.shell_motion(progress);
                    motion.faces.last().and_then(|face| {
                        let action = face.card.actions.get(idx)?;
                        Some((face.card.id, face.card.revision, action.key.clone()))
                    })
                };
                if let Some((id, revision, key)) = invoke {
                    (self.input)(Input::Invoke { id, revision, key });
                }
            }
            ControlId::BodyLink(seq, index) => {
                let uri = self.shell_motion(progress).faces.last()
                    .and_then(|face| face.card.link(seq, index))
                    .map(|link| link.uri.clone());
                if let Some(uri) = uri {
                    let context = self.window.display().app_launch_context();
                    if let Some(context) = &context {
                        context.set_timestamp(gtk::current_event_time());
                    }
                    gio::AppInfo::launch_default_for_uri_async(
                        &uri, context.as_ref(), gio::Cancellable::NONE, |result| {
                            if let Err(err) = result {
                                eprintln!("JANODI: could not open notification link: {err}");
                            }
                        },
                    );
                }
            }
        }
    }

    fn sync_link_keyboard_mode(&self) {
        if !self.keyboard_supported {
            return;
        }
        let motion = self.motion.borrow();
        let face = motion.faces.last();
        let has_links = motion.stage_goal() == Some(Stage::Expanded)
            && face.is_some_and(|face| {
                face.card.metrics.body_segments.iter().any(|segment| {
                    segment
                        .rich
                        .as_ref()
                        .is_some_and(|rich| rich.links().next().is_some())
                })
            });
        if !has_links
            || self
                .keyboard_link
                .get()
                .is_some_and(|control| match control {
                    ControlId::BodyLink(seq, index) => {
                        face.is_none_or(|face| face.card.link(seq, index).is_none())
                    }
                    _ => true,
                })
        {
            self.keyboard_link.set(None);
        }
        drop(motion);
        let mode = if has_links {
            KeyboardMode::OnDemand
        } else {
            KeyboardMode::None
        };
        if self.window.keyboard_mode() != mode {
            self.window.set_keyboard_mode(mode);
            if has_links {
                gtk::prelude::GtkWindowExt::set_focus(&self.window, Some(&self.canvas));
            }
        }
    }

    fn focus_next_link(self: &Rc<Self>, backward: bool) -> bool {
        let animate = self.flags.get().animate;
        let mut motion = self.motion.borrow_mut();
        let Some(face) = motion.faces.last() else {
            return false;
        };
        let Some(body) = face.card.metrics.body_rect else {
            return false;
        };
        let links: Vec<_> = body_slots(face)
            .filter_map(|slot| {
                let layout = slot.metrics.rich.as_ref()?;
                Some(layout.links().map(move |(link, rects)| {
                    (
                        ControlId::BodyLink(slot.segment.seq, link),
                        slot.top + rects[0].y,
                        rects[0].h,
                    )
                }))
            })
            .flatten()
            .collect();
        if links.is_empty() {
            return false;
        }
        let current = self
            .keyboard_link
            .get()
            .and_then(|id| links.iter().position(|(link, _, _)| *link == id));
        let next = match (current, backward) {
            (Some(index), true) => (index + links.len() - 1) % links.len(),
            (Some(index), false) => (index + 1) % links.len(),
            (None, true) => links.len() - 1,
            (None, false) => 0,
        };
        let (control, top, height) = links[next];
        self.keyboard_link.set(Some(control));
        let max_scroll = (face.card.metrics.body_full_height - body.h).max(0.0);
        let scroll = motion.body_scroll();
        let goal = scroll.min(top).max(top + height - body.h);
        let moving = motion.scroll_body_to(goal, max_scroll, animate);
        drop(motion);
        self.sync_accessible_control(Some(control), None);
        self.sync_surface_and_redraw(moving);
        true
    }

    fn connect_events(self: &Rc<Self>, screen: &gdk::Screen) {
        let weak = Rc::downgrade(self);
        screen.connect_monitors_changed(move |_| {
            if let Some(island) = weak.upgrade() {
                island.last_input_shape.borrow_mut().clear();
                island.update_surface_metrics();
                island.canvas.queue_draw();
            }
        });

        let weak = Rc::downgrade(self);
        screen.connect_size_changed(move |_| {
            if let Some(island) = weak.upgrade() {
                island.last_input_shape.borrow_mut().clear();
                island.update_surface_metrics();
                island.canvas.queue_draw();
            }
        });

        let weak = Rc::downgrade(self);
        self.window.connect_map(move |win| {
            let Some(island) = weak.upgrade() else {
                return;
            };
            island.last_input_shape.borrow_mut().clear();
            if island.flags.get().blur_enabled {
                let mut slot = island.blur.borrow_mut();
                if slot.is_none() {
                    *slot = Some(Blur::attach(win));
                }
            }
        });

        let weak = Rc::downgrade(self);
        self.window.connect_unmap(move |_| {
            let Some(island) = weak.upgrade() else {
                return;
            };
            island.blur.borrow_mut().take();
            island.last_input_shape.borrow_mut().clear();
            island.pointer_pos.set(None);
            island.set_pointer_inside(false);
            island.sync_cursor(false);
            let mut motion = island.motion.borrow_mut();
            let _ = motion.set_pressed(None);
            let _ = motion.set_hovered(None, false);
            drop(motion);
            for bubble in island.progress_motions.borrow_mut().iter_mut() {
                let _ = bubble.motion.set_pressed(None);
                let _ = bubble.motion.set_hovered(None, false);
            }
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_enter_notify_event(move |_, event| {
            if let Some(island) = weak.upgrade() {
                let animate = island.flags.get().animate;
                let moving = island.handle_pointer_move(event.position(), animate);
                island.sync_surface_and_redraw(moving);
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_motion_notify_event(move |_, event| {
            if let Some(island) = weak.upgrade() {
                let animate = island.flags.get().animate;
                let moving = island.handle_pointer_move(event.position(), animate);
                if moving {
                    island.sync_surface_and_redraw(true);
                }
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_leave_notify_event(move |_, event| {
            if event.detail() == gdk::NotifyType::Inferior {
                return glib::Propagation::Proceed;
            }
            if let Some(island) = weak.upgrade() {
                island.pointer_pos.set(None);
                island.set_pointer_inside(false);
                island.sync_cursor(false);
                island.sync_accessible_control(None, None);
                let animate = island.flags.get().animate;
                let moving = island.clear_hover(animate);
                island.sync_surface_and_redraw(moving);
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_button_press_event(move |_, event| {
            if event.event_type() != gdk::EventType::ButtonPress || event.button() != 1 {
                return glib::Propagation::Stop;
            }
            if let Some(island) = weak.upgrade() {
                island.keyboard_link.set(None);
                island.last_surface_press.set(Some(Instant::now()));
                let animate = island.flags.get().animate;
                let moving = island.handle_press(event.position(), animate);
                island.queue_island_draw();
                island.sync_surface_and_redraw(moving);
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.window.connect_key_press_event(move |_, event| {
            use gdk::keys::constants as keys;
            let Some(island) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if island.window.keyboard_mode() != KeyboardMode::OnDemand
                || event.state().intersects(
                    gdk::ModifierType::CONTROL_MASK
                        | gdk::ModifierType::MOD1_MASK
                        | gdk::ModifierType::SUPER_MASK,
                )
            {
                return glib::Propagation::Proceed;
            }
            let handled = match event.keyval() {
                keys::Tab | keys::ISO_Left_Tab => island.focus_next_link(
                    event.keyval() == keys::ISO_Left_Tab
                        || event.state().contains(gdk::ModifierType::SHIFT_MASK),
                ),
                keys::Return | keys::KP_Enter => island.keyboard_link.get().is_some_and(|link| {
                    island.activate_control(link, None);
                    true
                }),
                keys::Escape => {
                    island.keyboard_link.set(None);
                    island.window.set_keyboard_mode(KeyboardMode::None);
                    island.sync_accessible_control(None, None);
                    island.queue_island_draw();
                    true
                }
                _ => false,
            };
            if handled {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });

        let weak = Rc::downgrade(self);
        self.window.connect_focus_out_event(move |_, _| {
            if let Some(island) = weak.upgrade() {
                if island.keyboard_link.take().is_some() {
                    island.sync_accessible_control(None, None);
                    island.queue_island_draw();
                }
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_button_release_event(move |_, event| {
            if event.button() != 1 {
                return glib::Propagation::Stop;
            }
            if let Some(island) = weak.upgrade() {
                island.pointer_pos.set(Some(event.position()));
                island.handle_release(event.position());
                island.queue_island_draw();
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_scroll_event(move |_, event| {
            let Some(island) = weak.upgrade() else {
                return glib::Propagation::Stop;
            };
            if event.is_stop() {
                if let Some(scroll) = &island.demo_scroll {
                    scroll.set(0.0);
                }
                return glib::Propagation::Stop;
            }
            let pos = event.position();
            let (dx, dy, touchpad) = match event.direction() {
                gdk::ScrollDirection::Up => (0.0, -1.0, false),
                gdk::ScrollDirection::Down => (0.0, 1.0, false),
                gdk::ScrollDirection::Left => (-1.0, 0.0, false),
                gdk::ScrollDirection::Right => (1.0, 0.0, false),
                gdk::ScrollDirection::Smooth => {
                    let (dx, dy) = event.delta();
                    let tp = event
                        .source_device()
                        .is_some_and(|d| d.source() == gdk::InputSource::Touchpad);
                    (dx, dy, tp)
                }
                _ => (0.0, 0.0, false),
            };
            island.handle_scroll(pos, dx, dy, touchpad);
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas
            .connect_query_tooltip(move |_, x, y, _keyboard, tooltip| {
                let Some(island) = weak.upgrade() else {
                    return false;
                };
                island.query_tooltip((f64::from(x), f64::from(y)), tooltip)
            });

        let weak = Rc::downgrade(self);
        self.canvas.connect_draw(move |canvas, cr| {
            if let Some(island) = weak.upgrade() {
                island.draw(canvas, cr);
            }
            glib::Propagation::Stop
        });

        self.window.connect_delete_event(|_, _| {
            gtk::main_quit();
            glib::Propagation::Stop
        });
    }

    fn handle_scroll(self: &Rc<Self>, pos: (f64, f64), dx: f64, dy: f64, touchpad: bool) {
        let animate = self.flags.get().animate;
        let progress = self.progress_at(pos);
        let demo = progress.is_none() && self.demo_scroll.is_some();
        let (over_stepper, over_actions, over_body, max_actions, body_scrollable, max_body) = {
            let motion = self.shell_motion(progress);
            if !demo && motion.stage_goal() != Some(Stage::Expanded) {
                return;
            }
            let Some(face) = motion.faces.last() else {
                return;
            };
            let pose = motion.pose();
            let m = &face.card.metrics;
            let expanded = motion.stage_goal() == Some(Stage::Expanded);
            let (lx, ly) = self.shell_local_coords(pos, pose.x_offset, m.width, pose.top_y);
            let over_stepper = m
                .stepper_rect
                .is_some_and(|sr| sr.contains(lx, ly, 2.0));
            let over_actions = expanded
                && m.actions_viewport.is_some_and(|vp| vp.contains(lx, ly, 2.0));
            let over_body = expanded && m.body_rect.is_some_and(|body| body.contains(lx, ly, 0.0));
            let max_actions = m
                .actions_viewport
                .map_or(0.0, |vp| (m.actions_total_width - vp.w).max(0.0));
            let max_body = (m.body_full_height - MAX_BODY_HEIGHT).max(0.0);
            (
                over_stepper,
                over_actions,
                over_body,
                max_actions,
                m.body_scrollable,
                max_body,
            )
        };

        let delta = if dx.abs() >= dy.abs() { dx } else { dy };
        let scroll_actions = over_actions && max_actions > 0.5;
        let scroll_body = body_scrollable && dy.abs() >= dx.abs() && dy.abs() > 0.001;
        let browse_demo = demo && !scroll_actions && !(over_body && scroll_body);
        if browse_demo || (over_stepper && !touchpad) {
            let mut step = delta;
            if let Some(scroll) = self.demo_scroll.as_ref().filter(|_| touchpad) {
                // Smooth events can arrive in fractions of a wheel step.
                let total = scroll.get() + delta;
                if total.abs() < 1.0 {
                    scroll.set(total);
                    return;
                }
                step = total.signum();
                scroll.set(0.0);
            }
            if step > 0.25 {
                (self.input)(Input::SelectNext);
            } else if step < -0.25 {
                (self.input)(Input::SelectPrev);
            }
            return;
        }

        if let Some(scroll) = &self.demo_scroll {
            scroll.set(0.0);
        }
        if scroll_actions {
            if delta.abs() > 0.001 {
                let moving = {
                    let mut motion = self.shell_motion_mut(progress);
                    let next = motion.action_scroll() + delta * 28.0;
                    motion.scroll_actions_to(next, max_actions, animate)
                };
                self.sync_surface_and_redraw(moving);
            }
            return;
        }

        if scroll_body {
            let mut motion = self.shell_motion_mut(progress);
            let current = motion.body_scroll();
            let next = (current + dy * 26.0).clamp(0.0, max_body);
            if (next - current).abs() > 0.1 {
                let moving = motion.scroll_body_to(next, max_body, animate && !touchpad);
                drop(motion);
                self.sync_surface_and_redraw(moving);
            }
        }
    }

    fn query_tooltip(&self, pos: (f64, f64), tooltip: &gtk::Tooltip) -> bool {
        let progress = self.progress_at(pos);
        let Some(ctrl) = self.hit_control(pos, progress) else {
            return false;
        };
        if ctrl == ControlId::Pill {
            // Avoid redundant tooltip clutter on the compact pill itself.
            return false;
        }
        let motion = self.shell_motion(progress);
        let Some(face) = motion.faces.last() else {
            return false;
        };
        let pose = motion.pose();
        let m = &face.card.metrics;
        let text = if let ControlId::BodyLink(seq, index) = ctrl {
            face.card.link(seq, index).map(|link| link.uri.clone())
        } else {
            self.control_label(ctrl, &face.card)
        };
        let Some(text) = text else {
            return false;
        };
        let rect: Rect = match ctrl {
            ControlId::Pill => return false,
            ControlId::Prev => {
                let Some(r) = m.prev_rect else {
                    return false;
                };
                r
            }
            ControlId::Next => {
                let Some(r) = m.next_rect else {
                    return false;
                };
                r
            }
            ControlId::Dismiss => m.dismiss_rect,
            ControlId::Action(i) => {
                let Some(r) = m.action_rects.get(i) else {
                    return false;
                };
                Rect {
                    x: r.x - motion.action_scroll(),
                    ..*r
                }
            }
            ControlId::BodyLink(_, _) => {
                let (x, y) = self.shell_local_coords(pos, pose.x_offset, m.width, pose.top_y);
                let Some((_, rect)) = body_link_at(face, motion.body_scroll(), x, y) else {
                    return false;
                };
                rect
            }
        };
        let scale = self.content_scale();
        let left = (self.logical_center_x() + pose.x_offset - m.width * 0.5) * scale;
        let top = pose.top_y * scale;
        let tip_rect = gdk::Rectangle::new(
            (left + rect.x * scale).floor() as i32,
            (top + rect.y * scale).floor() as i32,
            (rect.w * scale).ceil().max(1.0) as i32,
            (rect.h * scale).ceil().max(1.0) as i32,
        );
        tooltip.set_text(Some(&text));
        tooltip.set_tip_area(&tip_rect);
        true
    }

    fn draw(&self, canvas: &gtk::DrawingArea, cr: &Context) {
        cr.set_operator(cairo::Operator::Source);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        let _ = cr.paint();
        cr.set_operator(cairo::Operator::Over);

        let flags = self.flags.get();
        let blur_wanted = flags.blur_enabled;
        let mut blur_slot = self.blur.borrow_mut();
        match (blur_wanted, blur_slot.as_ref()) {
            (false, Some(Some(_))) | (true, Some(None)) => {
                *blur_slot = None;
            }
            _ => {}
        }
        let effect = blur_slot
            .get_or_insert_with(|| {
                if blur_wanted {
                    Blur::attach(&self.window)
                } else {
                    None
                }
            })
            .as_mut();
        let blur_available = effect.as_deref().is_some_and(Blur::available);

        let motion = self.motion.borrow();
        let bubbles = self.progress_motions.borrow();
        let surface_w = canvas.allocated_width().max(1);
        let surface_h = canvas.allocated_height().max(1);
        let scale = self.content_scale();
        let primary = motion.pose();
        let drawn_rect =
            Self::all_shells_widget_rect(&motion, &bubbles, surface_w, surface_h, scale);
        LAST_DRAWN_RECTS.with(|cell| {
            cell.borrow_mut().insert(canvas.as_ptr() as usize, drawn_rect);
        });

        if let Some(effect) = effect {
            if flags.blur_enabled {
                let primary_open = primary.open > 0.02;
                let any_bubble_open = bubbles.iter().any(|b| b.motion.pose().open > 0.02);
                if !primary_open && !any_bubble_open {
                    effect.clear();
                } else if primary_open && !any_bubble_open && motion.lift() == 0.0 {
                    let cx = f64::from(surface_w) * 0.5 + primary.x_offset * scale;
                    let w = primary.width * scale;
                    let h = primary.height * scale;
                    let r = (primary.radius * scale).min(w * 0.5).min(h * 0.5);
                    let cy = primary.top_y * scale + h * 0.5;
                    effect.update_clamped_rounded_rect(cx, cy, w, h, r, surface_w);
                } else {
                    effect.update_with_scratch(|scratch| {
                        append_blur_region(&motion, scratch, surface_w, scale);
                        for bubble in bubbles.iter() {
                            append_blur_region(&bubble.motion, scratch, surface_w, scale);
                        }
                    });
                }
            } else {
                effect.clear();
            }
        }

        if primary.open <= 0.002
            && bubbles
                .iter()
                .all(|bubble| bubble.motion.pose().open <= 0.002)
        {
            return;
        }

        let _raster_guard = RasterScaleGuard::new(scale);
        let palette = self.palette.get();
        let material = Material {
            translucency: flags.translucency,
            compositor_blur: blur_available,
            high_contrast: flags.high_contrast,
        };
        let font = self.font_family.borrow();
        let keyboard = self.keyboard_link.get();

        let _ = draw_motion_shell(
            cr, &motion, surface_w, scale, &palette, material, &font, keyboard,
        );
        for bubble in bubbles.iter() {
            let _ = draw_motion_shell(
                cr,
                &bubble.motion,
                surface_w,
                scale,
                &palette,
                material,
                &font,
                None,
            );
        }
    }
}

/// Adds the area of one shell, at rest or in motion, to the compositor blur region.
fn append_blur_region(
    motion: &Motion<CardView>,
    scratch: &mut RegionScratch,
    surface_w: i32,
    scale: f64,
) {
    let pose = motion.pose();
    if pose.open <= 0.02 {
        return;
    }
    if motion.lift() == 0.0 {
        pose.append_surface_region(scratch, surface_w, scale);
    } else {
        motion
            .lens_shape(f64::from(surface_w) / scale * 0.5)
            .region_rows(scale, surface_w, |rect| scratch.push_rect(rect));
    }
}

/// Paints a shell in motion: the same material as at rest on a pane that stretches.
fn draw_lens_shell(
    cr: &Context,
    motion: &Motion<CardView>,
    screen_center_x: f64,
    palette: &Palette,
    material: Material,
    font: &str,
    keyboard_link: Option<ControlId>,
) -> Result<(), cairo::Error> {
    let pose = motion.pose();
    let shape = motion.lens_shape(screen_center_x);
    let (rim, rim_alpha, rim_width) =
        crate::motion::shell_rim(palette, material, motion.critical_mix(), motion.pill_hover());
    let glass = Glass {
        fill: palette.ring_fill(),
        fill_alpha: material.panel_opacity(),
        rim,
        rim_alpha,
        rim_width,
        rim_offset: -0.5,
        shadow: palette.shadow,
        shadow_steps: crate::motion::SHADOW_STEPS.map(|(at, weight)| (at, 2.8, 0.13 * weight)),
        lift: motion.lift(),
        opacity: smoothstep(0.0, 0.34, pose.open),
        gloss: 0.0,
        bottom_fade: motion.bottom_fade(),
    };
    let env_alpha = motion.content_envelope_alpha();
    lens::shell(cr, &shape, &glass, |cr| {
        let Some(primary) = motion.faces.last().filter(|_| env_alpha > 0.004) else {
            return Ok(());
        };
        configure_crisp_context(cr);
        let pop = pose.pop_scale.max(0.05);
        let (width, height) = (shape.width / pop, shape.height / pop);
        cr.translate(shape.cx, shape.cy);
        cr.scale(pop, pop);
        cr.translate(-shape.cx, -shape.cy);
        // Compact content stays centred while the pill's height breathes, but it does not follow
        // the glass down when the card opens.
        let compact = 1.0 - smoothstep(0.0, 0.2, motion.expand_value());
        let resting_height = (pose.height / pop).max(CIRCLE_SIZE);
        let top = shape.cy - height * 0.5 + (height - resting_height) * 0.5 * compact;
        let last = motion.faces.len() - 1;
        for (index, face) in motion.faces.iter().enumerate() {
            let alpha = env_alpha * face.opacity;
            if alpha > 0.005 {
                draw_face(
                    cr,
                    face,
                    index == last,
                    shape.cx,
                    top,
                    width,
                    motion,
                    palette,
                    material,
                    font,
                    alpha,
                    keyboard_link.filter(|_| index == last),
                )?;
            }
        }
        draw_persistent_chrome(
            cr,
            &primary.card,
            shape.cx,
            top,
            width,
            motion,
            palette,
            material,
            font,
            env_alpha,
        )
    })
}

/// Paints one notification shell (normal stack or a persistent progress bubble) into the
/// shared layer-shell surface.
#[allow(clippy::too_many_arguments)]
fn draw_motion_shell(
    cr: &Context,
    motion: &Motion<CardView>,
    surface_w: i32,
    scale: f64,
    palette: &Palette,
    material: Material,
    font: &str,
    keyboard_link: Option<ControlId>,
) -> Result<(), cairo::Error> {
    let pose = motion.pose();
    if pose.open <= 0.002 {
        return Ok(());
    }
    let screen_center_x = (f64::from(surface_w) / scale) * 0.5;
    let center_x = screen_center_x + pose.x_offset;

    cr.save()?;
    configure_crisp_context(cr);
    cr.scale(scale, scale);

    if motion.lift() > 0.0 {
        draw_lens_shell(
            cr,
            motion,
            screen_center_x,
            palette,
            material,
            font,
            keyboard_link,
        )?;
        return cr.restore();
    }

    pose.draw_shell(
        cr,
        screen_center_x,
        palette,
        material,
        motion.critical_mix(),
        motion.pill_hover(),
    )?;

    let env_alpha = motion.content_envelope_alpha();
    if env_alpha > 0.004 && !motion.faces.is_empty() {
        let shell_x = center_x - pose.width * 0.5;
        let shell_y = pose.top_y;
        let inner_r = (pose.radius - 1.0).max(0.0);

        cr.save()?;
        rounded_rect(
            cr,
            shell_x + 1.0,
            shell_y + 1.0,
            (pose.width - 2.0).max(1.0),
            (pose.height - 2.0).max(1.0),
            inner_r,
        );
        cr.clip();

        // Scale around the shell center by `pop_scale` so the circular logo pops in
        // concentrically around its center while text in the X-scaled pill stays 1:1 crisp.
        let shell_cy = shell_y + pose.height * 0.5;
        if (pose.pop_scale - 1.0).abs() > 1e-4 {
            cr.translate(center_x, shell_cy);
            cr.scale(pose.pop_scale, pose.pop_scale);
            cr.translate(-center_x, -shell_cy);
        }

        let (unscaled_w, unscaled_h) = motion.unscaled_size();
        let base_top = shell_cy - unscaled_h * 0.5;
        let last_idx = motion.faces.len().saturating_sub(1);
        for (face_idx, face) in motion.faces.iter().enumerate() {
            let face_alpha = env_alpha * face.opacity;
            if face_alpha <= 0.005 {
                continue;
            }
            let is_primary_face = face_idx == last_idx;
            draw_face(
                cr,
                face,
                is_primary_face,
                center_x,
                base_top,
                unscaled_w,
                motion,
                palette,
                material,
                font,
                face_alpha,
                keyboard_link.filter(|_| is_primary_face),
            )?;
        }

        if let Some(primary) = motion.faces.last() {
            draw_persistent_chrome(
                cr,
                &primary.card,
                center_x,
                base_top,
                unscaled_w,
                motion,
                palette,
                material,
                font,
                env_alpha,
            )?;
        }

        cr.restore()?;
    }

    cr.restore()
}

fn normalized_font_family(font: &str) -> String {
    let trimmed = font.trim();
    if trimmed.is_empty() {
        String::from("Sans")
    } else {
        trimmed.to_owned()
    }
}

fn configure_crisp_context(cr: &Context) {
    cr.set_antialias(cairo::Antialias::Best);
    thread_local! {
        static FONT_OPTIONS: Option<cairo::FontOptions> = cairo::FontOptions::new().ok().map(|mut opts| {
            opts.set_antialias(cairo::Antialias::Gray);
            opts.set_hint_style(cairo::HintStyle::Slight);
            opts.set_hint_metrics(cairo::HintMetrics::On);
            opts
        });
    }
    FONT_OPTIONS.with(|opts| {
        if let Some(opts) = opts {
            cr.set_font_options(opts);
        }
    });
}

fn surface_device_scale(cr: &Context) -> (f64, f64) {
    let (sx, sy) = cr.target().device_scale();
    (
        if sx.is_finite() && sx > 0.0 { sx } else { 1.0 },
        if sy.is_finite() && sy > 0.0 { sy } else { 1.0 },
    )
}

thread_local! {
    static RASTER_LOGICAL_SCALE: Cell<Option<f64>> = const { Cell::new(None) };
}

struct RasterScaleGuard(Option<f64>);

impl RasterScaleGuard {
    fn new(logical_scale: f64) -> Self {
        let valid = logical_scale.is_finite() && logical_scale > 0.0;
        let prev = RASTER_LOGICAL_SCALE.with(|cell| {
            let old = cell.get();
            cell.set(valid.then_some(logical_scale));
            old
        });
        Self(prev)
    }
}

impl Drop for RasterScaleGuard {
    fn drop(&mut self) {
        RASTER_LOGICAL_SCALE.with(|cell| cell.set(self.0));
    }
}

fn raster_device_scale(cr: &Context) -> (f64, f64) {
    let (dev_sx, dev_sy) = surface_device_scale(cr);
    if let Some(s) = RASTER_LOGICAL_SCALE.with(|cell| cell.get()) {
        return (dev_sx * s, dev_sy * s);
    }
    let mat = cr.matrix();
    let ctm_sx = mat.xx().hypot(mat.yx());
    let ctm_sy = mat.xy().hypot(mat.yy());
    (
        if ctm_sx.is_finite() && ctm_sx > 0.01 {
            dev_sx * ctm_sx
        } else {
            dev_sx
        },
        if ctm_sy.is_finite() && ctm_sy > 0.01 {
            dev_sy * ctm_sy
        } else {
            dev_sy
        },
    )
}

fn paint_surface(
    cr: &Context,
    surface: &ImageSurface,
    x: f64,
    y: f64,
    alpha: f64,
) -> Result<(), cairo::Error> {
    paint_surface_inner(cr, surface, x, y, alpha, false)
}

fn paint_surface_smooth(
    cr: &Context,
    surface: &ImageSurface,
    x: f64,
    y: f64,
    alpha: f64,
) -> Result<(), cairo::Error> {
    paint_surface_inner(cr, surface, x, y, alpha, true)
}

fn paint_surface_inner(
    cr: &Context,
    surface: &ImageSurface,
    x: f64,
    y: f64,
    alpha: f64,
    subpixel: bool,
) -> Result<(), cairo::Error> {
    if alpha <= 0.004 {
        return Ok(());
    }
    let mat = cr.matrix();
    let (src_sx, src_sy) = surface.device_scale();
    let (dst_sx, dst_sy) = surface_device_scale(cr);
    let axis_aligned = mat.xy().abs() < 1e-6
        && mat.yx().abs() < 1e-6
        && mat.xx() > 0.0
        && mat.yy() > 0.0;
    let unit_device_ratio = axis_aligned
        && (mat.xx() * dst_sx - src_sx).abs() < 1e-3
        && (mat.yy() * dst_sy - src_sy).abs() < 1e-3;
    if unit_device_ratio && !subpixel {
        let dev_x = (mat.xx() * x + mat.x0()) * dst_sx;
        let dev_y = (mat.yy() * y + mat.y0()) * dst_sy;
        let snapped_x = (dev_x.round() / dst_sx - mat.x0()) / mat.xx();
        let snapped_y = (dev_y.round() / dst_sy - mat.y0()) / mat.yy();
        cr.set_source_surface(surface, snapped_x, snapped_y)?;
        cr.source().set_filter(cairo::Filter::Nearest);
    } else {
        cr.set_source_surface(surface, x, y)?;
        let eff_x = mat.xx().hypot(mat.yx()) * dst_sx / src_sx.max(1e-6);
        let eff_y = mat.xy().hypot(mat.yy()) * dst_sy / src_sy.max(1e-6);
        let filter = if eff_x < 0.99 || eff_y < 0.99 {
            cairo::Filter::Best
        } else {
            cairo::Filter::Good
        };
        cr.source().set_filter(filter);
    }
    if alpha >= 0.996 {
        cr.paint()
    } else {
        cr.paint_with_alpha(alpha)
    }
}

fn rgb_bits((r, g, b): Rgb) -> [u64; 3] {
    [r.to_bits(), g.to_bits(), b.to_bits()]
}

#[derive(Clone)]
struct CachedText {
    surface: ImageSurface,
    origin_x: f64,
    origin_y: f64,
    logical_h: i32,
}

struct TextCacheEntry {
    font_family: String,
    text: String,
    size_bits: u64,
    semibold: bool,
    width_px: i32,
    max_lines: i8,
    ellipsize: bool,
    centered: bool,
    fg: [u64; 3],
    shadow: [u64; 3],
    shadow_w_bits: u64,
    sx: u64,
    sy: u64,
    value: Option<CachedText>,
}

#[derive(Clone, Copy)]
struct MeasureCacheKey<'a> {
    kind: u8,
    font_family: &'a str,
    size_bits: u64,
    width_px: i32,
    text: &'a str,
}

struct MeasureCacheEntry {
    kind: u8,
    font_family: String,
    size_bits: u64,
    width_px: i32,
    text: String,
    size: (i32, i32),
}

thread_local! {
    static LAST_DRAWN_RECTS: RefCell<HashMap<usize, Option<(i32, i32, i32, i32)>>> =
        RefCell::new(HashMap::new());
    static TEXT_CACHE: RefCell<HashMap<u64, Vec<TextCacheEntry>>> =
        RefCell::new(HashMap::with_capacity(64));
    static TEXT_CACHE_LEN: Cell<usize> = const { Cell::new(0) };
    static MEASURE_CACHE: RefCell<HashMap<u64, Vec<MeasureCacheEntry>>> =
        RefCell::new(HashMap::with_capacity(64));
    static MEASURE_CACHE_LEN: Cell<usize> = const { Cell::new(0) };
}

fn clear_text_cache() {
    TEXT_CACHE.with(|cache| cache.borrow_mut().clear());
    TEXT_CACHE_LEN.with(|len| len.set(0));
    MEASURE_CACHE.with(|cache| cache.borrow_mut().clear());
    MEASURE_CACHE_LEN.with(|len| len.set(0));
}

fn trim_text_cache(max_buckets: usize) {
    TEXT_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if map.len() > max_buckets {
            map.clear();
            TEXT_CACHE_LEN.with(|len| len.set(0));
        }
    });
}

fn subtle_shadow_weight(fg: Rgb, shadow: Rgb, base: f64) -> f64 {
    let lum = |(r, g, b): Rgb| 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if lum(shadow) > lum(fg) {
        base * 0.28
    } else {
        base
    }
}

#[allow(clippy::too_many_arguments)]
fn text_cache_hash(
    font_family: &str,
    text: &str,
    size_bits: u64,
    semibold: bool,
    width_px: i32,
    max_lines: i8,
    ellipsize: bool,
    centered: bool,
    fg: [u64; 3],
    shadow: [u64; 3],
    shadow_w_bits: u64,
    sx: u64,
    sy: u64,
) -> u64 {
    let mut h = DefaultHasher::new();
    font_family.hash(&mut h);
    text.hash(&mut h);
    size_bits.hash(&mut h);
    semibold.hash(&mut h);
    width_px.hash(&mut h);
    max_lines.hash(&mut h);
    ellipsize.hash(&mut h);
    centered.hash(&mut h);
    fg.hash(&mut h);
    shadow.hash(&mut h);
    shadow_w_bits.hash(&mut h);
    sx.hash(&mut h);
    sy.hash(&mut h);
    h.finish()
}

#[allow(clippy::too_many_arguments)]
fn cached_text_block(
    cr: &Context,
    font_family: &str,
    size: f64,
    semibold: bool,
    text: &str,
    width: f64,
    max_lines: i8,
    ellipsize: bool,
    centered: bool,
    fg: Rgb,
    shadow: Rgb,
    shadow_weight: f64,
) -> Result<Option<CachedText>, cairo::Error> {
    if text.is_empty() || width <= 1.0 {
        return Ok(None);
    }
    let width_px = width.floor().max(1.0) as i32;
    let (sx, sy) = raster_device_scale(cr);
    let size_bits = size.to_bits();
    let fg_bits = rgb_bits(fg);
    let shadow_bits = rgb_bits(shadow);
    let shadow_w_bits = shadow_weight.to_bits();
    let sx_bits = sx.to_bits();
    let sy_bits = sy.to_bits();
    let hash = text_cache_hash(
        font_family,
        text,
        size_bits,
        semibold,
        width_px,
        max_lines,
        ellipsize,
        centered,
        fg_bits,
        shadow_bits,
        shadow_w_bits,
        sx_bits,
        sy_bits,
    );
    TEXT_CACHE.with(|cache| {
        if let Some(bucket) = cache.borrow().get(&hash) {
            for entry in bucket {
                if entry.size_bits == size_bits
                    && entry.semibold == semibold
                    && entry.width_px == width_px
                    && entry.max_lines == max_lines
                    && entry.ellipsize == ellipsize
                    && entry.centered == centered
                    && entry.fg == fg_bits
                    && entry.shadow == shadow_bits
                    && entry.shadow_w_bits == shadow_w_bits
                    && entry.sx == sx_bits
                    && entry.sy == sy_bits
                    && entry.font_family == font_family
                    && entry.text == text
                {
                    return Ok(entry.value.clone());
                }
            }
        }
        let built = with_measure_context(|mcr| -> Result<Option<CachedText>, cairo::Error> {
            let weight = if semibold {
                Weight::Semibold
            } else {
                Weight::Medium
            };
            let layout = make_layout(mcr, font_family, size, weight, text);
            layout.set_width(width_px * SCALE);
            if max_lines == 1 {
                layout.set_single_paragraph_mode(true);
            } else {
                layout.set_wrap(WrapMode::WordChar);
                if max_lines > 1 {
                    layout.set_height(-i32::from(max_lines));
                }
            }
            if ellipsize {
                layout.set_ellipsize(EllipsizeMode::End);
            }
            layout.set_alignment(if centered {
                Alignment::Center
            } else {
                Alignment::Left
            });

            rasterize_layout(&layout, (sx, sy), fg, shadow, shadow_weight)
        })?;
        let mut map = cache.borrow_mut();
        let total = TEXT_CACHE_LEN.with(|len| {
            let cur = len.get();
            if cur >= 192 {
                map.clear();
                len.set(1);
                1
            } else {
                len.set(cur + 1);
                cur + 1
            }
        });
        let _ = total;
        map.entry(hash).or_default().push(TextCacheEntry {
            font_family: font_family.to_owned(),
            text: text.to_owned(),
            size_bits,
            semibold,
            width_px,
            max_lines,
            ellipsize,
            centered,
            fg: fg_bits,
            shadow: shadow_bits,
            shadow_w_bits,
            sx: sx_bits,
            sy: sy_bits,
            value: built.clone(),
        });
        Ok(built)
    })
}

fn rasterize_layout(
    layout: &PangoLayout,
    (sx, sy): (f64, f64),
    fg: Rgb,
    shadow: Rgb,
    shadow_weight: f64,
) -> Result<Option<CachedText>, cairo::Error> {
    let (ink, logical) = layout.pixel_extents();
    let x0 = ink.x().min(logical.x()) - 2;
    let y0 = ink.y().min(logical.y()) - 2;
    let x1 = (ink.x() + ink.width()).max(logical.x() + logical.width()) + 2;
    let y1 = (ink.y() + ink.height() + 1).max(logical.y() + logical.height() + 1) + 2;
    let lw = x1 - x0;
    let lh = y1 - y0;
    if lw <= 0 || lh <= 0 {
        return Ok(None);
    }
    let surf = ImageSurface::create(
        Format::ARgb32,
        (f64::from(lw) * sx).ceil() as i32 + 1,
        (f64::from(lh) * sy).ceil() as i32 + 1,
    )?;
    surf.set_device_scale(sx, sy);
    let draw_x = (f64::from(-x0) * sx).round() / sx;
    let draw_y = (f64::from(-y0) * sy).round() / sy;
    let eff_shadow = subtle_shadow_weight(fg, shadow, shadow_weight);
    {
        let ctx = Context::new(&surf)?;
        configure_crisp_context(&ctx);
        pangocairo::functions::update_layout(&ctx, layout);
        if eff_shadow > 0.01 {
            ctx.move_to(draw_x, draw_y + 1.0);
            color(&ctx, shadow, eff_shadow);
            pangocairo::functions::show_layout(&ctx, layout);
        }
        ctx.move_to(draw_x, draw_y);
        color(&ctx, fg, 1.0);
        pangocairo::functions::show_layout(&ctx, layout);
    }
    Ok(Some(CachedText {
        surface: surf,
        origin_x: -draw_x,
        origin_y: -draw_y,
        logical_h: logical.height(),
    }))
}

const PERCENT_LABELS: [&str; 101] = [
    "0%", "1%", "2%", "3%", "4%", "5%", "6%", "7%", "8%", "9%",
    "10%", "11%", "12%", "13%", "14%", "15%", "16%", "17%", "18%", "19%",
    "20%", "21%", "22%", "23%", "24%", "25%", "26%", "27%", "28%", "29%",
    "30%", "31%", "32%", "33%", "34%", "35%", "36%", "37%", "38%", "39%",
    "40%", "41%", "42%", "43%", "44%", "45%", "46%", "47%", "48%", "49%",
    "50%", "51%", "52%", "53%", "54%", "55%", "56%", "57%", "58%", "59%",
    "60%", "61%", "62%", "63%", "64%", "65%", "66%", "67%", "68%", "69%",
    "70%", "71%", "72%", "73%", "74%", "75%", "76%", "77%", "78%", "79%",
    "80%", "81%", "82%", "83%", "84%", "85%", "86%", "87%", "88%", "89%",
    "90%", "91%", "92%", "93%", "94%", "95%", "96%", "97%", "98%", "99%",
    "100%",
];

#[inline]
fn percent_label(percent: u8) -> &'static str {
    PERCENT_LABELS[usize::from(percent.min(100))]
}

fn default_text_attrs() -> AttrList {
    let attrs = AttrList::new();
    attrs.insert(AttrFontFeatures::new("tnum=1"));
    attrs
}

fn with_tnum_attrs<R>(f: impl FnOnce(&AttrList) -> R) -> R {
    thread_local! {
        static TNUM: AttrList = default_text_attrs();
    }
    TNUM.with(f)
}

fn make_layout(
    cr: &Context,
    font_family: &str,
    size: f64,
    weight: Weight,
    text: &str,
) -> PangoLayout {
    let layout = pangocairo::functions::create_layout(cr);
    let mut desc = FontDescription::new();
    desc.set_family(font_family);
    desc.set_weight(weight);
    desc.set_absolute_size(size * f64::from(SCALE));
    layout.set_font_description(Some(&desc));
    with_tnum_attrs(|attrs| layout.set_attributes(Some(attrs)));
    layout.set_text(text);
    layout
}

fn measure_cached(
    key: MeasureCacheKey<'_>,
    build: impl FnOnce() -> (i32, i32),
) -> (i32, i32) {
    let mut h = DefaultHasher::new();
    key.kind.hash(&mut h);
    key.font_family.hash(&mut h);
    key.size_bits.hash(&mut h);
    key.width_px.hash(&mut h);
    key.text.hash(&mut h);
    let hash = h.finish();

    MEASURE_CACHE.with(|cache| {
        if let Some(bucket) = cache.borrow().get(&hash) {
            for entry in bucket {
                if entry.kind == key.kind
                    && entry.size_bits == key.size_bits
                    && entry.width_px == key.width_px
                    && entry.font_family == key.font_family
                    && entry.text == key.text
                {
                    return entry.size;
                }
            }
        }
        let size = build();
        let mut map = cache.borrow_mut();
        MEASURE_CACHE_LEN.with(|len| {
            let cur = len.get();
            if cur >= 512 {
                map.clear();
                len.set(1);
            } else {
                len.set(cur + 1);
            }
        });
        map.entry(hash).or_default().push(MeasureCacheEntry {
            kind: key.kind,
            font_family: key.font_family.to_owned(),
            size_bits: key.size_bits,
            width_px: key.width_px,
            text: key.text.to_owned(),
            size,
        });
        size
    })
}

fn with_measure_context<R>(f: impl FnOnce(&Context) -> R) -> R {
    thread_local! {
        static CTX: RefCell<Option<Context>> = const { RefCell::new(None) };
    }
    CTX.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let cr = borrow.get_or_insert_with(|| {
            let surf = ImageSurface::create(Format::ARgb32, 1, 1).expect("1x1 measure surface");
            let c = Context::new(&surf).expect("1x1 measure context");
            configure_crisp_context(&c);
            c
        });
        f(cr)
    })
}

fn measure_card(card: &CardView, width: f64, font_family: &str) -> CardMetrics {
    with_measure_context(|cr| {
        let counter_label = card.counter_label();

        // 1. Compact pill dimensions (horizontal X-axis scale target).
        let (app_tw, _) = measure_cached(
            MeasureCacheKey {
                kind: 0,
                font_family,
                size_bits: 11.5_f64.to_bits(),
                width_px: -1,
                text: &card.app,
            },
            || {
                let layout = make_layout(cr, font_family, 11.5, Weight::Semibold, &card.app);
                layout.set_single_paragraph_mode(true);
                layout.pixel_size()
            },
        );

        let title_tw = if card.pill_title.is_empty() {
            0
        } else {
            measure_cached(
                MeasureCacheKey {
                    kind: 0,
                    font_family,
                    size_bits: 13.5_f64.to_bits(),
                    width_px: -1,
                    text: &card.pill_title,
                },
                || {
                    let layout =
                        make_layout(cr, font_family, 13.5, Weight::Semibold, &card.pill_title);
                    layout.set_single_paragraph_mode(true);
                    layout.pixel_size()
                },
            )
            .0
        };
        let progress_label_width = if card.progress.is_some() {
            let (pw, _) = measure_cached(
                MeasureCacheKey {
                    kind: 0,
                    font_family,
                    size_bits: PROGRESS_LABEL_SIZE.to_bits(),
                    width_px: -1,
                    text: "100%",
                },
                || {
                    let label =
                        make_layout(cr, font_family, PROGRESS_LABEL_SIZE, Weight::Semibold, "100%");
                    label.pixel_size()
                },
            );
            f64::from(pw + 4)
        } else {
            0.0
        };
        let mut natural_text_w = f64::from(app_tw.max(title_tw) + 4);
        if card.progress.is_some() {
            natural_text_w =
                natural_text_w.max(MIN_PILL_PROGRESS_W + PROGRESS_LABEL_GAP + progress_label_width);
        }
        let (pill_width, pill_text_width, pill_badge_width) = if let Some(counter) = &counter_label
        {
            let (btw, _) = measure_cached(
                MeasureCacheKey {
                    kind: 0,
                    font_family,
                    size_bits: 11.0_f64.to_bits(),
                    width_px: -1,
                    text: counter,
                },
                || {
                    let badge_layout = make_layout(cr, font_family, 11.0, Weight::Semibold, counter);
                    badge_layout.set_single_paragraph_mode(true);
                    badge_layout.pixel_size()
                },
            );
            let bw = (f64::from(btw) + 14.0).max(32.0);
            let right_extra = 10.0 + bw + 14.0;
            let pw = (PILL_TEXT_X + natural_text_w + right_extra)
                .ceil()
                .clamp(MIN_PILL_WIDTH, width);
            let ptw = (pw - PILL_TEXT_X - right_extra).max(36.0);
            (pw, ptw, Some(bw))
        } else {
            let pw = (PILL_TEXT_X + natural_text_w + PILL_RIGHT_PAD)
                .ceil()
                .clamp(MIN_PILL_WIDTH, width);
            let ptw = (pw - PILL_TEXT_X - PILL_RIGHT_PAD).max(48.0);
            (pw, ptw, None)
        };

        // 2. Full expanded notification card dimensions.
        let inner_w = (width - PAD_X * 2.0).max(120.0);
        let btn_y = CARD_ICON_Y + (HEADER_H - HEADER_BTN) * 0.5;
        let dismiss_rect = Rect::square(width - PAD_X - HEADER_BTN, btn_y, HEADER_BTN);

        let mut right_limit = dismiss_rect.x - 8.0;
        let (stepper_rect, prev_rect, counter_rect, next_rect) =
            if let Some(counter) = &counter_label {
                let (ctw, _) = measure_cached(
                    MeasureCacheKey {
                        kind: 0,
                        font_family,
                        size_bits: 11.5_f64.to_bits(),
                        width_px: -1,
                        text: counter,
                    },
                    || {
                        let cnt_layout =
                            make_layout(cr, font_family, 11.5, Weight::Semibold, counter);
                        cnt_layout.set_single_paragraph_mode(true);
                        cnt_layout.pixel_size()
                    },
                );
                let arrow_size = 24.0;
                let count_w = (f64::from(ctw) + 10.0).max(28.0);
                let stepper_w = 2.0 + arrow_size + count_w + arrow_size + 2.0;
                let stepper_x = dismiss_rect.x - 6.0 - stepper_w;
                let s_rect = Rect {
                    x: stepper_x,
                    y: btn_y,
                    w: stepper_w,
                    h: HEADER_BTN,
                };
                let p_rect = Rect::square(stepper_x + 2.0, btn_y + 2.0, arrow_size);
                let c_rect = Rect {
                    x: p_rect.x + arrow_size,
                    y: btn_y,
                    w: count_w,
                    h: HEADER_BTN,
                };
                let n_rect = Rect::square(c_rect.x + count_w, btn_y + 2.0, arrow_size);
                right_limit = stepper_x - 8.0;
                (Some(s_rect), Some(p_rect), Some(c_rect), Some(n_rect))
            } else {
                (None, None, None, None)
            };

        let critical_rect = if card.critical {
            let (tw, _) = measure_cached(
                MeasureCacheKey {
                    kind: 0,
                    font_family,
                    size_bits: 10.5_f64.to_bits(),
                    width_px: -1,
                    text: "Critical",
                },
                || {
                    let crit_layout =
                        make_layout(cr, font_family, 10.5, Weight::Semibold, "Critical");
                    crit_layout.set_single_paragraph_mode(true);
                    crit_layout.pixel_size()
                },
            );
            let cw = (f64::from(tw) + 14.0).max(46.0);
            let ch = 20.0;
            let cx = right_limit - cw;
            right_limit = cx - 8.0;
            Some(Rect {
                x: cx,
                y: CARD_ICON_Y + (HEADER_H - ch) * 0.5,
                w: cw,
                h: ch,
            })
        } else {
            None
        };

        let app_x = CARD_ICON_X + CARD_ICON_SIZE + 10.0;
        let app_rect = Rect {
            x: app_x,
            y: CARD_ICON_Y,
            w: (right_limit - app_x).max(24.0),
            h: HEADER_H,
        };

        let mut cursor_y = CARD_ICON_Y + HEADER_H;
        let has_summary = !card.summary.is_empty();
        let has_body = !card.body_segments.is_empty();
        if has_summary || has_body {
            cursor_y += 10.0;
        }

        let summary_rect = if has_summary {
            let sum_px = inner_w.floor().max(1.0) as i32;
            let (_, sh) = measure_cached(
                MeasureCacheKey {
                    kind: 1,
                    font_family,
                    size_bits: 15.5_f64.to_bits(),
                    width_px: sum_px,
                    text: &card.summary,
                },
                || {
                    let layout =
                        make_layout(cr, font_family, 15.5, Weight::Semibold, &card.summary);
                    layout.set_width(sum_px * SCALE);
                    layout.set_wrap(WrapMode::WordChar);
                    layout.set_height(-2);
                    layout.set_ellipsize(EllipsizeMode::End);
                    layout.pixel_size()
                },
            );
            let h = f64::from(sh.max(18));
            let r = Rect {
                x: PAD_X,
                y: cursor_y,
                w: f64::from(sum_px),
                h,
            };
            cursor_y += h;
            Some(r)
        } else {
            None
        };

        let measure_segments = |text_px: i32| -> (Vec<SegmentMetrics>, f64) {
            let mut segments = Vec::with_capacity(card.body_segments.len());
            let mut total = 0.0;
            for (idx, seg) in card.body_segments.iter().enumerate() {
                if idx > 0 {
                    total += BODY_SEGMENT_GAP;
                }
                let rich = seg.rich.as_ref().map(|body| {
                    Rc::new(RichLayout::new(cr, font_family, body, text_px))
                });
                let height = match &rich {
                    Some(layout) => layout.height(),
                    None => {
                        let (_, h) = measure_cached(
                            MeasureCacheKey {
                                kind: 2,
                                font_family,
                                size_bits: 13.0_f64.to_bits(),
                                width_px: text_px,
                                text: &seg.text,
                            },
                            || {
                                let layout =
                                    make_layout(cr, font_family, 13.0, Weight::Medium, &seg.text);
                                layout.set_width(text_px * SCALE);
                                layout.set_wrap(WrapMode::WordChar);
                                layout.pixel_size()
                            },
                        );
                        f64::from(h.max(17))
                    }
                };
                segments.push(SegmentMetrics { height, rich });
                total += height;
            }
            (segments, total)
        };

        let (body_rect, body_segments, body_full_height, body_scrollable, body_text_width) =
            if has_body {
                if has_summary {
                    cursor_y += 4.0;
                }
                let base_px = inner_w.floor().max(1.0) as i32;
                let (base_heights, raw_h_f) = measure_segments(base_px);
                if raw_h_f > MAX_BODY_HEIGHT {
                    let text_px = (inner_w - 10.0).floor().max(80.0) as i32;
                    let (adj_heights, full_h) = measure_segments(text_px);
                    let view_h = MAX_BODY_HEIGHT;
                    let r = Rect {
                        x: PAD_X,
                        y: cursor_y,
                        w: inner_w,
                        h: view_h,
                    };
                    cursor_y += view_h;
                    (Some(r), adj_heights, full_h, true, f64::from(text_px))
                } else {
                    let r = Rect {
                        x: PAD_X,
                        y: cursor_y,
                        w: inner_w,
                        h: raw_h_f,
                    };
                    cursor_y += raw_h_f;
                    (Some(r), base_heights, raw_h_f, false, f64::from(base_px))
                }
            } else {
                (None, Vec::new(), 0.0, false, inner_w)
            };

        let progress_rect = card.progress.map(|_| {
            cursor_y += 9.0;
            let row = Rect {
                x: PAD_X,
                y: cursor_y,
                w: inner_w,
                h: 16.0,
            };
            cursor_y += row.h;
            row
        });

        let mut action_rects = Vec::with_capacity(card.actions.len());
        let mut actions_total_width = 0.0;
        let actions_viewport = if !card.actions.is_empty() {
            cursor_y += 11.0;
            let vp = Rect {
                x: PAD_X,
                y: cursor_y,
                w: inner_w,
                h: ACTION_H,
            };
            let mut ax = PAD_X;
            for (idx, action) in card.actions.iter().enumerate() {
                if idx > 0 {
                    ax += 8.0;
                }
                let (tw, _) = measure_cached(
                    MeasureCacheKey {
                        kind: 3,
                        font_family,
                        size_bits: 12.5_f64.to_bits(),
                        width_px: 152,
                        text: &action.label,
                    },
                    || {
                        let layout =
                            make_layout(cr, font_family, 12.5, Weight::Semibold, &action.label);
                        layout.set_single_paragraph_mode(true);
                        layout.set_width(152 * SCALE);
                        layout.set_ellipsize(EllipsizeMode::End);
                        layout.pixel_size()
                    },
                );
                let bw = (f64::from(tw) + 22.0).clamp(56.0, 176.0);
                action_rects.push(Rect {
                    x: ax,
                    y: cursor_y,
                    w: bw,
                    h: ACTION_H,
                });
                ax += bw;
            }
            actions_total_width = (ax - PAD_X).max(0.0);
            cursor_y += ACTION_H;
            Some(vp)
        } else {
            None
        };

        let height = (cursor_y + PAD_Y).ceil().max(64.0);
        CardMetrics {
            pill_width,
            pill_text_width,
            pill_badge_width,
            width,
            height,
            dismiss_rect,
            stepper_rect,
            prev_rect,
            counter_rect,
            next_rect,
            critical_rect,
            app_rect,
            summary_rect,
            body_rect,
            body_segments,
            body_full_height,
            body_scrollable,
            body_text_width,
            progress_rect,
            progress_label_width,
            actions_viewport,
            action_rects,
            actions_total_width,
        }
    })
}

struct BodySlot<'a> {
    segment: &'a BodySegment,
    metrics: &'a SegmentMetrics,
    top: f64,
    roll: f64,
}

impl BodySlot<'_> {
    fn height(&self) -> f64 {
        self.metrics.height * self.roll
    }
}

fn body_slots(face: &Face<CardView>) -> impl Iterator<Item = BodySlot<'_>> {
    let all_full = face.all_segments_full();
    face.card
        .body_segments
        .iter()
        .zip(&face.card.metrics.body_segments)
        .enumerate()
        .scan(0.0, move |cursor, (idx, (segment, metrics))| {
            let roll = if all_full {
                1.0
            } else {
                face.segment_roll(segment.seq)
            };
            if idx > 0 {
                *cursor += BODY_SEGMENT_GAP * roll;
            }
            let slot = BodySlot {
                segment,
                metrics,
                top: *cursor,
                roll,
            };
            *cursor += slot.height();
            Some(slot)
        })
}

fn body_viewport(face: &Face<CardView>, mut rect: Rect, raw_scroll: f64) -> (Rect, f64) {
    let full_height = if face.all_segments_full() {
        face.card.metrics.body_full_height
    } else {
        body_slots(face)
            .last()
            .map_or(0.0, |slot| slot.top + slot.height())
    };
    rect.h = rect.h.min(full_height);
    let scroll = raw_scroll.clamp(0.0, full_height - rect.h);
    (rect, scroll)
}

fn body_link_at(
    face: &Face<CardView>,
    raw_scroll: f64,
    x: f64,
    y: f64,
) -> Option<(ControlId, Rect)> {
    let body = face.card.metrics.body_rect?;
    let (viewport, scroll) = body_viewport(face, body, raw_scroll);
    if !viewport.contains(x, y, 0.0) {
        return None;
    }
    for slot in body_slots(face).filter(|slot| slot.roll >= 0.998) {
        let Some(layout) = &slot.metrics.rich else {
            continue;
        };
        for (index, rects) in layout.links() {
            for rect in rects {
                let top = body.y + slot.top + rect.y - scroll;
                let y0 = top.max(viewport.y);
                let y1 = (top + rect.h).min(viewport.y + viewport.h);
                let bounds = Rect {
                    x: body.x + rect.x,
                    y: y0,
                    h: y1 - y0,
                    ..*rect
                };
                if bounds.w > 0.0 && bounds.h > 0.0 && bounds.contains(x, y, 0.0) {
                    return Some((ControlId::BodyLink(slot.segment.seq, index), bounds));
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn draw_face(
    cr: &Context,
    face: &Face<CardView>,
    is_primary_face: bool,
    center_x: f64,
    base_top: f64,
    unscaled_shell_w: f64,
    motion: &Motion<CardView>,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
    keyboard_link: Option<ControlId>,
) -> Result<(), cairo::Error> {
    let card = &face.card;
    let m = &card.metrics;
    let accent = if card.critical {
        palette.accent_windows
    } else {
        palette.accent_action
    };
    let shell_left = center_x - unscaled_shell_w * 0.5;
    let draw_progress = |row: Rect, height, opacity| -> Result<(), cairo::Error> {
        let Some(percent) = card.progress else {
            return Ok(());
        };
        SilkBar {
            x: row.x,
            center_y: row.y + row.h * 0.5,
            width: row.w - m.progress_label_width - PROGRESS_LABEL_GAP,
            height,
            accent,
            accent_opacity: 0.94,
            track: palette.divider,
            track_opacity: if material.high_contrast { 0.34 } else { 0.16 },
            opacity,
        }
        .draw(cr, &face.progress)?;
        draw_single_line_cached(
            cr,
            font_family,
            PROGRESS_LABEL_SIZE,
            true,
            percent_label(percent),
            Rect {
                x: row.x + row.w - m.progress_label_width,
                w: m.progress_label_width,
                ..row
            },
            true,
            palette.text_primary,
            palette.text_shadow,
            opacity,
        )
    };

    // 1. Persistent notification icon plate: starts centered inside the 50×50 circle,
    // glides with the left cap during horizontal X-expansion, and morphs smoothly into
    // the card header slot on click.
    let icon_pose: IconPose = motion.icon_pose();
    let tilt = if is_primary_face {
        motion.icon_tilt()
    } else {
        0.0
    };
    draw_icon_plate(
        cr,
        Rect::square(shell_left + icon_pose.x, base_top + icon_pose.y, icon_pose.size),
        icon_pose.radius,
        card.icon.as_ref(),
        accent,
        tilt,
        material.high_contrast,
        alpha,
    )?;

    // 2. Compact pill text (Stage 2: Header `app` + Title `pill_title` revealed as X scales up).
    let pill_alpha = alpha * motion.pill_text_alpha(m.pill_width);
    if pill_alpha > 0.005 {
        let slide_in = (1.0 - motion.pill_text_alpha(m.pill_width)) * -6.0;
        let tx = shell_left + PILL_TEXT_X + slide_in;
        let app_color = if card.critical {
            lerp_rgb(palette.accent_windows, palette.text_primary, 0.30)
        } else {
            lerp_rgb(palette.text_suggestion, palette.text_primary, 0.32)
        };

        let has_progress = card.progress.is_some();
        if card.pill_title.is_empty() {
            draw_single_line_cached(
                cr,
                font_family,
                13.0,
                true,
                &card.app,
                Rect {
                    x: tx,
                    y: base_top,
                    w: m.pill_text_width,
                    h: if has_progress { 34.0 } else { CIRCLE_SIZE },
                },
                false,
                palette.text_primary,
                palette.text_shadow,
                pill_alpha,
            )?;
        } else {
            draw_single_line_cached(
                cr,
                font_family,
                11.5,
                true,
                &card.app,
                Rect {
                    x: tx,
                    y: base_top + if has_progress { 3.0 } else { 7.5 },
                    w: m.pill_text_width,
                    h: 15.5,
                },
                false,
                app_color,
                palette.text_shadow,
                pill_alpha,
            )?;
            draw_single_line_cached(
                cr,
                font_family,
                13.5,
                true,
                &card.pill_title,
                Rect {
                    x: tx,
                    y: base_top + if has_progress { 16.0 } else { 23.5 },
                    w: m.pill_text_width,
                    h: 19.0,
                },
                false,
                palette.text_primary,
                palette.text_shadow,
                pill_alpha,
            )?;
        }
        draw_progress(
            Rect {
                x: tx,
                y: base_top + 34.0,
                w: m.pill_text_width,
                h: 14.0,
            },
            // The pill leaves little room between its title and its lower edge.
            4.5,
            pill_alpha,
        )?;
    }

    // 3. Expanded full notification card content (Stage 3: shown after clicking the pill).
    let card_alpha = alpha * motion.card_content_alpha();
    if card_alpha <= 0.005 {
        return Ok(());
    }

    let card_left = center_x - m.width * 0.5;
    cr.save()?;
    cr.translate(card_left, base_top);

    let app_color = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.35);
    draw_single_line_cached(
        cr,
        font_family,
        12.5,
        true,
        &card.app,
        m.app_rect,
        false,
        app_color,
        palette.text_shadow,
        card_alpha,
    )?;

    if let Some(crit_r) = m.critical_rect {
        rounded_rect(cr, crit_r.x, crit_r.y, crit_r.w, crit_r.h, crit_r.h * 0.5);
        color(
            cr,
            palette.capsule_fill(),
            material.pill_opacity() * card_alpha,
        );
        cr.fill_preserve()?;
        color(cr, accent, 0.20 * card_alpha);
        cr.fill_preserve()?;
        cr.set_line_width(if material.high_contrast { 1.5 } else { 1.0 });
        color(
            cr,
            accent,
            (if material.high_contrast { 1.0 } else { 0.72 }) * card_alpha,
        );
        cr.stroke()?;

        draw_single_line_cached(
            cr,
            font_family,
            10.5,
            true,
            "Critical",
            crit_r,
            true,
            palette.text_primary,
            palette.text_shadow,
            card_alpha,
        )?;
    }

    let focus_for = |id| {
        if is_primary_face {
            motion.control_focus(id)
        } else {
            0.0
        }
    };
    let pressed_for = |id| is_primary_face && motion.active_pressed(id);

    if let Some(sum_r) = m.summary_rect {
        if let Some(cached) = cached_text_block(
            cr,
            font_family,
            15.5,
            true,
            &card.summary,
            sum_r.w,
            2,
            true,
            false,
            palette.text_primary,
            palette.text_shadow,
            0.72,
        )? {
            paint_surface(
                cr,
                &cached.surface,
                sum_r.x + cached.origin_x,
                sum_r.y + cached.origin_y,
                card_alpha,
            )?;
        }
    }

    let mut below_body_offset = 0.0;
    if let Some(body_r) = m.body_rect {
        let raw_scroll = if is_primary_face {
            motion.body_scroll()
        } else {
            face.frozen_body_scroll
        };
        let (viewport, scroll_y) = body_viewport(face, body_r, raw_scroll);
        below_body_offset = viewport.h - body_r.h;

        if m.body_scrollable {
            cr.save()?;
            cr.rectangle(body_r.x - 1.0, body_r.y, body_r.w + 2.0, body_r.h);
            cr.clip();
        }

        for slot in body_slots(face) {
            let slot_h = slot.height();
            let draw_top = body_r.y + slot.top - scroll_y;
            if m.body_scrollable && draw_top > body_r.y + body_r.h + 2.0 {
                break;
            }
            let visible = !m.body_scrollable || draw_top + slot_h >= body_r.y - 2.0;
            if slot_h <= 0.25 || !visible {
                continue;
            }
            let rolling = slot.roll < 0.998;
            let smooth =
                rolling || (m.body_scrollable && is_primary_face && motion.is_body_scrolling());
            let (y, opacity) = if rolling {
                // Roll-from-top reveal against the growing body slot.
                cr.save()?;
                cr.rectangle(body_r.x - 2.0, draw_top, body_r.w + 4.0, slot_h + 2.0);
                cr.clip();
                (
                    draw_top - (1.0 - slot.roll) * slot.metrics.height,
                    card_alpha * smoothstep(0.0, 0.55, slot.roll),
                )
            } else {
                (draw_top, card_alpha)
            };
            if let Some(rich) = &slot.metrics.rich {
                rich.paint(
                    cr,
                    body_r.x,
                    y,
                    opacity,
                    smooth,
                    palette,
                    material.high_contrast,
                )?;
                if let Some(ControlId::BodyLink(seq, link)) = keyboard_link {
                    if seq == slot.segment.seq {
                        for rect in rich.link_rects(link) {
                            rounded_rect(
                                cr,
                                body_r.x + rect.x - 1.0,
                                y + rect.y,
                                rect.w + 2.0,
                                rect.h,
                                2.0,
                            );
                            color(cr, palette.text_primary, opacity);
                            cr.set_line_width(1.0);
                            cr.stroke()?;
                        }
                    }
                }
            } else if let Some(cached) = cached_text_block(
                cr,
                font_family,
                13.0,
                false,
                &slot.segment.text,
                m.body_text_width,
                0,
                false,
                false,
                palette.text_capsule,
                palette.text_shadow,
                0.65,
            )? {
                let paint = if smooth {
                    paint_surface_smooth
                } else {
                    paint_surface
                };
                paint(
                    cr,
                    &cached.surface,
                    body_r.x + cached.origin_x,
                    y + cached.origin_y,
                    opacity,
                )?;
            }
            if rolling {
                cr.restore()?;
            }
        }

        if m.body_scrollable {
            cr.restore()?;

            let track_x = body_r.x + body_r.w - 4.0;
            let track_h = (body_r.h - 2.0).max(16.0);
            let track_y = body_r.y + 1.0;
            rounded_rect(cr, track_x, track_y, 4.0, track_h, 2.0);
            color(
                cr,
                palette.divider,
                (if material.high_contrast { 0.30 } else { 0.10 }) * card_alpha,
            );
            cr.fill()?;

            let thumb_h = (track_h * (body_r.h / m.body_full_height.max(1.0))).clamp(18.0, track_h);
            let max_scroll = (m.body_full_height - body_r.h).max(1.0);
            let thumb_y = track_y + (track_h - thumb_h) * (scroll_y / max_scroll).clamp(0.0, 1.0);
            rounded_rect(cr, track_x, thumb_y, 4.0, thumb_h, 2.0);
            let thumb_rgb = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.35);
            color(
                cr,
                thumb_rgb,
                (if material.high_contrast { 0.95 } else { 0.56 }) * card_alpha,
            );
            cr.fill()?;
        }
    }

    if let Some(row) = m.progress_rect {
        draw_progress(
            Rect {
                y: row.y + below_body_offset,
                ..row
            },
            6.0,
            card_alpha,
        )?;
    }

    if let Some(vp) = m.actions_viewport {
        let scroll_x = if is_primary_face {
            motion.action_scroll()
        } else {
            face.frozen_action_scroll
        };
        let vp_y = vp.y + below_body_offset;
        cr.save()?;
        cr.rectangle(vp.x - 2.0, vp_y - 3.0, vp.w + 4.0, vp.h + 6.0);
        cr.clip();
        for (idx, (rect, action)) in m.action_rects.iter().zip(&card.actions).enumerate() {
            let shifted = Rect {
                x: rect.x - scroll_x,
                y: rect.y + below_body_offset,
                ..*rect
            };
            if shifted.x + shifted.w < vp.x - 4.0 || shifted.x > vp.x + vp.w + 4.0 {
                continue;
            }
            let ctrl = ControlId::Action(idx);
            draw_action_button(
                cr,
                shifted,
                &action.label,
                idx == 0,
                focus_for(ctrl),
                pressed_for(ctrl),
                accent,
                palette,
                material.high_contrast,
                font_family,
                card_alpha,
            )?;
        }
        cr.restore()?;
    }

    cr.restore()
}

/// Draws persistent chrome that stays anchored in place across stacked-notification morphs
/// (`Continuity over teleportation`): the compact pill counter badge (`1/4`) and the expanded
/// box's `[ ‹ 1/4 › ]` stepper + `[ × ]` dismiss button.
#[allow(clippy::too_many_arguments)]
fn draw_persistent_chrome(
    cr: &Context,
    card: &CardView,
    center_x: f64,
    base_top: f64,
    unscaled_shell_w: f64,
    motion: &Motion<CardView>,
    palette: &Palette,
    material: Material,
    font_family: &str,
    env_alpha: f64,
) -> Result<(), cairo::Error> {
    let m = &card.metrics;
    let stack_alpha = motion.stack_chrome_alpha();
    let counter_label = card.counter_label();

    // 1. Compact pill counter capsule (`1/4` anchored to the live right cap of the pill).
    let pill_badge_alpha = env_alpha * stack_alpha * motion.pill_text_alpha(m.pill_width);
    if pill_badge_alpha > 0.005 {
        if let (Some(bw), Some(counter)) = (m.pill_badge_width, &counter_label) {
            let bh = 22.0;
            let shell_right = center_x + unscaled_shell_w * 0.5;
            let bx = shell_right - 14.0 - bw;
            let by = base_top + (CIRCLE_SIZE - bh) * 0.5;
            let accent = if card.critical {
                palette.accent_windows
            } else {
                palette.accent_action
            };

            rounded_rect(cr, bx, by, bw, bh, bh * 0.5);
            color(cr, palette.recessed_fill(), 0.72 * pill_badge_alpha);
            cr.fill_preserve()?;
            color(cr, accent, 0.12 * pill_badge_alpha);
            cr.fill_preserve()?;
            cr.set_line_width(if material.high_contrast { 1.3 } else { 0.9 });
            color(
                cr,
                palette.capsule_border,
                (if material.high_contrast { 0.90 } else { 0.36 }) * pill_badge_alpha,
            );
            cr.stroke()?;

            let fg = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.78);
            draw_single_line_cached(
                cr,
                font_family,
                11.0,
                true,
                counter,
                Rect {
                    x: bx + 4.0,
                    y: by,
                    w: (bw - 8.0).max(12.0),
                    h: bh,
                },
                true,
                fg,
                palette.text_shadow,
                pill_badge_alpha,
            )?;
        }
    }

    // 2. Expanded card header controls (`[ ‹ 1/4 › ]` + `[ × ]`).
    let header_alpha = env_alpha * motion.card_content_alpha();
    if header_alpha <= 0.005 {
        return Ok(());
    }

    let card_left = center_x - m.width * 0.5;
    cr.save()?;
    cr.translate(card_left, base_top);

    let stepper_alpha = header_alpha * stack_alpha;
    if stepper_alpha > 0.005 {
        if let (Some(sr), Some(prev_r), Some(cnt_r), Some(next_r), Some(counter)) = (
            m.stepper_rect,
            m.prev_rect,
            m.counter_rect,
            m.next_rect,
            &counter_label,
        ) {
            rounded_rect(cr, sr.x, sr.y, sr.w, sr.h, 9.0);
            color(cr, palette.recessed_fill(), 0.52 * stepper_alpha);
            cr.fill_preserve()?;
            cr.set_line_width(if material.high_contrast { 1.4 } else { 0.9 });
            color(
                cr,
                palette.capsule_border,
                (if material.high_contrast { 0.85 } else { 0.28 }) * stepper_alpha,
            );
            cr.stroke()?;

            draw_icon_control(
                cr,
                prev_r,
                7.0,
                Glyph::ChevronLeft,
                card.prev_enabled(),
                motion.control_focus(ControlId::Prev),
                motion.active_pressed(ControlId::Prev),
                palette,
                material.high_contrast,
                stepper_alpha,
            )?;

            let cnt_fg = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.74);
            draw_single_line_cached(
                cr,
                font_family,
                11.5,
                true,
                counter,
                cnt_r,
                true,
                cnt_fg,
                palette.text_shadow,
                stepper_alpha,
            )?;

            draw_icon_control(
                cr,
                next_r,
                7.0,
                Glyph::ChevronRight,
                card.next_enabled(),
                motion.control_focus(ControlId::Next),
                motion.active_pressed(ControlId::Next),
                palette,
                material.high_contrast,
                stepper_alpha,
            )?;
        }
    }

    if !card.locked {
        draw_icon_control(
            cr,
            m.dismiss_rect,
            8.0,
            Glyph::Close,
            true,
            motion.control_focus(ControlId::Dismiss),
            motion.active_pressed(ControlId::Dismiss),
            palette,
            material.high_contrast,
            header_alpha,
        )?;
    }

    cr.restore()
}

fn pixbuf_surface(pixbuf: &Pixbuf) -> Result<ImageSurface, cairo::Error> {
    thread_local! {
        static CACHE: RefCell<HashMap<usize, (glib::WeakRef<Pixbuf>, ImageSurface)>> =
            RefCell::new(HashMap::new());
    }
    let key = pixbuf.as_ptr() as usize;
    CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some((weak, surface)) = map.get(&key) {
            if weak.upgrade().is_some_and(|alive| alive == *pixbuf) {
                return Ok(surface.clone());
            }
        }
        let surface = ImageSurface::create(Format::ARgb32, pixbuf.width(), pixbuf.height())?;
        {
            let ctx = Context::new(&surface)?;
            ctx.set_operator(cairo::Operator::Source);
            ctx.set_source_pixbuf(pixbuf, 0.0, 0.0);
            ctx.paint()?;
        }
        if map.len() >= 64 {
            map.retain(|_, (weak, _)| weak.upgrade().is_some());
            if map.len() >= 64 {
                map.clear();
            }
        }
        map.insert(key, (pixbuf.downgrade(), surface.clone()));
        Ok(surface)
    })
}

#[allow(clippy::too_many_arguments)]
fn draw_icon_plate(
    cr: &Context,
    rect: Rect,
    radius: f64,
    pixbuf: Option<&Pixbuf>,
    tint: Rgb,
    tilt: f64,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let plate = rect.w;

    cr.save()?;
    cr.translate(cx, cy);
    if tilt.abs() >= 0.003 {
        cr.rotate(tilt);
    }

    rounded_rect(cr, -plate * 0.5, -plate * 0.5, plate, plate, radius);
    color(cr, tint, 0.16 * alpha);
    cr.fill_preserve()?;
    color(
        cr,
        tint,
        (if high_contrast { 0.90 } else { 0.38 }) * alpha,
    );
    cr.set_line_width(if high_contrast { 1.4 } else { 0.9 });
    cr.stroke()?;

    if let Some(image) = pixbuf {
        let iw = f64::from(image.width().max(1));
        let ih = f64::from(image.height().max(1));
        let max_inner = plate - 8.0;
        let s = max_inner / iw.max(ih);
        let dw = iw * s;
        let dh = ih * s;
        // Clip image concentrically (circle in compact pill, rounded square in card).
        let img_radius = (radius - 4.0).clamp(5.5, dw.min(dh) * 0.5);

        cr.save()?;
        rounded_rect(cr, -dw * 0.5, -dh * 0.5, dw, dh, img_radius);
        cr.clip();
        cr.scale(s, s);
        if let Ok(surf) = pixbuf_surface(image) {
            cr.set_source_surface(&surf, -iw * 0.5, -ih * 0.5)?;
        } else {
            cr.set_source_pixbuf(image, -iw * 0.5, -ih * 0.5);
        }
        cr.source().set_filter(cairo::Filter::Best);
        if alpha >= 0.996 {
            cr.paint()?;
        } else {
            cr.paint_with_alpha(alpha)?;
        }
        cr.restore()?;
    } else {
        let icon_size = 19.5;
        cr.save()?;
        cr.translate(-icon_size * 0.5, -icon_size * 0.5);
        cr.scale(icon_size / 24.0, icon_size / 24.0);
        color(cr, tint, alpha);
        draw_glyph(cr, Glyph::Bell)?;
        cr.restore()?;
    }

    cr.restore()
}

#[allow(clippy::too_many_arguments)]
fn draw_icon_control(
    cr: &Context,
    rect: Rect,
    radius: f64,
    icon: Glyph,
    sensitive: bool,
    focus: f64,
    pressed: bool,
    palette: &Palette,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let zoom = if !sensitive {
        1.0
    } else if pressed {
        0.94
    } else {
        1.0 + 0.02 * focus
    };

    cr.save()?;
    cr.translate(cx, cy);
    if (zoom - 1.0).abs() >= 1e-4 {
        cr.scale(zoom, zoom);
    }

    if sensitive && (pressed || focus > 0.005) {
        let bg_alpha = if pressed { 0.84 } else { 0.68 * focus } * alpha;
        rounded_rect(cr, -rect.w * 0.5, -rect.h * 0.5, rect.w, rect.h, radius);
        color(cr, palette.recessed_fill(), bg_alpha);
        cr.fill_preserve()?;
        cr.set_line_width(if high_contrast { 1.4 } else { 0.9 });
        let border_tint = lerp_rgb(palette.capsule_border, palette.text_primary, 0.25 * focus);
        let border_alpha = if high_contrast {
            0.95 * focus.max(f64::from(pressed))
        } else if pressed {
            0.64
        } else {
            0.38 * focus
        } * alpha;
        color(cr, border_tint, border_alpha);
        cr.stroke()?;
    }

    let glyph_size = match icon {
        Glyph::ChevronLeft | Glyph::ChevronRight => 15.5,
        _ => 16.5,
    };
    cr.translate(-glyph_size * 0.5, -glyph_size * 0.5);
    cr.scale(glyph_size / 24.0, glyph_size / 24.0);
    if sensitive {
        let t = if pressed {
            1.0
        } else {
            (0.45 + 0.55 * focus).clamp(0.0, 1.0)
        };
        let fg = lerp_rgb(palette.text_suggestion, palette.text_primary, t);
        color(cr, fg, alpha);
    } else {
        color(cr, palette.text_suggestion, 0.36 * alpha);
    }
    draw_glyph(cr, icon)?;
    cr.restore()
}

#[allow(clippy::too_many_arguments)]
fn draw_action_button(
    cr: &Context,
    rect: Rect,
    label_text: &str,
    primary: bool,
    focus: f64,
    pressed: bool,
    accent: Rgb,
    palette: &Palette,
    high_contrast: bool,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let zoom = if pressed {
        0.97
    } else {
        1.0 + 0.018 * focus
    };

    cr.save()?;
    cr.translate(cx, cy);
    if (zoom - 1.0).abs() >= 1e-4 {
        cr.scale(zoom, zoom);
    }

    rounded_rect(cr, -rect.w * 0.5, -rect.h * 0.5, rect.w, rect.h, 9.0);
    if primary {
        let fill_a = if pressed {
            0.32
        } else {
            0.15 + 0.12 * focus
        } * alpha;
        color(cr, accent, fill_a);
        cr.fill_preserve()?;
        cr.set_line_width(if high_contrast { 1.6 } else { 1.0 });
        let stroke_a = if high_contrast {
            1.0
        } else if pressed {
            0.82
        } else {
            0.48 + 0.30 * focus
        } * alpha;
        color(cr, accent, stroke_a);
        cr.stroke()?;
    } else {
        let boost = if pressed { 0.14 } else { 0.09 * focus };
        color(cr, palette.recessed_fill(), (0.68 + boost) * alpha);
        cr.fill_preserve()?;
        cr.set_line_width(if high_contrast { 1.5 } else { 0.95 });
        let border_tint = lerp_rgb(palette.capsule_border, palette.text_primary, 0.28 * focus);
        let stroke_a = if high_contrast {
            0.95
        } else if pressed {
            0.64
        } else {
            0.32 + 0.26 * focus
        } * alpha;
        color(cr, border_tint, stroke_a);
        cr.stroke()?;
    }

    let text_rect = Rect {
        x: -rect.w * 0.5 + 10.0,
        y: -rect.h * 0.5,
        w: (rect.w - 20.0).max(16.0),
        h: rect.h,
    };
    draw_single_line_cached(
        cr,
        font_family,
        12.5,
        true,
        label_text,
        text_rect,
        true,
        palette.text_primary,
        palette.text_shadow,
        alpha,
    )?;

    cr.restore()
}

#[allow(clippy::too_many_arguments)]
fn draw_single_line_cached(
    cr: &Context,
    font_family: &str,
    size: f64,
    semibold: bool,
    text: &str,
    rect: Rect,
    centered: bool,
    fg: Rgb,
    shadow: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    if text.is_empty() || alpha <= 0.004 || rect.w <= 1.0 {
        return Ok(());
    }
    if let Some(cached) = cached_text_block(
        cr,
        font_family,
        size,
        semibold,
        text,
        rect.w,
        1,
        true,
        centered,
        fg,
        shadow,
        0.72,
    )? {
        let y = rect.y + (rect.h - f64::from(cached.logical_h)) * 0.5;
        paint_surface(
            cr,
            &cached.surface,
            rect.x + cached.origin_x,
            y + cached.origin_y,
            alpha,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Glyph {
    Bell,
    Close,
    ChevronLeft,
    ChevronRight,
}

/// Drawn in a 24 × 24 grid with ReCircles's rounded stroke weight.
fn draw_glyph(cr: &Context, icon: Glyph) -> Result<(), cairo::Error> {
    cr.new_path();
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.75);
    match icon {
        Glyph::Bell => {
            cr.move_to(12.0, 3.8);
            cr.curve_to(8.1, 3.8, 6.4, 6.6, 6.4, 9.6);
            cr.curve_to(6.4, 13.5, 4.5, 15.0, 4.2, 16.0);
            cr.line_to(19.8, 16.0);
            cr.curve_to(19.5, 15.0, 17.6, 13.5, 17.6, 9.6);
            cr.curve_to(17.6, 6.6, 15.9, 3.8, 12.0, 3.8);
            cr.close_path();
            cr.new_sub_path();
            cr.arc(12.0, 17.8, 2.3, 0.12 * TAU, 0.38 * TAU);
        }
        Glyph::Close => {
            cr.move_to(7.0, 7.0);
            cr.line_to(17.0, 17.0);
            cr.move_to(17.0, 7.0);
            cr.line_to(7.0, 17.0);
        }
        Glyph::ChevronLeft => {
            cr.move_to(14.2, 6.8);
            cr.line_to(9.0, 12.0);
            cr.line_to(14.2, 17.2);
        }
        Glyph::ChevronRight => {
            cr.move_to(9.8, 6.8);
            cr.line_to(15.0, 12.0);
            cr.line_to(9.8, 17.2);
        }
    }
    cr.stroke()
}

fn tick_dt(
    previous: &Cell<Option<i64>>,
    now: i64,
    started: i64,
    mapped_at_start: bool,
    refresh_interval_us: i64,
) -> f64 {
    match previous.get() {
        Some(prev) => {
            if now <= prev {
                return 0.0;
            }
            previous.set(Some(now));
            ((now - prev) as f64 / 1_000_000.0).min(MAX_TICK_DT)
        }
        None => {
            previous.set(Some(now));
            if !mapped_at_start {
                return 0.0;
            }
            let frame_dt = if refresh_interval_us > 0 {
                (refresh_interval_us as f64 / 1_000_000.0).min(MAX_TICK_DT)
            } else {
                1.0 / 60.0
            };
            ((now - started).max(0) as f64 / 1_000_000.0).min(frame_dt)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_row_reserves_one_peer_slot_across_hover_changes() {
        let slot = |shown_at_us, target_width| IslandSlotState {
            visible: true,
            shown_at_us,
            target_width,
            minimized: false,
        };
        let peers = [
            PeerSlot {
                role: IslandRole::Reisland,
                state: slot(1, 180.0),
            },
            PeerSlot {
                role: IslandRole::Jamewi,
                state: slot(2, 200.0),
            },
        ];
        let row = |width, previous| {
            ProgressRow::measure(
                [
                    (slot(3, width), 160.0, 380.0),
                    (slot(4, 190.0), 190.0, 380.0),
                ]
                .into_iter(),
                &peers,
                1200.0,
                previous,
            )
            .unwrap()
        };
        let compact = row(160.0, IslandSlotState::HIDDEN);
        let expanded = row(380.0, compact.slot);
        assert_eq!(compact.scale, expanded.scale);
        assert_eq!(compact.slot.shown_at_us, expanded.slot.shown_at_us);
        for row in [compact, expanded] {
            let left = row.left * row.scale;
            let right = left + row.slot.target_width;
            assert!(left >= 90.0 + ISLAND_GAP - 0.01 || right <= -90.0 - ISLAND_GAP + 0.01);
            assert!(left >= -600.01 && right <= 600.01);
            assert_eq!(row.top * row.scale, crate::motion::SURFACE_TOP);
        }
    }

    #[test]
    fn wrapped_link_hit_areas_follow_body_scroll_and_clipping() {
        let markup = format!(
            "{}<a href=\"https://example.com\">{}</a>",
            "Earlier text.\n".repeat(12),
            "A wrapped report title with several words and more details for the reader."
        );
        let (plain, rich) = crate::body::RichBody::parse(markup);
        let mut card = sample_card("Files", "Backup", &plain, 1, false, (0, 1));
        card.body_segments[0].rich = rich.map(Rc::new);
        card.metrics = measure_card(&card, MIN_PANEL_WIDTH, "Sans");
        let body = card.metrics.body_rect.unwrap();
        let last_rect = *card.metrics.body_segments[0]
            .rich
            .as_ref()
            .unwrap()
            .link_rects(0)
            .last()
            .unwrap();
        assert!(card.metrics.body_scrollable);
        assert!(last_rect.y > body.h);

        let seq = card.body_segments[0].seq;
        let max_scroll = card.metrics.body_full_height - body.h;
        let layout = TargetLayout {
            action_count: card.actions.len(),
            pill_width: card.metrics.pill_width,
            card_size: (card.metrics.width, card.metrics.height),
            critical: false,
            stacked: false,
            progress: None,
        };
        let mut motion = Motion::default();
        motion.show(card, Stage::Expanded, layout, 100, false, CardView::same_id);
        let face = motion.faces.last().unwrap();
        let (x, y) = last_rect.center();
        let x = body.x + x;
        let y = body.y + y - max_scroll;
        assert!(body_link_at(face, 0.0, x, y).is_none());
        assert_eq!(
            body_link_at(face, max_scroll, x, y).unwrap().0,
            ControlId::BodyLink(seq, 0)
        );
        assert!(body_link_at(face, max_scroll, x, body.y + body.h + 1.0).is_none());
    }
    use crate::motion::SURFACE_TOP;

    fn sample_card(
        app: &str,
        summary: &str,
        body: &str,
        actions: usize,
        critical: bool,
        stack_pos: (usize, usize),
    ) -> CardView {
        let acts = (0..actions)
            .map(|i| Action {
                key: format!("a{i}"),
                label: format!("Action button {i}"),
            })
            .collect();
        let mut card = CardView {
            id: 1,
            revision: 1,
            stack_pos,
            critical,
            locked: false,
            rich_images_loaded: 0,
            font_gen: 1,
            app: app.into(),
            pill_title: if !summary.is_empty() {
                summary.into()
            } else {
                body.into()
            },
            summary: summary.into(),
            body_segments: if body.trim().is_empty() {
                Vec::new()
            } else {
                vec![BodySegment {
                    seq: 1,
                    text: body.trim().into(),
                    rich: None,
                }]
            },
            icon: None,
            actions: acts,
            progress: None,
            metrics: CardMetrics {
                pill_width: MIN_PILL_WIDTH,
                pill_text_width: 0.0,
                pill_badge_width: None,
                width: BASE_PANEL_WIDTH,
                height: 0.0,
                dismiss_rect: Rect::default(),
                stepper_rect: None,
                prev_rect: None,
                counter_rect: None,
                next_rect: None,
                critical_rect: None,
                app_rect: Rect::default(),
                summary_rect: None,
                body_rect: None,
                body_segments: Vec::new(),
                body_full_height: 0.0,
                body_scrollable: false,
                body_text_width: 0.0,
                progress_rect: None,
                progress_label_width: 0.0,
                actions_viewport: None,
                action_rects: Vec::new(),
                actions_total_width: 0.0,
            },
        };
        card.metrics = measure_card(&card, BASE_PANEL_WIDTH, "Sans");
        card
    }

    #[test]
    fn compact_pill_and_expanded_card_metrics_and_rendering_work_across_all_stages() {
        let short = sample_card("Discord", "Alex", "Hey!", 0, false, (0, 1));
        assert!(short.metrics.pill_width >= MIN_PILL_WIDTH && short.metrics.pill_width < 260.0);
        assert!(short.metrics.stepper_rect.is_none());
        assert!(short.metrics.pill_badge_width.is_none());

        // Stacked burst (`1/4`..`4/4`) adds tabular-nums stepper without shifting arrow geometry.
        let stacked_1 = sample_card("Discord", "Alex", "Hey!", 0, false, (0, 4));
        let stacked_2 = sample_card("Discord", "Alex", "Hey!", 0, false, (1, 4));
        assert_eq!(stacked_1.counter_label().as_deref(), Some("1/4"));
        assert_eq!(stacked_2.counter_label().as_deref(), Some("2/4"));
        assert!(!stacked_1.prev_enabled() && stacked_1.next_enabled());
        assert!(stacked_2.prev_enabled() && stacked_2.next_enabled());
        assert_eq!(stacked_1.metrics.prev_rect, stacked_2.metrics.prev_rect);
        assert_eq!(stacked_1.metrics.next_rect, stacked_2.metrics.next_rect);

        let long_body = "https://extremely-long-unbreakable-domain.rekosk.dev/path/to/some/very/deep/notification/payload ".repeat(8);
        let mut rich = sample_card(
            "Messages",
            "Extremely long notification heading that wraps cleanly and clamps to two lines maximum",
            &long_body,
            5,
            true,
            (1, 4),
        );
        rich.progress = Some(48);
        rich.metrics = measure_card(&rich, BASE_PANEL_WIDTH, "Sans");
        assert_eq!(rich.metrics.pill_width, BASE_PANEL_WIDTH);
        assert!(rich.metrics.critical_rect.is_some());
        assert!(rich.metrics.stepper_rect.is_some());
        assert!(rich.metrics.body_scrollable);
        assert_eq!(rich.metrics.body_rect.unwrap().h, MAX_BODY_HEIGHT);
        let progress_row = rich.metrics.progress_rect.unwrap();
        let body = rich.metrics.body_rect.unwrap();
        assert!(progress_row.y > body.y + body.h);
        assert!(rich.metrics.actions_viewport.unwrap().y > progress_row.y + progress_row.h);
        assert!(rich.metrics.height <= MAX_CARD_HEIGHT);

        let surf = ImageSurface::create(Format::ARgb32, 420, 340).unwrap();
        let cr = Context::new(&surf).unwrap();
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: true,
            high_contrast: false,
        };

        // Smoke-test Stage 1 (Circle), Stage 2 (Compact Pill), and Stage 3 (Expanded Box + Stepper).
        let layout = TargetLayout {
            action_count: rich.actions.len(),
            pill_width: rich.metrics.pill_width,
            card_size: (rich.metrics.width, rich.metrics.height),
            critical: rich.critical,
            stacked: rich.is_stacked(),
            progress: rich.progress,
        };
        let mut motion = Motion::<CardView>::default();
        motion.show(
            rich.clone(),
            Stage::Compact,
            layout,
            100,
            true,
            CardView::same_id,
        );
        motion.advance(0.08);
        let pose_circle = motion.pose();
        pose_circle
            .draw_shell(&cr, 210.0, &palette, material, motion.critical_mix(), 0.0)
            .unwrap();
        draw_face(
            &cr,
            &motion.faces[0],
            true,
            210.0,
            SURFACE_TOP,
            motion.unscaled_size().0,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
            None,
        )
        .unwrap();
        draw_persistent_chrome(
            &cr,
            &motion.faces[0].card,
            210.0,
            SURFACE_TOP,
            motion.unscaled_size().0,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();

        motion.show(
            rich.clone(),
            Stage::Compact,
            layout,
            200,
            false,
            CardView::same_id,
        );
        motion
            .pose()
            .draw_shell(&cr, 210.0, &palette, material, motion.critical_mix(), 0.5)
            .unwrap();
        draw_face(
            &cr,
            &motion.faces[0],
            true,
            210.0,
            SURFACE_TOP,
            motion.unscaled_size().0,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
            None,
        )
        .unwrap();
        draw_persistent_chrome(
            &cr,
            &motion.faces[0].card,
            210.0,
            SURFACE_TOP,
            motion.unscaled_size().0,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();

        motion.show(
            rich.clone(),
            Stage::Expanded,
            layout,
            300,
            false,
            CardView::same_id,
        );
        motion
            .pose()
            .draw_shell(&cr, 210.0, &palette, material, motion.critical_mix(), 0.0)
            .unwrap();
        draw_face(
            &cr,
            &motion.faces[0],
            true,
            210.0,
            SURFACE_TOP,
            motion.unscaled_size().0,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
            None,
        )
        .unwrap();
        draw_persistent_chrome(
            &cr,
            &motion.faces[0].card,
            210.0,
            SURFACE_TOP,
            motion.unscaled_size().0,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
        )
        .unwrap();

        // Smoke-test coalesced multi-segment roll-from-top rendering mid-flight.
        let mut coalesced = sample_card("Discord", "Mouse", "hey", 1, false, (0, 1));
        let l1 = TargetLayout {
            action_count: coalesced.actions.len(),
            pill_width: coalesced.metrics.pill_width,
            card_size: (coalesced.metrics.width, coalesced.metrics.height),
            critical: false,
            stacked: false,
            progress: None,
        };
        motion.show(
            coalesced.clone(),
            Stage::Expanded,
            l1,
            400,
            false,
            CardView::same_id,
        );
        motion.sync_body_segments(&[1], true);

        coalesced.body_segments.push(BodySegment {
            seq: 2,
            text: "are you free?".into(),
            rich: None,
        });
        coalesced.metrics = measure_card(&coalesced, BASE_PANEL_WIDTH, "Sans");
        assert_eq!(coalesced.metrics.body_segments.len(), 2);
        let l2 = TargetLayout {
            action_count: coalesced.actions.len(),
            pill_width: coalesced.metrics.pill_width,
            card_size: (coalesced.metrics.width, coalesced.metrics.height),
            critical: false,
            stacked: false,
            progress: None,
        };
        motion.show(coalesced, Stage::Expanded, l2, 450, true, CardView::same_id);
        assert!(motion.sync_body_segments(&[1, 2], true));
        motion.advance(0.05);
        assert!(motion.faces[0].segment_roll(2) > 0.1 && motion.faces[0].segment_roll(2) < 0.95);
        draw_face(
            &cr,
            &motion.faces[0],
            true,
            210.0,
            SURFACE_TOP,
            motion.unscaled_size().0,
            &motion,
            &palette,
            material,
            "Sans",
            1.0,
            None,
        )
        .unwrap();
    }
}

#[cfg(test)]
mod perf_bench {
    use super::*;
    use crate::body::RichBody;
    use gtk::gdk_pixbuf::Colorspace;
    use std::fs;
    use std::hint::black_box;
    use std::path::Path;

    struct BenchResult {
        name: String,
        iters: usize,
        mean_us: f64,
        median_us: f64,
        p95_us: f64,
        p99_us: f64,
        min_us: f64,
    }

    struct DiffResult {
        name: String,
        width: i32,
        height: i32,
        max_channel_diff: u8,
        mean_abs_diff: f64,
        rmse: f64,
        pct_changed: f64,
    }

    fn summarize(name: String, mut samples: Vec<u128>) -> BenchResult {
        samples.sort_unstable();
        let n = samples.len().max(1);
        let sum: u128 = samples.iter().sum();
        BenchResult {
            name,
            iters: n,
            mean_us: (sum as f64 / n as f64) / 1000.0,
            median_us: samples[n / 2] as f64 / 1000.0,
            p95_us: samples[((n * 95) / 100).min(n - 1)] as f64 / 1000.0,
            p99_us: samples[((n * 99) / 100).min(n - 1)] as f64 / 1000.0,
            min_us: samples[0] as f64 / 1000.0,
        }
    }

    fn run_bench(name: &str, warmup: usize, iters: usize, mut f: impl FnMut(usize)) -> BenchResult {
        for i in 0..warmup {
            f(i);
        }
        let mut samples = Vec::with_capacity(iters);
        for i in 0..iters {
            let t0 = Instant::now();
            f(i);
            samples.push(t0.elapsed().as_nanos());
        }
        summarize(name.to_owned(), samples)
    }

    fn golden(name: &str, surf: &mut ImageSurface, diffs: &mut Vec<DiffResult>) {
        let Ok(dir) = std::env::var("PERF_GOLDEN_DIR") else {
            return;
        };
        let mode = std::env::var("PERF_GOLDEN_MODE").unwrap_or_default();
        surf.flush();
        let (w, h) = (surf.width(), surf.height());
        let stride = surf.stride() as usize;
        let data = surf.data().unwrap();
        let mut packed = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h as usize {
            packed.extend_from_slice(&data[y * stride..y * stride + (w as usize) * 4]);
        }
        let path = Path::new(&dir).join(format!("{name}.raw"));
        if mode == "save" {
            fs::create_dir_all(&dir).unwrap();
            let mut blob = Vec::with_capacity(8 + packed.len());
            blob.extend_from_slice(&w.to_le_bytes());
            blob.extend_from_slice(&h.to_le_bytes());
            blob.extend_from_slice(&packed);
            fs::write(&path, blob).unwrap();
        } else if mode == "compare" {
            let expected =
                fs::read(&path).unwrap_or_else(|e| panic!("missing golden {}: {e}", path.display()));
            let ew = i32::from_le_bytes(expected[0..4].try_into().unwrap());
            let eh = i32::from_le_bytes(expected[4..8].try_into().unwrap());
            assert_eq!((w, h), (ew, eh), "golden size mismatch for {name}");
            let exp = &expected[8..];
            let mut max_diff = 0u8;
            let mut sum_abs = 0u64;
            let mut sum_sq = 0u64;
            let mut changed = 0usize;
            let px_count = (w * h) as usize;
            for p in 0..px_count {
                let b = p * 4;
                let mut any = false;
                for c in 0..4 {
                    let d = packed[b + c].abs_diff(exp[b + c]);
                    if d > 0 {
                        any = true;
                        max_diff = max_diff.max(d);
                        sum_abs += u64::from(d);
                        sum_sq += u64::from(d) * u64::from(d);
                    }
                }
                if any {
                    changed += 1;
                }
            }
            let ch = (px_count * 4) as f64;
            diffs.push(DiffResult {
                name: name.to_owned(),
                width: w,
                height: h,
                max_channel_diff: max_diff,
                mean_abs_diff: sum_abs as f64 / ch,
                rmse: (sum_sq as f64 / ch).sqrt(),
                pct_changed: (changed as f64 / px_count as f64) * 100.0,
            });
        }
    }

    fn synth_icon(size: i32, seed: u8) -> Pixbuf {
        let mut rgba = Vec::with_capacity((size * size * 4) as usize);
        for y in 0..size {
            for x in 0..size {
                rgba.push(((x as u8).wrapping_mul(4)).wrapping_add(seed));
                rgba.push(((y as u8).wrapping_mul(5)).wrapping_add(seed));
                rgba.push(200);
                rgba.push(255);
            }
        }
        Pixbuf::from_bytes(
            &glib::Bytes::from_owned(rgba),
            Colorspace::Rgb,
            true,
            8,
            size,
            size,
            size * 4,
        )
    }

    fn make_card(
        app: &str,
        summary: &str,
        segments: Vec<BodySegment>,
        actions: usize,
        progress: Option<u8>,
        stack_pos: (usize, usize),
    ) -> CardView {
        let acts = (0..actions)
            .map(|i| Action {
                key: format!("a{i}"),
                label: format!("Action {i}"),
            })
            .collect();
        let mut card = CardView {
            id: 42,
            revision: 3,
            stack_pos,
            critical: false,
            locked: progress.is_some(),
            rich_images_loaded: 0,
            font_gen: 1,
            app: app.into(),
            pill_title: summary.into(),
            summary: summary.into(),
            body_segments: segments,
            icon: Some(synth_icon(48, 17)),
            actions: acts,
            progress,
            metrics: CardMetrics {
                pill_width: MIN_PILL_WIDTH,
                pill_text_width: 0.0,
                pill_badge_width: None,
                width: BASE_PANEL_WIDTH,
                height: 0.0,
                dismiss_rect: Rect::default(),
                stepper_rect: None,
                prev_rect: None,
                counter_rect: None,
                next_rect: None,
                critical_rect: None,
                app_rect: Rect::default(),
                summary_rect: None,
                body_rect: None,
                body_segments: Vec::new(),
                body_full_height: 0.0,
                body_scrollable: false,
                body_text_width: 0.0,
                progress_rect: None,
                progress_label_width: 0.0,
                actions_viewport: None,
                action_rects: Vec::new(),
                actions_total_width: 0.0,
            },
        };
        card.metrics = measure_card(&card, BASE_PANEL_WIDTH, "Sans");
        card
    }

    fn layout_for(card: &CardView) -> TargetLayout {
        TargetLayout {
            action_count: card.actions.len(),
            pill_width: card.metrics.pill_width,
            card_size: (card.metrics.width, card.metrics.height),
            critical: card.critical,
            stacked: card.is_stacked(),
            progress: card.progress,
        }
    }

    fn render_shell(
        surf: &ImageSurface,
        surface_w: i32,
        scale: f64,
        motion: &Motion<CardView>,
        palette: &Palette,
        material: Material,
        font: &str,
    ) {
        let cr = Context::new(surf).unwrap();
        cr.set_operator(cairo::Operator::Source);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.paint().unwrap();
        cr.set_operator(cairo::Operator::Over);
        draw_motion_shell(&cr, motion, surface_w, scale, palette, material, font, None).unwrap();
    }

    /// Every frame of a pill opening into a card and closing again, with its drawing time.
    fn lens_frames(scale: f64, mut each: impl FnMut(&Motion<CardView>, &mut ImageSurface, f64)) {
        let palette = Palette::default();
        let material = Material { translucency: 60, compositor_blur: true, high_contrast: false };
        let segments = vec![BodySegment {
            seq: 1,
            text: "There are three ready to view.".into(),
            rich: None,
        }];
        let card = make_card("Messages", "Alex", segments, 2, None, (0, 1));
        let layout = layout_for(&card);
        let (width, height) = ((900.0 * scale) as i32, (362.0 * scale) as i32);
        let mut surface = ImageSurface::create(Format::ARgb32, width, height).unwrap();
        let mut motion = Motion::<CardView>::default();
        for stage in [Some(Stage::Compact), Some(Stage::Expanded), None] {
            match stage {
                Some(stage) => motion.show(card.clone(), stage, layout, 1, true, CardView::same_id),
                None => motion.close(true),
            };
            for _ in 0..400 {
                let moving = motion.advance(1.0 / 144.0);
                let started = Instant::now();
                render_shell(&surface, width, scale, &motion, &palette, material, "Sans");
                each(&motion, &mut surface, started.elapsed().as_secs_f64() * 1000.0);
                if !moving {
                    break;
                }
            }
        }
        assert!(motion.is_hidden_at_rest());
    }

    #[test]
    fn moving_glass_hands_over_to_the_resting_shell_without_a_visible_step() {
        let mut previous: Option<(bool, Vec<u8>)> = None;
        let mut handovers = 0;
        lens_frames(1.2, |motion, surface, _| {
            let rests = motion.lift() == 0.0;
            let pixels = surface.data().unwrap().to_vec();
            if let Some((rested, before)) = &previous
                && *rested != rests
                && rests
            {
                let step = before.iter().zip(&pixels).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                assert!(step <= 32, "shell jumps by {step} when it comes to rest");
                handovers += 1;
            }
            previous = Some((rests, pixels));
        });
        assert!(handovers >= 2, "expected the pill and the card to come to rest");
    }

    #[test]
    fn blur_region_covers_the_moving_glass_and_little_else() {
        let scale = 1.2;
        let mut checked = 0;
        lens_frames(scale, |motion, surface, _| {
            if motion.lift() < 0.3 || motion.pose().open < 0.999 {
                return;
            }
            checked += 1;
            let (width, stride) = (surface.width(), surface.stride() as usize);
            let mut covered = vec![false; (width * surface.height()) as usize];
            let mut scratch = RegionScratch::new();
            append_blur_region(motion, &mut scratch, width, scale);
            for r in scratch.rectangles() {
                for y in r.y()..r.y() + r.height() {
                    for x in r.x()..r.x() + r.width() {
                        covered[(y * width + x) as usize] = true;
                    }
                }
            }
            let height = surface.height();
            let data = surface.data().unwrap();
            for y in 0..height {
                for x in 0..width {
                    let alpha = data[y as usize * stride + x as usize * 4 + 3];
                    let inside = covered[(y * width + x) as usize];
                    // The body is far more opaque than its shadow, so alpha tells them apart.
                    assert!(alpha < 190 || inside, "glass at {x},{y} has no blur");
                    assert!(alpha > 60 || !inside, "blur at {x},{y} has no glass");
                }
            }
        });
        assert!(checked > 20);
    }

    #[test]
    #[ignore]
    fn lens_frame_times() {
        for scale in [1.0, 1.2, 2.0] {
            let mut times = Vec::new();
            for _ in 0..4 {
                lens_frames(scale, |_, _, ms| times.push(ms));
            }
            times.sort_by(f64::total_cmp);
            let mean = times.iter().sum::<f64>() / times.len() as f64;
            let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
            println!(
                "scale {scale}: mean {mean:.2} ms, 99% under {:.2} ms, worst {:.2} ms over {} frames",
                at(0.99),
                at(1.0),
                times.len()
            );
        }
    }

    #[test]
    #[ignore]
    fn perf_bench_suite() {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: true,
            high_contrast: false,
        };
        let logical_w = 1240.0;
        let logical_h = 362.0;
        let mut results = Vec::new();
        let mut diffs = Vec::new();

        for (scale_tag, scale) in [("1x", 1.0_f64), ("2x", 2.0_f64)] {
            let px_w = (logical_w * scale) as i32;
            let px_h = (logical_h * scale) as i32;
            let surf = ImageSurface::create(Format::ARgb32, px_w, px_h).unwrap();
            let mut gsurf = ImageSurface::create(Format::ARgb32, px_w, px_h).unwrap();

            // 1. compact_progress_silk
            {
                let card = make_card(
                    "Downloads",
                    "Transferring backup.tar.zst",
                    vec![],
                    1,
                    Some(48),
                    (0, 1),
                );
                let l = layout_for(&card);
                let mut motion = Motion::<CardView>::default();
                motion.show(card, Stage::Compact, l, 10, false, CardView::same_id);
                let name = format!("compact_progress_silk_{scale_tag}");
                results.push(run_bench(&name, 20, 300, |_| {
                    motion.advance(1.0 / 144.0);
                    render_shell(&surf, px_w, scale, &motion, &palette, material, font);
                }));
                let mut gm = Motion::<CardView>::default();
                let gc = make_card("Downloads", "Transferring backup.tar.zst", vec![], 1, Some(48), (0, 1));
                let gl = layout_for(&gc);
                gm.show(gc, Stage::Compact, gl, 10, false, CardView::same_id);
                gm.advance(0.18);
                render_shell(&gsurf, px_w, scale, &gm, &palette, material, font);
                golden(&name, &mut gsurf, &mut diffs);
            }

            // 2. expanded_rich_card
            {
                let (plain, rich_opt) = RichBody::parse(
                    "Build <b>#412</b> finished with <i>warnings</i>. Open <a href=\"https://rekosk.dev/logs\">build logs</a> for full trace.".into(),
                );
                let card = make_card(
                    "BuildBot",
                    "CI Pipeline Summary",
                    vec![BodySegment {
                        seq: 1,
                        text: plain,
                        rich: rich_opt.map(Rc::new),
                    }],
                    3,
                    Some(72),
                    (1, 3),
                );
                let l = layout_for(&card);
                let mut motion = Motion::<CardView>::default();
                motion.show(card, Stage::Expanded, l, 20, false, CardView::same_id);
                let name = format!("expanded_rich_card_{scale_tag}");
                results.push(run_bench(&name, 15, 220, |_| {
                    motion.advance(1.0 / 144.0);
                    render_shell(&surf, px_w, scale, &motion, &palette, material, font);
                }));
                let (gp, gro) = RichBody::parse(
                    "Build <b>#412</b> finished with <i>warnings</i>. Open <a href=\"https://rekosk.dev/logs\">build logs</a> for full trace.".into(),
                );
                let gc = make_card(
                    "BuildBot",
                    "CI Pipeline Summary",
                    vec![BodySegment { seq: 1, text: gp, rich: gro.map(Rc::new) }],
                    3,
                    Some(72),
                    (1, 3),
                );
                let gl = layout_for(&gc);
                let mut gm = Motion::<CardView>::default();
                gm.show(gc, Stage::Expanded, gl, 20, false, CardView::same_id);
                gm.advance(0.18);
                render_shell(&gsurf, px_w, scale, &gm, &palette, material, font);
                golden(&name, &mut gsurf, &mut diffs);
            }

            // 3. expanded_50seg_scroll
            {
                let segs: Vec<BodySegment> = (0..50)
                    .map(|i| BodySegment {
                        seq: i as u64 + 1,
                        text: format!("Message #{i}: checking notification scroll and layout throughput."),
                        rich: None,
                    })
                    .collect();
                let card = make_card("Chat", "Group Conversation", segs, 2, None, (0, 2));
                let l = layout_for(&card);
                let mut motion = Motion::<CardView>::default();
                motion.show(card, Stage::Expanded, l, 30, false, CardView::same_id);
                let name = format!("expanded_50seg_scroll_{scale_tag}");
                results.push(run_bench(&name, 15, 220, |i| {
                    motion.scroll_body_to((i % 40) as f64 * 4.0, 400.0, true);
                    motion.advance(1.0 / 144.0);
                    render_shell(&surf, px_w, scale, &motion, &palette, material, font);
                }));
                let segs_g: Vec<BodySegment> = (0..50)
                    .map(|i| BodySegment {
                        seq: i as u64 + 1,
                        text: format!("Message #{i}: checking notification scroll and layout throughput."),
                        rich: None,
                    })
                    .collect();
                let gc = make_card("Chat", "Group Conversation", segs_g, 2, None, (0, 2));
                let gl = layout_for(&gc);
                let mut gm = Motion::<CardView>::default();
                gm.show(gc, Stage::Expanded, gl, 30, false, CardView::same_id);
                render_shell(&gsurf, px_w, scale, &gm, &palette, material, font);
                golden(&name, &mut gsurf, &mut diffs);
            }

            // 4. full_choreography_morph
            {
                let card = make_card(
                    "Mail",
                    "Project Update",
                    vec![BodySegment {
                        seq: 1,
                        text: "Review the latest performance benchmarks before deployment.".into(),
                        rich: None,
                    }],
                    2,
                    None,
                    (0, 1),
                );
                let l = layout_for(&card);
                let name = format!("full_choreography_morph_{scale_tag}");
                results.push(run_bench(&name, 15, 200, |i| {
                    let mut m = Motion::<CardView>::default();
                    m.show(card.clone(), Stage::Expanded, l, 100, true, CardView::same_id);
                    m.advance(0.02 + (i % 18) as f64 * 0.015);
                    render_shell(&surf, px_w, scale, &m, &palette, material, font);
                }));
                let mut gm = Motion::<CardView>::default();
                gm.show(card, Stage::Expanded, l, 100, true, CardView::same_id);
                gm.advance(0.11);
                render_shell(&gsurf, px_w, scale, &gm, &palette, material, font);
                golden(&name, &mut gsurf, &mut diffs);
            }
        }

        // Micro-bench: measure_card_50_segments
        {
            let segs: Vec<BodySegment> = (0..50)
                .map(|i| BodySegment {
                    seq: i as u64 + 1,
                    text: format!("Coalesced message #{i} with enough text to wrap cleanly inside the notification body."),
                    rich: None,
                })
                .collect();
            let card = make_card("Chat", "Team Channel", segs, 2, None, (0, 2));
            results.push(run_bench("measure_card_50_segments", 10, 200, |_| {
                let m = measure_card(&card, BASE_PANEL_WIDTH, font);
                black_box(m.height);
            }));
        }

        let mut json = String::from("{\n  \"project\": \"JANODI\",\n  \"benchmarks\": [\n");
        for (i, r) in results.iter().enumerate() {
            let fps_med = if r.median_us > 0.0 { 1_000_000.0 / r.median_us } else { 0.0 };
            println!(
                "BENCH JANODI {} iters={} mean={:.2}us median={:.2}us p95={:.2}us p99={:.2}us fps_med={:.1}",
                r.name, r.iters, r.mean_us, r.median_us, r.p95_us, r.p99_us, fps_med
            );
            if i > 0 {
                json.push_str(",\n");
            }
            json.push_str(&format!(
                "    {{\"name\":\"{}\",\"iters\":{},\"mean_us\":{:.3},\"median_us\":{:.3},\"p95_us\":{:.3},\"p99_us\":{:.3},\"min_us\":{:.3}}}",
                r.name, r.iters, r.mean_us, r.median_us, r.p95_us, r.p99_us, r.min_us
            ));
        }
        json.push_str("\n  ],\n  \"golden_diffs\": [\n");
        for (i, d) in diffs.iter().enumerate() {
            println!(
                "GOLDEN JANODI {} {}x{} max_diff={} mean_abs={:.4} rmse={:.4} pct_changed={:.3}%",
                d.name, d.width, d.height, d.max_channel_diff, d.mean_abs_diff, d.rmse, d.pct_changed
            );
            if i > 0 {
                json.push_str(",\n");
            }
            json.push_str(&format!(
                "    {{\"name\":\"{}\",\"width\":{},\"height\":{},\"max_channel_diff\":{},\"mean_abs_diff\":{:.6},\"rmse\":{:.6},\"pct_changed\":{:.4}}}",
                d.name, d.width, d.height, d.max_channel_diff, d.mean_abs_diff, d.rmse, d.pct_changed
            ));
        }
        json.push_str("\n  ]\n}\n");
        if let Ok(out) = std::env::var("PERF_BENCH_OUT") {
            if let Some(p) = Path::new(&out).parent() {
                fs::create_dir_all(p).unwrap();
            }
            fs::write(&out, json).unwrap();
        }
    }
}
