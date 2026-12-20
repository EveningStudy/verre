use verre_proto::rpc::BadgeTone;

#[cfg(any(target_os = "windows", test))]
pub(crate) const WINDOWS_BADGE_SIZE: usize = 32;

#[cfg(any(target_os = "windows", test))]
const WINDOWS_OVERLAY_BADGE_PX: f32 = 25.0;

#[cfg(any(target_os = "windows", test))]
const WINDOWS_OVERLAY_TOP_RIGHT_MARGIN_PX: f32 = 1.0;

#[cfg(any(target_os = "macos", test))]
pub(crate) const MACOS_BADGE_SIZE: usize = 128;

const SUPERSAMPLE: usize = 4;

struct Palette {
    fill_top: [f32; 3],
    fill_bot: [f32; 3],
    sheen: [f32; 3],
    rim_top: [f32; 3],
    rim_bot: [f32; 3],
    shadow: [f32; 3],
    ink: [f32; 3],
}

fn palette(tone: BadgeTone) -> Palette {
    match tone {
        BadgeTone::Attention => Palette {
            fill_top: [22.0, 56.0, 94.0],
            fill_bot: [8.0, 22.0, 41.0],
            sheen: [168.0, 230.0, 255.0],
            rim_top: [162.0, 228.0, 252.0],
            rim_bot: [77.0, 169.0, 224.0],
            shadow: [4.0, 12.0, 24.0],
            ink: [244.0, 251.0, 255.0],
        },
        BadgeTone::Input => Palette {
            fill_top: [68.0, 46.0, 18.0],
            fill_bot: [29.0, 18.0, 7.0],
            sheen: [255.0, 227.0, 168.0],
            rim_top: [252.0, 224.0, 156.0],
            rim_bot: [224.0, 145.0, 50.0],
            shadow: [18.0, 10.0, 2.0],
            ink: [255.0, 251.0, 242.0],
        },
    }
}

/// Renders an antialiased, 4x4 supersampled glass squircle badge in straight RGBA8.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn render_badge_rgba(size: usize, count: u32, tone: BadgeTone) -> Option<Vec<u8>> {
    render_badge_rgba_in_rect(size, 0.0, 0.0, size as f32, count, tone)
}

/// Renders a compact Windows taskbar overlay badge tucked into the top-right of the 32x32 slot.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn render_windows_badge_rgba(count: u32, tone: BadgeTone) -> Option<Vec<u8>> {
    let x0 =
        WINDOWS_BADGE_SIZE as f32 - WINDOWS_OVERLAY_BADGE_PX - WINDOWS_OVERLAY_TOP_RIGHT_MARGIN_PX;
    let y0 = WINDOWS_OVERLAY_TOP_RIGHT_MARGIN_PX;
    render_badge_rgba_in_rect(
        WINDOWS_BADGE_SIZE,
        x0,
        y0,
        WINDOWS_OVERLAY_BADGE_PX,
        count,
        tone,
    )
}

fn render_badge_rgba_in_rect(
    canvas_size: usize,
    rect_x: f32,
    rect_y: f32,
    rect_size: f32,
    count: u32,
    tone: BadgeTone,
) -> Option<Vec<u8>> {
    if count == 0 || canvas_size == 0 || rect_size <= 0.0 {
        return None;
    }
    let pal = palette(tone);
    let double = count > 9;
    let (rx, ry, exponent) = if double {
        (0.93_f32, 0.85_f32, 3.6_f32)
    } else {
        (0.88_f32, 0.88_f32, 3.2_f32)
    };
    let rim_width = 0.105_f32;
    let shadow_spread = 0.10_f32;
    let inv_rect = 2.0 / rect_size;
    let inv_samples = 1.0 / (SUPERSAMPLE * SUPERSAMPLE) as f32;
    let mut rgba = vec![0u8; canvas_size * canvas_size * 4];

    for py in 0..canvas_size {
        for px in 0..canvas_size {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            for sy in 0..SUPERSAMPLE {
                let fy = py as f32 + (sy as f32 + 0.5) / SUPERSAMPLE as f32;
                let v = (fy - rect_y) * inv_rect - 1.0;
                for sx in 0..SUPERSAMPLE {
                    let fx = px as f32 + (sx as f32 + 0.5) / SUPERSAMPLE as f32;
                    let u = (fx - rect_x) * inv_rect - 1.0;
                    let (r, g, b, a) = sample_badge(
                        u,
                        v,
                        count,
                        rx,
                        ry,
                        exponent,
                        rim_width,
                        shadow_spread,
                        &pal,
                    );
                    // Premultiplied accumulation prevents dark fringing at transparent edges.
                    acc_r += r * a;
                    acc_g += g * a;
                    acc_b += b * a;
                    acc_a += a;
                }
            }

            let out_a = (acc_a * inv_samples).clamp(0.0, 1.0);
            let idx = (py * canvas_size + px) * 4;
            if out_a > 1e-5 {
                let inv_a = inv_samples / out_a;
                rgba[idx] = (acc_r * inv_a).clamp(0.0, 255.0).round() as u8;
                rgba[idx + 1] = (acc_g * inv_a).clamp(0.0, 255.0).round() as u8;
                rgba[idx + 2] = (acc_b * inv_a).clamp(0.0, 255.0).round() as u8;
                rgba[idx + 3] = (out_a * 255.0).clamp(0.0, 255.0).round() as u8;
            }
        }
    }
    Some(rgba)
}

