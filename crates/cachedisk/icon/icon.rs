//! cachedisk's icon, drawn in code at any size: a drive's label (a dark card
//! with its top right corner cut, like a memory card) with the green $ of
//! the $disk wordmark on it. In the tray the $ takes the state's colour,
//! and a light in the cut corner tells the state. Drawn rather than shipped
//! as image files, so that each size is sharp: whole pixels at the sizes
//! the tray uses, exact shapes above them. [`svg`] writes the same shapes
//! as a picture (docs/icon.svg) for the README and the website.
//!
//! Plain Rust with no crates, kept beside cachedisk's own code so that what
//! builds cachedisk alone has it: crates/cachedisk/build.rs puts the icon in
//! `cachedisk.exe`, and the app takes this file for its window, tray and
//! notifications and for `cachedisk-app.exe` (app/build.rs). It builds with
//! cachedisk's oldest Rust (1.81).

use std::f64::consts::{PI, SQRT_2, TAU};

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

type Rgb = [u8; 3];

/// The label: the website's ink.
const INK: Rgb = [0x14, 0x17, 0x1C];
/// A hairline just inside the label's edge, so that it shows on a dark
/// taskbar.
const RIM: Rgb = [0x3A, 0x42, 0x50];
const GREEN: Rgb = [0x4A, 0xDE, 0x80];
const GREY: Rgb = [0x7C, 0x83, 0x8D];
const SKY: Rgb = [0x38, 0xBD, 0xF8];
const AMBER: Rgb = [0xF5, 0x9E, 0x0B];
const RED: Rgb = [0xEF, 0x44, 0x44];

/// The app's icon: the label with the green $.
pub fn app(size: u32) -> Image {
    tray(size, Icon::Well)
}

/// The tray's icon in a state: the $ green (all well, sending), amber
/// (waiting for the NAS), red (a problem) or grey (nothing mounted), and for
/// sending (sky), waiting (amber) and a problem (red) a light in the cut
/// corner.
pub fn tray(size: u32, state: Icon) -> Image {
    let (ink, light) = colours(state);
    let card = Card::new(size);
    let dollar = Dollar::new(size);
    let mut c = Canvas::new(size);
    c.paint(INK, |x, y, _| cover(card.distance(x, y)));
    c.paint(RIM, |x, y, _| {
        let d = card.distance(x, y);
        (cover(d) - cover(d + card.rim)).clamp(0.0, 1.0)
    });
    // The $ only where the label is.
    c.paint(ink, |x, y, alpha| if alpha > 0.5 { dollar.cover(x, y) } else { 0.0 });
    if let Some(colour) = light {
        let l = Light::new(size);
        c.erase(|x, y| cover(l.distance(x, y) - l.gap));
        c.paint(colour, |x, y, _| cover(l.distance(x, y)));
    }
    c.image()
}

/// The $'s colour, and the light's.
fn colours(state: Icon) -> (Rgb, Option<Rgb>) {
    match state {
        Icon::Off => (GREY, None),
        Icon::Well => (GREEN, None),
        Icon::Sending => (GREEN, Some(SKY)),
        Icon::Waiting => (AMBER, Some(AMBER)),
        Icon::Problem => (RED, Some(RED)),
    }
}

/// The app's icon as an SVG picture, 256 units square: the shapes `app(256)`
/// draws. docs/icon.svg holds it (a test keeps that file the same).
pub fn svg() -> String {
    let size = 256;
    let card = Card::new(size);
    let d = Dollar::new(size);
    let g = d.geometry();
    let r = d.bend;
    let (x0, x1, y1, y2, y3) = (g.x0, g.x1, g.y1, g.y2, g.y3);
    let s = [
        format!("M{} {}H{}", num(x1), num(y1), num(x0 + r)),
        format!("A{r} {r} 0 0 0 {} {}V{}", num(x0), num(y1 + r), num(y2 - r), r = num(r)),
        format!("A{r} {r} 0 0 0 {} {}H{}", num(x0 + r), num(y2), num(x1 - r), r = num(r)),
        format!("A{r} {r} 0 0 1 {} {}V{}", num(x1), num(y2 + r), num(y3 - r), r = num(r)),
        format!("A{r} {r} 0 0 1 {} {}H{}", num(x1 - r), num(y3), num(x0), r = num(r)),
    ]
    .concat();
    let tick = |top: f64, bottom: f64| {
        let (left, right) = (g.centre - d.u / 2.0, g.centre + d.u / 2.0);
        format!("M{} {}H{}V{}H{}Z", num(left), num(top), num(right), num(bottom), num(left))
    };
    let ticks = tick(d.top - d.k, g.y1) + &tick(g.y3, g.bottom + d.k);
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{size}\" height=\"{size}\" viewBox=\"0 0 {size} {size}\">\n\
         <!-- cachedisk's icon, written by crates/cachedisk/icon/icon.rs (UPDATE_SNAPSHOTS=1 cargo test, in app/, writes it again) -->\n\
         <path fill=\"{ink}\" d=\"{card}\"/>\n\
         <path fill=\"none\" stroke=\"{rim}\" stroke-width=\"{rim_w}\" d=\"{rim_path}\"/>\n\
         <path fill=\"none\" stroke=\"{green}\" stroke-width=\"{t}\" d=\"{s}\"/>\n\
         <path fill=\"{green}\" d=\"{ticks}\"/>\n\
         </svg>\n",
        ink = hex(INK),
        card = card.path(card.radius),
        rim = hex(RIM),
        rim_w = num(card.rim),
        rim_path = card.path(card.radius - card.rim / 2.0),
        green = hex(GREEN),
        t = num(d.t),
    )
}

