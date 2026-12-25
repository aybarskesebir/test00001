//! Yazışma paneli.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, Frame, Key, KeyboardShortcut, Label, Layout, Margin, Modifiers,
    Panel, RichText, Sense, TextureHandle, Ui, vec2,
};
use egui_phosphor::bold as ic;
use parking_lot::Mutex;

use super::{open_path, reveal, theme::*, widgets::*};
use crate::{
    core::{Cmd, Handle, RoomView, State},
    proto::{Body, ChatMsg, FileMeta, PeerId, RoomId},
};

enum Img {
    Loading,
    Ready(TextureHandle),
    Bad,
}

#[derive(Default)]
pub struct Chat {
    draft: HashMap<RoomId, String>,
    imgs: HashMap<[u8; 32], (Arc<Mutex<Img>>, Instant)>,
    show: usize,
    pub jump: bool,
    typed: Option<Instant>,
    focus: bool,
}

/// Mesajlar arası bu kadar dakika geçerse isim yeniden yazılır
const GROUP_MS: i64 = 5 * 60_000;
const PAGE: usize = 80;

/// Yerel saatle gün ve saat; tarih kütüphanesi taşımamak için sistemden.
fn local(ms: i64) -> (i64, String) {
    let off = offset_secs();
    let t = ms.div_euclid(1000) + off;
    let day = t.div_euclid(86_400);
    let s = t.rem_euclid(86_400);
    (day, format!("{:02}.{:02}", s / 3600, s / 60 % 60))
}

fn offset_secs() -> i64 {
    use std::sync::OnceLock;
    static O: OnceLock<i64> = OnceLock::new();
    *O.get_or_init(platform_offset)
}

#[cfg(unix)]
fn platform_offset() -> i64 {
    use std::ffi::{c_char, c_int, c_long};
    #[repr(C)]
    struct Tm {
        f: [c_int; 9],
        gmtoff: c_long,
        zone: *const c_char,
    }
    unsafe extern "C" {
        fn localtime_r(t: *const i64, tm: *mut Tm) -> *mut Tm;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let mut tm = Tm { f: [0; 9], gmtoff: 0, zone: std::ptr::null() };
    // SAFETY: Tm, macOS ve glibc'nin `struct tm` düzeniyle aynı.
    unsafe { localtime_r(&now, &mut tm) };
    tm.gmtoff as i64
}

#[cfg(windows)]
fn platform_offset() -> i64 {
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    let mut z = TIME_ZONE_INFORMATION::default();
    // 2 = yaz saati
    let r = unsafe { GetTimeZoneInformation(&mut z) };
    let extra = if r == 2 { z.DaylightBias } else { z.StandardBias };
    -((z.Bias + extra) as i64) * 60
}

const AYLAR: [&str; 12] =
    ["Ocak", "Şubat", "Mart", "Nisan", "Mayıs", "Haziran", "Temmuz", "Ağustos", "Eylül", "Ekim", "Kasım", "Aralık"];

/// 1970'ten beri gün sayısını "24 Aralık" biçimine çevirir.
fn day_text(day: i64, today: i64) -> String {
    match today - day {
        0 => return "Bugün".into(),
        1 => return "Dün".into(),
        _ => {}
    }
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let ty = 1970 + today * 400 / 146_097;
    let base = format!("{d} {}", AYLAR[(m - 1) as usize]);
    if y == ty { base } else { format!("{base} {y}") }
}

fn who<'a>(s: &'a State, r: &'a RoomView, p: &PeerId) -> (&'a str, Color32) {
    if *p == s.me {
        return (&s.cfg.name, person(s.cfg.hue));
    }
    r.members.iter().find(|m| m.id == *p).map_or(("Eski üye", SOLUK), |m| (&m.name, person(m.hue)))
}

