//! Dynamic Island spring choreography, dual-island horizontal slot sync, multi-notification
//! container morph, and ReCircles glass material model:
//! 1. Circle logo pop-in (`50 × 50`, `r = 25`),
//! 2. Horizontal X-axis scale-up into the compact header/title pill (`W × 50`, `r = 25`),
//! 3. Hover/click container morph into the full notification card (`380 × H`, `r = 20`),
//! 4. Critically damped in-place container morph (`zeta = 1.0`) with sequential content
//!    fade-out -> fade-in when switching between stacked notifications or receiving a burst,
//! 5. Critically damped lateral shift when JANODI and JAMeWi are visible simultaneously,
//! 6. Asymmetric fast critically damped close (`zeta = 1.0`) back to the logo circle.
use std::f64::consts::{FRAC_PI_2, PI};

use gtk::cairo::{self, Context, FillRule, LineJoin, Region};
use reko_lib::appearance::{lerp_rgb, Palette, Rgb};
use reko_lib::island_peer::{
    compute_multi_exit_circle_x_offset, compute_multi_placement, IslandRole, IslandSlotState,
    PeerSlot, PlacementConfig,
};
use reko_lib::silk_progress::{SilkFlow, SilkMotion};
use reko_lib::wayland_blur::{clamped_rounded_rect_region, RegionScratch};

pub use reko_lib::appearance::Material;
pub use reko_lib::island_peer::{
    CIRCLE_RADIUS, CIRCLE_SIZE, ISLAND_GAP, SURFACE_TOP, UNDER_MINIMIZED_TOP,
};
pub use reko_lib::motion::{ease, lerp, smoothstep, Spring};

use reko_lib::island_peer::slide_tuning;
use reko_lib::lens::{GATHER, Lift, SPREAD, Shape, SpringTuning};

use crate::inbox::Stage;