/// The label: a rounded square with its top right corner cut. Kept as a
/// convex outline set in by the corners' radius, which rounding by that
/// radius brings out to the edge.
struct Card {
    /// The outline set in, clockwise on screen (y down) from the top left.
    points: [(f64, f64); 5],
    radius: f64,
    /// The hairline's width.
    rim: f64,
}

impl Card {
    fn new(size: u32) -> Card {
        let s = f64::from(size);
        // Small icons fill their square, as Windows' own do; up to 64
        // pixels the margin is whole pixels.
        let margin = match size {
            0..=24 => 0.0,
            25..=64 => (s * 0.04).round_ties_even(),
            _ => s * 0.04,
        };
        let radius = s * 0.16;
        let cut = if size <= 32 { (s * 0.28).round_ties_even() } else { s * 0.28 };
        let (x0, y0, x1, y1) = (margin + radius, margin + radius, s - margin - radius, s - margin - radius);
        // The cut along the edges, for the outline set in.
        let k = (cut - radius * (2.0 - SQRT_2)).max(0.0);
        Card { points: [(x0, y0), (x1 - k, y0), (x1, y0 + k), (x1, y1), (x0, y1)], radius, rim: (s / 48.0).max(1.0) }
    }

    /// Signed distance from a point to the label's edge (negative inside).
    fn distance(&self, x: f64, y: f64) -> f64 {
        convex(x, y, &self.points) - self.radius
    }

    /// The outline `out` from the outline set in, as an SVG path: its sides,
    /// and arcs around the corners.
    fn path(&self, out: f64) -> String {
        let p = &self.points;
        let n = p.len();
        // Outwards from each side.
        let normal = |i: usize| {
            let (a, b) = (p[i], p[(i + 1) % n]);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let l = dx.hypot(dy);
            (dy / l, -dx / l)
        };
        let mut path = String::new();
        for i in 0..n {
            let (a, b) = (p[i], p[(i + 1) % n]);
            let (here, next) = (normal(i), normal((i + 1) % n));
            if i == 0 {
                path += &format!("M{} {}", num(a.0 + here.0 * out), num(a.1 + here.1 * out));
            }
            path += &format!("L{} {}", num(b.0 + here.0 * out), num(b.1 + here.1 * out));
            path += &format!("A{r} {r} 0 0 1 {} {}", num(b.0 + next.0 * out), num(b.1 + next.1 * out), r = num(out));
        }
        path + "Z"
    }
}

/// The $: three bars joined at alternate ends (an S) with flat ends, and a
/// tick above it and below.
#[derive(Clone, Copy)]
struct Dollar {
    /// Stroke.
    t: f64,
    /// Ticks' length.
    k: f64,
    /// Ticks' width.
    u: f64,
    left: f64,
    top: f64,
    /// Width.
    w: f64,
    /// Gap between the bars.
    g: f64,
    /// The bends' radius, along the middle of the stroke.
    bend: f64,
}

/// Whole pixels for the $ at the sizes the tray and small icons use: stroke,
/// gap between the bars, ticks' length, width, ticks' width.
const WHOLE_PIXELS: [(u32, [u32; 5]); 7] = [
    (16, [2, 2, 1, 8, 2]),
    (20, [2, 3, 2, 8, 2]),
    (24, [3, 3, 2, 10, 2]),
    (28, [3, 4, 2, 12, 2]),
    (32, [4, 4, 2, 14, 2]),
    (40, [4, 5, 3, 18, 4]),
    (48, [5, 6, 4, 22, 4]),
];