#[allow(clippy::too_many_arguments)]
fn sample_badge(
    u: f32,
    v: f32,
    count: u32,
    rx: f32,
    ry: f32,
    exponent: f32,
    rim_width: f32,
    shadow_spread: f32,
    pal: &Palette,
) -> (f32, f32, f32, f32) {
    let d = sd_superellipse(u, v, rx, ry, exponent);
    if d > shadow_spread + 0.04 {
        return (0.0, 0.0, 0.0, 0.0);
    }

    // Grounding drop shadow outside the silhouette so the badge reads cleanly on light & dark bars.
    let d_shadow = sd_superellipse(u, v - 0.035, rx, ry, exponent);
    let mut r = 0.0_f32;
    let mut g = 0.0_f32;
    let mut b = 0.0_f32;
    let mut a = 0.0_f32;

    if d_shadow < shadow_spread {
        let t = (1.0 - (d_shadow.max(0.0) / shadow_spread)).clamp(0.0, 1.0);
        let sa = t * t * 0.52;
        r = pal.shadow[0];
        g = pal.shadow[1];
        b = pal.shadow[2];
        a = sa;
    }

    let edge_aa = 0.025_f32;
    let body_cov = smoothstep(edge_aa, -edge_aa, d);
    if body_cov > 0.0 {
        let grad_t = ((v + ry) / (2.0 * ry)).clamp(0.0, 1.0);
        let mut br = lerp(pal.fill_top[0], pal.fill_bot[0], grad_t);
        let mut bg = lerp(pal.fill_top[1], pal.fill_bot[1], grad_t);
        let mut bb = lerp(pal.fill_top[2], pal.fill_bot[2], grad_t);

        // Soft top glass specular sheen.
        let sheen_y = ((0.18 - v) / (ry + 0.18)).clamp(0.0, 1.0);
        let sheen_x = (1.0 - (u / rx).powi(2)).clamp(0.0, 1.0);
        let sheen = sheen_y * sheen_y * sheen_x * 0.18;
        br = lerp(br, pal.sheen[0], sheen);
        bg = lerp(bg, pal.sheen[1], sheen);
        bb = lerp(bb, pal.sheen[2], sheen);

        // Subtle inner bevel darkening right inside the luminous rim.
        let inner_ring =
            smoothstep(-rim_width - 0.08, -rim_width - 0.01, d) * smoothstep(0.0, -rim_width, d);
        br *= 1.0 - inner_ring * 0.22;
        bg *= 1.0 - inner_ring * 0.22;
        bb *= 1.0 - inner_ring * 0.22;

        // Luminous glass rim.
        let rim_cov = smoothstep(-rim_width - 0.02, -rim_width + 0.02, d);
        if rim_cov > 0.0 {
            let rr = lerp(pal.rim_top[0], pal.rim_bot[0], grad_t);
            let rg = lerp(pal.rim_top[1], pal.rim_bot[1], grad_t);
            let rb = lerp(pal.rim_top[2], pal.rim_bot[2], grad_t);
            br = lerp(br, rr, rim_cov);
            bg = lerp(bg, rg, rim_cov);
            bb = lerp(bb, rb, rim_cov);
        }

        // Crisp geometric SDF numeral + subtle contact shadow.
        let glyph_d = label_sdf(u, v, count);
        let glyph_shadow_d = label_sdf(u, v - 0.05, count);
        let gs = smoothstep(0.06, -0.02, glyph_shadow_d) * 0.42;
        br = lerp(br, pal.shadow[0], gs);
        bg = lerp(bg, pal.shadow[1], gs);
        bb = lerp(bb, pal.shadow[2], gs);

        let g_cov = smoothstep(0.028, -0.028, glyph_d);
        br = lerp(br, pal.ink[0], g_cov);
        bg = lerp(bg, pal.ink[1], g_cov);
        bb = lerp(bb, pal.ink[2], g_cov);

        // Composite opaque badge body over outer drop shadow.
        let out_a = body_cov + a * (1.0 - body_cov);
        if out_a > 1e-6 {
            r = (br * body_cov + r * a * (1.0 - body_cov)) / out_a;
            g = (bg * body_cov + g * a * (1.0 - body_cov)) / out_a;
            b = (bb * body_cov + b * a * (1.0 - body_cov)) / out_a;
            a = out_a;
        }
    }

    (r, g, b, a)
}

