//! Zoom / pan math. Pure functions over sizes in **physical pixels**.

#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(self, pt: (f32, f32)) -> bool {
        pt.0 >= self.x && pt.0 <= self.x + self.w && pt.1 >= self.y && pt.1 <= self.y + self.h
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum ZoomMode {
    /// Fit inside the client area, never upscale beyond 100% (small images stay 1:1, centered).
    Fit,
    /// 1 source pixel = 1 screen pixel.
    Actual,
    /// Free zoom from wheel / +/-.
    Custom,
}

/// View state for one image. `scale` is screen px per **source** px
/// (so 1.0 == 100% regardless of whether the decoded bitmap was downscaled).
#[derive(Clone, Debug)]
pub struct View {
    pub mode: ZoomMode,
    pub scale: f32,
    /// Offset of the image center from the client center, in screen px.
    pub pan: (f32, f32),
}

impl View {
    pub const MIN_SCALE: f32 = 0.02;
    pub const MAX_SCALE: f32 = 64.0;

    fn fit_scale(source: (u32, u32), client: (u32, u32)) -> f32 {
        if source.0 == 0 || source.1 == 0 || client.0 == 0 || client.1 == 0 {
            return 1.0;
        }
        let sx = client.0 as f32 / source.0 as f32;
        let sy = client.1 as f32 / source.1 as f32;
        sx.min(sy).min(1.0)
    }

    fn clamp_pan(&mut self, source: (u32, u32), client: (u32, u32)) {
        let img_w = source.0 as f32 * self.scale;
        let img_h = source.1 as f32 * self.scale;
        let cli_w = client.0 as f32;
        let cli_h = client.1 as f32;

        self.pan.0 = if !self.pan.0.is_finite() || img_w <= cli_w {
            0.0
        } else {
            let max_x = (img_w - cli_w) * 0.5;
            self.pan.0.clamp(-max_x, max_x)
        };

        self.pan.1 = if !self.pan.1.is_finite() || img_h <= cli_h {
            0.0
        } else {
            let max_y = (img_h - cli_h) * 0.5;
            self.pan.1.clamp(-max_y, max_y)
        };
    }

    /// Fit view for an image of `source` size in a client of `client` size.
    pub fn fit(source: (u32, u32), client: (u32, u32)) -> Self {
        Self {
            mode: ZoomMode::Fit,
            scale: Self::fit_scale(source, client),
            pan: (0.0, 0.0),
        }
    }

    /// Recompute `scale` after a resize when in `Fit`/`Actual` mode; clamp pan otherwise.
    pub fn relayout(&mut self, source: (u32, u32), client: (u32, u32)) {
        match self.mode {
            ZoomMode::Fit => {
                self.scale = Self::fit_scale(source, client);
                self.pan = (0.0, 0.0);
            }
            ZoomMode::Actual => {
                self.scale = 1.0;
                self.clamp_pan(source, client);
            }
            ZoomMode::Custom => {
                self.clamp_pan(source, client);
            }
        }
    }

