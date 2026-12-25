//! Arayüz.

mod chat;
mod dialogs;
mod stage;
pub mod theme;
pub mod video;
mod widgets;

use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use eframe::egui::{self, Align, Align2, CornerRadius, Frame, Layout, Margin, Panel, Rect, RichText, Sense, Ui, vec2};
use egui_phosphor::bold as ic;

use crate::{
    core::{Cmd, Handle, LinkView, NetStatus, RoomView, State},
    proto::{Kind, PeerId, RoomId},
};
use theme::*;
use widgets::*;

/// Hangi görüntü büyük duruyor
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Focus {
    pub who: PeerId,
    pub kind: Kind,
}

pub struct App {
    h: Handle,
    room: Option<RoomId>,
    dialog: dialogs::Dialog,
    chat: chat::Chat,
    chat_open: bool,
    focus: Option<Focus>,
    full: bool,
    /// Tam ekranda imleç durunca düğmeler gizlensin
    moved: Instant,
    name: String,
    hue: Option<u8>,
    code: String,
    new_room: String,
}

/// İki ekran kartlı Mac'lerde pil yiyen kartı uyandırma, belleği de cimri kullan.
fn gpu() -> eframe::egui_wgpu::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup};
    let mut c = WgpuConfiguration::default();
    if let WgpuSetup::CreateNew(n) = &mut c.wgpu_setup {
        n.power_preference = wgpu::PowerPreference::LowPower;
        let base = n.device_descriptor.clone();
        n.device_descriptor =
            Arc::new(move |a| wgpu::DeviceDescriptor { memory_hints: wgpu::MemoryHints::MemoryUsage, ..base(a) });
    }
    c
}

pub fn options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        wgpu_options: gpu(),
        viewport: egui::ViewportBuilder::default()
            .with_title("Telsiz")
            .with_app_id("app.telsiz.desktop")
            .with_inner_size([1120.0, 720.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(Arc::new(icon())),
        system_font_fallback: true,
        persist_window: false,
        centered: true,
        ..Default::default()
    }
}

