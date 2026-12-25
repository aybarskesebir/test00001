//! Karşılama, oda ekleme, davet, ekran seçme, ayarlar.

use std::sync::atomic::Ordering;

use crossbeam_channel::Receiver;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, Frame, Layout, Margin, Modal, Rect, RichText, Sense, Stroke, StrokeKind,
    Ui, vec2,
};
use egui_phosphor::bold as ic;

use super::{App, theme::*, widgets::*};
use crate::{
    audio,
    core::{Cmd, Handle, State},
    proto::{Kind, RoomId},
    store::{Config, Noise, Quality},
    video::{self, Target, TargetInfo},
};

type Devices = (Vec<String>, Vec<String>);

pub enum Dialog {
    None,
    AddRoom,
    Invite(RoomId),
    Leave(RoomId),
    Share { rx: Receiver<std::result::Result<Vec<TargetInfo>, String>>, list: Option<std::result::Result<Vec<TargetInfo>, String>> },
    Settings { rx: Receiver<Devices>, dev: Option<Devices>, cams: Vec<(String, String)> },
}

impl Dialog {
    pub fn open(&self) -> bool {
        !matches!(self, Dialog::None)
    }
    pub fn settings() -> Self {
        Dialog::Settings { rx: audio::list_devices(), dev: None, cams: video::list_cameras() }
    }
    pub fn share(h: &Handle) -> Self {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let _ = h;
        std::thread::spawn(move || {
            let _ = tx.send(video::list_screens().map_err(|e| format!("{e:#}")));
        });
        Dialog::Share { rx, list: None }
    }
}

fn field(ui: &mut Ui, s: &mut String, hint: &str, w: f32) -> egui::Response {
    ui.add(
        egui::TextEdit::singleline(s)
            .hint_text(RichText::new(hint).color(SOLUK))
            .font(metin(16.0))
            .frame(Frame::new().fill(YUZEY).corner_radius(10).inner_margin(Margin::symmetric(14, 11)))
            .desired_width(w - 28.0)
            .char_limit(2000),
    )
}

fn swatches(ui: &mut Ui, cur: usize) -> Option<u8> {
    let mut hit = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
        for (i, c) in KISILER.iter().enumerate() {
            let (r, res) = ui.allocate_exact_size(vec2(29.0, 34.0), Sense::click());
            res.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, i == cur, format!("Renk {}", i + 1)));
            ui.painter().rect_filled(r, CornerRadius::same(10), *c);
            if i == cur || res.has_focus() {
                ui.painter().rect_stroke(r.expand(3.0), CornerRadius::same(12), Stroke::new(2.5, YAZI), StrokeKind::Outside);
            }
            if res.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                hit = Some(i as u8);
            }
        }
    });
    hit
}

fn title(ui: &mut Ui, t: &str) -> bool {
    let mut close = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(t).font(isim(24.0)));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            close = icon_btn(ui, ic::X, "Kapat", 32.0, Color32::TRANSPARENT, SOLUK).clicked();
        });
    });
    ui.add_space(6.0);
    close
}

fn section(ui: &mut Ui, t: &str) {
    ui.add_space(16.0);
    ui.label(RichText::new(t).font(kalin(16.0)));
    ui.add_space(2.0);
}

