use crate::contract::{DisplayRect, DisplayTopology};

/// Fixed-point normalized coordinate maximum (`0..=1_000_000`).
pub const NORM_COORD_MAX: u32 = 1_000_000;
/// Windows `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` coordinate maximum (`0..=65535`).
pub const WIN_VIRTUAL_DESK_MAX: i32 = 65_535;
/// Edge-snapping threshold (`< 0.0015` or `> 0.9985`, ~3 px at 1080p) when not dragging.
pub const EDGE_SNAP_THRESHOLD: f64 = 0.0015;
/// Hardware micro-jitter deadband in viewport pixels (`|Δpixel| < 0.35 px`) when not pressed.
pub const MICRO_JITTER_DEADBAND_PX: f64 = 0.35;

/// Protocol-level normalized pointer coordinate in `[0..=1_000_000]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NormalizedCoord {
    pub norm_x: u32,
    pub norm_y: u32,
}

impl NormalizedCoord {
    #[inline]
    pub const fn new(norm_x: u32, norm_y: u32) -> Self {
        Self {
            norm_x: if norm_x > NORM_COORD_MAX {
                NORM_COORD_MAX
            } else {
                norm_x
            },
            norm_y: if norm_y > NORM_COORD_MAX {
                NORM_COORD_MAX
            } else {
                norm_y
            },
        }
    }
}

/// Host desktop physical pixel coordinate (supports negative left/top for multi-monitor).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostAbsCoord {
    pub x: f64,
    pub y: f64,
}

impl HostAbsCoord {
    #[inline]
    pub fn rounded_pixel(self) -> (i32, i32) {
        (self.x.round() as i32, self.y.round() as i32)
    }
}

/// Windows `SendInput` (`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`) coordinate in `[0..=65535]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinVirtualCoord {
    pub x: i32,
    pub y: i32,
}

/// macOS CoreGraphics global logical display bounds (`CGDisplayBounds`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MacDisplayBounds {
    pub origin_x: f64,
    pub origin_y: f64,
    pub width: f64,
    pub height: f64,
}

impl MacDisplayBounds {
    #[inline]
    pub const fn new(origin_x: f64, origin_y: f64, width: f64, height: f64) -> Self {
        Self {
            origin_x,
            origin_y,
            width,
            height,
        }
    }

    /// Converts a physical `DisplayRect` with `dpi_scale_pct` (e.g. `200` for 2x Retina)
    /// into logical macOS display points.
    #[inline]
    pub fn from_display_rect(rect: &DisplayRect) -> Self {
        let scale = if rect.dpi_scale_pct == 0 {
            1.0
        } else {
            rect.dpi_scale_pct as f64 / 100.0
        };
        Self {
            origin_x: rect.left as f64 / scale,
            origin_y: rect.top as f64 / scale,
            width: rect.width as f64 / scale,
            height: rect.height as f64 / scale,
        }
    }
}

/// macOS logical pointer coordinate in global CoreGraphics point space (`CGPoint`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MacLogicalCoord {
    pub x: f64,
    pub y: f64,
}

/// Target region on the Host for coordinate projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinateTarget {
    /// Focus a single monitor by index in `DisplayTopology::displays`.
    SingleDisplay(usize),
    /// Focus a single monitor by its OS `display_id`.
    DisplayById(u32),
    /// Full multi-monitor fused virtual desktop (`D = V`).
    VirtualDesktop,
}

/// Aspect-ratio preserving (Letterbox) client viewport geometry (doc `03` §2.3.1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LetterboxViewport {
    pub viewport_w: f64,
    pub viewport_h: f64,
    pub remote_w: f64,
    pub remote_h: f64,
    pub scale: f64,
    pub offset_x: f64,
    pub offset_y: f64,
    pub scaled_w: f64,
    pub scaled_h: f64,
}

impl LetterboxViewport {
    /// Computes letterbox scale factor `s = min(W_v / W_r, H_v / H_r)` and centered
    /// black-bar offsets `(O_x, O_y)`. Returns `None` if any dimension is non-positive.
    pub fn new(viewport_w: f64, viewport_h: f64, remote_w: f64, remote_h: f64) -> Option<Self> {
        if viewport_w <= 0.0
            || viewport_h <= 0.0
            || remote_w <= 0.0
            || remote_h <= 0.0
            || !viewport_w.is_finite()
            || !viewport_h.is_finite()
            || !remote_w.is_finite()
            || !remote_h.is_finite()
        {
            return None;
        }
        let scale = (viewport_w / remote_w).min(viewport_h / remote_h);
        let scaled_w = remote_w * scale;
        let scaled_h = remote_h * scale;
        let offset_x = (viewport_w - scaled_w) * 0.5;
        let offset_y = (viewport_h - scaled_h) * 0.5;
        Some(Self {
            viewport_w,
            viewport_h,
            remote_w,
            remote_h,
            scale,
            offset_x,
            offset_y,
            scaled_w,
            scaled_h,
        })
    }

