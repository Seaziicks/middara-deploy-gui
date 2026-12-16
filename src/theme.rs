//! Theme sombre "console" : palette, polices, style egui global et primitives de dessin
//! (degrades, interrupteurs, cartes).

use crate::ansi;
use eframe::egui::{
    self, epaint::Mesh, pos2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily,
    FontId, Margin, Painter, Rect, Shadow, Shape, Stroke, TextStyle, Theme, Vec2,
};
use std::sync::Arc;

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

// ---------- Palette ----------

pub const BG: Color32 = rgb(0x0b, 0x0d, 0x13);
pub const SURFACE: Color32 = rgb(0x13, 0x16, 0x1f);
pub const SURFACE_2: Color32 = rgb(0x1a, 0x1e, 0x2a);
pub const SURFACE_3: Color32 = rgb(0x25, 0x2a, 0x39);
pub const BORDER: Color32 = rgb(0x2a, 0x30, 0x42);
pub const BORDER_SOFT: Color32 = rgb(0x1f, 0x24, 0x32);

pub const TEXT: Color32 = rgb(0xe9, 0xeb, 0xf3);
pub const TEXT_2: Color32 = rgb(0xa9, 0xaf, 0xc4);
pub const MUTED: Color32 = rgb(0x6c, 0x74, 0x8c);

pub const ACCENT: Color32 = rgb(0x8b, 0x7b, 0xff);
pub const ACCENT_2: Color32 = rgb(0x3f, 0xa7, 0xff);
pub const OK: Color32 = rgb(0x34, 0xd3, 0x99);
pub const ERR: Color32 = rgb(0xff, 0x5c, 0x7c);
pub const WARN: Color32 = rgb(0xff, 0xb8, 0x4d);
pub const CYAN: Color32 = rgb(0x4c, 0xd4, 0xf0);

pub const TERM_BG: Color32 = rgb(0x0a, 0x0c, 0x11);
pub const TERM_FG: Color32 = rgb(0xd3, 0xd7, 0xe2);
pub const TERM_BAND: Color32 = rgb(0x15, 0x19, 0x24);

/// Palette ANSI 16 couleurs (facon terminal moderne).
const ANSI16: [Color32; 16] = [
    rgb(0x3b, 0x41, 0x52), // noir
    rgb(0xf0, 0x6b, 0x80), // rouge
    rgb(0x5f, 0xd3, 0x8d), // vert
    rgb(0xf2, 0xc7, 0x6b), // jaune
    rgb(0x6c, 0xa8, 0xff), // bleu
    rgb(0xc6, 0x8b, 0xf5), // magenta
    rgb(0x5c, 0xcf, 0xe0), // cyan
    rgb(0xc5, 0xca, 0xd6), // blanc
    rgb(0x6c, 0x74, 0x8c), // gris
    rgb(0xff, 0x86, 0x98),
    rgb(0x82, 0xe8, 0xa9),
    rgb(0xff, 0xd9, 0x8a),
    rgb(0x8e, 0xbe, 0xff),
    rgb(0xd9, 0xa8, 0xff),
    rgb(0x82, 0xe3, 0xf0),
    rgb(0xff, 0xff, 0xff),
];

pub fn ansi_color(c: ansi::Color, bold: bool) -> Option<Color32> {
    match c {
        ansi::Color::Default => None,
        ansi::Color::Idx(i @ 0..=7) if bold => Some(ANSI16[i as usize + 8]),
        ansi::Color::Idx(i @ 0..=15) => Some(ANSI16[i as usize]),
        ansi::Color::Idx(i @ 16..=231) => {
            let i = i - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Some(rgb(level(i / 36), level((i / 6) % 6), level(i % 6)))
        }
        ansi::Color::Idx(i) => {
            let v = 8 + (i - 232) * 10;
            Some(rgb(v, v, v))
        }
        ansi::Color::Rgb(r, g, b) => Some(rgb(r, g, b)),
    }
}

pub fn tint(c: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha)
}

pub fn lerp(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()), m(a.a(), b.a()))
}

// ---------- Polices ----------

pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

pub fn sb(size: f32) -> FontId {
    FontId::new(size, semibold())
}