fn icon() -> egui::IconData {
    let img = image::load_from_memory(include_bytes!("../../assets/icon-256.png")).map(|i| i.into_rgba8()).unwrap_or_default();
    egui::IconData { width: img.width(), height: img.height(), rgba: img.into_raw() }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, h: Handle) -> Self {
        theme::install(&cc.egui_ctx);
        if let Some(rs) = &cc.wgpu_render_state {
            video::install(rs);
        }
        let name = h.state.lock().cfg.name.clone();
        Self {
            h,
            room: None,
            dialog: dialogs::Dialog::None,
            chat: chat::Chat::default(),
            chat_open: true,
            focus: None,
            full: false,
            moved: Instant::now(),
            name,
            hue: None,
            code: String::new(),
            new_room: String::new(),
        }
    }

    fn sidebar(&mut self, ui: &mut Ui, s: &State) {
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.add_space(4.0);
        egui::Panel::bottom("ben").frame(Frame::new().inner_margin(Margin { top: 10, ..Margin::ZERO })).show_separator_line(false).show(ui, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::hover());
                chip(ui, r, &s.cfg.name, person(s.cfg.hue), s.net == NetStatus::Online);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.set_width(ui.available_width() - 42.0);
                    ui.add_space(1.0);
                    ui.add(egui::Label::new(RichText::new(&s.cfg.name).font(kalin(14.5))).truncate());
                    let (t, c) = match s.net {
                        NetStatus::Online => ("Hazır", SOLUK),
                        NetStatus::Starting => ("Bağlanıyor", SOLUK),
                        NetStatus::Offline => ("İnternet yok", KIRMIZI),
                    };
                    ui.label(RichText::new(t).font(metin(12.5)).color(c));
                });
                if icon_btn(ui, ic::GEAR_SIX, "Ayarlar", 34.0, egui::Color32::TRANSPARENT, SOLUK).clicked() {
                    self.dialog = dialogs::Dialog::settings();
                }
            });
        });
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for r in &s.rooms {
                self.room_row(ui, s, r);
            }
            ui.add_space(6.0);
            let b = egui::Button::new(RichText::new("Oda ekle").font(metin(14.0)).color(SOLUK))
                .frame(false)
                .min_size(vec2(0.0, 32.0));
            if ui.add(b).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                self.dialog = dialogs::Dialog::AddRoom;
            }
        });
    }

    fn room_row(&mut self, ui: &mut Ui, s: &State, r: &RoomView) {
        let on = self.room == Some(r.id);
        let w = ui.available_width();
        let (rect, res) = ui.allocate_exact_size(vec2(w, 40.0), Sense::click());
        res.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, on, &r.name));
        let bg = if on { YUZEY } else { YUZEY.gamma_multiply(ui.ctx().animate_bool(res.id, res.hovered()) * 0.6) };
        ui.painter().rect_filled(rect, CornerRadius::same(9), bg);
        if res.has_focus() {
            ui.painter().rect_stroke(rect, CornerRadius::same(9), egui::Stroke::new(2.0, SARI), egui::StrokeKind::Inside);
        }
        let mut right = rect.right() - 12.0;
        if r.unread > 0 && !on {
            let t = if r.unread > 99 { "99".into() } else { r.unread.to_string() };
            let g = ui.painter().layout_no_wrap(t, kalin(12.0), SARI_YAZI);
            let bw = (g.size().x + 12.0).max(20.0);
            let b = Rect::from_min_size(egui::pos2(right - bw, rect.center().y - 10.0), vec2(bw, 20.0));
            ui.painter().rect_filled(b, CornerRadius::same(10), SARI);
            ui.painter().galley(b.center() - g.size() * 0.5, g, SARI_YAZI);
            right = b.left() - 6.0;
        }
        let strong = on || r.unread > 0;
        let mut job = egui::text::LayoutJob::simple_singleline(r.name.clone(), kalin(15.0), if strong { YAZI } else { SOLUK });
        job.wrap = egui::text::TextWrapping::truncate_at_width(right - rect.left() - 12.0);
        let g = ui.painter().layout_job(job);
        ui.painter().galley(egui::pos2(rect.left() + 12.0, rect.center().y - g.size().y * 0.5), g, YAZI);
        if res.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            self.select(r.id);
        }
        // İçeridekiler odanın altında
        let mut inside: Vec<(String, u8, bool)> = vec![];
        if s.my.room == Some(r.id) {
            inside.push((s.cfg.name.clone(), s.cfg.hue, s.my.muted));
        }
        inside.extend(r.members.iter().filter(|m| m.voice.room == Some(r.id)).map(|m| (m.name.clone(), m.hue, m.voice.muted)));
        for (name, hue, muted) in inside {
            let (rc, _) = ui.allocate_exact_size(vec2(w, 28.0), Sense::hover());
            let c = Rect::from_min_size(egui::pos2(rc.left() + 16.0, rc.center().y - 10.0), vec2(20.0, 20.0));
            chip(ui, c, &name, person(hue), true);
            ui.painter().text(egui::pos2(c.right() + 8.0, rc.center().y), Align2::LEFT_CENTER, &name, metin(14.0), YAZI);
            if muted {
                ui.painter().text(egui::pos2(rc.right() - 12.0, rc.center().y), Align2::RIGHT_CENTER, ic::MICROPHONE_SLASH, ikon(14.0), SOLUK);
            }
        }
    }

    fn select(&mut self, r: RoomId) {
        self.room = Some(r);
        self.focus = None;
        self.chat.jump = true;
    }

    fn header(&mut self, ui: &mut Ui, s: &State, r: &RoomView) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.set_width(ui.available_width() - 210.0);
                ui.add(egui::Label::new(RichText::new(&r.name).font(isim(25.0))).truncate());
                let (t, c) = summary(s, r);
                ui.add(egui::Label::new(RichText::new(t).font(metin(13.0)).color(c)).truncate());
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (g, t) = if self.chat_open { (ic::CHAT_CIRCLE_TEXT, "Yazışmayı gizle") } else { (ic::CHAT_CIRCLE_DOTS, "Yazışmayı aç") };
                let fg = if !self.chat_open && r.unread > 0 { SARI } else { SOLUK };
                if icon_btn(ui, g, t, 36.0, egui::Color32::TRANSPARENT, fg).clicked() {
                    self.chat_open = !self.chat_open;
                }
                let m = icon_btn(ui, ic::DOTS_THREE_VERTICAL, "Oda seçenekleri", 36.0, egui::Color32::TRANSPARENT, SOLUK);
                egui::Popup::menu(&m).show(|ui| {
                    if ui.button("Odadan ayrıl").clicked() {
                        self.dialog = dialogs::Dialog::Leave(r.id);
                    }
                });
                if quiet(ui, "Davet et").clicked() {
                    self.dialog = dialogs::Dialog::Invite(r.id);
                }
            });
        });
    }

    fn toasts(&self, ctx: &egui::Context, s: &State) {
        let Some(t) = s.toasts.last() else { return };
        egui::Area::new(egui::Id::unique("bildirim"))
            .anchor(Align2::CENTER_TOP, vec2(0.0, 16.0))
            .order(egui::Order::Tooltip)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(if t.bad { KIRMIZI } else { YUZEY_UST })
                    .corner_radius(10)
                    .inner_margin(Margin::symmetric(16, 11))
                    .show(ui, |ui| {
                        ui.set_max_width(460.0);
                        ui.label(RichText::new(&t.text).font(kalin(14.0)).color(if t.bad { KOYU_YAZI } else { YAZI }));
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn drops(&mut self, ctx: &egui::Context) {
        let Some(r) = self.room else { return };
        let files = ctx.input(|i| i.raw.dropped_files.clone());
        for f in files {
            if !f.path().as_os_str().is_empty() {
                self.h.send(Cmd::SendFile(r, f.path().into()));
            }
        }
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("birak")));
            let rc = ctx.content_rect();
            p.rect_filled(rc, 0, ZEMIN.gamma_multiply(0.85));
            p.text(rc.center(), Align2::CENTER_CENTER, "Göndermek için bırak", isim(34.0), SARI);
        }
    }

    fn keys(&mut self, ctx: &egui::Context, s: &State) {
        if self.dialog.open() || ctx.text_edit_focused() {
            return;
        }
        let (m, esc) = ctx.input(|i| (i.key_pressed(egui::Key::M) && !i.modifiers.any(), i.key_pressed(egui::Key::Escape)));
        if m && s.my.room.is_some() {
            self.h.send(Cmd::SetMuted(!s.my.muted));
        }
        if esc && self.full {
            self.set_full(ctx, false);
        }
    }

    fn set_full(&mut self, ctx: &egui::Context, on: bool) {
        self.full = on;
        self.moved = Instant::now();
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }
}