    /// Returns `true` if physical viewport coordinate `(x_v, y_v)` lies inside the
    /// scaled remote video content area (outside the letterbox black bars).
    #[inline]
    pub fn is_inside_content(&self, x_v: f64, y_v: f64) -> bool {
        x_v >= self.offset_x
            && x_v <= self.offset_x + self.scaled_w
            && y_v >= self.offset_y
            && y_v <= self.offset_y + self.scaled_h
    }

    /// Maps physical client viewport coordinate `(x_v, y_v)` to `[0.0, 1.0]` normalized floats.
    #[inline]
    pub fn map_to_unit(&self, x_v: f64, y_v: f64) -> (f64, f64) {
        let nx = ((x_v - self.offset_x) / self.scaled_w).clamp(0.0, 1.0);
        let ny = ((y_v - self.offset_y) / self.scaled_h).clamp(0.0, 1.0);
        (nx, ny)
    }

    /// Exact formula from doc `03` §2.3.1: maps physical client viewport coordinate `(x_v, y_v)`
    /// to fixed-point `NormalizedCoord` in `[0..=1_000_000]`.
    #[inline]
    pub fn map_to_norm(&self, x_v: f64, y_v: f64) -> NormalizedCoord {
        let (nx, ny) = self.map_to_unit(x_v, y_v);
        unit_to_norm(nx, ny)
    }

    /// Convenience helper for macOS logical `NSPoint` multiplied by `backing_scale_factor`.
    #[inline]
    pub fn map_logical_to_norm(
        &self,
        x_pt: f64,
        y_pt: f64,
        backing_scale_factor: f64,
    ) -> NormalizedCoord {
        self.map_to_norm(x_pt * backing_scale_factor, y_pt * backing_scale_factor)
    }
}

#[inline]
fn unit_to_norm(nx: f64, ny: f64) -> NormalizedCoord {
    let norm_x = (nx.clamp(0.0, 1.0) * NORM_COORD_MAX as f64 + 0.5).floor() as u32;
    let norm_y = (ny.clamp(0.0, 1.0) * NORM_COORD_MAX as f64 + 0.5).floor() as u32;
    NormalizedCoord::new(norm_x, norm_y)
}

/// Stateful client-side coordinate mapper applying:
/// 1. Exact Letterbox projection (`0..=1_000_000`),
/// 2. Micro-jitter deadband (`< 0.35 px` when no button is held),
/// 3. Non-dragging edge snapping (`< 0.0015` -> `0`, `> 0.9985` -> `1_000_000`),
/// 4. Letterbox edge deduplication (`|Δnorm_x| + |Δnorm_y| == 0` suppressed unless button changed).
#[derive(Debug, Clone, Copy)]
pub struct ClientCoordMapper {
    viewport: LetterboxViewport,
    edge_snap_threshold: f64,
    jitter_deadband_px: f64,
    last_sent_norm: Option<NormalizedCoord>,
    last_viewport_px: Option<(f64, f64)>,
}

impl ClientCoordMapper {
    #[inline]
    pub const fn new(viewport: LetterboxViewport) -> Self {
        Self {
            viewport,
            edge_snap_threshold: EDGE_SNAP_THRESHOLD,
            jitter_deadband_px: MICRO_JITTER_DEADBAND_PX,
            last_sent_norm: None,
            last_viewport_px: None,
        }
    }

    #[inline]
    pub const fn viewport(&self) -> LetterboxViewport {
        self.viewport
    }

    #[inline]
    pub fn set_viewport(&mut self, viewport: LetterboxViewport) {
        self.viewport = viewport;
        self.last_sent_norm = None;
        self.last_viewport_px = None;
    }

    #[inline]
    pub const fn last_sent_norm(&self) -> Option<NormalizedCoord> {
        self.last_sent_norm
    }

    #[inline]
    pub fn reset(&mut self) {
        self.last_sent_norm = None;
        self.last_viewport_px = None;
    }