    /// Multiply scale by `factor`, keeping the source point under `cursor` (client coords) fixed.
    /// Switches mode to `Custom`, clamps to [MIN_SCALE, MAX_SCALE], then clamps pan.
    pub fn zoom_at(
        &mut self,
        factor: f32,
        cursor: (f32, f32),
        source: (u32, u32),
        client: (u32, u32),
    ) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let old_scale = if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        };
        let new_scale = (old_scale * factor).clamp(Self::MIN_SCALE, Self::MAX_SCALE);
        let ratio = new_scale / old_scale;

        let cx = cursor.0 - client.0 as f32 * 0.5;
        let cy = cursor.1 - client.1 as f32 * 0.5;
        self.pan.0 = cx - (cx - self.pan.0) * ratio;
        self.pan.1 = cy - (cy - self.pan.1) * ratio;
        self.scale = new_scale;
        self.mode = ZoomMode::Custom;
        self.clamp_pan(source, client);
    }

    /// Set 100% centered on `cursor` (or client center when `None`).
    pub fn actual_size(
        &mut self,
        cursor: Option<(f32, f32)>,
        source: (u32, u32),
        client: (u32, u32),
    ) {
        let anchor = cursor.unwrap_or((client.0 as f32 * 0.5, client.1 as f32 * 0.5));
        if self.scale.is_finite() && self.scale > 0.0 {
            let ratio = 1.0 / self.scale;
            let cx = anchor.0 - client.0 as f32 * 0.5;
            let cy = anchor.1 - client.1 as f32 * 0.5;
            self.pan.0 = cx - (cx - self.pan.0) * ratio;
            self.pan.1 = cy - (cy - self.pan.1) * ratio;
        } else {
            self.pan = (0.0, 0.0);
        }
        self.scale = 1.0;
        self.mode = ZoomMode::Actual;
        self.clamp_pan(source, client);
    }

    /// Pan by a screen-px delta, then clamp so the image can't be dragged fully off-screen
    /// (an axis smaller than the client stays centered).
    pub fn pan_by(&mut self, dx: f32, dy: f32, source: (u32, u32), client: (u32, u32)) {
        if dx.is_finite() {
            self.pan.0 += dx;
        }
        if dy.is_finite() {
            self.pan.1 += dy;
        }
        self.clamp_pan(source, client);
    }

    /// Destination rectangle of the whole image in client coordinates.
    pub fn dest_rect(&self, source: (u32, u32), client: (u32, u32)) -> Rect {
        let w = source.0 as f32 * self.scale;
        let h = source.1 as f32 * self.scale;
        let x = client.0 as f32 * 0.5 + self.pan.0 - w * 0.5;
        let y = client.1 as f32 * 0.5 + self.pan.1 - h * 0.5;
        Rect { x, y, w, h }
    }

    /// True when the visible scale needs more source detail than a downscaled bitmap of
    /// `decoded` size provides (i.e. the app should request a full-resolution decode).
    pub fn needs_full_resolution(&self, source: (u32, u32), decoded: (u32, u32)) -> bool {
        if decoded.0 >= source.0 && decoded.1 >= source.1 {
            return false;
        }
        const EPS_PX: f32 = 1.0;
        let vis_w = source.0 as f32 * self.scale;
        let vis_h = source.1 as f32 * self.scale;
        (decoded.0 < source.0 && vis_w > decoded.0 as f32 + EPS_PX)
            || (decoded.1 < source.1 && vis_h > decoded.1 as f32 + EPS_PX)
    }
}

/// Interactive controls inside the auto-hiding Viewer Mode overlays
/// (top-right `Open` + `Edit (E)` + `?` pill, and left/right `Prev` / `Next` arrows).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ViewerButton {
    Open,
    Edit,
    Help,
    Prev,
    Next,
}

/// Physical-pixel geometry for the Viewer Mode floating controls:
/// - optional top-right floating pill (`Open`, `Edit (E)`, `?`)
/// - optional left/right edge navigation buttons (`Prev` / `Next`)
///
/// Shared across Windows (Direct2D) and Linux (Wayland `wl_shm`) so hit-testing and visuals
/// match pixel-for-pixel.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ViewerBarLayout {
    pub panel: Option<Rect>,
    pub open: Option<Rect>,
    pub edit: Option<Rect>,
    pub help: Option<Rect>,
    pub prev: Option<Rect>,
    pub next: Option<Rect>,
}

impl ViewerBarLayout {
    /// Compute viewer overlay geometry for client size `(client_w, client_h)` at `scale >= 1.0`.
    ///
    /// - `show_bar`: include the top-right `Edit (E)` + `?` pill.
    /// - `show_nav`: include the left/right edge `Prev` / `Next` buttons.
    pub fn compute(
        client_w: u32,
        client_h: u32,
        scale: f32,
        show_bar: bool,
        show_nav: bool,
    ) -> Self {
        let s = scale.max(1.0);
        let cw = client_w as f32;
        let ch = client_h as f32;

        let margin = 14.0 * s;

        let (panel, open, edit, help) = if show_bar {
            let pad = 4.0 * s;
            let btn_h = 28.0 * s;
            let open_w = 100.0 * s;
            let edit_w = 78.0 * s;
            let gap = 4.0 * s;
            let help_w = 28.0 * s;

            let panel_w = pad + open_w + gap + edit_w + gap + help_w + pad;
            let panel_h = pad + btn_h + pad;

            let panel_x = (cw - panel_w - margin).max(8.0 * s);
            let panel_y = margin.min((ch - panel_h - 8.0 * s).max(4.0 * s));

            let open_rect = Rect {
                x: panel_x + pad,
                y: panel_y + pad,
                w: open_w,
                h: btn_h,
            };
            let edit_rect = Rect {
                x: open_rect.x + open_rect.w + gap,
                y: panel_y + pad,
                w: edit_w,
                h: btn_h,
            };
            let help_rect = Rect {
                x: edit_rect.x + edit_rect.w + gap,
                y: panel_y + pad,
                w: help_w,
                h: btn_h,
            };
            let panel_rect = Rect {
                x: panel_x,
                y: panel_y,
                w: panel_w,
                h: panel_h,
            };
            (
                Some(panel_rect),
                Some(open_rect),
                Some(edit_rect),
                Some(help_rect),
            )
        } else {
            (None, None, None, None)
        };

        let (prev, next) = if show_nav {
            let nav_w = 40.0 * s;
            let nav_h = 40.0 * s;
            let nav_margin = margin.min(((cw - nav_w * 2.0) * 0.25).max(4.0 * s));
            let nav_y = ((ch - nav_h) * 0.5).max(8.0 * s);
            let prev_rect = Rect {
                x: nav_margin,
                y: nav_y,
                w: nav_w,
                h: nav_h,
            };
            let next_rect = Rect {
                x: (cw - nav_w - nav_margin).max(0.0),
                y: nav_y,
                w: nav_w,
                h: nav_h,
            };
            (Some(prev_rect), Some(next_rect))
        } else {
            (None, None)
        };

        Self {
            panel,
            open,
            edit,
            help,
            prev,
            next,
        }
    }