/// Where the $'s strokes run (along their middles).
struct Geometry {
    /// The left side, the right side.
    x0: f64,
    x1: f64,
    /// The top, middle and bottom bars.
    y1: f64,
    y2: f64,
    y3: f64,
    /// The bottom bar's lower edge.
    bottom: f64,
    /// The ticks' middle.
    centre: f64,
}

impl Dollar {
    fn new(size: u32) -> Dollar {
        let s = f64::from(size);
        let (t, g, k, w, u, left, top) = match WHOLE_PIXELS.iter().find(|(at, _)| *at == size) {
            Some(&(_, [t, g, k, w, u])) => {
                // In the middle, or half a pixel up and to the left.
                let (left, top) = ((size - w) / 2, (size - (3 * t + 2 * g)) / 2);
                let f = f64::from;
                (f(t), f(g), f(k), f(w), f(u), f(left), f(top))
            }
            None => {
                let (t, g, w) = (s * 0.11, s * 0.12, s * 0.44);
                (t, g, s * 0.08, w, s * 0.088, (s - w) / 2.0, (s - (3.0 * t + 2.0 * g)) / 2.0)
            }
        };
        // Below 28 pixels the bends are tighter, so that the bars stay apart.
        let bend = if size < 28 { 0.5 * t } else { t };
        Dollar { t, k, u, left, top, w, g, bend: bend.min((t + g) / 2.0).min((w - t) / 2.0) }
    }

    fn geometry(&self) -> Geometry {
        let half = self.t / 2.0;
        let y1 = self.top + half;
        let y2 = y1 + self.t + self.g;
        let y3 = y2 + self.t + self.g;
        Geometry {
            x0: self.left + half,
            x1: self.left + self.w - half,
            y1,
            y2,
            y3,
            bottom: y3 + half,
            centre: self.left + self.w / 2.0,
        }
    }

    /// How much of a pixel the $ covers, from the pixel's middle.
    fn cover(&self, x: f64, y: f64) -> f64 {
        let Geometry { x0, x1, y1, y2, y3, bottom, centre } = self.geometry();
        let (half, r) = (self.t / 2.0, self.bend);
        // From the top bar's end (right) to the bottom bar's (left).
        let top_bar = segment(x, y, (x1, y1), (x0 + r, y1));
        let between = [
            arc(x, y, (x0 + r, y1 + r), r, PI, 1.5 * PI),
            segment(x, y, (x0, y1 + r), (x0, y2 - r)),
            arc(x, y, (x0 + r, y2 - r), r, 0.5 * PI, PI),
            segment(x, y, (x0 + r, y2), (x1 - r, y2)),
            arc(x, y, (x1 - r, y2 + r), r, 1.5 * PI, TAU),
            segment(x, y, (x1, y2 + r), (x1, y3 - r)),
            arc(x, y, (x1 - r, y3 - r), r, 0.0, 0.5 * PI),
        ]
        .into_iter()
        .fold(f64::INFINITY, f64::min);
        let bottom_bar = segment(x, y, (x1 - r, y3), (x0, y3));
        // Flat ends: the end bars stop where their middle lines do.
        let s = cover(between - half)
            .max(cover(top_bar - half) * cover(x - x1))
            .max(cover(bottom_bar - half) * cover(x0 - x));
        let (a, b) = (centre - self.u / 2.0, centre + self.u / 2.0);
        let ticks = cover(rect(x, y, a, self.top - self.k, b, y1)).max(cover(rect(x, y, a, y3, b, bottom + self.k)));
        s.max(ticks)
    }
}

/// The tray's light, in the cut corner, with a clear ring around it so that
/// it reads on any taskbar.
struct Light {
    x: f64,
    y: f64,
    r: f64,
    gap: f64,
}

impl Light {
    fn new(size: u32) -> Light {
        let s = f64::from(size);
        // Up to 48 pixels, on half pixels: a round light.
        let half_pixels = |v: f64| if size <= 48 { (v * 2.0).round_ties_even() / 2.0 } else { v };
        let r = if size <= 48 { half_pixels(s * 0.15).max(2.0) } else { s * 0.15 };
        let from_edge = half_pixels(s * 0.17);
        Light { x: s - from_edge, y: from_edge, r, gap: (s * 0.06).max(1.0) }
    }