    /// Maps a client viewport pointer sample `(x_v, y_v)`.
    ///
    /// Returns `None` when the sample is filtered by the micro-jitter deadband or
    /// produces no change in `NormalizedCoord` (e.g. moving inside black letterbox bars)
    /// while `button_state_changed == false`.
    pub fn filter_and_map(
        &mut self,
        x_v: f64,
        y_v: f64,
        any_button_pressed: bool,
        button_state_changed: bool,
    ) -> Option<NormalizedCoord> {
        // 1. Hardware micro-jitter deadband (< 0.35 px) when idle (not pressed / not clicking).
        if !any_button_pressed && !button_state_changed {
            if let Some((lx, ly)) = self.last_viewport_px {
                let dx = x_v - lx;
                let dy = y_v - ly;
                if (dx * dx + dy * dy).sqrt() < self.jitter_deadband_px {
                    return None;
                }
            }
        }

        // 2. Project through Letterbox viewport into [0.0, 1.0].
        let (mut nx, mut ny) = self.viewport.map_to_unit(x_v, y_v);

        // 3. Edge snapping when not dragging (preserves Hot Corners / Win11 edge snap).
        if !any_button_pressed {
            if nx < self.edge_snap_threshold {
                nx = 0.0;
            } else if nx > 1.0 - self.edge_snap_threshold {
                nx = 1.0;
            }
            if ny < self.edge_snap_threshold {
                ny = 0.0;
            } else if ny > 1.0 - self.edge_snap_threshold {
                ny = 1.0;
            }
        }

        let norm = unit_to_norm(nx, ny);

        // 4. Deduplicate identical clamped coordinates (e.g. rapid swipes in letterbox bar).
        if !button_state_changed {
            if let Some(prev) = self.last_sent_norm {
                if prev == norm {
                    return None;
                }
            }
        }

        self.last_sent_norm = Some(norm);
        self.last_viewport_px = Some((x_v, y_v));
        Some(norm)
    }
}

/// Builds a `DisplayTopology` by computing the exact bounding virtual desktop box
/// `(virtual_left, virtual_top, virtual_width, virtual_height)` across all displays,
/// properly handling negative `left` and `top` offsets.
pub fn build_display_topology(displays: Vec<DisplayRect>) -> DisplayTopology {
    if displays.is_empty() {
        return DisplayTopology::default();
    }

    let mut min_left = i64::MAX;
    let mut min_top = i64::MAX;
    let mut max_right = i64::MIN;
    let mut max_bottom = i64::MIN;

    for d in &displays {
        let left = d.left as i64;
        let top = d.top as i64;
        let right = left + d.width as i64;
        let bottom = top + d.height as i64;
        if left < min_left {
            min_left = left;
        }
        if top < min_top {
            min_top = top;
        }
        if right > max_right {
            max_right = right;
        }
        if bottom > max_bottom {
            max_bottom = bottom;
        }
    }

    DisplayTopology {
        virtual_left: min_left as i32,
        virtual_top: min_top as i32,
        virtual_width: (max_right - min_left).max(0) as u32,
        virtual_height: (max_bottom - min_top).max(0) as u32,
        displays,
    }
}

/// Resolves the `(left, top, width, height)` target rectangle for a `CoordinateTarget`.
pub fn resolve_target_rect(
    topology: &DisplayTopology,
    target: CoordinateTarget,
) -> Option<(i32, i32, u32, u32)> {
    match target {
        CoordinateTarget::SingleDisplay(idx) => {
            let d = topology.displays.get(idx)?;
            if d.width == 0 || d.height == 0 {
                return None;
            }
            Some((d.left, d.top, d.width, d.height))
        }
        CoordinateTarget::DisplayById(id) => {
            let d = topology.displays.iter().find(|d| d.display_id == id)?;
            if d.width == 0 || d.height == 0 {
                return None;
            }
            Some((d.left, d.top, d.width, d.height))
        }
        CoordinateTarget::VirtualDesktop => {
            if topology.virtual_width == 0 || topology.virtual_height == 0 {
                return None;
            }
            Some((
                topology.virtual_left,
                topology.virtual_top,
                topology.virtual_width,
                topology.virtual_height,
            ))
        }
    }
}