    pub fn hit_test(&self, pt: (f32, f32)) -> Option<ViewerButton> {
        if self.open.is_some_and(|r| r.contains(pt)) {
            Some(ViewerButton::Open)
        } else if self.edit.is_some_and(|r| r.contains(pt)) {
            Some(ViewerButton::Edit)
        } else if self.help.is_some_and(|r| r.contains(pt)) {
            Some(ViewerButton::Help)
        } else if self.prev.is_some_and(|r| r.contains(pt)) {
            Some(ViewerButton::Prev)
        } else if self.next.is_some_and(|r| r.contains(pt)) {
            Some(ViewerButton::Next)
        } else {
            None
        }
    }

    pub fn contains_point(&self, pt: (f32, f32)) -> bool {
        self.panel.is_some_and(|r| r.contains(pt))
            || self.prev.is_some_and(|r| r.contains(pt))
            || self.next.is_some_and(|r| r.contains(pt))
    }
}

/// Physical-pixel geometry for the empty-state hint card and its primary "Open image…" button.
///
/// Shared across Windows (Direct2D) and Linux (Wayland `wl_shm`) so drawing and hit-testing match.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct EmptyStateLayout {
    pub panel: Rect,
    pub open: Option<Rect>,
}

impl EmptyStateLayout {
    pub fn compute(client_w: u32, client_h: u32, scale: f32) -> Self {
        let s = scale.max(1.0);
        let w = client_w as f32;
        let h = client_h as f32;
        let panel_w = (410.0 * s).min(w - 32.0 * s).max(180.0 * s);
        let panel_h = 172.0 * s;
        let panel = Rect {
            x: (w - panel_w) * 0.5,
            y: (h - panel_h) * 0.5,
            w: panel_w,
            h: panel_h,
        };
        let open_w = 156.0 * s;
        let open_h = 34.0 * s;
        let open = (panel_w >= open_w && panel_h >= open_h).then_some(Rect {
            x: panel.x + (panel.w - open_w) * 0.5,
            y: panel.y + 110.0 * s,
            w: open_w,
            h: open_h,
        });
        Self { panel, open }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f32, b: f32) {
        assert!((a - b).abs() < 1e-3, "expected {a} ≈ {b}");
    }

    #[test]
    fn fit_downscales_large_and_never_upscales_small() {
        let v = View::fit((4000, 3000), (1920, 1080));
        assert_eq!(v.mode, ZoomMode::Fit);
        approx_eq(v.scale, 1080.0 / 3000.0);
        assert_eq!(v.pan, (0.0, 0.0));
        let r = v.dest_rect((4000, 3000), (1920, 1080));
        approx_eq(r.w, 1440.0);
        approx_eq(r.h, 1080.0);
        approx_eq(r.x, 240.0);
        approx_eq(r.y, 0.0);

        // Small image stays 1:1, centered
        let small = View::fit((200, 100), (1920, 1080));
        approx_eq(small.scale, 1.0);
        let rs = small.dest_rect((200, 100), (1920, 1080));
        approx_eq(rs.x, 860.0);
        approx_eq(rs.y, 490.0);
        approx_eq(rs.w, 200.0);
        approx_eq(rs.h, 100.0);
    }

