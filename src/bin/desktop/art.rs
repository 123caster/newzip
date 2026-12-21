//! Custom vector artwork for the desktop shell: hero illustration and logo.
//! Every shape is painted directly with the egui painter, so there are no image assets.

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Stroke};

const WHITE: Color32 = Color32::WHITE;
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const TEAL: Color32 = Color32::from_rgb(0x00, 0xBD, 0xA8);

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()), a.a())
}

fn light(c: Color32, t: f32) -> Color32 {
    mix(c, WHITE, t)
}

fn dark(c: Color32, f: f32) -> Color32 {
    let f = f.clamp(0.0, 1.5);
    let ch = |v: u8| (v as f32 * f).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(ch(c.r()), ch(c.g()), ch(c.b()), c.a())
}

fn fade(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

fn tpoly(p: &egui::Painter, c: Pos2, pts: &[(f32, f32)], fill: Color32) {
    let v: Vec<Pos2> = pts
        .iter()
        .map(|(x, y)| egui::pos2(c.x + x, c.y + y))
        .collect();
    p.add(egui::Shape::convex_polygon(v, fill, Stroke::NONE));
}

fn trect(p: &egui::Painter, c: Pos2, (x0, y0, x1, y1): (f32, f32, f32, f32), r: u8, fill: Color32) {
    let rect = Rect::from_min_max(
        egui::pos2(c.x + x0, c.y + y0),
        egui::pos2(c.x + x1, c.y + y1),
    );
    p.rect_filled(rect, CornerRadius::same(r), fill);
}

fn tline(p: &egui::Painter, c: Pos2, a: (f32, f32), b: (f32, f32), w: f32, col: Color32) {
    p.line_segment(
        [
            egui::pos2(c.x + a.0, c.y + a.1),
            egui::pos2(c.x + b.0, c.y + b.1),
        ],
        Stroke::new(w, col),
    );
}

fn tcircle(p: &egui::Painter, c: Pos2, x: f32, y: f32, r: f32, fill: Color32) {
    p.circle_filled(egui::pos2(c.x + x, c.y + y), r, fill);
}

fn ellipse(p: &egui::Painter, ctr: Pos2, rx: f32, ry: f32, fill: Color32) {
    let n = 40;
    let pts: Vec<Pos2> = (0..n)
        .map(|i| {
            let a = i as f32 / n as f32 * std::f32::consts::TAU;
            egui::pos2(ctr.x + rx * a.cos(), ctr.y + ry * a.sin())
        })
        .collect();
    p.add(egui::Shape::convex_polygon(pts, fill, Stroke::NONE));
}

/// Rounded isometric diamond outline, ordered clockwise from the top corner.
fn diamond(ctr: Pos2, hw: f32, hh: f32, r: f32) -> Vec<Pos2> {
    let v = [
        egui::pos2(ctr.x, ctr.y - hh),
        egui::pos2(ctr.x + hw, ctr.y),
        egui::pos2(ctr.x, ctr.y + hh),
        egui::pos2(ctr.x - hw, ctr.y),
    ];
    let n = 5usize;
    let mut out = Vec::with_capacity(4 * n + 1);
    for i in 0..4 {
        let cur = v[i];
        let prev = v[(i + 3) % 4];
        let next = v[(i + 1) % 4];
        let a = cur + (prev - cur).normalized() * r;
        let b = cur + (next - cur).normalized() * r;
        let first = if i == 0 { 0 } else { 1 };
        for s in first..=n {
            let u = s as f32 / n as f32;
            let w = 1.0 - u;
            out.push(egui::pos2(
                a.x * w * w + cur.x * 2.0 * u * w + b.x * u * u,
                a.y * w * w + cur.y * 2.0 * u * w + b.y * u * u,
            ));
        }
    }
    out
}

/// Vertical extrusion band built as a single mesh so no seams appear between faces.
fn extrude(p: &egui::Painter, path: &[Pos2], depth: f32, top: Color32, bottom: Color32) {
    if path.len() < 2 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    // (0, 0) is the white pixel of the font atlas, so vertex colors show unmodified.
    let uv = egui::pos2(0.0, 0.0);
    for q in path {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: *q,
            uv,
            color: top,
        });
        mesh.vertices.push(egui::epaint::Vertex {
            pos: egui::pos2(q.x, q.y + depth),
            uv,
            color: bottom,
        });
    }
    for i in 0..path.len() - 1 {
        let k = (i * 2) as u32;
        mesh.indices
            .extend_from_slice(&[k, k + 1, k + 2, k + 2, k + 1, k + 3]);
    }
    p.add(egui::Shape::mesh(mesh));
}