impl App {
    pub fn welcome(&mut self, ui: &mut Ui, s: &State) {
        let hue = self.hue.unwrap_or(s.cfg.hue % KISILER.len() as u8);
        let c = person(hue);
        let all = ui.available_rect_before_wrap();
        ui.painter().rect_filled(all, 0, ZEMIN);
        // Sağdaki blok, odada nasıl görüneceğinin kendisi.
        let (l, r) = all.split_left_right_at_fraction(0.52);
        let card = r.shrink2(vec2(28.0, 28.0));
        let t = ui.input(|i| i.time) as f32;
        let k = ((t * 2.6).sin() * (t * 1.1).sin()).max(0.0);
        ui.painter().rect_filled(card, CornerRadius::same(22), mix(mix(c, ZEMIN, 0.5), c, 0.35 + 0.65 * k));
        let n = if self.name.trim().is_empty() { "Sen" } else { self.name.trim() };
        let mut job = egui::text::LayoutJob::simple_singleline(n.into(), isim(64.0), KOYU_YAZI);
        job.wrap = egui::text::TextWrapping::truncate_at_width(card.width() - 56.0);
        let g = ui.painter().layout_job(job);
        ui.painter().galley(card.left_bottom() + vec2(28.0, -22.0 - g.size().y), g, KOYU_YAZI);
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));

        let w = (l.width() - 88.0).min(400.0);
        let area = Rect::from_center_size(l.center(), vec2(w, 380.0));
        let mut u = ui.new_child(egui::UiBuilder::new().max_rect(area).layout(Layout::top_down(Align::Min)));
        u.label(RichText::new("Telsiz").font(isim(44.0)));
        u.label(RichText::new("Arkadaşlarınla tek oda, hep açık. Ses, ekran ve yazı doğrudan aranızda gider.").font(metin(15.5)).color(SOLUK));
        u.add_space(18.0);
        u.label(RichText::new("Adın").font(kalin(14.5)));
        let f = field(&mut u, &mut self.name, "Arkadaşların bunu görür", w);
        if self.name.is_empty() && !f.has_focus() && u.memory(|m| m.focused().is_none()) {
            f.request_focus();
        }
        u.add_space(8.0);
        u.label(RichText::new("Rengin").font(kalin(14.5)));
        if let Some(h) = swatches(&mut u, hue as usize) {
            self.hue = Some(h);
        }
        u.add_space(18.0);
        let ok = !self.name.trim().is_empty();
        let go = u.add_enabled_ui(ok, |u| primary(u, "Başla")).inner.clicked()
            || (ok && f.lost_focus() && u.input(|i| i.key_pressed(egui::Key::Enter)));
        if go {
            let mut c = s.cfg.clone();
            c.name = self.name.trim().chars().take(24).collect();
            c.hue = hue;
            self.h.send(Cmd::SetConfig(Box::new(c)));
        }
    }

    pub fn no_room(&mut self, ui: &mut Ui) {
        let all = ui.available_rect_before_wrap();
        let w = (all.width() - 80.0).min(460.0);
        let mut u = ui.new_child(
            egui::UiBuilder::new().max_rect(Rect::from_center_size(all.center(), vec2(w, 360.0))).layout(Layout::top_down(Align::Min)),
        );
        u.label(RichText::new("Bir oda aç ya da davete katıl").font(isim(30.0)));
        u.add_space(10.0);
        self.add_room(&mut u, w);
    }

    fn add_room(&mut self, ui: &mut Ui, w: f32) -> bool {
        let mut done = false;
        ui.label(RichText::new("Davet kodun varsa").font(kalin(14.5)));
        ui.horizontal(|ui| {
            let f = field(ui, &mut self.code, "Kodu buraya yapıştır", w - 100.0);
            let go = ui.add_enabled_ui(!self.code.trim().is_empty(), |ui| primary(ui, "Katıl")).inner.clicked()
                || (f.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.code.trim().is_empty());
            if go {
                self.h.send(Cmd::JoinInvite(std::mem::take(&mut self.code)));
                self.room = None;
                done = true;
            }
        });
        ui.add_space(18.0);
        ui.label(RichText::new("Yoksa yeni oda").font(kalin(14.5)));
        ui.horizontal(|ui| {
            let f = field(ui, &mut self.new_room, "Odanın adı", w - 100.0);
            let go = ui.add_enabled_ui(!self.new_room.trim().is_empty(), |ui| quiet(ui, "Aç")).inner.clicked()
                || (f.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.new_room.trim().is_empty());
            if go {
                self.h.send(Cmd::CreateRoom(std::mem::take(&mut self.new_room)));
                self.room = None;
                done = true;
            }
        });
        done
    }

    pub fn dialogs(&mut self, ctx: &egui::Context, s: &State) {
        let mut dlg = std::mem::replace(&mut self.dialog, Dialog::None);
        if !dlg.open() {
            return;
        }
        let wide: f32 = match dlg {
            Dialog::Settings { .. } => 520.0,
            Dialog::Share { .. } => 540.0,
            _ => 440.0,
        };
        let mut close = false;
        let m = Modal::new(egui::Id::unique("pencere"))
            .backdrop_color(Color32::from_black_alpha(130))
            .frame(Frame::new().fill(PANEL).corner_radius(16).inner_margin(Margin::same(22)))
            .show(ctx, |ui| {
                ui.set_width(wide.min(ctx.content_rect().width() - 80.0));
                let w = ui.available_width();
                match &mut dlg {
                    Dialog::None => {}
                    Dialog::AddRoom => {
                        close = title(ui, "Oda ekle");
                        close |= self.add_room(ui, w);
                    }
                    Dialog::Invite(r) => {
                        close = title(ui, "Arkadaşını davet et");
                        let Some(r) = s.room(*r) else {
                            close = true;
                            return;
                        };
                        ui.label("Bu kodu arkadaşına gönder, uygulamada \"Katıl\" alanına yapıştırsın.");
                        ui.add_space(4.0);
                        Frame::new().fill(ZEMIN).corner_radius(10).inner_margin(Margin::same(12)).show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(&r.invite).font(egui::FontId::monospace(12.5)).color(SOLUK)).wrap().selectable(true));
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let id = ui.scope_id().with("kopya");
                            let at: Option<f64> = ui.data(|d| d.get_temp(id));
                            let now = ui.input(|i| i.time);
                            let ok = at.is_some_and(|t| now - t < 2.0);
                            if primary(ui, if ok { "Kopyalandı" } else { "Kodu kopyala" }).clicked() {
                                ui.ctx().copy_text(r.invite.clone());
                                ui.data_mut(|d| d.insert_temp(id, now));
                                ui.ctx().request_repaint_after(std::time::Duration::from_secs(2));
                            }
                            soft(ui, "Kodu bilen herkes odaya girer.");
                        });
                    }
                    Dialog::Leave(id) => {
                        let Some(r) = s.room(*id) else {
                            close = true;
                            return;
                        };
                        close = title(ui, &format!("\"{}\" odasından ayrıl", r.name));
                        ui.label("Oda ve mesajları bu bilgisayardan silinir. Geri dönmek için yeniden davet kodu gerekir.");
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let b = egui::Button::new(RichText::new("Ayrıl").font(kalin(14.5)).color(KOYU_YAZI)).fill(KIRMIZI).corner_radius(9);
                            if ui.add(b).clicked() {
                                self.h.send(Cmd::LeaveRoom(*id));
                                close = true;
                            }
                            close |= quiet(ui, "Vazgeç").clicked();
                        });
                    }
                    Dialog::Share { rx, list } => {
                        close = title(ui, "Ne paylaşacaksın?");
                        if let Ok(l) = rx.try_recv() {
                            *list = Some(l);
                        }
                        close |= self.share(ui, s, list.as_ref());
                    }
                    Dialog::Settings { rx, dev, cams } => {
                        if let Ok(d) = rx.try_recv() {
                            *dev = Some(d);
                        }
                        close = title(ui, "Ayarlar");
                        let max = ctx.content_rect().height() - 170.0;
                        egui::ScrollArea::vertical().max_height(max).min_scrolled_height(max.min(620.0)).show(ui, |ui| {
                            ui.set_width(w - 10.0);
                            self.settings(ui, s, dev.as_ref(), cams);
                        });
                    }
                }
            });
        if close || m.should_close() {
            if matches!(dlg, Dialog::Settings { .. }) {
                self.h.audio.shared.loopback.store(false, Ordering::Relaxed);
            }
            return;
        }
        // İçerideki bir düğme başka pencere açtıysa onu ezme.
        if !self.dialog.open() {
            self.dialog = dlg;
        }
    }

    fn share(&mut self, ui: &mut Ui, s: &State, list: Option<&std::result::Result<Vec<TargetInfo>, String>>) -> bool {
        let mut done = false;
        match list {
            None => {
                soft(ui, "Ekranlar listeleniyor");
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(80));
            }
            Some(Err(e)) => {
                ui.label(e);
                #[cfg(target_os = "macos")]
                if quiet(ui, "Sistem Ayarları'nı aç").clicked() {
                    let _ = std::process::Command::new("open")
                        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
                        .spawn();
                }
                return false;
            }
            Some(Ok(v)) => {
                egui::ScrollArea::vertical().max_height((ui.ctx().content_rect().height() - 330.0).max(140.0)).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    for t in v {
                        let screen = !matches!(t.target, Target::Window(_));
                        let w = ui.available_width() - 8.0;
                        let (r, res) = ui.allocate_exact_size(vec2(w, 52.0), Sense::click());
                        res.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &t.title));
                        let k = ui.ctx().animate_bool(res.id, res.hovered() || res.has_focus());
                        ui.painter().rect_filled(r, CornerRadius::same(10), mix(YUZEY, YUZEY_UST, k));
                        ui.painter().text(
                            r.left_center() + vec2(28.0, 0.0),
                            egui::Align2::CENTER_CENTER,
                            if screen { ic::MONITOR } else { ic::APP_WINDOW },
                            ikon(22.0),
                            if screen { SARI } else { SOLUK },
                        );
                        let line = |txt: &str, f, c| {
                            let mut j = egui::text::LayoutJob::simple_singleline(txt.into(), f, c);
                            j.wrap = egui::text::TextWrapping::truncate_at_width(w - 70.0);
                            ui.painter().layout_job(j)
                        };
                        ui.painter().galley(r.left_top() + vec2(54.0, 8.0), line(&t.title, kalin(14.5), YAZI), YAZI);
                        ui.painter().galley(r.left_top() + vec2(54.0, 28.0), line(&t.detail, metin(12.5), SOLUK), SOLUK);
                        if res.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                            self.h.send(Cmd::Share(Kind::Screen, t.target.clone()));
                            done = true;
                        }
                    }
                });
            }
        }
        ui.add_space(8.0);
        let mut c = s.cfg.clone();
        let mut ch = toggle(ui, &mut c.share_audio, "Bilgisayarın sesini de gönder", "Oyun, film, müzik. Arkadaşının kendi sesi geri gitmez.");
        ch |= quality(ui, &mut c);
        if ch {
            self.h.send(Cmd::SetConfig(Box::new(c)));
        }
        done
    }

    fn settings(&mut self, ui: &mut Ui, s: &State, dev: Option<&Devices>, cams: &[(String, String)]) {
        let mut c = s.cfg.clone();
        let mut ch = false;

        ui.label(RichText::new("Sen").font(kalin(16.0)));
        if field(ui, &mut self.name, "Adın", 300.0).changed() {
            let n: String = self.name.trim().chars().take(24).collect();
            if !n.is_empty() {
                c.name = n;
                ch = true;
            }
        }
        if let Some(h) = swatches(ui, c.hue as usize % KISILER.len()) {
            c.hue = h;
            ch = true;
        }

        section(ui, "Ses");
        let empty = (vec![], vec![]);
        let (ins, outs) = dev.unwrap_or(&empty);
        ch |= device(ui, "mic", "Mikrofon", ins, &mut c.input);
        ch |= gain(ui, "Mikrofon düzeyi", &mut c.in_gain);
        ui.horizontal(|ui| {
            let sh = &self.h.audio.shared;
            let on = sh.loopback.load(Ordering::Relaxed);
            if quiet(ui, if on { "Denemeyi bitir" } else { "Mikrofonu dene" }).clicked() {
                sh.loopback.store(!on, Ordering::Relaxed);
            }
            meter(ui, if on || s.my.room.is_some() { sh.mic_level.get() } else { 0.0 }, 220.0);
            if on {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
            }
        });
        if self.h.audio.shared.loopback.load(Ordering::Relaxed) {
            soft(ui, "Konuş, kendini duyacaksın. Kulaklık tak ki ses dönmesin.");
        }
        ch |= device(ui, "spk", "Hoparlör", outs, &mut c.output);
        ch |= gain(ui, "Hoparlör düzeyi", &mut c.out_gain);
        ui.add_space(6.0);
        ui.label("Gürültü engelleme");
        ui.horizontal(|ui| {
            for (v, t) in [(Noise::Off, "Kapalı"), (Noise::Normal, "Normal"), (Noise::Strong, "Güçlü")] {
                ch |= pick(ui, &mut c.noise, v, t);
            }
        });
        soft(
            ui,
            match c.noise {
                Noise::Off => "Ses olduğu gibi gider. Enstrüman çalıyorsan bunu seç.",
                Noise::Normal => "Fan, uğultu gibi sabit sesleri alır.",
                Noise::Strong => "Klavye, sokak, köpek sesini de alır; ses biraz daha işlenmiş duyulur.",
            },
        );
        ui.add_space(4.0);
        ch |= toggle(ui, &mut c.echo, "Yankı engelleme", "Hoparlörden çıkan ses mikrofona geri dönmesin.");
        ch |= toggle(ui, &mut c.agc, "Ses seviyesini dengele", "Uzaktan konuşunca açar, bağırınca kısar.");
        ch |= toggle(ui, &mut c.sounds, "Uygulama sesleri", "Odaya giren, çıkan, yeni mesaj.");

        section(ui, "Görüntü");
        ch |= quality(ui, &mut c);
        if !cams.is_empty() {
            ui.label("Kamera");
            let cur = cams.iter().find(|x| Some(&x.0) == c.camera.as_ref()).map_or("Otomatik", |x| x.1.as_str());
            egui::ComboBox::from_id_salt("kam").selected_text(cur).width(ui.available_width() - 20.0).show_ui(ui, |ui| {
                ch |= ui.selectable_value(&mut c.camera, None, "Otomatik").changed();
                for (id, n) in cams {
                    ch |= ui.selectable_value(&mut c.camera, Some(id.clone()), n).changed();
                }
            });
        }

        section(ui, "Bağlantı");
        soft(ui, "Doğrudan bağlantı kurulamazsa ses ve görüntü bir aktarma sunucusundan geçer (şifreli). Kendi sunucun varsa adresini yaz; boş bırakırsan ortak sunucu kullanılır.");
        let mut r = c.relay.clone().unwrap_or_default();
        if field(ui, &mut r, "https://", ui.available_width() - 12.0).changed() {
            c.relay = Some(r.trim().to_string()).filter(|r| !r.is_empty());
            ch = true;
        }
        ui.add_space(10.0);
        soft(ui, format!("Telsiz {}", env!("CARGO_PKG_VERSION")));
        if ch {
            self.h.send(Cmd::SetConfig(Box::new(c)));
        }
    }
}

