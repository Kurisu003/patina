//! Layer perspective: drag the four corners of a layer's content and the
//! pixels follow with a projective (homography) warp.

use crate::surface::{IRect, Surface, TILE};
use std::sync::Arc;

/// Corners in order top-left, top-right, bottom-right, bottom-left.
pub type Quad = [[f32; 2]; 4];

pub struct PerspEdit {
    pub doc_id: u64,
    pub layer_id: u64,
    /// Content bounds of the layer when the edit started.
    pub src_rect: IRect,
    /// Premultiplied RGBA of `src_rect`, row-major.
    src: Arc<Vec<u8>>,
    pub corners: Quad,
    /// Corner being dragged (0..4) or 4 = moving the whole quad.
    pub drag: Option<(usize, [f32; 2], Quad)>,
    width: u32,
    height: u32,
}

impl PerspEdit {
    /// Start editing; `None` if the layer is empty.
    pub fn new(doc_id: u64, layer_id: u64, surface: &Surface) -> Option<Self> {
        let r = surface.content_bounds()?;
        if r.is_empty() {
            return None;
        }
        let src = Arc::new(surface.read_rect(r));
        let (x0, y0, x1, y1) = (r.x as f32, r.y as f32, r.right() as f32, r.bottom() as f32);
        Some(PerspEdit { doc_id, layer_id, src_rect: r, src, corners: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]], drag: None, width: surface.width, height: surface.height })
    }

    fn start_corners(&self) -> Quad {
        let r = self.src_rect;
        let (x0, y0, x1, y1) = (r.x as f32, r.y as f32, r.right() as f32, r.bottom() as f32);
        [[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
    }

    pub fn reset(&mut self) {
        self.corners = self.start_corners();
    }

    pub fn is_identity(&self) -> bool {
        self.corners == self.start_corners()
    }

    /// Render the warped layer. `block` > 1 draws a fast preview with one
    /// sample per block x block pixels; `clip` limits it to the visible area.
    pub fn render(&self, block: i32, clip: Option<IRect>) -> Surface {
        let mut out = Surface::new(self.width, self.height);
        let Some(inv) = invert(&square_to_quad(&self.corners)) else { return out };
        let q = &self.corners;
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in q {
            x0 = x0.min(p[0]);
            y0 = y0.min(p[1]);
            x1 = x1.max(p[0]);
            y1 = y1.max(p[1]);
        }
        let mut dst = IRect::from_f(x0, y0, x1, y1).inflate(1).intersect(&IRect::new(0, 0, self.width as i32, self.height as i32));
        if let Some(c) = clip {
            dst = dst.intersect(&c.inflate(TILE as i32));
        }
        if dst.is_empty() {
            return out;
        }
        let (sw, sh) = (self.src_rect.w, self.src_rect.h);
        let src: &[u8] = &self.src;
        // supersample where the quad is much smaller than the source
        let shrink = ((sw as f32 * sh as f32) / quad_area(q).max(1.0)).sqrt();
        let n = (shrink.ceil() as i32).clamp(1, 3);
        let kb = block.max(1);
        let sample = |px: f32, py: f32| -> Option<[u32; 4]> {
            let w = inv[6] * px as f64 + inv[7] * py as f64 + inv[8];
            if w <= 1e-9 {
                return None;
            }
            let u = (inv[0] * px as f64 + inv[1] * py as f64 + inv[2]) / w * sw as f64;
            let v = (inv[3] * px as f64 + inv[4] * py as f64 + inv[5]) / w * sh as f64;
            if u <= -0.5 || v <= -0.5 || u >= sw as f64 + 0.5 || v >= sh as f64 + 0.5 {
                return None;
            }
            Some(bilinear(src, sw, sh, u as f32 - 0.5, v as f32 - 0.5))
        };
        out.par_tiles_mut(dst, true, |tile, tr| {
            let c = tr.intersect(&dst);
            if kb > 1 {
                let mut by = c.y - c.y.rem_euclid(kb);
                while by < c.bottom() {
                    let mut bx = c.x - c.x.rem_euclid(kb);
                    while bx < c.right() {
                        if let Some(s) = sample(bx as f32 + kb as f32 / 2.0, by as f32 + kb as f32 / 2.0) {
                            let s = [s[0] as u8, s[1] as u8, s[2] as u8, s[3] as u8];
                            for y in by.max(c.y)..(by + kb).min(c.bottom()) {
                                for x in bx.max(c.x)..(bx + kb).min(c.right()) {
                                    tile.set((x - tr.x) as usize, (y - tr.y) as usize, s);
                                }
                            }
                        }
                        bx += kb;
                    }
                    by += kb;
                }
                return;
            }
            let nn = (n * n) as u32;
            for y in c.y..c.bottom() {
                for x in c.x..c.right() {
                    let mut acc = [0u32; 4];
                    for sy in 0..n {
                        for sx in 0..n {
                            if let Some(s) = sample(x as f32 + (sx as f32 + 0.5) / n as f32, y as f32 + (sy as f32 + 0.5) / n as f32) {
                                for k in 0..4 {
                                    acc[k] += s[k];
                                }
                            }
                        }
                    }
                    if acc[3] != 0 {
                        tile.set((x - tr.x) as usize, (y - tr.y) as usize, acc.map(|a| ((a + nn / 2) / nn) as u8));
                    }
                }
            }
        });
        out.compact();
        out
    }
}

/// Whether the quad is convex and not folded over (all turns the same way).
pub fn is_convex(q: &Quad) -> bool {
    let mut sign = 0.0f32;
    for i in 0..4 {
        let (a, b, c) = (q[i], q[(i + 1) % 4], q[(i + 2) % 4]);
        let cross = (b[0] - a[0]) * (c[1] - b[1]) - (b[1] - a[1]) * (c[0] - b[0]);
        if cross.abs() < 1e-3 {
            return false;
        }
        if sign == 0.0 {
            sign = cross.signum();
        } else if cross.signum() != sign {
            return false;
        }
    }
    true
}

pub fn contains(q: &Quad, p: [f32; 2]) -> bool {
    let mut sign = 0.0f32;
    for i in 0..4 {
        let (a, b) = (q[i], q[(i + 1) % 4]);
        let cross = (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0]);
        if sign == 0.0 {
            sign = cross.signum();
        } else if cross.signum() != sign && cross != 0.0 {
            return false;
        }
    }
    true
}

