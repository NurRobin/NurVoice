//! The recording indicator on Windows without FFI: where the pill goes. What
//! each frame shows and when is `nurvoice_base::overlay::Anim`. The drawing itself is `nurvoice_base::overlay::paint`,
//! identical on every system.

use nurvoice_base::overlay::{HEIGHT, MARGIN_BOTTOM, WIDTH};

/// A rectangle in physical screen pixels, as in `RECT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Window position and size in physical pixels, and the drawing scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale: f32,
}

/// Bottom centre of `work` (the monitor's work area, so above the taskbar),
/// `MARGIN_BOTTOM` logical pixels up, as the layer shell places it on Linux.
/// `dpi` is the monitor's effective DPI; 96 is 100 %.
pub fn place(work: Rect, dpi: u32) -> Placement {
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    let w = (WIDTH as f32 * scale).round() as i32;
    let h = (HEIGHT as f32 * scale).round() as i32;
    let margin = (MARGIN_BOTTOM as f32 * scale).round() as i32;
    let x = work.left + (work.right - work.left - w) / 2;
    let y = work.bottom - margin - h;
    Placement { x, y, w, h, scale }
}

/// Size of a 32-bit top-down DIB for the placement.
pub fn buffer_len(p: &Placement) -> usize {
    (p.w.max(0) as usize) * (p.h.max(0) as usize) * 4
}

#[cfg(test)]
mod tests {
    use super::*;

    const FHD: Rect = Rect { left: 0, top: 0, right: 1920, bottom: 1040 };

    #[test]
    fn bottom_centre_of_the_work_area_at_100_percent() {
        let p = place(FHD, 96);
        assert_eq!((p.w, p.h, p.scale), (WIDTH as i32, HEIGHT as i32, 1.0));
        assert_eq!(p.x, (1920 - WIDTH as i32) / 2);
        assert_eq!(p.y, 1040 - MARGIN_BOTTOM - HEIGHT as i32);
    }

    #[test]
    fn scales_with_the_monitor_dpi() {
        let p = place(FHD, 144);
        assert_eq!(p.scale, 1.5);
        assert_eq!((p.w, p.h), (198, 54));
        assert_eq!(p.y, 1040 - 84 - 54);
        let p = place(FHD, 120);
        assert_eq!((p.w, p.h), (165, 45), "125 % rounds");
        assert_eq!(place(FHD, 0).scale, 1.0, "unknown DPI counts as 100 %");
    }

    #[test]
    fn second_monitor_left_of_the_primary() {
        let work = Rect { left: -2560, top: 0, right: 0, bottom: 1400 };
        let p = place(work, 192);
        assert_eq!(p.w, 264);
        assert_eq!(p.x, -2560 + (2560 - 264) / 2);
        assert_eq!(p.y, 1400 - 112 - 72);
        assert_eq!(buffer_len(&p), 264 * 72 * 4);
    }
}