fn pick<T: PartialEq + Copy>(ui: &mut Ui, cur: &mut T, v: T, t: &str) -> bool {
    let on = *cur == v;
    let b = egui::Button::new(RichText::new(t).font(kalin(13.5)).color(if on { SARI_YAZI } else { YAZI }))
        .fill(if on { SARI } else { YUZEY })
        .corner_radius(9);
    let hit = ui.add(b).on_hover_cursor(CursorIcon::PointingHand).clicked() && !on;
    if hit {
        *cur = v;
    }
    hit
}

fn quality(ui: &mut Ui, c: &mut Config) -> bool {
    let mut ch = false;
    ui.label("Yayın kalitesi");
    egui::ComboBox::from_id_salt("kalite").selected_text(c.quality.label()).width(ui.available_width() - 20.0).show_ui(ui, |ui| {
        for q in [Quality::Auto, Quality::Q1440, Quality::Q1080, Quality::Low] {
            ch |= ui.selectable_value(&mut c.quality, q, q.label()).changed();
        }
    });
    ch
}

fn device(ui: &mut Ui, id: &str, name: &str, list: &[String], cur: &mut Option<String>) -> bool {
    let mut ch = false;
    ui.label(name);
    egui::ComboBox::from_id_salt(id)
        .selected_text(cur.clone().unwrap_or_else(|| "Otomatik".into()))
        .width(ui.available_width() - 20.0)
        .show_ui(ui, |ui| {
            ch |= ui.selectable_value(cur, None, "Otomatik").changed();
            for d in list {
                ch |= ui.selectable_value(cur, Some(d.clone()), d).changed();
            }
        });
    ch
}

fn gain(ui: &mut Ui, name: &str, v: &mut f32) -> bool {
    let mut p = *v * 100.0;
    ui.horizontal(|ui| {
        ui.add_sized(vec2(130.0, 20.0), egui::Label::new(RichText::new(name).font(metin(13.5)).color(SOLUK)).halign(Align::Min));
        let r = ui.add(egui::Slider::new(&mut p, 0.0..=200.0).suffix("%").fixed_decimals(0));
        if r.changed() {
            *v = p / 100.0;
        }
        r.changed()
    })
    .inner
}