/// Exact formula from doc `03` §2.3.2: reconstructs physical Host absolute desktop
/// coordinate `(X_abs, Y_abs)` from `NormalizedCoord`.
pub fn norm_to_host_abs(
    topology: &DisplayTopology,
    target: CoordinateTarget,
    norm: NormalizedCoord,
) -> Option<HostAbsCoord> {
    let (dx, dy, dw, dh) = resolve_target_rect(topology, target)?;
    let nx = (norm.norm_x.min(NORM_COORD_MAX) as f64) / (NORM_COORD_MAX as f64);
    let ny = (norm.norm_y.min(NORM_COORD_MAX) as f64) / (NORM_COORD_MAX as f64);

    let x_abs = if dw <= 1 {
        dx as f64
    } else {
        dx as f64 + nx * (dw - 1) as f64
    };
    let y_abs = if dh <= 1 {
        dy as f64
    } else {
        dy as f64 + ny * (dh - 1) as f64
    };

    Some(HostAbsCoord { x: x_abs, y: y_abs })
}

/// Exact formula from doc `03` §2.3.2: converts `NormalizedCoord` directly to Windows
/// `SendInput(MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)` `[0..=65535]` coordinates
/// across arbitrary multi-monitor topologies (including negative `virtual_left`/`virtual_top`).
pub fn norm_to_win_virtual(
    topology: &DisplayTopology,
    target: CoordinateTarget,
    norm: NormalizedCoord,
) -> Option<WinVirtualCoord> {
    if topology.virtual_width == 0 || topology.virtual_height == 0 {
        return None;
    }
    let abs = norm_to_host_abs(topology, target, norm)?;
    host_abs_to_win_virtual(topology, abs)
}

/// Converts a Host physical absolute pixel coordinate `(X_abs, Y_abs)` to Windows
/// `[0..=65535]` virtual desktop space.
pub fn host_abs_to_win_virtual(
    topology: &DisplayTopology,
    abs: HostAbsCoord,
) -> Option<WinVirtualCoord> {
    if topology.virtual_width == 0 || topology.virtual_height == 0 {
        return None;
    }

    let x_win = if topology.virtual_width <= 1 {
        0
    } else {
        let raw = ((abs.x - topology.virtual_left as f64) * WIN_VIRTUAL_DESK_MAX as f64)
            / (topology.virtual_width - 1) as f64
            + 0.5;
        raw.floor().clamp(0.0, WIN_VIRTUAL_DESK_MAX as f64) as i32
    };

    let y_win = if topology.virtual_height <= 1 {
        0
    } else {
        let raw = ((abs.y - topology.virtual_top as f64) * WIN_VIRTUAL_DESK_MAX as f64)
            / (topology.virtual_height - 1) as f64
            + 0.5;
        raw.floor().clamp(0.0, WIN_VIRTUAL_DESK_MAX as f64) as i32
    };

    Some(WinVirtualCoord { x: x_win, y: y_win })
}

/// Inverse of Windows virtual desktop mapping (models how Windows maps `0..=65535` back
/// to virtual desktop pixels), useful for precision verification and diagnostics.
pub fn win_virtual_to_host_abs(
    topology: &DisplayTopology,
    win: WinVirtualCoord,
) -> Option<HostAbsCoord> {
    if topology.virtual_width == 0 || topology.virtual_height == 0 {
        return None;
    }
    let x = if topology.virtual_width <= 1 {
        topology.virtual_left as f64
    } else {
        topology.virtual_left as f64
            + (win.x.clamp(0, WIN_VIRTUAL_DESK_MAX) as f64 / WIN_VIRTUAL_DESK_MAX as f64)
                * (topology.virtual_width - 1) as f64
    };
    let y = if topology.virtual_height <= 1 {
        topology.virtual_top as f64
    } else {
        topology.virtual_top as f64
            + (win.y.clamp(0, WIN_VIRTUAL_DESK_MAX) as f64 / WIN_VIRTUAL_DESK_MAX as f64)
                * (topology.virtual_height - 1) as f64
    };
    Some(HostAbsCoord { x, y })
}

/// Exact formula from doc `03` §2.3.2: converts `NormalizedCoord` to macOS CoreGraphics
/// global logical coordinates (`CGPoint`) using `CGDisplayBounds`.
#[inline]
pub fn norm_to_mac_logical(bounds: MacDisplayBounds, norm: NormalizedCoord) -> MacLogicalCoord {
    let nx = (norm.norm_x.min(NORM_COORD_MAX) as f64) / (NORM_COORD_MAX as f64);
    let ny = (norm.norm_y.min(NORM_COORD_MAX) as f64) / (NORM_COORD_MAX as f64);
    MacLogicalCoord {
        x: bounds.origin_x + nx * bounds.width,
        y: bounds.origin_y + ny * bounds.height,
    }
}