#[allow(clippy::too_many_arguments)]
fn plate(
    p: &egui::Painter,
    ctr: Pos2,
    hw: f32,
    hh: f32,
    r: f32,
    depth: f32,
    face: Color32,
    left: Color32,
    right: Color32,
    edge: Color32,
) {
    let pts = diamond(ctr, hw, hh, r);
    let (mut ir, mut ib, mut il) = (0usize, 0usize, 0usize);
    for (i, q) in pts.iter().enumerate() {
        if q.x > pts[ir].x {
            ir = i;
        }
        if q.y > pts[ib].y {
            ib = i;
        }
        if q.x < pts[il].x {
            il = i;
        }
    }
    if ir < ib {
        extrude(p, &pts[ir..=ib], depth, right, dark(right, 0.82));
    }
    if ib < il {
        extrude(p, &pts[ib..=il], depth, left, dark(left, 0.80));
    }
    let rim = if face == WHITE {
        fade(Color32::from_rgb(0xB6, 0xCB, 0xE2), 180)
    } else {
        fade(dark(face, 0.65), 110)
    };
    for i in ir..il {
        p.line_segment(
            [
                egui::pos2(pts[i].x, pts[i].y + depth),
                egui::pos2(pts[i + 1].x, pts[i + 1].y + depth),
            ],
            Stroke::new(1.0_f32, rim),
        );
    }
    p.add(egui::Shape::convex_polygon(
        pts,
        face,
        Stroke::new(1.0_f32, edge),
    ));

    let sheen = if face == WHITE {
        mix(BLUE, WHITE, 0.82)
    } else {
        WHITE
    };
    for (s, off, alpha) in [(0.90f32, -0.04f32, 38u8), (0.60, -0.22, 28)] {
        let q = diamond(egui::pos2(ctr.x, ctr.y + hh * off), hw * s, hh * s, r * s);
        p.add(egui::Shape::convex_polygon(
            q,
            fade(sheen, alpha),
            Stroke::NONE,
        ));
    }
    let a = egui::pos2(ctr.x - hw * 0.55, ctr.y - hh * 0.42);
    let b = egui::pos2(ctr.x - hw * 0.05, ctr.y - hh * 0.90);
    let c2 = egui::pos2(ctr.x + hw * 0.55, ctr.y - hh * 0.42);
    p.line_segment([a, b], Stroke::new(1.2_f32, fade(sheen, 120)));
    p.line_segment([b, c2], Stroke::new(1.0_f32, fade(sheen, 70)));
}

fn satellite(p: &egui::Painter, c: Pos2, s: f32, tint: Color32) {
    let hw = s;
    let hh = s * 0.52;
    let dep = s * 0.70;
    ellipse(
        p,
        egui::pos2(c.x, c.y + hh + dep + 1.5),
        s * 1.5,
        s * 0.42,
        fade(Color32::from_rgb(0x9F, 0xBC, 0xDD), 26),
    );
    let top = egui::pos2(c.x, c.y - hh);
    let right = egui::pos2(c.x + hw, c.y);
    let bottom = egui::pos2(c.x, c.y + hh);
    let left = egui::pos2(c.x - hw, c.y);
    p.add(egui::Shape::convex_polygon(
        vec![
            right,
            bottom,
            egui::pos2(bottom.x, bottom.y + dep),
            egui::pos2(right.x, right.y + dep),
        ],
        dark(tint, 0.78),
        Stroke::NONE,
    ));
    p.add(egui::Shape::convex_polygon(
        vec![
            bottom,
            left,
            egui::pos2(left.x, left.y + dep),
            egui::pos2(bottom.x, bottom.y + dep),
        ],
        light(tint, 0.15),
        Stroke::NONE,
    ));
    p.add(egui::Shape::convex_polygon(
        vec![top, right, bottom, left],
        mix(tint, WHITE, 0.62),
        Stroke::new(0.8_f32, fade(WHITE, 130)),
    ));
    p.line_segment(
        [
            egui::pos2(c.x - hw * 0.45, c.y - hh * 0.42),
            egui::pos2(c.x + hw * 0.10, c.y - hh * 0.82),
        ],
        Stroke::new(0.8_f32, fade(WHITE, 150)),
    );
}