fn quad_area(q: &Quad) -> f32 {
    let mut a = 0.0;
    for i in 0..4 {
        let (p, n) = (q[i], q[(i + 1) % 4]);
        a += p[0] * n[1] - n[0] * p[1];
    }
    (a / 2.0).abs()
}

/// Homography taking the unit square (0,0),(1,0),(1,1),(0,1) to `q`
/// (Heckbert, "Fundamentals of Texture Mapping"), row-major 3x3.
fn square_to_quad(q: &Quad) -> [f64; 9] {
    let [x0, y0] = q[0].map(|v| v as f64);
    let [x1, y1] = q[1].map(|v| v as f64);
    let [x2, y2] = q[2].map(|v| v as f64);
    let [x3, y3] = q[3].map(|v| v as f64);
    let (sx, sy) = (x0 - x1 + x2 - x3, y0 - y1 + y2 - y3);
    if sx.abs() < 1e-9 && sy.abs() < 1e-9 {
        return [x1 - x0, x3 - x0, x0, y1 - y0, y3 - y0, y0, 0.0, 0.0, 1.0];
    }
    let (dx1, dx2, dy1, dy2) = (x1 - x2, x3 - x2, y1 - y2, y3 - y2);
    let det = dx1 * dy2 - dx2 * dy1;
    let g = (sx * dy2 - dx2 * sy) / det;
    let h = (dx1 * sy - sx * dy1) / det;
    [x1 - x0 + g * x1, x3 - x0 + h * x3, x0, y1 - y0 + g * y1, y3 - y0 + h * y3, y0, g, h, 1.0]
}