pub const EXPANDED_RADIUS: f64 = 20.0;
pub const PILL_ICON_SIZE: f64 = 38.0;
pub const PILL_ICON_PAD: f64 = (CIRCLE_SIZE - PILL_ICON_SIZE) * 0.5;
pub const CARD_ICON_SIZE: f64 = 36.0;
pub const CARD_ICON_X: f64 = 16.0;
pub const CARD_ICON_Y: f64 = 14.0;
/// Beat during which the circular notification icon pops in before scaling up along X.
pub const PILL_EXPAND_DELAY: f64 = 0.145;
/// Brief beat at the 50 × 50 logo-only circle on exit before popping out and disappearing.
pub const CIRCLE_EXIT_HOLD: f64 = 0.065;
/// Outgoing notification text fade-out duration during a container morph (`95ms`).
pub const CONTENT_FADE_OUT_DUR: f64 = 0.095;
/// Incoming notification text fade-in duration once outgoing content clears (`135ms`).
pub const CONTENT_FADE_IN_DUR: f64 = 0.135;
/// Critically damped spring frequency (`zeta = 1.0`) paired with `SEGMENT_ROLL_INIT_RATIO`
/// to match `$ui-animation`'s `cubic-bezier(0.22, 1, 0.36, 1)` enter/resize glide (~280ms,
/// immediate frame-1 response with zero ease-in lag and zero overshoot), shared by in-place
/// expanded height growth, appended-message roll-from-top reveal, and roll auto-scroll.
pub const SEGMENT_ROLL_OMEGA: f64 = 15.0;
/// Initial velocity factor (`0.80 * omega`, strictly `< 1.0` so overshoot is impossible).
pub const SEGMENT_ROLL_INIT_RATIO: f64 = 0.80;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlId {
    /// Whole compact pill / circle trigger (click to expand into full box).
    Pill,
    /// Step to newer notification (`←`, toward `1/N`).
    Prev,
    /// Step to older notification (`→`, toward `N/N`).
    Next,
    Dismiss,
    Action(usize),
    BodyLink(u64, usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IconPose {
    pub x: f64,
    pub y: f64,
    pub size: f64,
    pub radius: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShellPose {
    /// Horizontal offset from screen center when sharing the top bar with JAMeWi.
    pub x_offset: f64,
    /// Drawn width in unscaled logical island units (incorporating pop-in scale).
    pub width: f64,
    /// Drawn height in unscaled logical island units (incorporating pop-in scale).
    pub height: f64,
    /// Corner radius in unscaled logical island units.
    pub radius: f64,
    /// Top Y offset in unscaled logical island units.
    pub top_y: f64,
    /// Pop-in scale factor (`0.58..=1.02`).
    pub pop_scale: f64,
    /// Overall open progress `0.0..=1.0`.
    pub open: f64,
}

/// Distance and weight of each step of the shell's shadow.
pub const SHADOW_STEPS: [(f64, f64); 3] = [(1.4, 0.85), (4.0, 0.50), (6.6, 0.18)];

/// Colour, opacity and width of the shell's hairline.
pub fn shell_rim(
    palette: &Palette,
    material: Material,
    critical_mix: f64,
    pill_hover: f64,
) -> (Rgb, f64, f64) {
    let base = palette.rim_stroke();
    let normal = lerp_rgb(base, palette.text_primary, 0.22 * pill_hover);
    let critical = lerp_rgb(base, palette.accent_windows, 0.45);
    let rim = lerp_rgb(normal, critical, critical_mix.clamp(0.0, 1.0));
    if material.high_contrast {
        (rim, 1.0, 1.8)
    } else {
        (rim, 0.45 + 0.18 * pill_hover, 1.0)
    }
}

impl ShellPose {
    pub const HIDDEN: Self = Self {
        x_offset: 0.0,
        width: CIRCLE_SIZE,
        height: CIRCLE_SIZE,
        radius: CIRCLE_RADIUS,
        top_y: SURFACE_TOP,
        pop_scale: 0.64,
        open: 0.0,
    };

    /// Draws the ReCircles glass shell, stepped exterior drop shadow, and rim highlight.
    /// `critical_mix` (`0.0..=1.0`) smoothly blends the critical rim stroke across card morphs.
    pub fn draw_shell(
        &self,
        cr: &Context,
        screen_center_x: f64,
        palette: &Palette,
        material: Material,
        critical_mix: f64,
        pill_hover: f64,
    ) -> Result<(), cairo::Error> {
        if self.open <= 0.002 {
            return Ok(());
        }
        let shell_alpha = smoothstep(0.0, 0.28, self.open);
        let center_x = screen_center_x + self.x_offset;
        let x = center_x - self.width * 0.5;
        let y = self.top_y;
        let w = self.width;
        let h = self.height;
        let r = self.radius.min(w * 0.5).min(h * 0.5);

        let fill_rgb = palette.ring_fill();
        let fill_alpha = material.panel_opacity() * shell_alpha;
        let (rim, rim_alpha, rim_line_w) = shell_rim(palette, material, critical_mix, pill_hover);

        let mat = cr.matrix();
        let can_cache = self.open >= 0.998
            && mat.xy().abs() < 1e-6
            && mat.yx().abs() < 1e-6
            && mat.xx() > 0.05
            && mat.yy() > 0.05;
        if can_cache {
            #[derive(Clone, Copy, PartialEq, Eq)]
            struct ShellCacheKey {
                x_sub: u64,
                y_sub: u64,
                w: u64,
                h: u64,
                r: u64,
                fill_rgb: (u64, u64, u64),
                fill_alpha: u64,
                rim_rgb: (u64, u64, u64),
                rim_alpha: u64,
                rim_w: u64,
                shadow_rgb: (u64, u64, u64),
                shell_alpha: u64,
                eff_sx: u64,
                eff_sy: u64,
            }
            thread_local! {
                static SHELL_CACHE: std::cell::RefCell<Vec<(ShellCacheKey, gtk::cairo::ImageSurface)>> =
                    const { std::cell::RefCell::new(Vec::new()) };
            }
            const PAD: f64 = 16.0;
            let (dsx, dsy) = cr.target().device_scale();
            let eff_sx = mat.xx() * if dsx.is_finite() && dsx > 0.05 { dsx } else { 1.0 };
            let eff_sy = mat.yy() * if dsy.is_finite() && dsy > 0.05 { dsy } else { 1.0 };
            // Whole pixels at every scale, so the copy lands exactly where the shell was asked for.
            let (pad_x, pad_y) = ((PAD * eff_sx).ceil() / eff_sx, (PAD * eff_sy).ceil() / eff_sy);
            let x_floor = (x * eff_sx).floor() / eff_sx;
            let y_floor = (y * eff_sy).floor() / eff_sy;
            let x_sub = x - x_floor;
            let y_sub = y - y_floor;
            let key = ShellCacheKey {
                x_sub: x_sub.to_bits(),
                y_sub: y_sub.to_bits(),
                w: w.to_bits(),
                h: h.to_bits(),
                r: r.to_bits(),
                fill_rgb: (fill_rgb.0.to_bits(), fill_rgb.1.to_bits(), fill_rgb.2.to_bits()),
                fill_alpha: fill_alpha.to_bits(),
                rim_rgb: (rim.0.to_bits(), rim.1.to_bits(), rim.2.to_bits()),
                rim_alpha: rim_alpha.to_bits(),
                rim_w: rim_line_w.to_bits(),
                shadow_rgb: (
                    palette.shadow.0.to_bits(),
                    palette.shadow.1.to_bits(),
                    palette.shadow.2.to_bits(),
                ),
                shell_alpha: shell_alpha.to_bits(),
                eff_sx: eff_sx.to_bits(),
                eff_sy: eff_sy.to_bits(),
            };
            let surf = SHELL_CACHE.with(|cache| -> Result<gtk::cairo::ImageSurface, cairo::Error> {
                let mut vec = cache.borrow_mut();
                if let Some(pos) = vec.iter().position(|(k, _)| *k == key) {
                    if pos > 0 {
                        let item = vec.remove(pos);
                        vec.insert(0, item);
                    }
                    return Ok(vec[0].1.clone());
                }
                let dev_w = ((w + pad_x * 2.0).ceil() * eff_sx).ceil().max(1.0) as i32;
                let dev_h = ((h + pad_y * 2.0 + 4.0).ceil() * eff_sy).ceil().max(1.0) as i32;
                let surf = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, dev_w, dev_h)?;
                surf.set_device_scale(eff_sx, eff_sy);
                {
                    let ctx = Context::new(&surf)?;
                    Self::draw_shell_uncached(
                        &ctx,
                        pad_x + x_sub,
                        pad_y + y_sub,
                        w,
                        h,
                        r,
                        palette.shadow,
                        shell_alpha,
                        fill_rgb,
                        fill_alpha,
                        rim,
                        rim_alpha,
                        rim_line_w,
                    )?;
                }
                if vec.len() >= 4 {
                    vec.pop();
                }
                vec.insert(0, (key, surf.clone()));
                Ok(surf)
            })?;
            cr.save()?;
            cr.set_source_surface(&surf, x_floor - pad_x, y_floor - pad_y)?;
            cr.source().set_filter(gtk::cairo::Filter::Nearest);
            cr.paint()?;
            return cr.restore();
        }

        Self::draw_shell_uncached(
            cr,
            x,
            y,
            w,
            h,
            r,
            palette.shadow,
            shell_alpha,
            fill_rgb,
            fill_alpha,
            rim,
            rim_alpha,
            rim_line_w,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shell_uncached(
        cr: &Context,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        r: f64,
        shadow: Rgb,
        shell_alpha: f64,
        fill_rgb: Rgb,
        fill_alpha: f64,
        rim: Rgb,
        rim_alpha: f64,
        rim_line_w: f64,
    ) -> Result<(), cairo::Error> {
        // Stepped soft shadow strictly outside the glass outline (EvenOdd clip prevents
        // any shadow tint from darkening the translucent glass interior).
        cr.save()?;
        let pad_outer = 14.0;
        cr.set_fill_rule(FillRule::EvenOdd);
        cr.rectangle(
            x - pad_outer,
            y - pad_outer,
            w + pad_outer * 2.0,
            h + pad_outer * 2.0 + 4.0,
        );
        rounded_rect(cr, x, y, w, h, r);
        cr.clip();
        cr.set_fill_rule(FillRule::Winding);
        cr.set_line_join(LineJoin::Round);
        cr.set_line_width(2.8);
        for (expand, weight) in SHADOW_STEPS {
            cr.new_path();
            rounded_rect(
                cr,
                x - expand,
                y - expand + 1.0,
                w + 2.0 * expand,
                h + 2.0 * expand,
                r + expand,
            );
            color(cr, shadow, 0.13 * weight * shell_alpha);
            cr.stroke()?;
        }
        cr.restore()?;

        // Frosted / translucent glass fill (exact ReCircles ring_fill + panel_opacity).
        cr.new_path();
        rounded_rect(cr, x, y, w, h, r);
        color(cr, fill_rgb, fill_alpha);
        cr.fill()?;

        // Crisp rim stroke (subtly brightened when hovering the clickable compact pill).
        cr.new_path();
        rounded_rect(
            cr,
            x + 0.5,
            y + 0.5,
            (w - 1.0).max(1.0),
            (h - 1.0).max(1.0),
            (r - 0.5).max(0.0),
        );
        color(cr, rim, rim_alpha * shell_alpha);
        cr.set_line_width(rim_line_w);
        cr.stroke()
    }

    /// Appends this shell's surface-space clamped rounded rectangle to a reusable `RegionScratch`.
    pub fn append_surface_region(
        &self,
        scratch: &mut RegionScratch,
        surface_width: i32,
        ui_scale: f64,
    ) {
        if self.open <= 0.02 || ui_scale <= 0.0 || surface_width <= 0 {
            return;
        }
        let cx = f64::from(surface_width) * 0.5 + self.x_offset * ui_scale;
        let w = self.width * ui_scale;
        let h = self.height * ui_scale;
        let r = (self.radius * ui_scale).min(w * 0.5).min(h * 0.5);
        let cy = self.top_y * ui_scale + h * 0.5;
        scratch.append_clamped_rounded_rect(cx, cy, w, h, r, surface_width);
    }

    /// Surface-space rounded-rectangle region used for both pointer input pass-through
    /// and Wayland `ext_background_effect_v1` live background blur.
    #[allow(dead_code)]
    pub fn surface_region(&self, surface_width: i32, ui_scale: f64) -> Region {
        if self.open <= 0.02 || ui_scale <= 0.0 || surface_width <= 0 {
            return Region::create();
        }
        let cx = f64::from(surface_width) * 0.5 + self.x_offset * ui_scale;
        let w = self.width * ui_scale;
        let h = self.height * ui_scale;
        let r = (self.radius * ui_scale).min(w * 0.5).min(h * 0.5);
        let cy = self.top_y * ui_scale + h * 0.5;
        clamped_rounded_rect_region(cx, cy, w, h, r, surface_width)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TargetLayout {
    pub action_count: usize,
    pub pill_width: f64,
    pub card_size: (f64, f64),
    pub critical: bool,
    pub stacked: bool,
    pub progress: Option<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ExitPhase {
    #[default]
    None,
    /// Collapse width, height, and expand back to the 50 × 50 logo-only circle (`open = 1.0`).
    ToCircle,
    /// Brief beat on the 50 × 50 logo circle before popping out.
    HoldCircle,
    /// Scale and fade the 50 × 50 logo circle out (`open: 1.0 -> 0.0`).
    PopOut,
}

pub struct Face<T> {
    pub card: T,
    pub opacity: f64,
    enter_progress: f64,
    pub frozen_body_scroll: f64,
    pub frozen_action_scroll: f64,
    pub progress: SilkMotion,
    segment_rolls: Vec<(u64, Spring)>,
}

impl<T> Face<T> {
    /// Current roll-from-top progress (`0.0..=1.0`) for an appended body segment.
    pub fn segment_roll(&self, seq: u64) -> f64 {
        self.segment_rolls
            .iter()
            .find(|(s, _)| *s == seq)
            .map_or(1.0, |(_, spring)| spring.value.clamp(0.0, 1.0))
    }

    /// True when no appended segment is currently mid-roll (`roll == 1.0` for all).
    pub fn all_segments_full(&self) -> bool {
        self.segment_rolls
            .iter()
            .all(|(_, spring)| spring.value >= 1.0)
    }
}

pub struct Motion<T> {
    x_offset: Spring,
    top_y: Spring,
    /// Absolute center and top for a shell sharing JANODI's advertised peer slot.
    row_position: Option<(f64, f64)>,
    shown_at_us: u64,
    peers: Vec<PeerSlot>,
    max_half_span: f64,
    self_tie_left: bool,
    open: Spring,
    width: Spring,
    height: Spring,
    expand: Spring,
    icon_pop: Spring,
    pill_hold: f64,
    exit_phase: ExitPhase,
    exit_hold: f64,
    suppress_pill_text: bool,
    /// True when morphing dimensions between stacked notifications within the same stage
    /// (uses critically damped `zeta = 1.0` springs with zero overshoot).
    in_place_morph: bool,
    /// True when the latest `show()` updated the active notification in place while already expanded.
    last_show_in_place_expanded: bool,
    /// Height increase (logical px) requested by the latest in-place expanded update.
    last_in_place_height_delta: f64,
    /// True while any appended body segment is actively rolling in from the top.
    segment_roll_active: bool,
    /// True while `body_scroll` is auto-following an appended rolling segment.
    body_scroll_roll_sync: bool,
    pill_target_width: f64,
    card_target_size: (f64, f64),
    stage_goal: Option<Stage>,
    pub faces: Vec<Face<T>>,
    critical_mix: f64,
    critical_goal: f64,
    stack_chrome: f64,
    stack_chrome_goal: f64,
    pill_focus: Spring,
    prev_focus: Spring,
    next_focus: Spring,
    dismiss_focus: Spring,
    action_focus: Vec<Spring>,
    body_scroll: Spring,
    action_scroll: Spring,
    hovered: Option<ControlId>,
    pressed: Option<ControlId>,
    /// Pace of the sideways slide, set by whatever caused it.
    slide: SpringTuning,
    lift: Lift,
    /// Keeps progress bars flat and still for high contrast.
    pub plain_progress: bool,
}

impl<T> Default for Motion<T> {
    fn default() -> Self {
        Self {
            x_offset: Spring::at(0.0),
            top_y: Spring::at(SURFACE_TOP),
            row_position: None,
            shown_at_us: 0,
            peers: Vec::new(),
            max_half_span: 410.0,
            self_tie_left: false,
            open: Spring::at(0.0),
            width: Spring::at(CIRCLE_SIZE),
            height: Spring::at(CIRCLE_SIZE),
            expand: Spring::at(0.0),
            icon_pop: Spring::at(0.0),
            pill_hold: 0.0,
            exit_phase: ExitPhase::None,
            exit_hold: 0.0,
            suppress_pill_text: false,
            in_place_morph: false,
            last_show_in_place_expanded: false,
            last_in_place_height_delta: 0.0,
            segment_roll_active: false,
            body_scroll_roll_sync: false,
            pill_target_width: CIRCLE_SIZE,
            card_target_size: (CIRCLE_SIZE, CIRCLE_SIZE),
            stage_goal: None,
            faces: Vec::new(),
            critical_mix: 0.0,
            critical_goal: 0.0,
            stack_chrome: 0.0,
            stack_chrome_goal: 0.0,
            pill_focus: Spring::at(0.0),
            prev_focus: Spring::at(0.0),
            next_focus: Spring::at(0.0),
            dismiss_focus: Spring::at(0.0),
            action_focus: Vec::new(),
            body_scroll: Spring::at(0.0),
            action_scroll: Spring::at(0.0),
            hovered: None,
            pressed: None,
            slide: SPREAD,
            lift: Lift::default(),
            plain_progress: false,
        }
    }
}

impl<T> Motion<T> {
    pub fn is_hidden_at_rest(&self) -> bool {
        self.exit_phase != ExitPhase::ToCircle
            && self.exit_phase != ExitPhase::HoldCircle
            && self.open.goal == 0.0
            && self.open.value <= 0.001
            && self.open.velocity.abs() < 0.01
    }

    pub fn is_open_goal(&self) -> bool {
        self.exit_phase == ExitPhase::None && self.stage_goal.is_some()
    }

    pub fn is_closing(&self) -> bool {
        self.exit_phase != ExitPhase::None
    }

    /// Advertised horizontal slot state broadcast to `JAMeWi`.
    pub fn slot_state(&self) -> IslandSlotState {
        match self.exit_phase {
            ExitPhase::None => {
                if self.stage_goal.is_some() {
                    IslandSlotState {
                        visible: true,
                        shown_at_us: self.shown_at_us,
                        target_width: self.width.goal.max(CIRCLE_SIZE),
                        minimized: false,
                    }
                } else {
                    IslandSlotState::HIDDEN
                }
            }
            ExitPhase::ToCircle => IslandSlotState {
                visible: true,
                shown_at_us: self.shown_at_us,
                target_width: CIRCLE_SIZE,
                minimized: false,
            },
            ExitPhase::HoldCircle | ExitPhase::PopOut => IslandSlotState::HIDDEN,
        }
    }

    pub fn set_max_half_span(&mut self, max_half_span: f64, animate: bool) -> bool {
        let clamped = max_half_span.max(CIRCLE_SIZE);
        if (self.max_half_span - clamped).abs() < 0.5 {
            return false;
        }
        self.max_half_span = clamped;
        self.recompute_slot_goals(false, animate)
    }

    fn effective_role(&self) -> IslandRole {
        if self.self_tie_left {
            IslandRole::Jamewi
        } else {
            IslandRole::Janodi
        }
    }

    fn any_docked_top(&self) -> bool {
        self.peers.iter().any(|p| p.state.is_docked_top())
    }

    #[allow(dead_code)]
    pub fn set_peer(&mut self, peer: IslandSlotState, animate: bool) -> bool {
        let peer_role = if self.self_tie_left {
            IslandRole::Janodi
        } else {
            IslandRole::Jamewi
        };
        self.set_peers(
            &[PeerSlot {
                role: peer_role,
                state: peer,
            }],
            animate,
        )
    }

    pub fn set_peers(&mut self, peers: &[PeerSlot], animate: bool) -> bool {
        let sanitized: Vec<PeerSlot> = peers
            .iter()
            .map(|p| PeerSlot {
                role: p.role,
                state: p.state.sanitized(),
            })
            .collect();
        let unchanged = self.peers.len() == sanitized.len()
            && self
                .peers
                .iter()
                .zip(&sanitized)
                .all(|(a, b)| a.role == b.role && a.state.approx_eq(b.state));
        if unchanged {
            return false;
        }
        self.slide = slide_tuning(&self.peers, &sanitized);
        self.peers = sanitized;
        self.recompute_slot_goals(false, animate)
    }

    fn placement_config(&self) -> PlacementConfig {
        PlacementConfig {
            surface_top: SURFACE_TOP,
            under_minimized_top: UNDER_MINIMIZED_TOP,
            island_gap: ISLAND_GAP,
            circle_radius: CIRCLE_RADIUS,
            max_half_span: self.max_half_span,
            self_tie_left: self.self_tie_left,
        }
    }

    fn recompute_slot_goals(&mut self, just_opened_from_hidden: bool, animate: bool) -> bool {
        if self.is_hidden_at_rest() {
            self.x_offset.snap(0.0);
            self.top_y.snap(SURFACE_TOP);
            return false;
        }

        if let Some((x, y)) = self.row_position {
            if !animate || just_opened_from_hidden || self.open.value < 0.001 {
                self.x_offset.snap(x);
                self.top_y.snap(y);
                return false;
            }
            self.x_offset.goal = x;
            self.top_y.goal = y;
            return (self.x_offset.value - x).abs() > 0.001
                || (self.top_y.value - y).abs() > 0.001;
        }

        let role = self.effective_role();
        let own = self.slot_state();
        let cfg = self.placement_config();
        let placement = compute_multi_placement(role, own, &self.peers, cfg);
        let any_docked = self.any_docked_top();

        // Vertical placement: sit directly underneath a top-docked (minimized) peer,
        // otherwise share the primary horizontal top row at `SURFACE_TOP`.
        let y_moving = if !animate || just_opened_from_hidden {
            self.top_y.snap(placement.top_y);
            false
        } else {
            self.top_y.goal = placement.top_y;
            (self.top_y.value - placement.top_y).abs() > 0.001 || self.top_y.velocity.abs() > 0.01
        };

        let x_moving = if !own.visible {
            if matches!(self.exit_phase, ExitPhase::HoldCircle | ExitPhase::PopOut) {
                if let Some(goal) =
                    compute_multi_exit_circle_x_offset(role, self.shown_at_us, &self.peers, cfg)
                {
                    self.x_offset.goal = goal;
                    if !animate {
                        self.x_offset.snap(goal);
                        false
                    } else {
                        (self.x_offset.value - goal).abs() > 0.001
                    }
                } else if !animate {
                    self.x_offset.snap(0.0);
                    false
                } else if any_docked {
                    self.x_offset.goal = 0.0;
                    (self.x_offset.value - 0.0).abs() > 0.001
                        || self.x_offset.velocity.abs() > 0.01
                } else {
                    false
                }
            } else if !animate {
                self.x_offset.snap(0.0);
                false
            } else if any_docked {
                self.x_offset.goal = 0.0;
                (self.x_offset.value - 0.0).abs() > 0.001 || self.x_offset.velocity.abs() > 0.01
            } else {
                false
            }
        } else if !placement.side_by_side {
            self.x_offset.goal = 0.0;
            if !animate || just_opened_from_hidden {
                self.x_offset.snap(0.0);
                false
            } else {
                (self.x_offset.value - 0.0).abs() > 0.001 || self.x_offset.velocity.abs() > 0.01
            }
        } else if !animate {
            self.x_offset.snap(placement.x_offset);
            false
        } else if just_opened_from_hidden {
            self.x_offset = Spring {
                value: placement.spawn_x_offset,
                velocity: 0.0,
                goal: placement.x_offset,
            };
            (self.x_offset.value - placement.x_offset).abs() > 0.001
                || self.x_offset.velocity.abs() > 0.01
        } else {
            self.x_offset.goal = placement.x_offset;
            (self.x_offset.value - placement.x_offset).abs() > 0.001
                || self.x_offset.velocity.abs() > 0.01
        };

        x_moving || y_moving
    }

    pub fn stage_goal(&self) -> Option<Stage> {
        self.stage_goal
    }

    pub fn unscaled_size(&self) -> (f64, f64) {
        (
            self.width.value.max(CIRCLE_SIZE * 0.8),
            self.height.value.max(CIRCLE_SIZE * 0.8),
        )
    }

    pub fn leave_row(&mut self, previous: IslandSlotState, animate: bool) -> bool {
        if self.row_position.take().is_none() {
            return false;
        }
        if previous.visible {
            self.shown_at_us = previous.shown_at_us;
        }
        self.recompute_slot_goals(false, animate)
    }

    pub fn set_row_position(&mut self, center: (f64, f64), animate: bool) -> bool {
        let position = Some(center);
        if self.row_position == position {
            return false;
        }
        self.row_position = position;
        // The row spreads out from its middle and gathers back toward it.
        self.slide = if center.0.abs() > self.x_offset.value.abs() { SPREAD } else { GATHER };
        self.recompute_slot_goals(false, animate)
    }

    pub fn pose(&self) -> ShellPose {
        let open = self.open.value.clamp(0.0, 1.0);
        if open <= 0.0005 && self.open.goal == 0.0 {
            return ShellPose::HIDDEN;
        }
        let (base_w, base_h) = self.unscaled_size();
        // Pop-in/out scales the circle around its center on entrance/exit; subtle press/hover
        // feedback applies when interacting with the compact pill.
        // The first bead is a small drop that lands with a slight rebound.
        let base_pop = lerp(0.30, 1.0, self.open.value.max(0.0));
        let pill_weight = 1.0 - self.expand.value.clamp(0.0, 1.0);
        let interactive_zoom = if self.active_pressed(ControlId::Pill) {
            1.0 - 0.025 * pill_weight
        } else {
            1.0 + 0.012 * self.pill_focus.value.clamp(0.0, 1.0) * pill_weight
        };
        let pop_scale = base_pop * interactive_zoom;

        let w = base_w * pop_scale;
        let h = base_h * pop_scale;
        let base_r = lerp(
            CIRCLE_RADIUS,
            EXPANDED_RADIUS,
            smoothstep(0.0, 0.85, self.expand.value.clamp(0.0, 1.0)),
        );
        let r = (base_r * pop_scale).min(w * 0.5).min(h * 0.5);
        // Keep the circle vertically centered around its resting center during pop-in.
        let center_rest_y = self.top_y.value + base_h * 0.5;
        let top_y = (center_rest_y - h * 0.5).max(0.5);

        ShellPose {
            x_offset: self.x_offset.value,
            width: w,
            height: h,
            radius: r,
            top_y,
            pop_scale,
            open,
        }
    }

    /// How far the glass has lifted, `0.0` at rest.
    pub fn lift(&self) -> f64 {
        self.lift.get()
    }

    /// Outline of the moving glass. Speed swells the side that leads and thins the pill.
    pub fn lens_shape(&self, screen_center_x: f64) -> Shape {
        let pose = self.pose();
        let (vw, vh) = (self.width.velocity, self.height.velocity);
        let vx = self.x_offset.velocity.abs();
        let expand = self.expand.value;
        let compact = 1.0 - smoothstep(0.05, 0.45, expand);
        let thin = ((vw.abs() + vx * 0.6) * 0.0052).min(7.0) * compact;
        let width = (pose.width + (vx * 0.014).min(12.0) * compact).max(10.0);
        let height = (pose.height - thin).max(10.0);
        let half = width.min(height) * 0.5;
        // Rounder in motion, less so once the card is nearly open.
        let round = 0.72 * self.lift.get() * lerp(1.0, 0.16, smoothstep(0.45, 0.90, expand));
        Shape {
            cx: screen_center_x + pose.x_offset,
            cy: pose.top_y + pose.height * 0.5,
            width,
            height,
            radius: lerp(pose.radius, half.min(66.0).max(pose.radius), round).min(half),
            hole: 0.0,
            top: 0.0,
            bottom: (vh * 0.0088).clamp(-13.0, 22.0).min(width * 0.055),
            side: (vw * 0.0040 - vh * 0.0005).clamp(-3.0, 9.0).min(height * 0.055),
        }
    }

    /// Strength of the content fade along the travelling bottom edge.
    pub fn bottom_fade(&self) -> f64 {
        (self.height.velocity.abs() * 0.00055).min(1.0)
    }

    pub fn content_envelope_alpha(&self) -> f64 {
        let open = self.open.value.clamp(0.0, 1.0);
        if self.open.goal > 0.5 {
            smoothstep(0.08, 0.52, open)
        } else {
            smoothstep(0.24, 0.78, open)
        }
    }

    pub fn critical_mix(&self) -> f64 {
        self.critical_mix.clamp(0.0, 1.0)
    }

    pub fn stack_chrome_alpha(&self) -> f64 {
        self.stack_chrome.clamp(0.0, 1.0)
    }

    /// Persistent icon plate pose inside the unscaled logical shell `(0, 0) = (shell_left, shell_top)`.
    /// At `width == CIRCLE_SIZE` (`50 × 50`), `(6, 6, 38 × 38)` is dead-center of the circle;
    /// as X scales up it rides the left cap of the pill, then morphs smoothly to `(16, 14, 36 × 36)`
    /// when opened into the full notification card.
    pub fn icon_pose(&self) -> IconPose {
        let t = smoothstep(0.0, 0.92, self.expand.value.clamp(0.0, 1.0));
        let size = lerp(PILL_ICON_SIZE, CARD_ICON_SIZE, t);
        IconPose {
            x: lerp(PILL_ICON_PAD, CARD_ICON_X, t),
            y: lerp(PILL_ICON_PAD, CARD_ICON_Y, t),
            size,
            radius: lerp(PILL_ICON_SIZE * 0.5, size * 0.29, t),
        }
    }

    /// Alpha (`0.0..=1.0`) for the compact pill's header + title text: stays `0.0` during the
    /// circular icon pop-in, rises as the shell scales horizontally along X, fades out cleanly
    /// on hover-to-expand or pill X-retraction, and stays suppressed when collapsing directly
    /// from Full View to the logo-only circle.
    pub fn pill_text_alpha(&self, pill_width: f64) -> f64 {
        if self.suppress_pill_text {
            return 0.0;
        }
        let span = (pill_width - CIRCLE_SIZE).max(1.0);
        let x_progress = ((self.width.value - CIRCLE_SIZE) / span).clamp(0.0, 1.0);
        let x_reveal = smoothstep(0.22, 0.88, x_progress);
        let collapse_on_expand = 1.0 - smoothstep(0.0, 0.36, self.expand.value.clamp(0.0, 1.0));
        x_reveal * collapse_on_expand
    }

    /// Alpha (`0.0..=1.0`) for the full notification card's header controls, summary, body, and actions.
    pub fn card_content_alpha(&self) -> f64 {
        let low = if self.exit_phase != ExitPhase::None {
            0.38
        } else {
            0.26
        };
        smoothstep(low, 0.90, self.expand.value.clamp(0.0, 1.0))
    }

    pub fn expand_value(&self) -> f64 {
        self.expand.value.clamp(0.0, 1.0)
    }

    pub fn icon_tilt(&self) -> f64 {
        self.icon_pop.value.clamp(-0.14, 0.14)
    }

    pub fn pill_hover(&self) -> f64 {
        let pill_weight = 1.0 - self.expand.value.clamp(0.0, 1.0);
        self.pill_focus.value.clamp(0.0, 1.0) * pill_weight
    }

    pub fn body_scroll(&self) -> f64 {
        self.body_scroll.value.max(0.0)
    }

    pub fn is_body_scrolling(&self) -> bool {
        !self.body_scroll.is_settled()
    }

    pub fn action_scroll(&self) -> f64 {
        self.action_scroll.value.max(0.0)
    }

    pub fn scroll_body_to(&mut self, goal: f64, max_scroll: f64, animate: bool) -> bool {
        self.body_scroll_roll_sync = false;
        let clamped = goal.clamp(0.0, max_scroll.max(0.0));
        self.body_scroll.goal = clamped;
        if !animate {
            self.body_scroll.snap(clamped);
            return false;
        }
        (self.body_scroll.value - clamped).abs() > 0.001
    }

    /// Auto-scrolls a scrollable body to track newly appended rolling segments in exact lockstep
    /// with `SEGMENT_ROLL_OMEGA` and `SEGMENT_ROLL_INIT_RATIO`.
    pub fn scroll_body_for_roll(&mut self, goal: f64, max_scroll: f64, animate: bool) -> bool {
        let clamped = goal.clamp(0.0, max_scroll.max(0.0));
        if !animate {
            self.body_scroll_roll_sync = false;
            self.body_scroll.snap(clamped);
            return false;
        }
        let delta = (clamped - self.body_scroll.goal).max(0.0);
        self.body_scroll.goal = clamped;
        if delta > 0.0 {
            self.body_scroll_roll_sync = true;
            let max_v = SEGMENT_ROLL_OMEGA * (clamped - self.body_scroll.value).max(0.0);
            let boost = SEGMENT_ROLL_INIT_RATIO * SEGMENT_ROLL_OMEGA * delta;
            let boosted = (self.body_scroll.velocity + boost).min(max_v);
            if boosted > self.body_scroll.velocity {
                self.body_scroll.velocity = boosted;
            }
        }
        !self.body_scroll.is_settled()
    }

    pub fn scroll_actions_to(&mut self, goal: f64, max_scroll: f64, animate: bool) -> bool {
        let clamped = goal.clamp(0.0, max_scroll.max(0.0));
        self.action_scroll.goal = clamped;
        if !animate {
            self.action_scroll.snap(clamped);
            return false;
        }
        (self.action_scroll.value - clamped).abs() > 0.001
    }

    pub fn clamp_scroll_limits(&mut self, max_body: f64, max_actions: f64) {
        let mb = max_body.max(0.0);
        let ma = max_actions.max(0.0);
        if self.body_scroll.goal > mb {
            self.body_scroll.goal = mb;
        }
        if self.body_scroll.value > mb {
            self.body_scroll.value = mb;
        }
        if self.action_scroll.goal > ma {
            self.action_scroll.goal = ma;
        }
        if self.action_scroll.value > ma {
            self.action_scroll.value = ma;
        }
    }

    pub fn set_hovered(&mut self, hovered: Option<ControlId>, animate: bool) -> bool {
        if self.hovered == hovered && animate {
            return false;
        }
        self.hovered = hovered;
        let mut changed = false;
        let mut set = |spring: &mut Spring, active: bool| {
            let goal = f64::from(active);
            if (spring.goal - goal).abs() > 1e-6 {
                spring.goal = goal;
                changed = true;
            }
            if !animate {
                spring.snap(goal);
            }
        };
        set(&mut self.pill_focus, hovered == Some(ControlId::Pill));
        set(&mut self.prev_focus, hovered == Some(ControlId::Prev));
        set(&mut self.next_focus, hovered == Some(ControlId::Next));
        set(&mut self.dismiss_focus, hovered == Some(ControlId::Dismiss));
        for (i, spring) in self.action_focus.iter_mut().enumerate() {
            set(spring, hovered == Some(ControlId::Action(i)));
        }
        changed && animate
    }

    pub fn hovered(&self) -> Option<ControlId> {
        self.hovered
    }

    pub fn set_pressed(&mut self, pressed: Option<ControlId>) -> bool {
        let prev = self.pressed;
        self.pressed = pressed;
        prev != pressed
    }

    pub fn take_pressed(&mut self) -> Option<ControlId> {
        self.pressed.take()
    }

    pub fn active_pressed(&self, id: ControlId) -> bool {
        self.pressed == Some(id) && self.hovered == Some(id)
    }

    pub fn control_focus(&self, id: ControlId) -> f64 {
        match id {
            ControlId::Pill => self.pill_focus.value.clamp(0.0, 1.0),
            ControlId::Prev => self.prev_focus.value.clamp(0.0, 1.0),
            ControlId::Next => self.next_focus.value.clamp(0.0, 1.0),
            ControlId::Dismiss => self.dismiss_focus.value.clamp(0.0, 1.0),
            ControlId::Action(i) => self
                .action_focus
                .get(i)
                .map_or(0.0, |s| s.value.clamp(0.0, 1.0)),
            ControlId::BodyLink(_, _) => 0.0,
        }
    }

    /// Retargets the island toward `None` using the reverse of the entrance choreography:
    /// first collapses back into the `50 × 50` logo-only circle (from either Compact Pill or
    /// Full View), holds a crisp beat on the circular logo, and then pops out to disappear.
    pub fn close(&mut self, animate: bool) -> bool {
        self.hovered = None;
        self.pressed = None;
        self.stage_goal = None;
        self.pill_hold = 0.0;
        self.in_place_morph = false;
        self.last_show_in_place_expanded = false;
        self.last_in_place_height_delta = 0.0;
        self.segment_roll_active = false;
        self.body_scroll_roll_sync = false;
        let _ = self.set_hovered(None, animate);

        if !animate {
            self.lift.snap_to_rest();
            self.exit_phase = ExitPhase::None;
            self.exit_hold = 0.0;
            self.suppress_pill_text = false;
            self.open.snap(0.0);
            self.x_offset.snap(0.0);
            self.top_y.snap(SURFACE_TOP);
            self.width.snap(CIRCLE_SIZE);
            self.height.snap(CIRCLE_SIZE);
            self.expand.snap(0.0);
            self.icon_pop.snap(0.0);
            self.critical_mix = 0.0;
            self.critical_goal = 0.0;
            self.stack_chrome = 0.0;
            self.stack_chrome_goal = 0.0;
            self.faces.clear();
            return false;
        }

        if self.is_hidden_at_rest() {
            self.exit_phase = ExitPhase::None;
            self.exit_hold = 0.0;
            self.suppress_pill_text = false;
            self.x_offset.snap(0.0);
            self.top_y.snap(SURFACE_TOP);
            self.faces.clear();
            return false;
        }

        // Keep an already-running exit sequence uninterrupted on duplicate close() calls.
        if self.exit_phase != ExitPhase::None {
            return true;
        }
        self.slide = GATHER;

        // Ensure the collapsing 50×50 logo circle always has a visible icon even if close()
        // was triggered right in the middle of a sequential face fade-out/in.
        if let Some(mut primary) = self.faces.pop() {
            let max_live = self
                .faces
                .iter()
                .fold(primary.opacity, |acc, f| acc.max(f.opacity));
            primary.opacity = max_live.max(1.0);
            primary.enter_progress = 1.0;
            self.faces.clear();
            self.faces.push(primary);
        }

        self.width.goal = CIRCLE_SIZE;
        self.height.goal = CIRCLE_SIZE;
        self.expand.goal = 0.0;

        let already_circle = (self.width.value - CIRCLE_SIZE).abs() < 2.0
            && (self.height.value - CIRCLE_SIZE).abs() < 2.0
            && self.expand.value < 0.04;

        if already_circle {
            self.suppress_pill_text = true;
            self.exit_phase = ExitPhase::PopOut;
            self.exit_hold = 0.0;
            self.open.goal = 0.0;
        } else {
            // Suppress compact pill text when collapsing directly from Full View so it goes
            // straight from the full card into the logo-only circle.
            self.suppress_pill_text = self.expand.value > 0.15;
            self.exit_phase = ExitPhase::ToCircle;
            self.exit_hold = 0.0;
            self.open.goal = 1.0;
        }
        let _ = self.recompute_slot_goals(false, true);
        true
    }

    /// Retargets the island toward `stage` (`Stage::Compact` pill or `Stage::Expanded` card).
    /// `same_id` compares notification `id` so in-place replacements update immediately,
    /// brand-new entrances from hidden run the circle pop-in -> X-axis scale-up sequence, and
    /// switching between stacked notifications (or receiving a burst while already open) performs
    /// a critically damped container morph with sequential text fade-out -> fade-in.
    pub fn show<F>(
        &mut self,
        card: T,
        stage: Stage,
        layout: TargetLayout,
        now_us: u64,
        animate: bool,
        same_id: F,
    ) -> bool
    where
        F: Fn(&T, &T) -> bool,
    {
        let was_slot_visible = self.slot_state().visible;
        let was_hidden = self.is_hidden_at_rest();
        if !was_slot_visible {
            self.shown_at_us = now_us;
        }

        let action_count = layout.action_count;
        let pill_w = layout.pill_width.max(CIRCLE_SIZE);
        let (card_w, card_h) = (
            layout.card_size.0.max(CIRCLE_SIZE),
            layout.card_size.1.max(CIRCLE_SIZE),
        );
        let prev_stage = self.stage_goal;
        let prev_height_goal = self.height.goal;
        let was_closing = self.exit_phase != ExitPhase::None;

        self.pill_target_width = pill_w;
        self.card_target_size = (card_w, card_h);
        self.stage_goal = Some(stage);
        self.exit_phase = ExitPhase::None;
        self.exit_hold = 0.0;
        self.suppress_pill_text = match stage {
            Stage::Compact => false,
            Stage::Expanded => was_closing && self.suppress_pill_text,
        };

        if was_hidden {
            self.width.snap(CIRCLE_SIZE);
            self.height.snap(CIRCLE_SIZE);
            self.expand.snap(0.0);
            self.in_place_morph = false;
            self.faces.clear();
        }

        self.critical_goal = f64::from(layout.critical);
        self.stack_chrome_goal = f64::from(layout.stacked);
        if was_hidden || !animate {
            self.critical_mix = self.critical_goal;
            self.stack_chrome = self.stack_chrome_goal;
        }

        self.open.goal = 1.0;

        let matched_current = self
            .faces
            .last()
            .is_some_and(|f| same_id(&f.card, &card));

        let was_already_expanded =
            prev_stage == Some(Stage::Expanded) || (was_closing && self.expand.value > 0.25);
        self.last_show_in_place_expanded =
            matched_current && was_already_expanded && stage == Stage::Expanded && !was_hidden;
        self.last_in_place_height_delta = if self.last_show_in_place_expanded {
            (card_h - prev_height_goal).max(0.0)
        } else {
            0.0
        };

        if matched_current {
            if let Some(last) = self.faces.last_mut() {
                last.card = card;
            }
            if !was_already_expanded && prev_stage != Some(stage) {
                self.in_place_morph = false;
                self.segment_roll_active = false;
            } else if stage == Stage::Expanded && animate {
                self.in_place_morph = true;
            }
        } else {
            self.segment_roll_active = false;
            self.body_scroll_roll_sync = false;
            // Freeze scroll positions on the outgoing primary face so scrolled bodies/actions
            // fade out in place without snapping back to 0.0 during the 95ms exit fade.
            if let Some(prev_face) = self.faces.last_mut() {
                prev_face.frozen_body_scroll = self.body_scroll.value.max(0.0);
                prev_face.frozen_action_scroll = self.action_scroll.value.max(0.0);
            }
            // Drop any unseen intermediate faces (e.g. rapid multi-clicks on `→` `→` `→`) so
            // consecutive clicks never queue up extra fade delays.
            self.faces.retain(|f| f.opacity > 0.004);

            self.body_scroll.snap(0.0);
            self.action_scroll.snap(0.0);
            if matches!(self.pressed, Some(ControlId::Action(_) | ControlId::BodyLink(_, _))) {
                self.pressed = None;
            }
            self.action_focus = vec![Spring::at(0.0); action_count];

            let immediate_content = was_hidden || !animate || self.pill_hold > 0.0;
            let (initial_opacity, enter_progress) = if immediate_content {
                self.faces.clear();
                (1.0, 1.0)
            } else {
                (0.0, 0.0)
            };
            self.faces.push(Face {
                card,
                opacity: initial_opacity,
                enter_progress,
                frozen_body_scroll: 0.0,
                frozen_action_scroll: 0.0,
                progress: SilkMotion::default(),
                segment_rolls: Vec::new(),
            });

            if animate {
                if was_hidden || was_closing {
                    self.in_place_morph = false;
                    self.icon_pop.velocity = -4.0;
                    if was_hidden && stage == Stage::Compact {
                        // Hold as a 50×50 circle for the initial pop-in beat before scaling along X.
                        self.pill_hold = PILL_EXPAND_DELAY;
                    }
                } else {
                    // Switching between notifications (or receiving a burst while already visible):
                    // morph the container with critically damped springs (`zeta = 1.0`, no bounce).
                    self.in_place_morph = prev_stage == Some(stage);
                }
            }
        }

        if let Some(face) = self.faces.last_mut() {
            if let Some(percent) = layout.progress {
                let progress = f64::from(percent) / 100.0;
                // Ribbons flow while there is something left to do, and fold away when it is done.
                let flow = if percent > 0 && percent < 100 {
                    SilkFlow::in_progress(Some(progress), animate, self.plain_progress)
                } else {
                    SilkFlow::Flat
                };
                face.progress.retarget(progress, flow, animate);
            } else {
                face.progress = SilkMotion::default();
            }
        }

        if self.action_focus.len() != action_count {
            self.action_focus.resize(action_count, Spring::at(0.0));
        }

        match stage {
            Stage::Compact => {
                self.expand.goal = 0.0;
                self.height.goal = CIRCLE_SIZE;
                self.width.goal = if animate && self.pill_hold > 0.0 {
                    CIRCLE_SIZE
                } else {
                    pill_w
                };
            }
            Stage::Expanded => {
                self.pill_hold = 0.0;
                self.expand.goal = 1.0;
                self.width.goal = card_w;
                self.height.goal = card_h;
            }
        }

        self.slide = SPREAD;
        if !animate {
            self.lift.snap_to_rest();
            self.pill_hold = 0.0;
            self.in_place_morph = false;
            self.last_in_place_height_delta = 0.0;
            self.segment_roll_active = false;
            self.body_scroll_roll_sync = false;
            self.open.snap(1.0);
            match stage {
                Stage::Compact => {
                    self.expand.snap(0.0);
                    self.width.snap(pill_w);
                    self.height.snap(CIRCLE_SIZE);
                }
                Stage::Expanded => {
                    self.expand.snap(1.0);
                    self.width.snap(card_w);
                    self.height.snap(card_h);
                }
            }
            self.icon_pop.snap(0.0);
            let _ = self.recompute_slot_goals(was_hidden, false);
            if let Some(mut active) = self.faces.pop() {
                active.opacity = 1.0;
                active.enter_progress = 1.0;
                self.faces.clear();
                self.faces.push(active);
            }
            return false;
        }

        let _ = self.recompute_slot_goals(was_hidden, true);
        self.advance(0.0)
    }

    /// Synchronizes per-segment roll-from-top springs for the active face.
    /// Newly appended segments on an already-expanded card start at `0.0` and roll smoothly
    /// down into place using the same critically damped frequency (`SEGMENT_ROLL_OMEGA`) as the
    /// container height morph. Existing segments preserve their velocity across rapid bursts.
    pub fn sync_body_segments(&mut self, seqs: &[u64], animate: bool) -> bool {
        let Some(face) = self.faces.last_mut() else {
            return false;
        };
        let is_full_replacement = !face.segment_rolls.is_empty()
            && !seqs
                .iter()
                .any(|seq| face.segment_rolls.iter().any(|(s, _)| s == seq));
        let should_roll = animate && self.last_show_in_place_expanded && !is_full_replacement;
        let mut next_rolls = Vec::with_capacity(seqs.len());
        let mut started_new = false;
        for &seq in seqs {
            if let Some((_, existing)) = face.segment_rolls.iter().find(|(s, _)| *s == seq) {
                let mut spring = *existing;
                if !animate {
                    spring.snap(1.0);
                } else {
                    spring.goal = 1.0;
                }
                next_rolls.push((seq, spring));
            } else if should_roll {
                next_rolls.push((
                    seq,
                    Spring {
                        value: 0.0,
                        velocity: SEGMENT_ROLL_INIT_RATIO * SEGMENT_ROLL_OMEGA,
                        goal: 1.0,
                    },
                ));
                started_new = true;
            } else {
                next_rolls.push((seq, Spring::at(1.0)));
            }
        }
        face.segment_rolls = next_rolls;
        if started_new {
            self.in_place_morph = true;
            self.segment_roll_active = true;
            if self.last_in_place_height_delta > 0.0 {
                let max_v = SEGMENT_ROLL_OMEGA * (self.height.goal - self.height.value).max(0.0);
                let boost =
                    SEGMENT_ROLL_INIT_RATIO * SEGMENT_ROLL_OMEGA * self.last_in_place_height_delta;
                let boosted = (self.height.velocity + boost).min(max_v);
                if boosted > self.height.velocity {
                    self.height.velocity = boosted;
                }
            }
            self.last_in_place_height_delta = 0.0;
        }
        let any_moving = face
            .segment_rolls
            .iter()
            .any(|(_, s)| !s.is_settled());
        if !any_moving {
            self.segment_roll_active = false;
        }
        any_moving
    }

    pub fn advance(&mut self, dt: f64) -> bool {
        let dt_clamped = dt.clamp(0.0, 0.05);
        let closing = self.exit_phase != ExitPhase::None;

        if !closing && self.pill_hold > 0.0 {
            self.pill_hold = (self.pill_hold - dt_clamped).max(0.0);
            if self.pill_hold == 0.0 && self.stage_goal == Some(Stage::Compact) {
                self.width.goal = self.pill_target_width;
                let _ = self.recompute_slot_goals(false, true);
            }
        }

        let (open_omega, open_zeta) = match self.exit_phase {
            ExitPhase::PopOut => (26.0, 1.0),
            _ => (19.0, 0.62),
        };
        let (w_omega, w_zeta, h_omega, h_zeta) = if closing {
            // Drawn up first, then gathered into the 50 × 50 logo circle with hardly a rebound.
            (GATHER.0, GATHER.1, 24.0, 0.84)
        } else if self.in_place_morph {
            // Critically damped container morph (`zeta = 1.0`). When new lines are rolling in
            // from the top, height locks to `SEGMENT_ROLL_OMEGA` for exact 1:1 tracking; stacked
            // card switching keeps its snappier `28.0` response.
            match self.stage_goal {
                Some(Stage::Expanded) => {
                    let h_w = if self.segment_roll_active {
                        SEGMENT_ROLL_OMEGA
                    } else {
                        28.0
                    };
                    (28.0, 1.0, h_w, 1.0)
                }
                _ => (26.0, 1.0, 28.0, 1.0),
            }
        } else {
            match self.stage_goal {
                // The sides part first, then the glass pours down.
                Some(Stage::Expanded) => (SPREAD.0, SPREAD.1, 14.5, 0.76),
                _ => {
                    if self.pill_hold > 0.0 {
                        (30.0, 1.0, 30.0, 1.0)
                    } else {
                        (SPREAD.0, SPREAD.1, 24.0, 0.84)
                    }
                }
            }
        };

        let body_scroll_omega = if self.body_scroll_roll_sync {
            SEGMENT_ROLL_OMEGA
        } else {
            38.0
        };

        let expand_omega = if closing {
            32.0
        } else if self.in_place_morph {
            26.0
        } else {
            15.0
        };
        let mut moving = self.open.advance_damped(dt_clamped, open_omega, open_zeta)
            | (self.x_offset.advance_damped(dt_clamped, self.slide.0, self.slide.1)
                && self.x_offset.settle_pixels())
            | (self.top_y.advance_critical(dt_clamped, 26.0) && self.top_y.settle_pixels())
            | (self.width.advance_damped(dt_clamped, w_omega, w_zeta) && self.width.settle_pixels())
            | (self.height.advance_damped(dt_clamped, h_omega, h_zeta) && self.height.settle_pixels())
            | self.expand.advance_critical(dt_clamped, expand_omega)
            | self.icon_pop.advance_critical(dt_clamped, 50.0)
            | self.pill_focus.advance_critical(dt_clamped, 58.0)
            | self.prev_focus.advance_critical(dt_clamped, 58.0)
            | self.next_focus.advance_critical(dt_clamped, 58.0)
            | self.dismiss_focus.advance_critical(dt_clamped, 58.0)
            | self.body_scroll.advance_critical(dt_clamped, body_scroll_omega)
            | self.action_scroll.advance_critical(dt_clamped, 38.0)
            | (self.pill_hold > 0.0);

        if self.body_scroll_roll_sync && self.body_scroll.is_settled() {
            self.body_scroll_roll_sync = false;
        }

        let speed = (self.width.velocity.abs())
            .max(self.height.velocity.abs() * 0.8)
            .max(self.x_offset.velocity.abs() * 1.3)
            .max(self.open.velocity.abs() * 90.0);
        moving |= self.lift.advance(dt_clamped, speed, 45.0, 620.0);

        for spring in &mut self.action_focus {
            moving |= spring.advance_critical(dt_clamped, 58.0);
        }

        if !closing && self.pill_hold == 0.0 {
            if let Some(face) = self.faces.last_mut() {
                if face.opacity > 0.004 {
                    moving |= face.progress.advance(dt_clamped);
                }
            }
        }

        let mut any_roll_moving = false;
        for face in &mut self.faces {
            for (_, roll) in &mut face.segment_rolls {
                let roll_moving = roll.advance_critical(dt_clamped, SEGMENT_ROLL_OMEGA);
                moving |= roll_moving;
                any_roll_moving |= roll_moving;
            }
        }
        self.segment_roll_active = any_roll_moving;

        if self.in_place_morph
            && !self.segment_roll_active
            && (self.width.value - self.width.goal).abs() < 0.25
            && (self.height.value - self.height.goal).abs() < 0.25
            && self.width.velocity.abs() < 0.5
            && self.height.velocity.abs() < 0.5
        {
            self.in_place_morph = false;
        }

        if dt_clamped > 0.0 {
            let chrome_blend = 1.0 - (-22.0 * dt_clamped).exp();
            moving |= ease(&mut self.critical_mix, self.critical_goal, chrome_blend);
            moving |= ease(&mut self.stack_chrome, self.stack_chrome_goal, chrome_blend);
        } else if (self.critical_mix - self.critical_goal).abs() > 0.002
            || (self.stack_chrome - self.stack_chrome_goal).abs() > 0.002
        {
            moving = true;
        }

        // Sequential content transition (`Container morph` / `Text state swap` recipe):
        // Phase 1: Outgoing notification content fades out to `0.0` over `CONTENT_FADE_OUT_DUR`.
        // Phase 2: Once outgoing content clears, incoming content fades in with steep ease-out
        //          over `CONTENT_FADE_IN_DUR` while the shell finishes morphing to target size.
        if dt_clamped > 0.0 && !self.faces.is_empty() {
            let mut in_dt = dt_clamped;
            if self.faces.len() > 1 {
                let last_idx = self.faces.len() - 1;
                let max_out_opacity = self.faces[..last_idx]
                    .iter()
                    .fold(0.0_f64, |acc, f| acc.max(f.opacity));
                let out_step = dt_clamped / CONTENT_FADE_OUT_DUR;
                for face in &mut self.faces[..last_idx] {
                    face.opacity = (face.opacity - out_step).max(0.0);
                    face.enter_progress = face.opacity;
                }
                let latest = self.faces.pop().expect("faces non-empty");
                self.faces.retain(|f| f.opacity > 0.002);
                self.faces.push(latest);

                if self.faces.len() > 1 {
                    in_dt = 0.0;
                    moving = true;
                } else {
                    let time_spent_fading_out = max_out_opacity * CONTENT_FADE_OUT_DUR;
                    in_dt = (dt_clamped - time_spent_fading_out).max(0.0);
                }
            }

            if self.faces.len() == 1 {
                let active = &mut self.faces[0];
                if active.opacity < 0.999 {
                    if in_dt > 0.0 {
                        active.enter_progress =
                            (active.enter_progress + in_dt / CONTENT_FADE_IN_DUR).min(1.0);
                        let inv = 1.0 - active.enter_progress;
                        active.opacity = 1.0 - inv * inv;
                    }
                    if active.enter_progress >= 0.999 {
                        active.enter_progress = 1.0;
                        active.opacity = 1.0;
                    } else {
                        moving = true;
                    }
                }
            }
        } else if dt_clamped == 0.0
            && (self.faces.len() > 1
                || self
                    .faces
                    .last()
                    .is_some_and(|f| (f.opacity - 1.0).abs() > 0.002))
        {
            moving = true;
        }

        match self.exit_phase {
            ExitPhase::ToCircle => {
                let at_circle = (self.width.value - CIRCLE_SIZE).abs() < 1.5
                    && (self.height.value - CIRCLE_SIZE).abs() < 1.5
                    && self.expand.value < 0.03;
                if at_circle {
                    self.width.snap(CIRCLE_SIZE);
                    self.height.snap(CIRCLE_SIZE);
                    self.expand.snap(0.0);
                    self.suppress_pill_text = true;
                    self.exit_phase = ExitPhase::HoldCircle;
                    self.exit_hold = CIRCLE_EXIT_HOLD;
                    let _ = self.recompute_slot_goals(false, true);
                }
                moving = true;
            }
            ExitPhase::HoldCircle => {
                self.exit_hold = (self.exit_hold - dt_clamped).max(0.0);
                if self.exit_hold == 0.0 {
                    self.exit_phase = ExitPhase::PopOut;
                    self.open.goal = 0.0;
                }
                moving = true;
            }
            ExitPhase::PopOut => {
                if self.open.goal == 0.0
                    && self.open.value <= 0.001
                    && self.open.velocity.abs() < 0.01
                {
                    self.open.snap(0.0);
                    self.x_offset.snap(0.0);
                    self.top_y.snap(SURFACE_TOP);
                    self.exit_phase = ExitPhase::None;
                    self.suppress_pill_text = false;
                    self.critical_mix = 0.0;
                    self.critical_goal = 0.0;
                    self.stack_chrome = 0.0;
                    self.stack_chrome_goal = 0.0;
                    self.faces.clear();
                } else {
                    moving = true;
                }
            }
            ExitPhase::None => {}
        }

        moving
    }
}

pub fn color(cr: &Context, (r, g, b): Rgb, alpha: f64) {
    cr.set_source_rgba(r, g, b, alpha.clamp(0.0, 1.0));
}

pub fn rounded_rect(cr: &Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let w = width.max(0.0);
    let h = height.max(0.0);
    let r = radius.clamp(0.0, w * 0.5).min(h * 0.5);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, FRAC_PI_2, PI);
    cr.arc(x + r, y + r, r, PI, PI + FRAC_PI_2);
    cr.close_path();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_animations_the_glass_never_lifts() {
        let mut motion = Motion::<u32>::default();
        let short = layout(180.0, (380.0, 120.0), 0);
        for (id, stage) in [(1, Stage::Compact), (1, Stage::Expanded), (2, Stage::Compact)] {
            motion.show(id, stage, short, 1_000, false, |a, b| a == b);
            assert_eq!(motion.lift(), 0.0);
            assert!(!motion.advance(1.0 / 144.0) && motion.lift() == 0.0);
        }
        motion.close(false);
        assert!(!motion.advance(1.0 / 144.0) && motion.lift() == 0.0);
    }

    #[test]
    fn live_compositor_blur_uses_full_frosted_tint() {
        let frosted = Material {
            translucency: 60,
            compositor_blur: true,
            high_contrast: false,
        };
        let translucent = Material {
            compositor_blur: false,
            ..frosted
        };

        assert!((frosted.panel_opacity() - 0.75).abs() < 1e-12);
        assert!((translucent.panel_opacity() - 0.88).abs() < 1e-12);
    }

    fn layout(pill_width: f64, card_size: (f64, f64), action_count: usize) -> TargetLayout {
        TargetLayout {
            action_count,
            pill_width,
            card_size,
            critical: false,
            stacked: false,
            progress: None,
        }
    }

    fn settle<T>(motion: &mut Motion<T>) {
        for _ in 0..240 {
            if !motion.advance(1.0 / 120.0) {
                return;
            }
        }
        panic!("motion did not settle within 2.0s");
    }

    #[test]
    fn circle_pops_in_first_then_scales_exclusively_on_x_axis_into_pill() {
        let mut motion = Motion::<u32>::default();
        assert!(motion.is_hidden_at_rest());

        let l = layout(280.0, (380.0, 160.0), 0);
        assert!(motion.show(1, Stage::Compact, l, 1_000, true, |a, b| a == b));

        for _ in 0..10 {
            motion.advance(0.01);
        }
        let (uw, uh) = motion.unscaled_size();
        assert!((uw - CIRCLE_SIZE).abs() < 1e-4);
        assert!((uh - CIRCLE_SIZE).abs() < 1e-4);
        assert_eq!(motion.pill_text_alpha(280.0), 0.0);
        assert!(motion.pose().open > 0.7);

        for _ in 0..12 {
            motion.advance(0.01);
        }
        let (uw_mid, uh_mid) = motion.unscaled_size();
        assert!(uw_mid > CIRCLE_SIZE + 40.0);
        assert!((uh_mid - CIRCLE_SIZE).abs() < 1e-4);

        settle(&mut motion);
        let pose = motion.pose();
        assert!((pose.width - 280.0).abs() < 0.02);
        assert!((pose.height - CIRCLE_SIZE).abs() < 0.02);
        assert!((pose.radius - CIRCLE_RADIUS).abs() < 0.02);
        assert!((motion.pill_text_alpha(280.0) - 1.0).abs() < 1e-4);
        assert_eq!(motion.card_content_alpha(), 0.0);
    }

    #[test]
    fn switching_stacked_notifications_morphs_box_critically_damped_and_fades_text_sequentially() {
        let mut motion = Motion::<u32>::default();
        let mut short_layout = layout(220.0, (380.0, 108.0), 0);
        short_layout.stacked = true;
        let mut tall_layout = layout(310.0, (380.0, 232.0), 2);
        tall_layout.stacked = true;

        motion.show(1, Stage::Expanded, short_layout, 1_000, false, |a, b| a == b);
        assert_eq!(motion.pose().height, 108.0);
        assert_eq!(motion.faces.len(), 1);
        assert_eq!(motion.faces[0].opacity, 1.0);

        // Switch from notification #1 (height 108) to notification #2 (height 232).
        assert!(motion.show(2, Stage::Expanded, tall_layout, 1_500, true, |a, b| a == b));
        assert_eq!(motion.slot_state().shown_at_us, 1_000);
        assert_eq!(motion.faces.len(), 2);
        assert_eq!(motion.faces[0].opacity, 1.0);
        assert_eq!(motion.faces[1].opacity, 0.0);

        let mut max_height_seen = 0.0_f64;
        let mut saw_fade_out_phase = false;
        let mut saw_fade_in_phase = false;
        for _ in 0..240 {
            let moving = motion.advance(1.0 / 120.0);
            let h = motion.pose().height;
            max_height_seen = max_height_seen.max(h);

            // Outgoing and incoming texts must NEVER overlap (no simultaneous muddy crossfade).
            if motion.faces.len() > 1 {
                saw_fade_out_phase = true;
                assert!(motion.faces[0].opacity > 0.0);
                assert_eq!(
                    motion.faces[1].opacity, 0.0,
                    "incoming notification text must wait until outgoing text has faded out"
                );
            } else if motion.faces[0].opacity < 0.99 {
                saw_fade_in_phase = true;
            }
            if !moving {
                break;
            }
        }
        assert!(saw_fade_out_phase);
        assert!(saw_fade_in_phase);
        assert!(
            max_height_seen <= 232.02,
            "in-place box morph must be critically damped without overshoot (saw {max_height_seen})"
        );
        assert!((motion.pose().height - 232.0).abs() < 0.02);
        assert_eq!(motion.faces.len(), 1);
        assert_eq!(motion.faces[0].opacity, 1.0);

        // Rapid multi-click interruption (`2 -> 3 -> 4`) drops unseen intermediate faces and
        // shrinks back to 108px without undershooting below 108px.
        assert!(motion.show(3, Stage::Expanded, tall_layout, 2_000, true, |a, b| a == b));
        for _ in 0..5 {
            motion.advance(1.0 / 120.0);
        }
        let mid_alpha = motion.faces[0].opacity;
        assert!(mid_alpha > 0.2 && mid_alpha < 0.9);
        assert!(motion.show(4, Stage::Expanded, short_layout, 2_100, true, |a, b| a == b));
        assert_eq!(motion.faces.len(), 2);
        assert_eq!(motion.faces[1].card, 4);
        assert!((motion.faces[0].opacity - mid_alpha).abs() < 1e-6);

        let mut min_height_seen = f64::INFINITY;
        for _ in 0..240 {
            let moving = motion.advance(1.0 / 120.0);
            min_height_seen = min_height_seen.min(motion.pose().height);
            if !moving {
                break;
            }
        }
        assert!(
            min_height_seen >= 107.98,
            "shrinking box morph must not undershoot target height (saw {min_height_seen})"
        );
        assert!((motion.pose().height - 108.0).abs() < 0.02);
        assert_eq!(motion.faces[0].card, 4);

        // Compact pill burst morph: second notification arriving while compact pill is open
        // morphs pill width in place without collapsing back to the 50×50 circle.
        motion.show(10, Stage::Compact, short_layout, 3_000, false, |a, b| a == b);
        assert_eq!(motion.pose().width, 220.0);
        assert!(motion.show(11, Stage::Compact, tall_layout, 3_200, true, |a, b| a == b));
        let mut min_pill_w = f64::INFINITY;
        for _ in 0..240 {
            let moving = motion.advance(1.0 / 120.0);
            min_pill_w = min_pill_w.min(motion.pose().width);
            if !moving {
                break;
            }
        }
        assert!(
            min_pill_w >= 219.9,
            "in-row compact pill update must morph directly from 220 -> 310 without collapsing to circle (saw {min_pill_w})"
        );
        assert!((motion.pose().width - 310.0).abs() < 0.02);
    }

    #[test]
    fn clicking_pill_morphs_to_expanded_box_without_jump_and_hover_settles_under_200ms() {
        let mut motion = Motion::<u32>::default();
        let l = layout(260.0, (380.0, 184.0), 2);
        motion.show(7, Stage::Compact, l, 100, true, |a, b| a == b);
        for _ in 0..20 {
            motion.advance(0.01);
        }
        let mid_pill = motion.pose();
        assert!(mid_pill.width > CIRCLE_SIZE && mid_pill.width < 260.0);

        assert!(motion.show(7, Stage::Expanded, l, 200, true, |a, b| a == b));
        let after_click = motion.pose();
        assert!((after_click.width - mid_pill.width).abs() < 1e-5);
        assert!((after_click.height - mid_pill.height).abs() < 1e-5);

        settle(&mut motion);
        assert!((motion.pose().width - 380.0).abs() < 0.02);
        assert!((motion.pose().height - 184.0).abs() < 0.02);
        assert!((motion.pose().radius - EXPANDED_RADIUS).abs() < 0.02);
        assert!((motion.card_content_alpha() - 1.0).abs() < 1e-4);
        assert_eq!(motion.pill_text_alpha(260.0), 0.0);

        for ctrl in [ControlId::Prev, ControlId::Next, ControlId::Action(0)] {
            assert!(motion.set_hovered(Some(ctrl), true));
            let mut still_moving = true;
            for _ in 0..23 {
                still_moving = motion.advance(1.0 / 120.0);
            }
            assert!(!still_moving, "hover feedback for {ctrl:?} must settle within 200ms");
        }

        assert!(motion.close(true));
        settle(&mut motion);
        assert!(motion.is_hidden_at_rest());
        assert!(motion.faces.is_empty());

        let snap_layout = layout(240.0, (380.0, 150.0), 1);
        assert!(!motion.show(9, Stage::Compact, snap_layout, 300, false, |a, b| a == b));
        assert_eq!(motion.pose().width, 240.0);
        assert_eq!(motion.pose().height, CIRCLE_SIZE);
        assert!(!motion.show(9, Stage::Expanded, snap_layout, 400, false, |a, b| a == b));
        assert_eq!(motion.pose().width, 380.0);
        assert_eq!(motion.pose().height, 150.0);
    }

    #[test]
    fn progress_ribbons_flow_until_the_job_is_done() {
        let layout = |percent| TargetLayout {
            progress: Some(percent),
            ..layout(256.0, (420.0, 180.0), 0)
        };
        // Whether the island still wants frames once everything else has settled.
        let settles = |motion: &mut Motion<u32>| (0..720).any(|_| !motion.advance(1.0 / 144.0));
        let mut motion = Motion::<u32>::default();
        motion.show(1, Stage::Compact, layout(24), 1_000, true, |a, b| a == b);
        assert_eq!(motion.faces[0].progress.progress(), Some(0.24));
        assert!(!settles(&mut motion));

        // Updates glide, and the last one lets the ribbons fold into a full bar.
        motion.show(1, Stage::Compact, layout(60), 2_000, true, |a, b| a == b);
        motion.advance(0.05);
        let shown = motion.faces[0].progress.progress().unwrap();
        assert!(shown > 0.24 && shown < 0.60);
        motion.show(1, Stage::Compact, layout(100), 3_000, true, |a, b| a == b);
        assert!(settles(&mut motion));
        assert_eq!(motion.faces[0].progress.progress(), Some(1.0));

        // High contrast and reduced motion only move the plain bar.
        motion.plain_progress = true;
        motion.show(1, Stage::Compact, layout(30), 4_000, true, |a, b| a == b);
        assert!(settles(&mut motion));
        motion.plain_progress = false;
        motion.show(1, Stage::Compact, layout(40), 5_000, false, |a, b| a == b);
        assert!(!motion.advance(1.0 / 144.0));
    }

    #[test]
    fn exit_returns_to_logo_only_circle_before_disappearing_from_both_pill_and_full_view() {
        let l = layout(260.0, (380.0, 184.0), 1);

        let mut motion = Motion::<u32>::default();
        motion.show(1, Stage::Compact, l, 100, false, |a, b| a == b);
        assert!(motion.close(true));
        assert!(!motion.is_open_goal());

        let mut saw_full_circle_at_open_one = false;
        for _ in 0..240 {
            let moving = motion.advance(1.0 / 120.0);
            let pose = motion.pose();
            if (pose.width - CIRCLE_SIZE).abs() < 0.1
                && (pose.height - CIRCLE_SIZE).abs() < 0.1
                && (pose.open - 1.0).abs() < 1e-4
                && motion.pill_text_alpha(l.pill_width) == 0.0
            {
                saw_full_circle_at_open_one = true;
                assert!(motion.close(true));
            }
            if !moving {
                break;
            }
        }
        assert!(
            saw_full_circle_at_open_one,
            "compact pill exit must reach 50×50 logo-only circle at full open before disappearing"
        );
        assert!(motion.is_hidden_at_rest());

        motion.show(2, Stage::Expanded, l, 200, false, |a, b| a == b);
        assert!(motion.close(true));

        let mut saw_circle_from_full = false;
        for _ in 0..240 {
            let moving = motion.advance(1.0 / 120.0);
            assert_eq!(
                motion.pill_text_alpha(l.pill_width),
                0.0,
                "compact pill text must stay hidden when collapsing from full view to logo circle"
            );
            let pose = motion.pose();
            if (pose.width - CIRCLE_SIZE).abs() < 0.1
                && (pose.height - CIRCLE_SIZE).abs() < 0.1
                && (pose.radius - CIRCLE_RADIUS).abs() < 0.1
                && (pose.open - 1.0).abs() < 1e-4
                && motion.card_content_alpha() == 0.0
            {
                saw_circle_from_full = true;
            }
            if !moving {
                break;
            }
        }
        assert!(
            saw_circle_from_full,
            "full view exit must collapse to 50×50 logo-only circle before disappearing"
        );
        assert!(motion.is_hidden_at_rest());
    }

    #[test]
    fn notifications_sit_directly_under_minimized_jamewi_and_smoothly_transition_to_shared_x_axis()
    {
        let mut janodi = Motion::<u32>::default();
        let l = layout(260.0, (380.0, 160.0), 1);

        let jamewi_min = IslandSlotState {
            visible: true,
            shown_at_us: 1_000,
            target_width: 108.0,
            minimized: true,
        };
        janodi.set_peer(jamewi_min, true);

        // 1. Notification arrives while JAMeWi is minimized: spawns dead-center right under
        //    JAMeWi (no left/right shift, no bogus Y travel on mount).
        assert!(janodi.show(1, Stage::Compact, l, 2_000, true, |a, b| a == b));
        assert_eq!(janodi.pose().x_offset, 0.0);
        settle(&mut janodi);
        assert!(janodi.pose().x_offset.abs() < 1e-4);
        assert!((janodi.pose().top_y - UNDER_MINIMIZED_TOP).abs() < 0.05);

        // 2. JAMeWi unminimizes while notification exists: JANODI rises smoothly from
        //    UNDER_MINIMIZED_TOP -> SURFACE_TOP and shifts onto the same x-axis. The slide rebounds a little, and only away
        //    from JAMeWi.
        let jamewi_expanded = IslandSlotState {
            visible: true,
            shown_at_us: 3_000,
            target_width: 336.0,
            minimized: false,
        };
        assert!(janodi.set_peer(jamewi_expanded, true));
        let expected_left_x = -(jamewi_expanded.target_width + ISLAND_GAP) * 0.5;
        let rebound = expected_left_x.abs() * 0.04;
        let mut prev_x: f64 = 0.0;
        let mut prev_y = UNDER_MINIMIZED_TOP;
        for _ in 0..240 {
            let moving = janodi.advance(1.0 / 120.0);
            let pose = janodi.pose();
            assert!(pose.x_offset <= prev_x.max(expected_left_x + 0.5) + 1e-4);
            assert!(pose.x_offset >= expected_left_x - rebound);
            assert!(pose.top_y <= prev_y + 1e-4 && pose.top_y >= SURFACE_TOP - 0.05);
            prev_x = pose.x_offset;
            prev_y = pose.top_y;
            if !moving {
                break;
            }
        }
        assert!((janodi.pose().x_offset - expected_left_x).abs() < 0.05);
        assert!((janodi.pose().top_y - SURFACE_TOP).abs() < 0.05);

        // 3. JAMeWi minimizes again while notification still shows: JANODI glides back to
        //    x = 0 and lowers smoothly underneath the top tray, within half a pixel of its place.
        assert!(janodi.set_peer(jamewi_min, true));
        prev_x = janodi.pose().x_offset;
        prev_y = janodi.pose().top_y;
        for _ in 0..240 {
            let moving = janodi.advance(1.0 / 120.0);
            let pose = janodi.pose();
            assert!(pose.x_offset >= prev_x.min(0.0) - 1e-4 && pose.x_offset <= 0.5);
            assert!(pose.top_y >= prev_y - 1e-4 && pose.top_y <= UNDER_MINIMIZED_TOP + 0.05);
            prev_x = pose.x_offset;
            prev_y = pose.top_y;
            if !moving {
                break;
            }
        }
        assert!(janodi.pose().x_offset.abs() < 0.05);
        assert!((janodi.pose().top_y - UNDER_MINIMIZED_TOP).abs() < 0.05);

        // 4. JAMeWi closes while minimized: JANODI stays centered and smoothly rises to SURFACE_TOP.
        assert!(janodi.set_peer(IslandSlotState::HIDDEN, true));
        prev_y = janodi.pose().top_y;
        for _ in 0..240 {
            let moving = janodi.advance(1.0 / 120.0);
            let pose = janodi.pose();
            assert!(pose.x_offset.abs() < 1e-4);
            assert!(pose.top_y <= prev_y + 1e-4 && pose.top_y >= SURFACE_TOP - 0.05);
            prev_y = pose.top_y;
            if !moving {
                break;
            }
        }
        assert!((janodi.pose().top_y - SURFACE_TOP).abs() < 0.05);

        // 5. Reduced motion snaps immediately between docked-under and normal positions.
        assert!(!janodi.set_peer(jamewi_min, false));
        assert!(janodi.pose().x_offset.abs() < 1e-4);
        assert!((janodi.pose().top_y - UNDER_MINIMIZED_TOP).abs() < 1e-4);
    }

    #[test]
    fn reviving_mid_exit_reverses_smoothly_into_expanded_box_across_all_exit_phases() {
        let l = layout(260.0, (380.0, 184.0), 1);

        // 1. Revive during ToCircle (halfway shrinking from compact pill to logo circle).
        let mut motion = Motion::<u32>::default();
        motion.show(1, Stage::Compact, l, 1_000, false, |a, b| a == b);
        assert!(motion.close(true));
        assert!(motion.is_closing());
        for _ in 0..8 {
            motion.advance(1.0 / 120.0);
        }
        let mid_to_circle = motion.pose();
        assert!(mid_to_circle.width > CIRCLE_SIZE + 10.0 && mid_to_circle.width < 260.0);

        assert!(motion.show(1, Stage::Expanded, l, 2_000, true, |a, b| a == b));
        assert!(!motion.is_closing());
        assert_eq!(motion.slot_state().shown_at_us, 1_000);
        assert_eq!(motion.faces.len(), 1);
        assert_eq!(motion.faces[0].opacity, 1.0);
        let after_revive = motion.pose();
        assert!((after_revive.width - mid_to_circle.width).abs() < 1e-5);
        settle(&mut motion);
        assert!((motion.pose().width - 380.0).abs() < 0.02);
        assert!((motion.pose().height - 184.0).abs() < 0.02);
        assert!((motion.card_content_alpha() - 1.0).abs() < 1e-4);

        // 2. Revive during PopOut (circle already shrinking & fading out).
        assert!(motion.close(true));
        let mut reached_pop_out = false;
        for _ in 0..240 {
            motion.advance(1.0 / 120.0);
            let p = motion.pose();
            if p.open < 0.65 && p.open > 0.20 {
                reached_pop_out = true;
                break;
            }
        }
        assert!(reached_pop_out, "should reach mid-PopOut phase");
        let mid_pop_out = motion.pose();

        assert!(motion.show(1, Stage::Expanded, l, 3_000, true, |a, b| a == b));
        assert!(!motion.is_closing());
        assert!((motion.pose().open - mid_pop_out.open).abs() < 1e-5);
        // Reviving directly from the logo-only circle into Expanded must not flash compact pill text.
        for _ in 0..240 {
            let moving = motion.advance(1.0 / 120.0);
            assert_eq!(motion.pill_text_alpha(l.pill_width), 0.0);
            if !moving {
                break;
            }
        }
        assert!((motion.pose().open - 1.0).abs() < 0.01);
        assert!((motion.pose().width - 380.0).abs() < 0.02);
        assert!((motion.pose().height - 184.0).abs() < 0.02);
    }

    #[test]
    fn appended_segments_roll_from_top_critically_damped_in_lockstep_with_height() {
        let mut motion = Motion::<u32>::default();
        let l1 = layout(220.0, (380.0, 120.0), 1);
        let l2 = layout(220.0, (380.0, 140.0), 1);
        let l3 = layout(220.0, (380.0, 160.0), 1);

        // Initial expanded card: existing segment starts fully settled (`1.0`).
        motion.show(1, Stage::Expanded, l1, 1_000, false, |a, b| a == b);
        assert!(!motion.sync_body_segments(&[10], true));
        assert_eq!(motion.faces[0].segment_roll(10), 1.0);

        // Same sender appends a second message while expanded: no face swap, old segment stays
        // rock-solid at `1.0`, new segment rolls from `0.0 -> 1.0` in lockstep with height.
        assert!(motion.show(1, Stage::Expanded, l2, 1_500, true, |a, b| a == b));
        assert!(motion.sync_body_segments(&[10, 20], true));
        assert_eq!(motion.faces.len(), 1);
        assert_eq!(motion.faces[0].opacity, 1.0);
        assert_eq!(motion.faces[0].segment_roll(10), 1.0);
        assert_eq!(motion.faces[0].segment_roll(20), 0.0);

        let mut prev_roll = 0.0;
        let mut prev_h = 120.0;
        for step in 0..8 {
            assert!(motion.advance(1.0 / 120.0));
            let r = motion.faces[0].segment_roll(20);
            let h = motion.pose().height;
            assert!(r >= prev_roll && r <= 1.0);
            assert!(h >= prev_h && h <= 140.02);
            let h_progress = (h - 120.0) / 20.0;
            assert!(
                (h_progress - r).abs() < 1e-3,
                "height growth ({h_progress:.4}) and roll-from-top ({r:.4}) must stay in lockstep"
            );
            // At ~16.7ms (step 1), ease-out initial velocity ensures immediate response (>0.15)
            // without ease-in hesitation, matching `$ui-animation`'s enter/resize curve.
            if step == 1 {
                assert!(r > 0.15 && r < 0.30, "expected crisp ease-out start, got {r:.4}");
            }
            prev_roll = r;
            prev_h = h;
        }

        // Rapid burst interruption: third message arrives mid-roll; second message preserves its
        // progress without resetting to zero while third starts at `0.0`, and height tracks the
        // exact superposition `120 + 20 * r20 + 20 * r30` with zero overshoot.
        let mid_roll_20 = motion.faces[0].segment_roll(20);
        assert!(mid_roll_20 > 0.45 && mid_roll_20 < 0.85);
        assert!(motion.show(1, Stage::Expanded, l3, 1_600, true, |a, b| a == b));
        assert!(motion.sync_body_segments(&[10, 20, 30], true));
        assert!((motion.faces[0].segment_roll(20) - mid_roll_20).abs() < 1e-6);
        assert_eq!(motion.faces[0].segment_roll(30), 0.0);

        for _ in 0..10 {
            motion.advance(1.0 / 120.0);
            let r20 = motion.faces[0].segment_roll(20);
            let r30 = motion.faces[0].segment_roll(30);
            let expected_h = 120.0 + 20.0 * r20 + 20.0 * r30;
            let h = motion.pose().height;
            assert!(
                (h - expected_h).abs() < 0.05,
                "burst height ({h:.3}) must match exact segment superposition ({expected_h:.3})"
            );
            assert!(h <= 160.02, "height must never overshoot during rapid burst (saw {h:.3})");
        }

        settle(&mut motion);
        assert!((motion.pose().height - 160.0).abs() < 0.02);
        assert_eq!(motion.faces[0].segment_roll(10), 1.0);
        assert_eq!(motion.faces[0].segment_roll(20), 1.0);
        assert_eq!(motion.faces[0].segment_roll(30), 1.0);

        // Scrollable-body auto-scroll moves in exact lockstep with segment roll (even when
        // card height is already clamped at max so `show()` itself reports no shell resize).
        assert!(!motion.show(1, Stage::Expanded, l3, 1_900, true, |a, b| a == b));
        assert!(motion.sync_body_segments(&[10, 20, 30, 35], true));
        assert!(motion.scroll_body_for_roll(20.0, 20.0, true));
        for _ in 0..10 {
            motion.advance(1.0 / 120.0);
            let r35 = motion.faces[0].segment_roll(35);
            let s_progress = motion.body_scroll() / 20.0;
            assert!(
                (s_progress - r35).abs() < 1e-3,
                "auto-scroll ({s_progress:.4}) must stay locked to segment roll ({r35:.4})"
            );
        }
        settle(&mut motion);
        assert!((motion.body_scroll() - 20.0).abs() < 0.02);

        // Reduced motion (`animate = false`) snaps newly appended segments immediately.
        let l4 = layout(220.0, (380.0, 180.0), 1);
        assert!(!motion.show(1, Stage::Expanded, l4, 2_000, false, |a, b| a == b));
        assert!(!motion.sync_body_segments(&[10, 20, 30, 35, 40], false));
        assert_eq!(motion.faces[0].segment_roll(40), 1.0);
    }
}