    #[test]
    fn zoom_at_keeps_source_point_under_cursor_fixed() {
        let source = (2000, 2000);
        let client = (1000, 1000);
        let mut v = View::fit(source, client); // scale = 0.5, pan = (0, 0)
        let cursor = (700.0, 400.0); // 200 right, 100 up of center -> source offset (+400, -200)

        let before = v.dest_rect(source, client);
        let src_u = (cursor.0 - before.x) / before.w;
        let src_v = (cursor.1 - before.y) / before.h;

        v.zoom_at(2.0, cursor, source, client); // scale = 1.0, img = 2000x2000 > client 1000x1000
        assert_eq!(v.mode, ZoomMode::Custom);
        approx_eq(v.scale, 1.0);

        let after = v.dest_rect(source, client);
        let screen_x = after.x + src_u * after.w;
        let screen_y = after.y + src_v * after.h;
        approx_eq(screen_x, cursor.0);
        approx_eq(screen_y, cursor.1);
    }

    #[test]
    fn zoom_clamps_to_min_and_max() {
        let mut v = View::fit((1000, 1000), (1000, 1000));
        v.zoom_at(1000.0, (500.0, 500.0), (1000, 1000), (1000, 1000));
        approx_eq(v.scale, View::MAX_SCALE);
        v.zoom_at(1e-6, (500.0, 500.0), (1000, 1000), (1000, 1000));
        approx_eq(v.scale, View::MIN_SCALE);
    }

    #[test]
    fn pan_clamping_centers_small_axis_and_bounds_large_axis() {
        // Wide image at 1:1 in 1000x1000 client: X can pan ±500, Y (600 <= 1000) stays centered
        let source = (2000, 600);
        let client = (1000, 1000);
        let mut v = View::fit(source, client);
        v.actual_size(None, source, client);
        assert_eq!(v.mode, ZoomMode::Actual);
        approx_eq(v.scale, 1.0);

        v.pan_by(9999.0, 9999.0, source, client);
        approx_eq(v.pan.0, 500.0);
        approx_eq(v.pan.1, 0.0);
        let r = v.dest_rect(source, client);
        approx_eq(r.x, 0.0); // left edge flush with client left edge

        v.pan_by(-9999.0, -9999.0, source, client);
        approx_eq(v.pan.0, -500.0);
        approx_eq(v.pan.1, 0.0);
        let r2 = v.dest_rect(source, client);
        approx_eq(r2.x + r2.w, 1000.0); // right edge flush with client right edge
    }

    #[test]
    fn relayout_updates_fit_and_clamps_custom() {
        let source = (2000, 1000);
        let mut v = View::fit(source, (1000, 1000));
        approx_eq(v.scale, 0.5);
        v.relayout(source, (500, 500));
        approx_eq(v.scale, 0.25);

        v.actual_size(None, source, (500, 500));
        v.pan_by(1000.0, 1000.0, source, (500, 500));
        approx_eq(v.pan.0, 750.0);
        // Grow client so image fits: pan snaps to 0
        v.relayout(source, (2500, 1500));
        approx_eq(v.scale, 1.0);
        assert_eq!(v.pan, (0.0, 0.0));
    }

    #[test]
    fn needs_full_resolution_checks_scale_and_downscale() {
        let source = (4000, 3000);
        let decoded = (1440, 1080);

        // At fit scale (0.36): visible is 1440x1080 == decoded -> false
        let mut v = View::fit(source, (1920, 1080));
        assert!(!v.needs_full_resolution(source, decoded));

        // Slightly zoomed in -> needs full resolution
        v.zoom_at(1.1, (960.0, 540.0), source, (1920, 1080));
        assert!(v.needs_full_resolution(source, decoded));

        // Already full resolution: even at 4x zoom -> false
        v.zoom_at(10.0, (960.0, 540.0), source, (1920, 1080));
        assert!(!v.needs_full_resolution(source, source));
    }