fn invert(m: &[f64; 9]) -> Option<[f64; 9]> {
    let [a, b, c, d, e, f, g, h, i] = *m;
    let co = [e * i - f * h, -(d * i - f * g), d * h - e * g];
    let det = a * co[0] + b * co[1] + c * co[2];
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let k = 1.0 / det;
    Some([
        co[0] * k,
        -(b * i - c * h) * k,
        (b * f - c * e) * k,
        co[1] * k,
        (a * i - c * g) * k,
        -(a * f - c * d) * k,
        co[2] * k,
        -(a * h - b * g) * k,
        (a * e - b * d) * k,
    ])
}

/// Bilinear sample of premultiplied RGBA; outside pixels are transparent.
fn bilinear(src: &[u8], w: i32, h: i32, fu: f32, fv: f32) -> [u32; 4] {
    let x0 = fu.floor();
    let y0 = fv.floor();
    let wx = ((fu - x0) * 256.0) as u32;
    let wy = ((fv - y0) * 256.0) as u32;
    let (x0, y0) = (x0 as i32, y0 as i32);
    let px = |x: i32, y: i32| -> [u32; 4] {
        if x < 0 || y < 0 || x >= w || y >= h {
            return [0; 4];
        }
        let i = ((y * w + x) * 4) as usize;
        [src[i] as u32, src[i + 1] as u32, src[i + 2] as u32, src[i + 3] as u32]
    };
    let (a, b, c, d) = (px(x0, y0), px(x0 + 1, y0), px(x0, y0 + 1), px(x0 + 1, y0 + 1));
    let mut o = [0u32; 4];
    for k in 0..4 {
        let top = a[k] * (256 - wx) + b[k] * wx;
        let bot = c[k] * (256 - wx) + d[k] * wx;
        o[k] = (top * (256 - wy) + bot * wy + 32768) >> 16;
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::premul;

    #[test]
    fn homography_maps_corners() {
        let q: Quad = [[10.0, 20.0], [90.0, 5.0], [120.0, 100.0], [0.0, 80.0]];
        let m = square_to_quad(&q);
        for (i, (u, v)) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)].into_iter().enumerate() {
            let w = m[6] * u + m[7] * v + m[8];
            let x = (m[0] * u + m[1] * v + m[2]) / w;
            let y = (m[3] * u + m[4] * v + m[5]) / w;
            assert!((x - q[i][0] as f64).abs() < 1e-6 && (y - q[i][1] as f64).abs() < 1e-6, "corner {i}: {x},{y}");
        }
        let inv = invert(&m).unwrap();
        let w = inv[6] * 120.0 + inv[7] * 100.0 + inv[8];
        assert!(((inv[0] * 120.0 + inv[1] * 100.0 + inv[2]) / w - 1.0).abs() < 1e-6);
    }

    #[test]
    fn identity_keeps_pixels_and_warp_moves_them() {
        let mut s = Surface::new(300, 300);
        // opaque red square 100..200 with a blue top-left pixel
        let r = IRect::new(100, 100, 100, 100);
        let mut data = vec![0u8; 100 * 100 * 4];
        for p in data.chunks_exact_mut(4) {
            p.copy_from_slice(&premul([255, 0, 0, 255]));
        }
        data[..4].copy_from_slice(&[0, 0, 255, 255]);
        s.write_rect(r, &data);
        let mut pe = PerspEdit::new(1, 1, &s).unwrap();
        assert!(pe.is_identity());
        let same = pe.render(1, None);
        assert_eq!(same.read_rect(s.bounds()), s.read_rect(s.bounds()));
        // pull the top edge inwards: a trapezoid
        pe.corners[0] = [140.0, 100.0];
        pe.corners[1] = [160.0, 100.0];
        assert!(is_convex(&pe.corners));
        let out = pe.render(1, None);
        assert_eq!(out.get_pixel(110, 101)[3], 0, "outside the trapezoid at the top");
        assert_eq!(out.get_pixel(150, 101), premul([255, 0, 0, 255]));
        assert_eq!(out.get_pixel(105, 195), premul([255, 0, 0, 255]), "bottom stays full width");
        // a folded quad is rejected
        let mut bad = pe.corners;
        bad.swap(0, 1);
        assert!(!is_convex(&bad));
    }
}