pub fn prop(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

fn load_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, file: &str| -> bool {
        match std::fs::read(format!(r"C:\Windows\Fonts\{file}")) {
            Ok(bytes) => {
                fonts.font_data.insert(name.into(), Arc::new(FontData::from_owned(bytes)));
                true
            }
            Err(_) => false,
        }
    };
    let ui = add("segoe", "segoeui.ttf");
    let semi = add("segoe_sb", "seguisb.ttf");
    let code = add("cascadia", "CascadiaMono.ttf") || add("cascadia", "consola.ttf");
    let sym = add("segoe_symbol", "seguisym.ttf");

    let defaults_prop = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let fam = |primary: Option<&str>, base: Vec<String>| {
        let mut v: Vec<String> = primary.map(String::from).into_iter().collect();
        v.extend(base);
        if sym {
            v.push("segoe_symbol".into());
        }
        v
    };
    let mono_base = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    let p = fam(ui.then_some("segoe"), defaults_prop.clone());
    let m = fam(code.then_some("cascadia"), mono_base);
    let s = fam(semi.then_some("segoe_sb").or(ui.then_some("segoe")), defaults_prop);
    fonts.families.insert(FontFamily::Proportional, p);
    fonts.families.insert(FontFamily::Monospace, m);
    fonts.families.insert(semibold(), s);
    ctx.set_fonts(fonts);
}

// ---------- Style global ----------

pub fn install(ctx: &egui::Context) {
    load_fonts(ctx);
    ctx.set_theme(Theme::Dark);
    // barre de titre Windows sombre
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
    ctx.style_mut_of(Theme::Dark, |s| {
        s.text_styles = [
            (TextStyle::Small, prop(12.0)),
            (TextStyle::Body, prop(14.0)),
            (TextStyle::Button, prop(13.5)),
            (TextStyle::Heading, sb(20.0)),
            (TextStyle::Monospace, mono(12.5)),
        ]
        .into();
        s.spacing.item_spacing = Vec2::new(8.0, 6.0);
        s.spacing.button_padding = Vec2::new(12.0, 6.0);
        s.spacing.interact_size.y = 28.0;

        let v = &mut s.visuals;
        v.dark_mode = true;
        v.panel_fill = BG;
        v.window_fill = SURFACE;
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.window_corner_radius = CornerRadius::same(16);
        v.window_shadow = Shadow { offset: [0, 18], blur: 48, spread: 0, color: Color32::from_black_alpha(160) };
        v.popup_shadow = Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(120) };
        v.menu_corner_radius = CornerRadius::same(10);
        v.extreme_bg_color = TERM_BG;
        v.faint_bg_color = SURFACE_2;
        v.hyperlink_color = ACCENT_2;
        v.selection.bg_fill = tint(ACCENT, 90);
        v.selection.stroke = Stroke::new(1.0, ACCENT);
        v.override_text_color = None;

        let r = CornerRadius::same(8);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SOFT);
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_2);
        w.noninteractive.corner_radius = r;

        w.inactive.bg_fill = SURFACE_2;
        w.inactive.weak_bg_fill = SURFACE_2;
        w.inactive.bg_stroke = Stroke::new(1.0, BORDER);
        w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        w.inactive.corner_radius = r;

        w.hovered.bg_fill = SURFACE_3;
        w.hovered.weak_bg_fill = SURFACE_3;
        w.hovered.bg_stroke = Stroke::new(1.0, tint(ACCENT, 140));
        w.hovered.fg_stroke = Stroke::new(1.5, TEXT);
        w.hovered.corner_radius = r;
        w.hovered.expansion = 0.0;

        w.active.bg_fill = tint(ACCENT, 70);
        w.active.weak_bg_fill = tint(ACCENT, 70);
        w.active.bg_stroke = Stroke::new(1.0, ACCENT);
        w.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        w.active.corner_radius = r;
        w.active.expansion = 0.0;
    });
}

// ---------- Primitives ----------

/// Carte : surface arrondie avec bordure douce et ombre portee.
pub fn card() -> egui::Frame {
    egui::Frame::NONE
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER_SOFT))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(16))
        .shadow(Shadow { offset: [0, 8], blur: 28, spread: 0, color: Color32::from_black_alpha(70) })
}

