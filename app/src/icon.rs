//! nasdisk's icon, drawn in code at any size: a blue tile with two bars (a
//! drive), and for the tray a dot in its corner that tells the state. Drawn
//! rather than shipped as image files, so that each size is sharp: the tray
//! wants 16 to 32 pixels, the window and the program file up to 256.
//!
//! Plain Rust with nothing from the rest of the app: the build script
//! (build.rs) draws the program file's icon with it too.

/// The tray icon's state: the most urgent among the drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Icon {
    /// No drive is mounted (or there are none).
    Off,
    /// Drives are mounted and well.
    Well,
    /// Writes are on their way to the NAS.
    Sending,
    /// A mounted drive cannot reach the NAS.
    Waiting,
    /// A drive needs attention: stopped by an error, failed, not
    /// responding.
    Problem,
}

impl Icon {
    /// The state as `--tray-model` prints it.
    pub fn word(self) -> &'static str {
        match self {
            Icon::Off => "off",
            Icon::Well => "well",
            Icon::Sending => "sending",
            Icon::Waiting => "waiting",
            Icon::Problem => "problem",
        }
    }
}

/// RGBA pixels, row by row from the top, not premultiplied.
pub struct Image {
    pub size: u32,
    pub rgba: Vec<u8>,
}

type Rgb = [f32; 3];

const BLUE: Rgb = rgb(37, 99, 235);
const GREY: Rgb = rgb(124, 131, 141);
const WHITE: Rgb = rgb(255, 255, 255);
const SKY: Rgb = rgb(56, 189, 248);
const AMBER: Rgb = rgb(245, 158, 11);
const RED: Rgb = rgb(220, 38, 38);

const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]
}

/// The app's icon: the tile without a dot.
pub fn app(size: u32) -> Image {
    draw(size, BLUE, None)
}

/// The tray's icon in a state.
pub fn tray(size: u32, state: Icon) -> Image {
    match state {
        Icon::Off => draw(size, GREY, None),
        Icon::Well => draw(size, BLUE, None),
        Icon::Sending => draw(size, BLUE, Some(SKY)),
        Icon::Waiting => draw(size, BLUE, Some(AMBER)),
        Icon::Problem => draw(size, BLUE, Some(RED)),
    }
}

/// Signed distance from a point to a rounded rectangle (negative inside).
fn rounded_rect(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let (hw, hh) = ((x1 - x0) / 2.0 - r, (y1 - y0) / 2.0 - r);
    let (qx, qy) = ((px - cx).abs() - hw, (py - cy).abs() - hh);
    let (ox, oy) = (qx.max(0.0), qy.max(0.0));
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// How much of a pixel a shape covers, from its distance: a pixel's width
/// of soft edge.
fn cover(distance: f32) -> f32 {
    (0.5 - distance).clamp(0.0, 1.0)
}

fn draw(size: u32, tile: Rgb, dot: Option<Rgb>) -> Image {
    let s = size as f32;
    // Small sizes keep whole pixels: the tile fills the square, and the
    // bars' edges fall between pixels, at least 2 pixels high.
    let small = size <= 32;
    let snap = |v: f32| if small { v.round() } else { v };
    let margin = if size <= 24 { 0.0 } else { s * 0.06 };
    let radius = s * 0.22;
    let bar_h = snap(s * 0.15).max(2.0);
    // Big enough to see it: each bar ends in a light, like a drive's.
    let light = size >= 40;
    let (bar_x0, bar_x1) = (snap(s * if light { 0.22 } else { 0.24 }), snap(s * if light { 0.62 } else { 0.76 }));
    let light_x = s * 0.72;
    let bar_tops = [snap(s * 0.37 - bar_h / 2.0), snap(s * 0.63 - bar_h / 2.0)];
    let (dot_c, dot_r, gap) = (s * 0.77, s * 0.22, (s * 0.07).max(1.0));
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut a = cover(rounded_rect(px, py, margin, margin, s - margin, s - margin, radius));
            let mut c = tile;
            for &top in &bar_tops {
                let bar = cover(rounded_rect(px, py, bar_x0, top, bar_x1, top + bar_h, bar_h * 0.3));
                c = mix(c, WHITE, bar);
                if light {
                    let d = ((px - light_x).powi(2) + (py - (top + bar_h / 2.0)).powi(2)).sqrt();
                    c = mix(c, WHITE, cover(d - bar_h * 0.32));
                }
            }
            if let Some(dot) = dot {
                let d = ((px - dot_c).powi(2) + (py - dot_c).powi(2)).sqrt();
                // A gap around the dot, so that it reads on the tile.
                a *= 1.0 - cover(d - (dot_r + gap));
                let inside = cover(d - dot_r);
                c = mix(c, dot, inside);
                a = a + inside * (1.0 - a);
            }
            rgba.extend([c[0], c[1], c[2]].map(|v| (v * 255.0).round() as u8));
            rgba.push((a * 255.0).round() as u8);
        }
    }
    Image { size, rgba }
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(i: &Image, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * i.size + x) * 4) as usize;
        [i.rgba[at], i.rgba[at + 1], i.rgba[at + 2], i.rgba[at + 3]]
    }

    #[test]
    fn the_icon_at_each_size() {
        for size in [16, 20, 24, 32, 48, 64, 256] {
            let i = app(size);
            assert_eq!(i.rgba.len(), (size * size * 4) as usize);
            // The corner is outside the rounded tile; the middle of the top
            // bar is white; between the bars is the tile's blue.
            assert_eq!(pixel(&i, 0, 0)[3], 0, "{size}");
            let bar = pixel(&i, (size as f32 * 0.4) as u32, (size as f32 * 0.37) as u32);
            assert_eq!(bar, [255, 255, 255, 255], "{size}");
            let between = pixel(&i, size / 2, size / 2);
            assert_eq!(between, [37, 99, 235, 255], "{size}");
        }
    }

    #[test]
    fn the_tray_dot_tells_the_state() {
        let centre = |state| {
            let i = tray(32, state);
            pixel(&i, 25, 25)
        };
        assert_eq!(centre(Icon::Problem), [220, 38, 38, 255]);
        assert_eq!(centre(Icon::Waiting), [245, 158, 11, 255]);
        assert_eq!(centre(Icon::Sending), [56, 189, 248, 255]);
        assert_eq!(centre(Icon::Well)[..3], [37, 99, 235]);
        assert_eq!(pixel(&tray(32, Icon::Off), 16, 16)[..3], [124, 131, 141]);
        // The gap: clear between the tile and the dot.
        let i = tray(32, Icon::Problem);
        assert_eq!(pixel(&i, 18, 18)[3], 0);
    }
}