    #[test]
    fn viewer_bar_layout_positions_top_right_and_hit_tests() {
        let layout = ViewerBarLayout::compute(1280, 720, 1.0, true, false);
        let panel = layout.panel.expect("top-right panel present");
        let open = layout.open.expect("open button present");
        let edit = layout.edit.expect("edit button present");
        let help = layout.help.expect("help button present");
        assert!(layout.prev.is_none());
        assert!(layout.next.is_none());

        // Anchored 14px from top-right corner.
        approx_eq(panel.x + panel.w, 1280.0 - 14.0);
        approx_eq(panel.y, 14.0);

        let open_center = (open.x + open.w * 0.5, open.y + open.h * 0.5);
        let edit_center = (edit.x + edit.w * 0.5, edit.y + edit.h * 0.5);
        let help_center = (help.x + help.w * 0.5, help.y + help.h * 0.5);
        assert_eq!(layout.hit_test(open_center), Some(ViewerButton::Open));
        assert_eq!(layout.hit_test(edit_center), Some(ViewerButton::Edit));
        assert_eq!(layout.hit_test(help_center), Some(ViewerButton::Help));
        assert!(layout.contains_point(edit_center));
        assert!(layout.contains_point(help_center));
        assert_eq!(layout.hit_test((10.0, 10.0)), None);
        assert!(!layout.contains_point((10.0, 10.0)));

        // HiDPI scales proportionally.
        let hidpi = ViewerBarLayout::compute(2560, 1440, 2.0, true, true);
        let hidpi_panel = hidpi.panel.unwrap();
        approx_eq(hidpi_panel.w, panel.w * 2.0);
        approx_eq(hidpi_panel.h, panel.h * 2.0);
        approx_eq(hidpi_panel.x + hidpi_panel.w, 2560.0 - 28.0);
        let hidpi_prev = hidpi.prev.unwrap();
        let hidpi_next = hidpi.next.unwrap();
        approx_eq(hidpi_prev.x, 28.0);
        approx_eq(hidpi_prev.w, 80.0);
        approx_eq(hidpi_prev.h, 80.0);
        approx_eq(hidpi_next.x + hidpi_next.w, 2560.0 - 28.0);
    }

    #[test]
    fn viewer_nav_buttons_position_at_edges_and_hit_test() {
        let layout = ViewerBarLayout::compute(1280, 720, 1.0, true, true);
        let prev = layout.prev.expect("prev button present");
        let next = layout.next.expect("next button present");

        // Vertically centered and inset 14px from left/right edges.
        approx_eq(prev.x, 14.0);
        approx_eq(prev.y, (720.0 - 40.0) * 0.5);
        approx_eq(prev.w, 40.0);
        approx_eq(prev.h, 40.0);
        approx_eq(next.x + next.w, 1280.0 - 14.0);
        approx_eq(next.y, prev.y);

        let prev_center = (prev.x + prev.w * 0.5, prev.y + prev.h * 0.5);
        let next_center = (next.x + next.w * 0.5, next.y + next.h * 0.5);
        assert_eq!(layout.hit_test(prev_center), Some(ViewerButton::Prev));
        assert_eq!(layout.hit_test(next_center), Some(ViewerButton::Next));
        assert!(layout.contains_point(prev_center));
        assert!(layout.contains_point(next_center));
        assert_eq!(layout.hit_test((640.0, 360.0)), None);
        assert!(!layout.contains_point((640.0, 360.0)));

        // Nav-only mode (e.g. error/loading card in multi-image folder) omits top-right pill.
        let nav_only = ViewerBarLayout::compute(1280, 720, 1.0, false, true);
        assert!(nav_only.panel.is_none());
        assert!(nav_only.open.is_none());
        assert!(nav_only.edit.is_none());
        assert!(nav_only.help.is_none());
        assert_eq!(nav_only.hit_test(prev_center), Some(ViewerButton::Prev));
        assert_eq!(nav_only.hit_test(next_center), Some(ViewerButton::Next));
    }

    #[test]
    fn empty_state_layout_centers_panel_and_open_button() {
        let layout = EmptyStateLayout::compute(1280, 720, 1.0);
        approx_eq(layout.panel.x + layout.panel.w * 0.5, 640.0);
        approx_eq(layout.panel.y + layout.panel.h * 0.5, 360.0);
        let open = layout.open.expect("open button present");
        approx_eq(open.x + open.w * 0.5, 640.0);
        assert!(open.y > layout.panel.y && open.y + open.h < layout.panel.y + layout.panel.h);

        // HiDPI scales proportionally.
        let hidpi = EmptyStateLayout::compute(2560, 1440, 2.0);
        approx_eq(hidpi.panel.w, layout.panel.w * 2.0);
        approx_eq(hidpi.panel.h, layout.panel.h * 2.0);
        let hidpi_open = hidpi.open.expect("hidpi open button present");
        approx_eq(hidpi_open.w, open.w * 2.0);
    }
}