/// First-order Euclidean signed distance to the superellipse `(|u|/rx)^p + (|v|/ry)^p = 1`.
fn sd_superellipse(u: f32, v: f32, rx: f32, ry: f32, p: f32) -> f32 {
    let ax = u.abs();
    let ay = v.abs();
    if ax < 1e-6 && ay < 1e-6 {
        return -rx.min(ry);
    }
    let ux = ax / rx;
    let uy = ay / ry;
    let f = ux.powf(p) + uy.powf(p);
    let inv_p = 1.0 / p;
    let f_pow = f.powf(inv_p);
    let gx = ux.powf(p - 1.0) / rx;
    let gy = uy.powf(p - 1.0) / ry;
    let grad = (f_pow / f) * (gx * gx + gy * gy).sqrt();
    if grad < 1e-6 {
        return -rx.min(ry);
    }
    (f_pow - 1.0) / grad
}

fn label_sdf(u: f32, v: f32, count: u32) -> f32 {
    if count > 9 {
        // Balanced optical centering so "9+" breathes inside the squircle on both sides.
        let scale_x = 0.34_f32;
        let scale_y = 0.43_f32;
        let d9 = glyph_sdf('9', (u + 0.27) / scale_x, (v - 0.01) / scale_y) * scale_x;
        let dp = glyph_sdf('+', (u - 0.30) / scale_x, (v - 0.01) / scale_y) * scale_x;
        d9.min(dp) - 0.066
    } else {
        let ch = char::from_digit(count, 10).unwrap_or('9');
        let scale = 0.49_f32;
        // Optical x-nudge for '1' so the vertical stem centers visually.
        let x_offset = if ch == '1' { -0.02 } else { 0.0 };
        glyph_sdf(ch, (u - x_offset) / scale, (v - 0.01) / scale) * scale - 0.086
    }
}

/// Centerline distance in normalized glyph space `[-1, 1] x [-1, 1]` (y increases downward).
fn glyph_sdf(ch: char, x: f32, y: f32) -> f32 {
    use std::f32::consts::PI;
    let p = (x, y);
    match ch {
        '1' => {
            let stem = sd_segment(p, (0.04, -0.80), (0.04, 0.78));
            let flag = sd_segment(p, (-0.30, -0.48), (0.04, -0.80));
            let base = sd_segment(p, (-0.36, 0.78), (0.40, 0.78));
            stem.min(flag).min(base)
        }
        '2' => {
            let arch = sd_circle_arc(p, (0.0, -0.36), 0.44, -PI * 0.92, PI * 0.16);
            let diag = sd_segment(p, (0.39, -0.14), (-0.44, 0.78));
            let base = sd_segment(p, (-0.44, 0.78), (0.46, 0.78));
            arch.min(diag).min(base)
        }
        '3' => {
            let top = sd_circle_arc(p, (-0.02, -0.40), 0.39, -PI * 0.86, PI * 0.50);
            let bot = sd_circle_arc(p, (-0.02, 0.36), 0.43, -PI * 0.50, PI * 0.86);
            let mid = sd_segment(p, (-0.10, -0.02), (0.02, -0.02));
            top.min(bot).min(mid)
        }
        '4' => {
            let diag = sd_segment(p, (0.18, -0.80), (-0.48, 0.24));
            let bar = sd_segment(p, (-0.48, 0.24), (0.48, 0.24));
            let stem = sd_segment(p, (0.18, -0.80), (0.18, 0.78));
            diag.min(bar).min(stem)
        }
        '5' => {
            let top = sd_segment(p, (0.38, -0.78), (-0.34, -0.78));
            let stem = sd_segment(p, (-0.34, -0.78), (-0.38, -0.10));
            let waist = sd_segment(p, (-0.38, -0.10), (-0.02, -0.14));
            let bowl = sd_circle_arc(p, (-0.02, 0.32), 0.46, -PI * 0.52, PI * 0.82);
            top.min(stem).min(waist).min(bowl)
        }
        '6' => {
            let loop_d = sd_circle(p, (0.0, 0.34), 0.43);
            let spine = sd_circle_arc(p, (0.75, 0.34), 1.18, -PI, -PI * 0.63);
            loop_d.min(spine)
        }
        '7' => {
            let top = sd_segment(p, (-0.44, -0.78), (0.44, -0.78));
            let diag = sd_segment(p, (0.44, -0.78), (-0.12, 0.78));
            top.min(diag)
        }
        '8' => {
            let top = sd_circle(p, (0.0, -0.42), 0.38);
            let bot = sd_circle(p, (0.0, 0.36), 0.44);
            top.min(bot)
        }
        '9' => glyph_sdf('6', -x, -y),
        '+' => {
            let h = sd_segment(p, (-0.38, 0.0), (0.38, 0.0));
            let v = sd_segment(p, (0.0, -0.38), (0.0, 0.38));
            h.min(v)
        }
        _ => 10.0,
    }
}