/// Rectangle arrondi rempli d'un degrade horizontal `a` -> `b`.
pub fn gradient_rect(p: &Painter, rect: Rect, radius: f32, a: Color32, b: Color32) {
    let r = radius.min(rect.height() / 2.0).min(rect.width() / 2.0).max(0.0);
    if rect.width() <= 2.0 * r + 2.0 {
        p.rect_filled(rect, CornerRadius::same(r as u8), lerp(a, b, 0.5));
        return;
    }
    let ri = r.round() as u8;
    let span = rect.width();
    // les embouts arrondis reprennent la couleur de leur bord
    let ca = lerp(a, b, (r + 1.0) / span);
    let cb = lerp(a, b, 1.0 - (r + 1.0) / span);
    p.rect_filled(
        Rect::from_min_max(rect.min, pos2(rect.min.x + r + 1.0, rect.max.y)),
        CornerRadius { nw: ri, sw: ri, ne: 0, se: 0 },
        ca,
    );
    p.rect_filled(
        Rect::from_min_max(pos2(rect.max.x - r - 1.0, rect.min.y), rect.max),
        CornerRadius { ne: ri, se: ri, nw: 0, sw: 0 },
        cb,
    );
    let mid = Rect::from_min_max(pos2(rect.min.x + r, rect.min.y), pos2(rect.max.x - r, rect.max.y));
    let mut mesh = Mesh::default();
    mesh.colored_vertex(mid.left_top(), ca);
    mesh.colored_vertex(mid.right_top(), cb);
    mesh.colored_vertex(mid.right_bottom(), cb);
    mesh.colored_vertex(mid.left_bottom(), ca);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    p.add(Shape::mesh(mesh));
}

/// Barre de progression arrondie, remplissage en degrade.
pub fn progress_bar(p: &Painter, rect: Rect, fraction: f32, a: Color32, b: Color32) {
    let r = rect.height() / 2.0;
    p.rect_filled(rect, CornerRadius::same(r as u8), SURFACE_3);
    let f = fraction.clamp(0.0, 1.0);
    if f > 0.0 {
        let w = (rect.width() * f).max(rect.height());
        let fill = Rect::from_min_size(rect.min, Vec2::new(w, rect.height()));
        gradient_rect(p, fill, r, a, lerp(a, b, f));
    }
}

/// Barre indeterminee (bande qui defile).
pub fn indeterminate_bar(p: &Painter, rect: Rect, time: f64, color: Color32) {
    let r = rect.height() / 2.0;
    p.rect_filled(rect, CornerRadius::same(r as u8), SURFACE_3);
    let w = rect.width() * 0.3;
    let t = (time * 0.6).fract() as f32;
    let x = rect.left() - w + (rect.width() + w) * t;
    let band = Rect::from_min_max(pos2(x.max(rect.left()), rect.top()), pos2((x + w).min(rect.right()), rect.bottom()));
    if band.width() > 1.0 {
        p.rect_filled(band, CornerRadius::same(r as u8), color);
    }
}

/// Interrupteur facon iOS, anime.
pub fn switch(ctx: &egui::Context, p: &Painter, rect: Rect, on: bool, id: egui::Id, color: Color32) {
    let t = ctx.animate_bool_with_time(id, on, 0.15);
    let r = rect.height() / 2.0;
    p.rect_filled(rect, CornerRadius::same(r as u8), lerp(SURFACE_3, color, t));
    let cx = egui::lerp(rect.left() + r..=rect.right() - r, t);
    p.circle_filled(pos2(cx, rect.center().y + 0.5), r - 2.5, Color32::from_black_alpha(60));
    p.circle_filled(pos2(cx, rect.center().y), r - 3.0, Color32::WHITE);
}

/// Pastille d'etat avec halo.
pub fn glow_dot(p: &Painter, center: egui::Pos2, color: Color32) {
    p.circle_filled(center, 7.0, tint(color, 40));
    p.circle_filled(center, 4.0, color);
}

// Icones dessinees (nettes a toute taille)

pub fn draw_check(p: &Painter, c: egui::Pos2, s: f32, color: Color32) {
    let stroke = Stroke::new(s * 0.22, color);
    p.line(vec![pos2(c.x - s * 0.42, c.y + s * 0.02), pos2(c.x - s * 0.12, c.y + s * 0.32), pos2(c.x + s * 0.45, c.y - s * 0.3)], stroke);
}

pub fn draw_cross(p: &Painter, c: egui::Pos2, s: f32, color: Color32) {
    let stroke = Stroke::new(s * 0.22, color);
    let d = s * 0.32;
    p.line_segment([pos2(c.x - d, c.y - d), pos2(c.x + d, c.y + d)], stroke);
    p.line_segment([pos2(c.x - d, c.y + d), pos2(c.x + d, c.y - d)], stroke);
}

pub fn draw_bang(p: &Painter, c: egui::Pos2, s: f32, color: Color32) {
    p.line_segment([pos2(c.x, c.y - s * 0.38), pos2(c.x, c.y + s * 0.08)], Stroke::new(s * 0.22, color));
    p.circle_filled(pos2(c.x, c.y + s * 0.34), s * 0.12, color);
}

pub fn draw_dash(p: &Painter, c: egui::Pos2, s: f32, color: Color32) {
    p.line_segment([pos2(c.x - s * 0.3, c.y), pos2(c.x + s * 0.3, c.y)], Stroke::new(s * 0.2, color));
}
