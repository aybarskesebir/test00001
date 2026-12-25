//! Küçük ortak parçalar.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
    WidgetInfo, Role, vec2,
};

use super::theme::*;

/// Yuvarlak ikon düğmesi. `hint` hem ipucu hem ekran okuyucu adı.
pub fn icon_btn(ui: &mut Ui, glyph: &str, hint: &str, size: f32, bg: Color32, fg: Color32) -> Response {
    let (r, res) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    res.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), hint));
    let t = ui.ctx().animate_bool(res.id, res.hovered() || res.has_focus());
    let down = if res.is_pointer_button_down_on() { 0.94 } else { 1.0 };
    let bg = if bg == Color32::TRANSPARENT { YUZEY.gamma_multiply(t) } else { mix(bg, Color32::WHITE, t * 0.12) };
    ui.painter().circle_filled(r.center(), size * 0.5 * down, bg);
    if res.has_focus() {
        ui.painter().circle_stroke(r.center(), size * 0.5 + 2.0, Stroke::new(2.0, SARI));
    }
    ui.painter().text(r.center(), Align2::CENTER_CENTER, glyph, ikon(size * 0.46 * down), fg);
    res.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(hint)
}

pub fn primary(ui: &mut Ui, text: &str) -> Response {
    let b = egui::Button::new(RichText::new(text).font(kalin(15.0)).color(SARI_YAZI))
        .fill(SARI)
        .corner_radius(10)
        .min_size(vec2(0.0, 40.0));
    ui.add(b).on_hover_cursor(CursorIcon::PointingHand)
}

pub fn quiet(ui: &mut Ui, text: &str) -> Response {
    let b = egui::Button::new(RichText::new(text).font(kalin(14.0))).fill(YUZEY).corner_radius(9);
    ui.add(b).on_hover_cursor(CursorIcon::PointingHand)
}

pub fn soft(ui: &mut Ui, text: impl Into<String>) -> Response {
    ui.label(RichText::new(text).font(metin(13.0)).color(SOLUK))
}

/// Kişinin renkli karesi, içinde baş harfi.
pub fn chip(ui: &Ui, r: Rect, name: &str, color: Color32, on: bool) {
    let c = if on { color } else { mix(color, PANEL, 0.62) };
    ui.painter().rect_filled(r, CornerRadius::same((r.width() * 0.28) as u8), c);
    let l: String = name.chars().next().map(upper).unwrap_or_else(|| "?".into());
    ui.painter().text(r.center(), Align2::CENTER_CENTER, l, isim(r.height() * 0.58), KOYU_YAZI);
}

/// Türkçe büyük harf: i → İ
pub fn upper(c: char) -> String {
    match c {
        'i' => "İ".into(),
        'ı' => "I".into(),
        c => c.to_uppercase().collect(),
    }
}

/// Aç/kapa anahtarı ve yanında açıklaması
pub fn toggle(ui: &mut Ui, on: &mut bool, title: &str, sub: &str) -> bool {
    let w = ui.available_width();
    let mut hit = false;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width(w - 64.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).font(metin(14.5)));
            if !sub.is_empty() {
                soft(ui, sub);
            }
        });
        let (r, res) = ui.allocate_exact_size(vec2(44.0, 26.0), Sense::click());
        res.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, *on, title));
        if res.clicked() {
            *on = !*on;
            hit = true;
        }
        let t = ui.ctx().animate_bool(res.id, *on);
        ui.painter().rect_filled(r, CornerRadius::same(13), mix(YUZEY_UST, SARI, t));
        if res.has_focus() {
            ui.painter().rect_stroke(r.expand(2.0), CornerRadius::same(15), Stroke::new(2.0, YAZI), StrokeKind::Outside);
        }
        let x = egui::lerp(r.left() + 13.0..=r.right() - 13.0, t);
        ui.painter().circle_filled(egui::pos2(x, r.center().y), 9.0, if *on { SARI_YAZI } else { YAZI });
        res.on_hover_cursor(CursorIcon::PointingHand);
    });
    hit
}

/// Seviye çubuğu
pub fn meter(ui: &mut Ui, v: f32, w: f32) {
    let (r, _) = ui.allocate_exact_size(vec2(w, 8.0), Sense::hover());
    ui.painter().rect_filled(r, CornerRadius::same(4), ZEMIN);
    // Kulak logaritmik: -50 dB..0 dB arası
    let k = ((20.0 * v.max(1e-5).log10() + 50.0) / 50.0).clamp(0.0, 1.0);
    let mut f = r;
    f.set_width(r.width() * k);
    let c = if k > 0.94 { KIRMIZI } else { SARI };
    ui.painter().rect_filled(f, CornerRadius::same(4), c);
}

pub fn size_text(b: u64) -> String {
    let b = b as f64;
    let s = if b < 1e3 {
        format!("{b:.0} B")
    } else if b < 1e6 {
        format!("{:.0} KB", b / 1e3)
    } else if b < 1e9 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.2} GB", b / 1e9)
    };
    s.replace('.', ",")
}