    fn distance(&self, x: f64, y: f64) -> f64 {
        (x - self.x).hypot(y - self.y) - self.r
    }
}

/// Colours painted one over the other, with how much of each pixel they
/// cover.
struct Canvas {
    size: u32,
    rgb: Vec<[f64; 3]>,
    alpha: Vec<f64>,
}

impl Canvas {
    fn new(size: u32) -> Canvas {
        let n = (size * size) as usize;
        Canvas { size, rgb: vec![[0.0; 3]; n], alpha: vec![0.0; n] }
    }

    /// Paints `colour` over what is there: `cover` says how much of each
    /// pixel, from its middle and its alpha so far.
    fn paint(&mut self, colour: Rgb, cover: impl Fn(f64, f64, f64) -> f64) {
        let c = colour.map(|v| f64::from(v) / 255.0);
        let size = self.size as usize;
        for (i, (rgb, alpha)) in self.rgb.iter_mut().zip(&mut self.alpha).enumerate() {
            let (x, y) = middle(i, size);
            let a = *alpha;
            let k = cover(x, y, a);
            let out = k + a * (1.0 - k);
            if out > 0.0 {
                for (v, c) in rgb.iter_mut().zip(c) {
                    *v = (c * k + *v * a * (1.0 - k)) / out;
                }
            }
            *alpha = out;
        }
    }

    /// Clears what `cover` says of each pixel.
    fn erase(&mut self, cover: impl Fn(f64, f64) -> f64) {
        let size = self.size as usize;
        for (i, alpha) in self.alpha.iter_mut().enumerate() {
            let (x, y) = middle(i, size);
            *alpha *= 1.0 - cover(x, y);
        }
    }

    fn image(self) -> Image {
        let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        let mut rgba = Vec::with_capacity(self.alpha.len() * 4);
        for (c, &a) in self.rgb.iter().zip(&self.alpha) {
            let a = byte(a);
            rgba.extend(if a == 0 { [0; 4] } else { [byte(c[0]), byte(c[1]), byte(c[2]), a] });
        }
        Image { size: self.size, rgba }
    }
}

/// The middle of pixel `i` of a square `size` pixels wide.
fn middle(i: usize, size: usize) -> (f64, f64) {
    ((i % size) as f64 + 0.5, (i / size) as f64 + 0.5)
}

/// How much of a pixel a shape covers, from its signed distance: a pixel's
/// width of soft edge.
fn cover(distance: f64) -> f64 {
    (0.5 - distance).clamp(0.0, 1.0)
}

/// Distance from a point to a line segment.
fn segment(x: f64, y: f64, a: (f64, f64), b: (f64, f64)) -> f64 {
    let (vx, vy) = (b.0 - a.0, b.1 - a.1);
    let l2 = vx * vx + vy * vy;
    if l2 == 0.0 {
        return (x - a.0).hypot(y - a.1);
    }
    let t = (((x - a.0) * vx + (y - a.1) * vy) / l2).clamp(0.0, 1.0);
    (x - (a.0 + t * vx)).hypot(y - (a.1 + t * vy))
}

/// Distance from a point to an arc of radius `r` around `c`, from angle `a0`
/// to `a1` (radians, clockwise on screen); none beside its span, where the
/// pieces it joins take over.
fn arc(x: f64, y: f64, c: (f64, f64), r: f64, a0: f64, a1: f64) -> f64 {
    let along = ((y - c.1).atan2(x - c.0) - a0).rem_euclid(TAU);
    if along <= a1 - a0 {
        ((x - c.0).hypot(y - c.1) - r).abs()
    } else {
        f64::INFINITY
    }
}

/// Signed distance from a point to a rectangle (negative inside).
fn rect(x: f64, y: f64, x0: f64, y0: f64, x1: f64, y1: f64) -> f64 {
    let qx = (x - (x0 + x1) / 2.0).abs() - (x1 - x0) / 2.0;
    let qy = (y - (y0 + y1) / 2.0).abs() - (y1 - y0) / 2.0;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0)
}

/// Signed distance from a point to a convex polygon, its points clockwise on
/// screen (negative inside).
fn convex(x: f64, y: f64, points: &[(f64, f64)]) -> f64 {
    let mut d = f64::INFINITY;
    let mut inside = true;
    for (i, &a) in points.iter().enumerate() {
        let b = points[(i + 1) % points.len()];
        d = d.min(segment(x, y, a, b));
        inside &= (b.0 - a.0) * (y - a.1) - (b.1 - a.1) * (x - a.0) >= 0.0;
    }
    if inside {
        -d
    } else {
        d
    }
}