fn sparkle(p: &egui::Painter, c: Pos2, s: f32, tint: Color32) {
    ellipse(p, c, s * 2.3, s * 2.3, fade(tint, 16));
    let arm = |dx: f32, dy: f32| -> Vec<Pos2> {
        vec![
            egui::pos2(c.x + dx, c.y + dy - s),
            egui::pos2(c.x + dx + s * 0.23, c.y + dy),
            egui::pos2(c.x + dx, c.y + dy + s),
            egui::pos2(c.x + dx - s * 0.23, c.y + dy),
        ]
    };
    p.add(egui::Shape::convex_polygon(
        arm(0.0, 0.0),
        fade(tint, 220),
        Stroke::NONE,
    ));
    p.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(c.x - s, c.y),
            egui::pos2(c.x, c.y - s * 0.23),
            egui::pos2(c.x + s, c.y),
            egui::pos2(c.x, c.y + s * 0.23),
        ],
        fade(tint, 220),
        Stroke::NONE,
    ));
    p.circle_filled(c, s * 0.34, fade(WHITE, 225));
}

fn zipper(p: &egui::Painter, c: Pos2) {
    let pale = Color32::from_rgb(0xEB, 0xF2, 0xFD);
    let top = -24.0f32;
    let bottom = 7.0f32;
    trect(p, c, (-5.0, top, 5.0, bottom), 2, pale);
    let rect = Rect::from_min_max(
        egui::pos2(c.x - 5.0, c.y + top),
        egui::pos2(c.x + 5.0, c.y + bottom),
    );
    p.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(0.9_f32, fade(BLUE, 55)),
        egui::StrokeKind::Inside,
    );
    tline(
        p,
        c,
        (-4.1, top + 1.5),
        (-4.1, bottom - 1.2),
        1.0,
        fade(BLUE, 150),
    );
    tline(
        p,
        c,
        (4.1, top + 1.5),
        (4.1, bottom - 1.2),
        1.0,
        fade(BLUE, 150),
    );
    for k in 0..6 {
        let y = top + 3.0 + k as f32 * 4.2;
        trect(p, c, (-3.4, y, -0.4, y + 2.2), 1, BLUE);
        trect(p, c, (0.4, y + 1.9, 3.4, y + 4.1), 1, BLUE);
    }
    tline(
        p,
        c,
        (0.0, top + 2.0),
        (0.0, bottom - 1.5),
        0.7,
        fade(WHITE, 210),
    );
    trect(
        p,
        c,
        (-6.0, bottom - 2.0, 6.0, bottom + 5.0),
        2,
        dark(BLUE, 0.78),
    );
    tline(
        p,
        c,
        (-4.5, bottom - 0.8),
        (4.5, bottom - 0.8),
        1.0,
        fade(WHITE, 120),
    );
    trect(p, c, (-3.3, bottom + 6.0, 3.3, bottom + 14.0), 2, BLUE);
    tcircle(p, c, 0.0, bottom + 9.0, 1.3, pale);
    tline(
        p,
        c,
        (-2.3, bottom + 11.5),
        (2.3, bottom + 11.5),
        0.8,
        fade(WHITE, 80),
    );
}

