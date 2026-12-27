//! A bounded, browser-independent vision overview. It always describes the
//! same immutable revision as the returned coordinates. No remote image URLs.
use super::agent::{control, rotate, Point};
use super::{Item, Kind};
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{ImageEncoder, ImageReader, Rgb, RgbImage, RgbaImage};
use std::io::Cursor;

pub(super) struct View {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub png: Vec<u8>,
}

type Color = Rgb<u8>;
const PAPER: Color = Rgb([250, 250, 248]);
const INK: Color = Rgb([35, 38, 52]);

fn color(s: &str) -> Color {
    let n = u32::from_str_radix(s.trim_start_matches('#'), 16).unwrap_or(0x232634);
    Rgb([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

fn mix(a: Color, b: Color, weight: f64) -> Color {
    Rgb(std::array::from_fn(|i| {
        (a[i] as f64 * (1.0 - weight) + b[i] as f64 * weight).round() as u8
    }))
}

fn decode(src: &str) -> Option<RgbaImage> {
    let data = STANDARD.decode(src.split_once(',')?.1).ok()?;
    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 << 20);
    reader.limits(limits);
    Some(reader.decode().ok()?.into_rgba8())
}

struct Canvas {
    bitmap: RgbImage,
    x: f64,
    y: f64,
    scale: f64,
    remaining: usize,
}

pub(super) fn render(items: &[Item]) -> Result<View> {
    let mut x = f64::INFINITY;
    let mut y = f64::INFINITY;
    let mut right = f64::NEG_INFINITY;
    let mut bottom = f64::NEG_INFINITY;
    for s in items {
        let extra = if s.route == "curve" { 90.0 } else { 0.0 };
        let pad = 30.0 + s.size / 2.0 + extra;
        for (u, v) in [(0.0, 0.0), (0.0, 1.0), (1.0, 0.0), (1.0, 1.0)] {
            let (a, b) = s.point(u, v);
            x = x.min(a - pad);
            y = y.min(b - pad);
            right = right.max(a + pad);
            bottom = bottom.max(b + pad);
        }
    }
    if items.is_empty() {
        (x, y, right, bottom) = (0.0, 0.0, 640.0, 400.0);
    }
    let scale = (1152.0 / (right - x)).min(896.0 / (bottom - y)).min(3.0);
    let width = ((right - x) * scale).ceil().max(1.0) as u32;
    let height = ((bottom - y) * scale).ceil().max(1.0) as u32;
    let mut canvas = Canvas {
        bitmap: RgbImage::from_pixel(width, height, PAPER),
        x,
        y,
        scale,
        remaining: 40_000_000,
    };
    for s in items {
        canvas.draw(s)?;
    }
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png).write_image(
        canvas.bitmap.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgb8,
    )?;
    Ok(View { x, y, w: width as f64 / scale, h: height as f64 / scale, png })
}

impl Canvas {
    fn screen(&self, (x, y): Point) -> Point {
        ((x - self.x) * self.scale, (y - self.y) * self.scale)
    }

    // Charge candidates before rasterizing to bound work even for thousands
    // of overlapping full-canvas objects or hostile imported point sets.
    fn pixels(
        &mut self,
        a: Point,
        b: Point,
        mut paint: impl FnMut(f64, f64, &mut Color),
    ) -> Result<()> {
        let x = a.0.floor() as u32;
        let y = a.1.floor() as u32;
        let right = (b.0.ceil() as u32).min(self.bitmap.width());
        let bottom = (b.1.ceil() as u32).min(self.bitmap.height());
        let cost = right.saturating_sub(x) as usize * bottom.saturating_sub(y) as usize;
        ensure!(cost <= self.remaining, "Tab too complex to render, use snapshot");
        self.remaining -= cost;
        for j in y..bottom {
            for i in x..right {
                paint(i as f64 + 0.5, j as f64 + 0.5, self.bitmap.get_pixel_mut(i, j));
            }
        }
        Ok(())
    }

    fn line(&mut self, a: Point, b: Point, width: f64, ink: Color) -> Result<()> {
        let (x, y) = self.screen(a);
        let (u, v) = self.screen(b);
        let dx = u - x;
        let dy = v - y;
        let d = (dx * dx + dy * dy).max(0.001);
        let r = (width * self.scale / 2.0).max(0.8);
        self.pixels(
            (x.min(u) - r, y.min(v) - r),
            (x.max(u) + r, y.max(v) + r),
            |px, py, pixel| {
                let t = (((px - x) * dx + (py - y) * dy) / d).clamp(0.0, 1.0);
                if (px - x - dx * t).hypot(py - y - dy * t) <= r {
                    *pixel = ink;
                }
            },
        )
    }

    fn connector(&mut self, s: &Item, ink: Color) -> Result<()> {
        let a = s.point(s.p[0][0], s.p[0][1]);
        let b = s.point(s.p[1][0], s.p[1][1]);
        let mut prev = a;
        let mut mid = s.center();
        if s.route == "curve" {
            let c = control(a, b);
            for i in 1..32 {
                let t = i as f64 / 32.0;
                let u = 1.0 - t;
                let q = (
                    u * u * a.0 + 2.0 * u * t * c.0 + t * t * b.0,
                    u * u * a.1 + 2.0 * u * t * c.1 + t * t * b.1,
                );
                self.line(prev, q, s.size, ink)?;
                if i == 16 {
                    mid = q;
                }
                prev = q;
            }
        } else if s.route == "elbow" && a.0 != b.0 && a.1 != b.1 {
            let (p, q) = if (a.0 - b.0).abs() >= (a.1 - b.1).abs() {
                ((mid.0, a.1), (mid.0, b.1))
            } else {
                ((a.0, mid.1), (b.0, mid.1))
            };
            self.line(a, p, s.size, ink)?;
            self.line(p, q, s.size, ink)?;
            prev = q;
        }
        self.line(prev, b, s.size, ink)?;
        if matches!(s.kind, Kind::Arrow) {
            let theta = (b.1 - prev.1).atan2(b.0 - prev.0);
            let len = (10.0 + s.size * 3.0).min((b.0 - a.0).hypot(b.1 - a.1) * 0.35);
            for angle in [theta - 0.54, theta + 0.54] {
                let tip = (b.0 - len * angle.cos(), b.1 - len * angle.sin());
                self.line(b, tip, s.size, ink)?;
            }
        }
        if !s.text.is_empty() {
            let width = (s.text.chars().count() as f64 * 13.0).clamp(50.0, 240.0);
            let (x, y) = self.screen(mid);
            let w = width * self.scale / 2.0;
            let h = 13.0 * self.scale;
            self.pixels((x - w, y - h), (x + w, y + h), |_, _, p| *p = PAPER)?;
            self.label(s, mid, (width, 26.0), INK)?;
        }
        Ok(())
    }

    fn draw(&mut self, s: &Item) -> Result<()> {
        let ink = color(&s.color);
        match s.kind {
            Kind::Arrow | Kind::Line => return self.connector(s, ink),
            Kind::Ink | Kind::Marker | Kind::Calligraphy => {
                let mut last = s.point(s.p[0][0], s.p[0][1]);
                for &[u, v, pressure] in &s.p {
                    let q = s.point(u, v);
                    if matches!(s.kind, Kind::Marker) {
                        self.line(last, q, s.size, mix(PAPER, ink, 0.36))?;
                    } else {
                        self.line(last, q, s.size * (0.3 + pressure), ink)?;
                    }
                    last = q;
                }
                return Ok(());
            }
            Kind::Text => return self.label(s, s.center(), (s.w, s.h), ink),
            _ => {}
        }
        let img = if matches!(s.kind, Kind::Image) { decode(&s.src) } else { None };
        let center = self.screen(s.center());
        let (w, h) = (s.w * self.scale / 2.0, s.h * self.scale / 2.0);
        let (sin, cos) = s.r.sin_cos();
        let dx = cos.abs() * w + sin.abs() * h;
        let dy = sin.abs() * w + cos.abs() * h;
        let fill = if s.fill.is_empty() { PAPER } else { color(&s.fill) };
        let edge = (s.size * self.scale).max(1.5);
        self.pixels(
            (center.0 - dx, center.1 - dy),
            (center.0 + dx, center.1 + dy),
            |x, y, pixel| {
                let u = ((x - center.0) * cos + (y - center.1) * sin) / w;
                let v = ((y - center.1) * cos - (x - center.0) * sin) / h;
                let d = match s.kind {
                    Kind::Diamond => u.abs() + v.abs(),
                    Kind::Ellipse => u.hypot(v),
                    _ => u.abs().max(v.abs()),
                };
                if d > 1.0 {
                    return;
                }
                if let Some(image) = &img {
                    let col = ((u + 1.0) * 0.5 * image.width() as f64) as u32;
                    let row = ((v + 1.0) * 0.5 * image.height() as f64) as u32;
                    if let Some(p) = image.get_pixel_checked(col, row) {
                        *pixel = mix(*pixel, Rgb([p[0], p[1], p[2]]), p[3] as f64 / 255.0);
                    }
                } else if matches!(s.kind, Kind::Note) {
                    *pixel = fill;
                } else if (1.0 - d) * w.min(h) < edge {
                    *pixel = ink;
                } else if s.hatch {
                    *pixel = mix(fill, ink, if (x + y) % 10.0 < 2.0 { 0.35 } else { 0.08 });
                } else if !s.fill.is_empty() {
                    *pixel = fill;
                }
            },
        )?;
        let dark = fill.0.iter().map(|v| *v as u32).sum::<u32>() < 350;
        self.label(s, s.center(), (s.w * 0.85, s.h * 0.77), if dark { PAPER } else { INK })
    }

    fn label(&mut self, s: &Item, center: Point, size: Point, ink: Color) -> Result<()> {
        let text = if matches!(s.kind, Kind::Sketch) { &s.art } else { &s.text };
        if text.is_empty() {
            return Ok(());
        }
        let font = if matches!(s.kind, Kind::Note | Kind::Text) { s.size } else { 22.0 };
        let columns = ((size.0 / (font * 0.62)) as usize).max(1);
        let mut lines: Vec<Vec<char>> = Vec::new();
        for line in text.lines().take(64) {
            let chars: Vec<_> = line.chars().take(512).collect();
            lines.extend(chars.chunks(columns).map(|s| s.to_vec()));
        }
        if lines.is_empty() {
            return Ok(());
        }
        let longest = lines.iter().map(Vec::len).max().unwrap_or(1) as f64;
        let unit = (font / 10.0).min(size.0 / (6.0 * longest)).min(size.1 / (10 * lines.len()) as f64);
        let height = unit * (lines.len() * 10 - 3) as f64;
        let align = |key: &str, room: f64| match key {
            "top" | "left" => 0.0,
            "bottom" | "right" => room,
            _ => room / 2.0,
        };
        let y = center.1 - size.1 / 2.0 + align(&s.vertical_align, size.1 - height);
        let radius = (unit * self.scale * 0.52).max(0.45);
        for (row, line) in lines.iter().enumerate() {
            let width = unit * (line.len() * 6 - 1) as f64;
            let x = center.0 - size.0 / 2.0 + align(&s.text_align, size.0 - width);
            for (col, &ch) in line.iter().enumerate() {
                for (j, bits) in glyph(ch).iter().enumerate() {
                    for i in 0..5 {
                        if bits & (16 >> i) == 0 {
                            continue;
                        }
                        let a = x + (col * 6 + i) as f64 * unit;
                        let b = y + (row * 10 + j) as f64 * unit;
                        let (u, v) = self.screen(rotate((a, b), center, s.r));
                        self.pixels(
                            (u - radius, v - radius),
                            (u + radius, v + radius),
                            |_, _, p| *p = ink,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }
}

// Five bits per row. Keep the headless renderer independent of system fonts.
fn glyph(c: char) -> [u8; 7] {
    match c.to_ascii_uppercase() {
        'A' => [14, 17, 17, 31, 17, 17, 17],
        'B' => [30, 17, 17, 30, 17, 17, 30],
        'C' => [14, 17, 16, 16, 16, 17, 14],
        'D' => [30, 17, 17, 17, 17, 17, 30],
        'E' => [31, 16, 16, 30, 16, 16, 31],
        'F' => [31, 16, 16, 30, 16, 16, 16],
        'G' => [14, 17, 16, 23, 17, 17, 14],
        'H' => [17, 17, 17, 31, 17, 17, 17],
        'I' => [14, 4, 4, 4, 4, 4, 14],
        'J' => [7, 2, 2, 2, 18, 18, 12],
        'K' => [17, 18, 20, 24, 20, 18, 17],
        'L' => [16, 16, 16, 16, 16, 16, 31],
        'M' => [17, 27, 21, 21, 17, 17, 17],
        'N' => [17, 25, 25, 21, 19, 19, 17],
        'O' => [14, 17, 17, 17, 17, 17, 14],
        'P' => [30, 17, 17, 30, 16, 16, 16],
        'Q' => [14, 17, 17, 17, 21, 18, 13],
        'R' => [30, 17, 17, 30, 20, 18, 17],
        'S' => [15, 16, 16, 14, 1, 1, 30],
        'T' => [31, 4, 4, 4, 4, 4, 4],
        'U' => [17, 17, 17, 17, 17, 17, 14],
        'V' => [17, 17, 17, 17, 17, 10, 4],
        'W' => [17, 17, 17, 21, 21, 21, 10],
        'X' => [17, 17, 10, 4, 10, 17, 17],
        'Y' => [17, 17, 10, 4, 4, 4, 4],
        'Z' => [31, 1, 2, 4, 8, 16, 31],
        '0' => [14, 17, 19, 21, 25, 17, 14],
        '1' => [4, 12, 4, 4, 4, 4, 14],
        '2' => [14, 17, 1, 2, 4, 8, 31],
        '3' => [30, 1, 1, 14, 1, 1, 30],
        '4' => [2, 6, 10, 18, 31, 2, 2],
        '5' => [31, 16, 16, 30, 1, 1, 30],
        '6' => [14, 16, 16, 30, 17, 17, 14],
        '7' => [31, 1, 2, 4, 8, 8, 8],
        '8' => [14, 17, 17, 14, 17, 17, 14],
        '9' => [14, 17, 17, 15, 1, 1, 14],
        ' ' => [0; 7],
        '.' => [0, 0, 0, 0, 0, 0, 4],
        '?' => [14, 17, 1, 2, 4, 0, 4],
        '!' => [4, 4, 4, 4, 4, 0, 4],
        '-' => [0, 0, 0, 31, 0, 0, 0],
        '/' => [1, 2, 2, 4, 8, 8, 16],
        ':' => [0, 0, 4, 0, 4, 0, 0],
        _ => [31, 17, 17, 17, 17, 17, 31],
    }
}