/// A number for the SVG picture: two decimals at most.
fn num(v: f64) -> String {
    let s = format!("{v:.2}");
    match s.trim_end_matches('0').trim_end_matches('.') {
        "-0" => "0".into(),
        s => s.into(),
    }
}

fn hex(c: Rgb) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [u32; 10] = [16, 20, 24, 28, 32, 40, 48, 64, 96, 256];
    const RING_AT_LEAST: usize = 4;

    fn pixel(i: &Image, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * i.size + x) * 4) as usize;
        [i.rgba[at], i.rgba[at + 1], i.rgba[at + 2], i.rgba[at + 3]]
    }

    fn opaque(c: Rgb) -> [u8; 4] {
        [c[0], c[1], c[2], 255]
    }

    #[test]
    fn the_icon_at_each_size() {
        for size in SIZES {
            let i = app(size);
            assert_eq!(i.rgba.len(), (size * size * 4) as usize);
            let g = Dollar::new(size).geometry();
            // The top right corner is cut off.
            assert_eq!(pixel(&i, size - 1, 0)[3], 0, "{size}");
            // The $'s middle bar crosses the middle, in green; above it, between
            // the bars, is the label.
            assert_eq!(pixel(&i, size / 2, size / 2), opaque(GREEN), "{size}");
            let gap = (g.y2 - Dollar::new(size).t / 2.0 - 1.0) as u32;
            assert_eq!(pixel(&i, size / 2 + size / 8, gap), opaque(INK), "{size}");
            // The hairline at the left edge, halfway down.
            let edge = Card::new(size).points[0].0 - Card::new(size).radius;
            assert_eq!(pixel(&i, edge.ceil() as u32, size / 2), opaque(RIM), "{size}");
        }
    }

    #[test]
    fn small_sizes_keep_whole_pixels() {
        // Down the $'s middle, through both ticks and the three bars: only
        // green and the label, nothing in between.
        for (size, _) in WHOLE_PIXELS {
            let i = app(size);
            let d = Dollar::new(size);
            let g = d.geometry();
            let x = g.centre as u32;
            let mut greens = 0;
            for y in (d.top - d.k - 1.0) as u32..=(g.bottom + d.k) as u32 {
                let p = pixel(&i, x, y);
                assert!(p == opaque(GREEN) || p == opaque(INK), "{size}: {p:?} at {x}, {y}");
                greens += usize::from(p == opaque(GREEN));
            }
            let t = d.t as usize;
            assert_eq!(greens, 3 * t + 2 * d.k as usize, "{size}");
        }
    }

    #[test]
    fn the_tray_tells_the_state() {
        let alpha = |i: &Image| i.rgba.chunks_exact(4).map(|p| p[3]).collect::<Vec<_>>();
        for size in SIZES {
            let well = alpha(&app(size));
            let l = Light::new(size);
            for state in [Icon::Off, Icon::Well, Icon::Sending, Icon::Waiting, Icon::Problem] {
                let i = tray(size, state);
                let (ink, light) = colours(state);
                assert_eq!(pixel(&i, size / 2, size / 2), opaque(ink), "{size} {state:?}");
                match light {
                    // The same label.
                    None => assert!(alpha(&i) == well, "{size} {state:?}"),
                    Some(light) => {
                        assert_eq!(pixel(&i, l.x as u32, l.y as u32), opaque(light), "{size} {state:?}");
                        // A clear ring around the light, cut out of the label.
                        let cut = well.iter().zip(alpha(&i)).filter(|&(&w, a)| w == 255 && a < 64).count();
                        assert!(cut >= RING_AT_LEAST, "{size} {state:?}: {cut}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_svg_picture_is_the_icon() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/icon.svg");
        let svg = svg();
        if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
            std::fs::write(path, &svg).expect("cannot write docs/icon.svg");
        }
        // Git may have checked it out with Windows' line ends.
        let file = std::fs::read_to_string(path).unwrap_or_default().replace("\r\n", "\n");
        assert!(
            file == svg,
            "docs/icon.svg is not the icon icon.rs draws: UPDATE_SNAPSHOTS=1 cargo test writes it again"
        );
    }

    #[test]
    fn numbers_in_the_picture() {
        assert_eq!(num(28.16), "28.16");
        assert_eq!(num(10.0), "10");
        assert_eq!(num(22.528), "22.53");
        assert_eq!(num(0.001), "0");
        assert_eq!(num(-0.001), "0");
        assert_eq!(hex(INK), "#14171C");
    }
}