fn sd_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let pax = p.0 - a.0;
    let pay = p.1 - a.1;
    let bax = b.0 - a.0;
    let bay = b.1 - a.1;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-8 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

fn sd_circle(p: (f32, f32), c: (f32, f32), r: f32) -> f32 {
    let dx = p.0 - c.0;
    let dy = p.1 - c.1;
    ((dx * dx + dy * dy).sqrt() - r).abs()
}

/// Exact distance to a circular arc spanning angles `[start, end]` (`start <= end`, radians).
fn sd_circle_arc(p: (f32, f32), c: (f32, f32), r: f32, start: f32, end: f32) -> f32 {
    use std::f32::consts::TAU;
    let dx = p.0 - c.0;
    let dy = p.1 - c.1;
    let angle = dy.atan2(dx);
    let mid = 0.5 * (start + end);
    let half = 0.5 * (end - start);
    let mut delta = (angle - mid) % TAU;
    if delta > std::f32::consts::PI {
        delta -= TAU;
    } else if delta < -std::f32::consts::PI {
        delta += TAU;
    }
    if delta.abs() <= half {
        ((dx * dx + dy * dy).sqrt() - r).abs()
    } else {
        let e0 = (c.0 + r * start.cos(), c.1 + r * start.sin());
        let e1 = (c.0 + r * end.cos(), c.1 + r * end.sin());
        let d0 = ((p.0 - e0.0).powi(2) + (p.1 - e0.1).powi(2)).sqrt();
        let d1 = ((p.0 - e1.0).powi(2) + (p.1 - e1.1).powi(2)).sqrt();
        d0.min(d1)
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_distinct_tones_counts_and_transparent_corners() {
        assert!(render_windows_badge_rgba(0, BadgeTone::Attention).is_none());
        let att_1 = render_windows_badge_rgba(1, BadgeTone::Attention).unwrap();
        let inp_1 = render_windows_badge_rgba(1, BadgeTone::Input).unwrap();
        let att_9p = render_windows_badge_rgba(12, BadgeTone::Attention).unwrap();
        assert_eq!(att_1.len(), WINDOWS_BADGE_SIZE * WINDOWS_BADGE_SIZE * 4);
        assert_eq!(att_1[3], 0, "top-left corner should stay transparent");
        let bottom_left = ((WINDOWS_BADGE_SIZE - 1) * WINDOWS_BADGE_SIZE) * 4 + 3;
        assert_eq!(
            att_1[bottom_left], 0,
            "bottom-left corner stays clear when badge is tucked top-right"
        );
        assert_ne!(att_1, inp_1, "attention and input tones must differ");
        assert_ne!(att_1, att_9p, "1 and 9+ badges must differ");
        let mac = render_badge_rgba(MACOS_BADGE_SIZE, 3, BadgeTone::Attention).unwrap();
        assert_eq!(mac.len(), MACOS_BADGE_SIZE * MACOS_BADGE_SIZE * 4);
    }

    #[test]
    fn every_digit_renders_visible_ink_pixels() {
        for count in 1..=10 {
            let rgba = render_windows_badge_rgba(count, BadgeTone::Attention).unwrap();
            let bright = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] > 220 && px[0] > 200 && px[1] > 210 && px[2] > 220)
                .count();
            assert!(
                bright >= 10,
                "count {count} had too few ink pixels: {bright}"
            );
        }
    }
}