/// Bağlantı durumu, insan diliyle.
fn summary(s: &State, r: &RoomView) -> (String, egui::Color32) {
    if r.members.is_empty() {
        return ("Henüz kimse yok. Davet kodunu arkadaşına gönder.".into(), SOLUK);
    }
    let on: Vec<_> = r.members.iter().filter(|m| m.link.is_some()).collect();
    if s.net == NetStatus::Offline {
        return ("İnternet bağlantın yok, geri gelince kendiliğinden bağlanır.".into(), KIRMIZI);
    }
    if on.is_empty() {
        return ("Şu an kimse çevrimiçi değil. Yazdıkların, açtıklarında ulaşır.".into(), SOLUK);
    }
    if let [m] = on[..]
        && let Some(l) = m.link
    {
        return (format!("{}: {}", m.name, link_text(l)), if weak(l) { SARI } else { SOLUK });
    }
    let bad = on.iter().filter(|m| m.link.is_some_and(weak)).count();
    let t = format!("{} kişi çevrimiçi", on.len());
    if bad > 0 { (format!("{t}, {bad} kişinin bağlantısı zayıf"), SARI) } else { (t, SOLUK) }
}

pub fn weak(l: LinkView) -> bool {
    l.loss_permille > 30 || l.rtt_ms > 250
}

pub fn link_text(l: LinkView) -> String {
    let yol = if l.direct { "doğrudan bağlı" } else { "aktarma üzerinden bağlı" };
    let mut t = format!("{yol}, {} ms", l.rtt_ms);
    if l.loss_permille > 10 {
        t += &format!(", kayıp %{:.0}", l.loss_permille as f32 / 10.0);
    }
    t
}

pub fn open_path(p: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(p).spawn();
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(p).spawn();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(p).spawn();
}

pub fn reveal(p: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg("-R").arg(p).spawn();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
    }
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(p.parent().unwrap_or(p)).spawn();
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _f: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let state = self.h.state.clone();
        let mut s = state.lock();
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if s.attention {
            s.attention = false;
            if !focused {
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
            }
        }
        let s = &*s;
        if self.room.is_none_or(|r| s.room(r).is_none()) {
            self.room = s.rooms.last().map(|r| r.id);
            self.chat.jump = true;
        }
        if s.cfg.name.is_empty() {
            self.welcome(ui, s);
            self.toasts(&ctx, s);
            return;
        }
        self.keys(&ctx, s);
        if ctx.input(|i| i.pointer.is_moving() || i.pointer.any_down()) {
            self.moved = Instant::now();
        }
        let room = self.room.and_then(|r| s.room(r));
        if self.full && (room.is_none() || self.focus.is_none()) {
            self.set_full(&ctx, false);
        }
        if self.full {
            if let Some(r) = room {
                self.stage(ui, s, r);
            }
        } else {
            Panel::left("odalar")
                .exact_size(218.0)
                .resizable(false)
                .show_separator_line(false)
                .frame(Frame::new().fill(PANEL).inner_margin(Margin::same(12)))
                .show(ui, |ui| self.sidebar(ui, s));
            if let Some(r) = room {
                if self.chat_open {
                    Panel::right("yazisma")
                        .default_size(320.0)
                        .size_range(260.0..=520.0)
                        .show_separator_line(false)
                        .frame(Frame::new().fill(PANEL).inner_margin(Margin::same(14)))
                        .show(ui, |ui| self.chat.ui(ui, &self.h, s, r, focused));
                }
                egui::CentralPanel::default()
                    .frame(Frame::new().fill(ZEMIN).inner_margin(Margin { left: 18, right: 18, top: 14, bottom: 14 }))
                    .show(ui, |ui| {
                        self.header(ui, s, r);
                        ui.add_space(8.0);
                        self.stage(ui, s, r);
                    });
            } else {
                egui::CentralPanel::default().frame(Frame::new().fill(ZEMIN)).show(ui, |ui| self.no_room(ui));
            }
        }
        self.dialogs(&ctx, s);
        self.drops(&ctx);
        self.toasts(&ctx, s);
        if s.my.room.is_some() {
            // Konuşma ışıkları için; arka planda daha seyrek.
            ctx.request_repaint_after(Duration::from_millis(if focused { 33 } else { 120 }));
        }
    }

    fn on_exit(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.h.send(Cmd::Quit(tx));
        let _ = rx.recv_timeout(Duration::from_secs(3));
    }
}

type Tiles = HashMap<PeerId, Rect>;