impl Chat {
    pub fn ui(&mut self, ui: &mut Ui, h: &Handle, s: &State, r: &RoomView, focused: bool) {
        Panel::bottom("yaz")
            .show_separator_line(false)
            .frame(Frame::new().inner_margin(Margin { top: 10, ..Margin::ZERO }))
            .show(ui, |ui| self.input(ui, h, s, r));
        let shown: Vec<&ChatMsg> = r
            .log
            .msgs
            .iter()
            .filter(|m| !matches!(m.body, Body::Delete(_)) && !r.log.deleted.contains(&(m.author, m.seq)))
            .collect();
        if self.jump {
            self.show = PAGE;
        }
        self.show = self.show.max(PAGE);
        if shown.is_empty() {
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                soft(ui, "Yazdıkların burada kalır. Arkadaşın kapalıyken gönderdiklerin, açınca ulaşır.");
                ui.label(RichText::new("Henüz mesaj yok").font(kalin(15.0)));
            });
        } else {
            let from = shown.len().saturating_sub(self.show);
            let today = local(now()).0;
            let mut sa = egui::ScrollArea::vertical().id_salt(("yazi", r.id)).auto_shrink(false).stick_to_bottom(true);
            if std::mem::take(&mut self.jump) {
                sa = sa.vertical_scroll_offset(1e9);
            }
            sa.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                if from > 0 && ui.add(egui::Button::new(RichText::new("Daha eskileri göster").font(metin(13.0)).color(SOLUK)).frame(false)).clicked() {
                    self.show += PAGE * 2;
                }
                let mut prev: Option<(&PeerId, i64, i64)> = None;
                for m in &shown[from..] {
                    let (day, time) = local(m.ts);
                    if prev.is_none_or(|p| p.2 != day) {
                        ui.add_space(12.0);
                        ui.vertical_centered(|ui| ui.label(RichText::new(day_text(day, today)).font(metin(12.5)).color(SOLUK)));
                    }
                    let head = prev.is_none_or(|p| *p.0 != m.author || m.ts - p.1 > GROUP_MS || p.2 != day);
                    prev = Some((&m.author, m.ts, day));
                    if head {
                        ui.add_space(10.0);
                        let (n, c) = who(s, r, &m.author);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().interact_size.y = 18.0;
                            ui.add(Label::new(RichText::new(n).font(kalin(14.5)).color(c)).truncate());
                            ui.label(RichText::new(time).font(metin(12.0)).color(SOLUK));
                        });
                    }
                    self.message(ui, h, s, r, m);
                }
                ui.add_space(6.0);
            });
        }
        if focused && r.unread > 0 {
            h.send(Cmd::Read(r.id));
        }
        // Ekranda olmayan görseller belleği bırakır.
        self.imgs.retain(|_, v| v.1.elapsed() < Duration::from_secs(20));
    }

    fn message(&mut self, ui: &mut Ui, h: &Handle, s: &State, r: &RoomView, m: &ChatMsg) {
        let res = ui
            .scope(|ui| match &m.body {
                Body::Text(t) => text(ui, t),
                Body::File(f) => self.file(ui, h, s, r, f),
                Body::Delete(_) => {}
            })
            .response;
        let res = ui.interact(res.rect, ui.scope_id().with(("m", m.author, m.seq)), Sense::hover());
        res.context_menu(|ui| {
            if let Body::Text(t) = &m.body
                && ui.button("Kopyala").clicked()
            {
                ui.ctx().copy_text(t.clone());
                ui.close();
            }
            if m.author == s.me && ui.button("Sil").clicked() {
                h.send(Cmd::Delete(r.id, m.seq));
                ui.close();
            }
        });
    }

    fn file(&mut self, ui: &mut Ui, h: &Handle, s: &State, r: &RoomView, f: &FileMeta) {
        let have = s.files.get(&f.hash);
        if let (Some((w, hh)), Some(p)) = (f.image, have) {
            let img = self.imgs.entry(f.hash).or_insert_with(|| (load(ui.ctx(), p.clone()), Instant::now()));
            img.1 = Instant::now();
            let max = vec2(ui.available_width(), 260.0);
            let k = (max.x / w.max(1) as f32).min(max.y / hh.max(1) as f32).min(1.0);
            let sz = vec2(w as f32 * k, hh as f32 * k).max(vec2(24.0, 24.0));
            match &*img.0.lock() {
                Img::Ready(t) => {
                    let x = egui::Image::new((t.id(), sz)).corner_radius(10).sense(Sense::click()).alt_text(&f.name);
                    if ui.add(x).on_hover_cursor(CursorIcon::PointingHand).on_hover_text("Büyük aç").clicked() {
                        open_path(p);
                    }
                    return;
                }
                Img::Loading => {
                    let (rc, _) = ui.allocate_exact_size(sz, Sense::hover());
                    ui.painter().rect_filled(rc, CornerRadius::same(10), YUZEY);
                    return;
                }
                Img::Bad => {}
            }
        }
        let tr = h.transfers.lock().get(&f.hash).cloned();
        Frame::new().fill(YUZEY).corner_radius(10).inner_margin(Margin::symmetric(12, 9)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.set_width(ui.available_width() - 44.0);
                    ui.add(Label::new(RichText::new(&f.name).font(kalin(14.0))).truncate());
                    let t = match &tr {
                        Some(t) => format!("{} / {}", size_text(t.done.load(Ordering::Relaxed)), size_text(f.size)),
                        None if have.is_none() && s.fetch_failed.contains(&f.hash) => {
                            format!("{}, şu an kimsede açık değil", size_text(f.size))
                        }
                        None => size_text(f.size),
                    };
                    soft(ui, t);
                });
                if let Some(p) = have {
                    if icon_btn(ui, ic::FOLDER_OPEN, "Klasörde göster", 34.0, Color32::TRANSPARENT, YAZI).clicked() {
                        reveal(p);
                    }
                } else if tr.is_none() && icon_btn(ui, ic::DOWNLOAD_SIMPLE, "İndir", 34.0, SARI, SARI_YAZI).clicked() {
                    h.send(Cmd::Fetch(r.id, f.clone()));
                }
            });
            if let Some(t) = &tr {
                let k = t.done.load(Ordering::Relaxed) as f32 / t.size.max(1) as f32;
                let (rc, _) = ui.allocate_exact_size(vec2(ui.available_width(), 5.0), Sense::hover());
                ui.painter().rect_filled(rc, CornerRadius::same(3), ZEMIN);
                let mut x = rc;
                x.set_width(rc.width() * k.clamp(0.0, 1.0));
                ui.painter().rect_filled(x, CornerRadius::same(3), SARI);
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
        });
    }

    fn input(&mut self, ui: &mut Ui, h: &Handle, s: &State, r: &RoomView) {
        let typing: Vec<&str> = r.typing.keys().map(|p| who(s, r, p).0).collect();
        let t = match typing[..] {
            [] => String::new(),
            [a] => format!("{a} yazıyor"),
            _ => "Birkaç kişi yazıyor".into(),
        };
        ui.label(RichText::new(if t.is_empty() { " " } else { &t }).font(metin(12.5)).color(SOLUK));
        let d = self.draft.entry(r.id).or_default();
        let id = egui::Id::unique(("taslak", r.id));
        let shift_enter = KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter);
        let mut send = false;
        Frame::new().fill(YUZEY).corner_radius(12).inner_margin(Margin { left: 12, right: 4, top: 4, bottom: 4 }).show(ui, |ui| {
            ui.horizontal(|ui| {
                let w = ui.available_width() - 82.0;
                let e = egui::TextEdit::multiline(d)
                    .id(id)
                    .hint_text(RichText::new("Bir şey yaz").color(SOLUK))
                    .frame(Frame::new().inner_margin(Margin::symmetric(0, 8)))
                    .desired_rows(1)
                    .desired_width(w)
                    .return_key(shift_enter);
                let out = ui.add(e);
                if self.focus {
                    out.request_focus();
                    self.focus = false;
                }
                if out.has_focus() {
                    // Enter gönderir, Shift+Enter alt satıra geçer.
                    send = ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
                    let img = ui.input(|i| {
                        i.events.iter().find_map(|e| if let egui::Event::PasteImage(p) = e { Some(p.clone()) } else { None })
                    });
                    if let Some(img) = img {
                        paste(h.clone(), r.id, img);
                    }
                }
                if out.changed() && !d.trim().is_empty() && self.typed.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                    self.typed = Some(Instant::now());
                    h.send(Cmd::Typing(r.id));
                }
                if icon_btn(ui, ic::PAPERCLIP, "Dosya ekle", 34.0, Color32::TRANSPARENT, SOLUK).clicked() {
                    let (h, id, ctx) = (h.clone(), r.id, ui.ctx().clone());
                    pick(ctx, move |p| h.send(Cmd::SendFile(id, p)));
                }
                let full = !d.trim().is_empty();
                let (bg, fg) = if full { (SARI, SARI_YAZI) } else { (Color32::TRANSPARENT, SOLUK) };
                send |= icon_btn(ui, ic::PAPER_PLANE_RIGHT, "Gönder", 34.0, bg, fg).clicked();
            });
        });
        if send && !d.trim().is_empty() {
            h.send(Cmd::Send(r.id, std::mem::take(d)));
            self.jump = true;
            self.focus = true;
            self.typed = None;
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Dosya seçme penceresi. Mac'te ana iş parçacığından açılmalı.
fn pick(ctx: egui::Context, f: impl FnOnce(PathBuf) + Send + 'static) {
    let d = rfd::AsyncFileDialog::new().set_title("Gönderilecek dosyayı seç").pick_files();
    std::thread::spawn(move || {
        let r = block_on(d);
        let mut f = Some(f);
        if let Some(v) = r
            && let Some(x) = v.into_iter().next()
            && let Some(f) = f.take()
        {
            f(x.path().to_path_buf());
        }
        ctx.request_repaint();
    });
}

/// Tek bir future için küçük yürütücü
fn block_on<F: std::future::Future>(f: F) -> F::Output {
    struct W(std::thread::Thread);
    impl std::task::Wake for W {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let w = Arc::new(W(std::thread::current())).into();
    let mut cx = std::task::Context::from_waker(&w);
    let mut f = std::pin::pin!(f);
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}

fn paste(h: Handle, r: RoomId, img: Arc<egui::ColorImage>) {
    std::thread::spawn(move || {
        let [w, hh] = img.resolution();
        let raw: Vec<u8> = img.pixels().iter().flat_map(|p| p.to_srgba_unmultiplied()).collect();
        let Some(b) = image::RgbaImage::from_raw(w as u32, hh as u32, raw) else { return };
        let mut out = std::io::Cursor::new(vec![]);
        if b.write_to(&mut out, image::ImageFormat::Png).is_ok() {
            h.send(Cmd::SendImage(r, out.into_inner()));
        }
    });
}

fn load(ctx: &egui::Context, p: PathBuf) -> Arc<Mutex<Img>> {
    let slot = Arc::new(Mutex::new(Img::Loading));
    let (s, ctx) = (slot.clone(), ctx.clone());
    std::thread::spawn(move || {
        let r = image::ImageReader::open(&p).ok().and_then(|r| r.with_guessed_format().ok()).and_then(|mut r| {
            // "Zip bombası" görseller belleği şişirmesin.
            let mut l = image::Limits::default();
            l.max_alloc = Some(400 << 20);
            r.limits(l);
            r.decode().ok()
        });
        *s.lock() = match r {
            Some(i) => {
                let i = if i.width() > 900 || i.height() > 900 { i.thumbnail(900, 900) } else { i }.into_rgba8();
                let c = egui::ColorImage::from_rgba_unmultiplied([i.width() as usize, i.height() as usize], i.as_raw());
                Img::Ready(ctx.load_texture("gorsel", c, egui::TextureOptions::LINEAR))
            }
            None => Img::Bad,
        };
        ctx.request_repaint();
    });
    slot
}

fn text(ui: &mut Ui, t: &str) {
    let has = |w: &str| (w.starts_with("https://") || w.starts_with("http://")) && w.len() > 10;
    // Yalnız emoji ise büyük göster.
    let big = t.chars().count() <= 6 && t.chars().all(|c| c as u32 > 0x2100 || c == '\u{fe0f}' || c.is_whitespace());
    let font = metin(if big { 30.0 } else { 14.5 });
    if !t.split_whitespace().any(has) {
        ui.add(Label::new(RichText::new(t).font(font)).wrap().selectable(true));
        return;
    }
    for line in t.lines() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let mut buf = String::new();
            for w in line.split(' ') {
                if has(w) {
                    if !buf.is_empty() {
                        ui.add(Label::new(RichText::new(std::mem::take(&mut buf)).font(font.clone())).selectable(true));
                    }
                    ui.hyperlink_to(RichText::new(w).font(font.clone()).color(SARI), w);
                } else {
                    if !buf.is_empty() {
                        buf.push(' ');
                    }
                    buf += w;
                }
            }
            if !buf.is_empty() {
                ui.add(Label::new(RichText::new(buf).font(font.clone())).selectable(true));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        // 25 Aralık 2026 = 20812. gün
        let d = 20_812;
        assert_eq!(day_text(d, d), "Bugün");
        assert_eq!(day_text(d - 1, d), "Dün");
        assert_eq!(day_text(d - 2, d), "23 Aralık");
        assert_eq!(day_text(d - 365, d), "25 Aralık 2025");
        assert_eq!(day_text(19_782, d), "29 Şubat 2024");
    }
}
