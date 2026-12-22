#![allow(dead_code)]
use std::{hint::black_box, time::Instant};
pub mod video_color { include!(concat!(env!("OUT_DIR"), "/video_color.rs")); }
pub mod color_rows {
    include!(concat!(env!("OUT_DIR"), "/color_rows.rs"));
    pub fn fwd_base(b: &[u8], y: &mut [u8], u: &mut [u8], v: &mut [u8], c: &ForwardRowCoeffs) { bgra_row_to_ycbcr_impl(b, y, u, v, c) }
    pub fn inv_base(y: &[u8], u: &[u8], v: &[u8], b: &mut [u8], c: &InverseRowCoeffs) { i420_row_to_bgra_impl(y, u, v, b, c) }
    #[target_feature(enable = "sse4.1")]
    pub unsafe fn fwd_sse41(b: &[u8], y: &mut [u8], u: &mut [u8], v: &mut [u8], c: &ForwardRowCoeffs) { bgra_row_to_ycbcr_impl(b, y, u, v, c) }
    #[target_feature(enable = "sse4.1")]
    pub unsafe fn inv_sse41(y: &[u8], u: &[u8], v: &[u8], b: &mut [u8], c: &InverseRowCoeffs) { i420_row_to_bgra_impl(y, u, v, b, c) }
}
use color_rows::*;
use video_color::*;
const W: usize = 3840;
const H: usize = 1980;
fn med(name: &str, mut f: impl FnMut()) {
    let mut t: Vec<f64> = (0..15).map(|_| { let s = Instant::now(); f(); s.elapsed().as_secs_f64() * 1e3 }).collect();
    t.sort_by(f64::total_cmp);
    println!("{name:<28} median {:8.2} ms  max {:8.2} ms", t[7], t[14]);
}
fn fwd41(a: &[u8], b: &mut [u8], c: &mut [u8], d: &mut [u8], e: &ForwardRowCoeffs) { unsafe { fwd_sse41(a, b, c, d, e) } }
fn inv41(a: &[u8], b: &[u8], c: &[u8], d: &mut [u8], e: &InverseRowCoeffs) { unsafe { inv_sse41(a, b, c, d, e) } }
fn main() {
    let p = VideoColorProfile::SRGB_BT709_FULL;
    println!("{W}x{H} avx2={}", std::arch::is_x86_feature_detected!("avx2"));
    let mut s = 1u32;
    let src: Vec<u8> = (0..W * H * 4).map(|_| { s ^= s << 13; s ^= s >> 17; s ^= s << 5; s as u8 }).collect();
    let (cw, ch) = (W / 2, H / 2);
    let (mut y, mut u, mut v) = (vec![0u8; W * H], vec![0u8; cw * ch], vec![0u8; cw * ch]);
    med("forward old", || {
        for cy in 0..ch { for cx in 0..cw {
            let (mut a, mut b, mut n) = (0u16, 0u16, 0u16);
            for dy in 0..2 { let yy = cy * 2 + dy; if yy >= H { continue } for dx in 0..2 { let x = cx * 2 + dx; if x >= W { continue }
                let o = yy * W * 4 + x * 4;
                let c = rgb_to_ycbcr_8bit(apple_bgra_to_rgb8([src[o], src[o + 1], src[o + 2], src[o + 3]]), p);
                y[yy * W + x] = c.y; a += u16::from(c.cb); b += u16::from(c.cr); n += 1; } }
            u[cy * cw + cx] = ((a + n / 2) / n) as u8; v[cy * cw + cx] = ((b + n / 2) / n) as u8;
        } }
        black_box((&y, &u, &v));
    });
    let c = forward_row_coeffs(p);
    let mut t = vec![0u8; W * 4];
    type F = fn(&[u8], &mut [u8], &mut [u8], &mut [u8], &ForwardRowCoeffs);
    for (name, f) in [("forward new (dispatch)", bgra_row_to_ycbcr as F), ("forward new sse4.1", fwd41 as F), ("forward new baseline", fwd_base as F)] {
        med(name, || {
            let (a, b) = t.split_at_mut(W * 2); let (a0, a1) = a.split_at_mut(W); let (b0, b1) = b.split_at_mut(W);
            for cy in 0..ch {
                f(&src[cy * 2 * W * 4..][..W * 4], &mut y[cy * 2 * W..][..W], a0, b0, &c);
                f(&src[(cy * 2 + 1) * W * 4..][..W * 4], &mut y[(cy * 2 + 1) * W..][..W], a1, b1, &c);
                average_chroma_rows(a0, a1, &mut u[cy * cw..][..cw]);
                average_chroma_rows(b0, b1, &mut v[cy * cw..][..cw]);
            }
            black_box((&y, &u, &v));
        });
    }
    let mut out = vec![0u8; W * H * 4];
    med("inverse old", || {
        for py in 0..H { for x in 0..W {
            let c = ycbcr_to_rgb_8bit(YCbCr8 { y: y[py * W + x], cb: u[py / 2 * cw + x / 2], cr: v[py / 2 * cw + x / 2] }, p);
            let o = (py * W + x) * 4; out[o] = c.b; out[o + 1] = c.g; out[o + 2] = c.r; out[o + 3] = 255;
        } }
        black_box(&out);
    });
    let c = inverse_row_coeffs(p);
    type G = fn(&[u8], &[u8], &[u8], &mut [u8], &InverseRowCoeffs);
    for (name, f) in [("inverse new (dispatch)", i420_row_to_bgra as G), ("inverse new sse4.1", inv41 as G), ("inverse new baseline", inv_base as G)] {
        med(name, || {
            for (py, o) in out.chunks_exact_mut(W * 4).enumerate() { f(&y[py * W..][..W], &u[py / 2 * cw..][..cw], &v[py / 2 * cw..][..cw], o, &c); }
            black_box(&out);
        });
    }
}