pub(crate) fn hero(p: &egui::Painter, c: Pos2, t: f32) {
    let t = t.clamp(0.0, 1.0);

    // Fading dot field.
    let mut gy = -66.0f32;
    while gy <= 66.0 {
        let mut gx = -120.0f32;
        while gx <= 120.0 {
            let n = ((gx / 122.0).powi(2) + (gy / 70.0).powi(2)).sqrt();
            let a = (1.0 - n).max(0.0);
            if a > 0.08 {
                p.circle_filled(
                    egui::pos2(c.x + gx, c.y + gy),
                    1.05,
                    Color32::from_rgba_unmultiplied(0xB6, 0xCE, 0xE8, (a * 46.0) as u8),
                );
            }
            gx += 15.0;
        }
        gy += 13.0;
    }

    let shade = Color32::from_rgb(0x9F, 0xBC, 0xDD);
    let sy = c.y + 62.0 + 2.0 * t;
    for (rx, ry, a) in [
        (84.0f32, 8.5f32, 13u8),
        (62.0, 7.0, 17),
        (40.0, 4.6, 21),
        (20.0, 2.6, 25),
    ] {
        ellipse(p, egui::pos2(c.x, sy), rx, ry, fade(shade, a));
    }

    // Dashed elliptical orbit.
    let orbit = fade(mix(TEAL, WHITE, 0.42), 145);
    let count = 52;
    for k in 0..count {
        let a0 = k as f32 / count as f32 * std::f32::consts::TAU;
        let a1 = a0 + std::f32::consts::TAU / count as f32 * 0.60;
        let at = |a: f32| egui::pos2(c.x + 112.0 * a.cos(), c.y + 56.0 * a.sin());
        p.line_segment([at(a0), at(a1)], Stroke::new(1.1_f32, orbit));
    }

    for (ang, s, tint) in [
        (2.45f32, 5.2f32, TEAL),
        (5.60, 4.4, BLUE),
        (0.80, 3.8, mix(BLUE, TEAL, 0.5)),
    ] {
        satellite(
            p,
            egui::pos2(c.x + 112.0 * ang.cos(), c.y + 56.0 * ang.sin()),
            s,
            tint,
        );
    }
    for (ang, s, tint) in [
        (1.15f32, 4.0f32, mix(BLUE, WHITE, 0.10)),
        (3.35, 3.0, mix(TEAL, BLUE, 0.40)),
        (5.95, 2.5, mix(BLUE, WHITE, 0.20)),
        (2.95, 2.1, mix(TEAL, WHITE, 0.15)),
    ] {
        sparkle(
            p,
            egui::pos2(c.x + 112.0 * ang.cos(), c.y + 56.0 * ang.sin()),
            s,
            tint,
        );
    }

    let lift = 3.0 * t;
    let bottom_c = egui::pos2(c.x, c.y + 20.0 + 4.0 * t - lift);
    let mid_c = egui::pos2(c.x, c.y - 4.0 - lift);
    let top_c = egui::pos2(c.x, c.y - 30.0 - 4.0 * t - lift);

    plate(
        p,
        bottom_c,
        96.0,
        35.0,
        10.0,
        11.0,
        TEAL,
        light(TEAL, 0.12),
        dark(TEAL, 0.82),
        fade(light(TEAL, 0.50), 160),
    );
    ellipse(
        p,
        egui::pos2(c.x, mid_c.y + 33.0),
        60.0,
        5.0,
        fade(shade, 22),
    );
    plate(
        p,
        mid_c,
        86.0,
        32.0,
        9.0,
        10.0,
        BLUE,
        light(BLUE, 0.14),
        dark(BLUE, 0.78),
        fade(light(BLUE, 0.45), 150),
    );
    ellipse(
        p,
        egui::pos2(c.x, top_c.y + 27.0),
        49.0,
        4.2,
        fade(shade, 18),
    );
    plate(
        p,
        top_c,
        74.0,
        28.0,
        8.0,
        9.0,
        WHITE,
        Color32::from_rgb(0xF0, 0xF6, 0xFD),
        Color32::from_rgb(0xD6, 0xE4, 0xF5),
        Color32::from_rgb(0xD3, 0xE1, 0xF0),
    );

    zipper(p, top_c);
}

pub(crate) fn logo(p: &egui::Painter, c: Pos2) {
    let back = dark(TEAL, 0.72);
    let zed = |p: &egui::Painter, dx: f32, dy: f32, top: Color32, mid: Color32, bot: Color32| {
        tpoly(
            p,
            c,
            &[
                (-12.0 + dx, -13.0 + dy),
                (12.0 + dx, -13.0 + dy),
                (8.5 + dx, -4.5 + dy),
                (-12.0 + dx, -4.5 + dy),
            ],
            top,
        );
        tpoly(
            p,
            c,
            &[
                (9.0 + dx, -7.0 + dy),
                (13.0 + dx, -3.0 + dy),
                (-5.0 + dx, 11.0 + dy),
                (-9.0 + dx, 7.0 + dy),
            ],
            mid,
        );
        tpoly(
            p,
            c,
            &[
                (-12.0 + dx, 5.0 + dy),
                (10.0 + dx, 5.0 + dy),
                (13.0 + dx, 12.0 + dy),
                (-9.0 + dx, 12.0 + dy),
            ],
            bot,
        );
    };
    zed(p, 2.4, 2.3, back, back, back);
    zed(p, 0.0, 0.0, BLUE, light(BLUE, 0.18), TEAL);

    tpoly(
        p,
        c,
        &[(8.0, -13.0), (12.0, -13.0), (8.5, -4.5), (6.8, -4.5)],
        dark(BLUE, 0.78),
    );
    tpoly(
        p,
        c,
        &[(13.0, -3.0), (-5.0, 11.0), (-6.8, 9.4), (11.0, -4.6)],
        fade(dark(BLUE, 0.72), 150),
    );
    tpoly(
        p,
        c,
        &[(-12.0, 5.0), (-4.5, 5.0), (-7.5, 12.0), (-9.0, 12.0)],
        fade(dark(TEAL, 0.80), 140),
    );
    tline(p, c, (-11.2, -11.6), (10.4, -11.6), 1.2, fade(WHITE, 95));
    tline(p, c, (-11.4, 6.4), (8.4, 6.4), 1.0, fade(WHITE, 80));
    tline(p, c, (10.0, -6.0), (-6.6, 9.4), 1.0, fade(WHITE, 55));
    tcircle(p, c, -10.6, -10.6, 1.1, fade(WHITE, 150));
}
