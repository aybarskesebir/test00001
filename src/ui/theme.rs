//! Renkler, yazı, ölçüler.
//!
//! Fikir: arayüz sessiz, insanlar renkli. Herkesin kendi rengi var; susarken
//! koyu durur, konuşunca yanar.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Stroke, TextStyle, Visuals,
};

pub const ZEMIN: Color32 = Color32::from_rgb(0x18, 0x26, 0x2C);
pub const PANEL: Color32 = Color32::from_rgb(0x20, 0x31, 0x38);
pub const YUZEY: Color32 = Color32::from_rgb(0x2B, 0x40, 0x48);
pub const YUZEY_UST: Color32 = Color32::from_rgb(0x38, 0x51, 0x5A);
pub const CIZGI: Color32 = Color32::from_rgb(0x34, 0x4A, 0x52);
pub const YAZI: Color32 = Color32::from_rgb(0xEE, 0xF4, 0xF0);
pub const SOLUK: Color32 = Color32::from_rgb(0x9D, 0xB3, 0xB4);
pub const SARI: Color32 = Color32::from_rgb(0xFF, 0xC5, 0x4D);
pub const SARI_YAZI: Color32 = Color32::from_rgb(0x2B, 0x20, 0x05);
pub const KIRMIZI: Color32 = Color32::from_rgb(0xEE, 0x67, 0x55);
pub const YESIL: Color32 = Color32::from_rgb(0x7B, 0xCB, 0x8B);

/// Kişi renkleri. Koyu yazı üstünde okunacak kadar açık, birbirinden ayrık.
pub const KISILER: [Color32; 10] = [
    Color32::from_rgb(0xF0, 0x7A, 0x55),
    Color32::from_rgb(0xF4, 0xB4, 0x4C),
    Color32::from_rgb(0xBC, 0xCB, 0x55),
    Color32::from_rgb(0x72, 0xC2, 0x83),
    Color32::from_rgb(0x4F, 0xC0, 0xB8),
    Color32::from_rgb(0x6C, 0xB4, 0xEC),
    Color32::from_rgb(0x8C, 0x9C, 0xF2),
    Color32::from_rgb(0xB5, 0x91, 0xEE),
    Color32::from_rgb(0xE3, 0x8D, 0xD2),
    Color32::from_rgb(0xF2, 0x8A, 0x9E),
];

pub fn person(hue: u8) -> Color32 {
    KISILER[hue as usize % KISILER.len()]
}

pub const KOYU_YAZI: Color32 = Color32::from_rgb(0x13, 0x1E, 0x22);

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

pub fn metin(s: f32) -> FontId {
    FontId::new(s, FontFamily::Proportional)
}
pub fn kalin(s: f32) -> FontId {
    FontId::new(s, FontFamily::Name("kalin".into()))
}
/// Dar ve ağır: yalnız insan ve oda adları
pub fn isim(s: f32) -> FontId {
    FontId::new(s, FontFamily::Name("isim".into()))
}
pub fn ikon(s: f32) -> FontId {
    FontId::new(s, FontFamily::Name("ikon".into()))
}

pub fn install(ctx: &egui::Context) {
    let mut f = FontDefinitions::default();
    let mut add = |n: &str, b: &'static [u8]| {
        f.font_data.insert(n.into(), Arc::new(FontData::from_static(b)));
    };
    add("metin", include_bytes!("../../assets/metin.ttf"));
    add("kalin", include_bytes!("../../assets/kalin.ttf"));
    add("isim", include_bytes!("../../assets/isim.ttf"));
    f.font_data.insert("phosphor".into(), Arc::new(egui_phosphor::Variant::Bold.font_data()));
    let base = f.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    for (fam, first) in [
        (FontFamily::Proportional, "metin"),
        (FontFamily::Name("kalin".into()), "kalin"),
        (FontFamily::Name("isim".into()), "isim"),
        (FontFamily::Name("ikon".into()), "phosphor"),
    ] {
        let mut v = vec![first.to_string()];
        v.extend(base.iter().cloned());
        f.families.insert(fam, v);
    }
    ctx.set_fonts(f);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|s| {
        s.text_styles = [
            (TextStyle::Heading, kalin(19.0)),
            (TextStyle::Body, metin(14.5)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
            (TextStyle::Button, kalin(14.0)),
            (TextStyle::Small, metin(12.5)),
        ]
        .into();
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(14.0, 8.0);
        s.spacing.interact_size.y = 34.0;
        s.spacing.slider_width = 200.0;
        s.spacing.menu_margin = Margin::same(8);
        s.spacing.scroll = egui::style::ScrollStyle::thin();
        s.interaction.selectable_labels = false;
        s.animation_time = 0.12;
        let v = &mut s.visuals;
        *v = Visuals::dark();
        v.panel_fill = ZEMIN;
        v.window_fill = PANEL;
        v.window_stroke = Stroke::new(1.0, CIZGI);
        v.window_corner_radius = CornerRadius::same(14);
        v.menu_corner_radius = CornerRadius::same(10);
        v.extreme_bg_color = ZEMIN;
        v.override_text_color = Some(YAZI);
        v.hyperlink_color = SARI;
        v.selection.bg_fill = mix(SARI, PANEL, 0.6);
        v.selection.stroke = Stroke::new(1.5, SARI);
        let r = CornerRadius::same(9);
        for (w, bg) in [
            (&mut v.widgets.noninteractive, PANEL),
            (&mut v.widgets.inactive, YUZEY),
            (&mut v.widgets.hovered, YUZEY_UST),
            (&mut v.widgets.active, YUZEY_UST),
            (&mut v.widgets.open, YUZEY_UST),
        ] {
            w.corner_radius = r;
            w.bg_fill = bg;
            w.weak_bg_fill = bg;
            w.bg_stroke = Stroke::NONE;
            w.fg_stroke = Stroke::new(1.0, YAZI);
            w.expansion = 0.0;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, CIZGI);
    });
}
