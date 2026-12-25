//! Orta alan: insanlar ve yayınlar.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, Frame, Margin, Rect, RichText, Sense, Stroke, StrokeKind, Ui, pos2,
    vec2,
};
use egui_phosphor::bold as ic;

use super::{App, Focus, Tiles, dialogs, link_text, theme::*, video, weak, widgets::*};
use crate::{
    core::{Cmd, RoomView, State},
    proto::{Kind, PeerId, VoiceState},
    video::FrameSlot,
};

const GAP: f32 = 10.0;

struct Person<'a> {
    id: PeerId,
    name: &'a str,
    color: Color32,
    voice: VoiceState,
    me: bool,
    flaky: bool,
    level: f32,
    cam: Option<Arc<FrameSlot>>,
    note: Option<String>,
}

/// `n` kutuyu alanı en iyi dolduracak sütun sayısıyla diz.
fn grid(area: Rect, n: usize) -> Vec<Rect> {
    if n == 0 {
        return vec![];
    }
    let mut best = (0.0, 1);
    for c in 1..=n {
        let rows = n.div_ceil(c);
        let w = (area.width() - GAP * (c - 1) as f32) / c as f32;
        let h = (area.height() - GAP * (rows - 1) as f32) / rows as f32;
        // Çok ince uzun kutular insan için çirkin; 1.4 oranına yakını sev.
        let r = w / h.max(1.0);
        let score = w.min(h * 1.5) * h.min(w * 1.1) * if (0.75..=2.4).contains(&r) { 1.0 } else { 0.75 };
        if score > best.0 {
            best = (score, c);
        }
    }
    let c = best.1;
    let rows = n.div_ceil(c);
    let h = (area.height() - GAP * (rows - 1) as f32) / rows as f32;
    let mut out = vec![];
    for i in 0..n {
        let row = i / c;
        let inrow = if row == rows - 1 { n - c * (rows - 1) } else { c };
        let w = (area.width() - GAP * (inrow - 1) as f32) / inrow as f32;
        let x = area.left() + (i % c) as f32 * (w + GAP);
        out.push(Rect::from_min_size(pos2(x, area.top() + row as f32 * (h + GAP)), vec2(w, h)));
    }
    out
}

fn loud(v: f32) -> f32 {
    ((20.0 * v.max(1e-5).log10() + 44.0) / 28.0).clamp(0.0, 1.0)
}

fn key_of(p: &PeerId, k: Kind) -> u64 {
    u64::from_le_bytes(p.as_bytes()[..8].try_into().unwrap_or_default()) ^ (k as u64 + 1)
}

impl App {
    fn people<'a>(&self, s: &'a State, r: &'a RoomView, inside: bool) -> Vec<Person<'a>> {
        let mut v = vec![];
        if inside {
            v.push(Person {
                id: s.me,
                name: &s.cfg.name,
                color: person(s.cfg.hue),
                voice: s.my,
                me: true,
                flaky: false,
                level: if s.my.muted { 0.0 } else { loud(self.h.audio.shared.mic_level.get()) },
                cam: s.my_cam.clone(),
                note: None,
            });
        }
        let rx = self.h.receivers.lock();
        for m in r.members.iter().filter(|m| !inside || m.voice.room == Some(r.id)) {
            v.push(Person {
                id: m.id,
                name: &m.name,
                color: person(m.hue),
                voice: if m.voice.room == Some(r.id) { m.voice } else { VoiceState::default() },
                me: false,
                flaky: m.flaky,
                level: self.h.audio.peer(&m.id).map_or(0.0, |a| loud(a.level.get())),
                cam: rx.get(&(m.id, Kind::Camera)).map(|r| r.slot.clone()),
                note: m.link.filter(|l| weak(*l) || !l.direct).map(link_text),
            });
        }
        v
    }

    pub fn stage(&mut self, ui: &mut Ui, s: &State, r: &RoomView) {
        let inside = s.my.room == Some(r.id);
        let mut area = ui.available_rect_before_wrap();
        let bar = 64.0;
        if self.full {
            ui.painter().rect_filled(area, 0, Color32::BLACK);
        } else {
            area.max.y -= bar;
        }
        let people = self.people(s, r, inside);

        // Açık ekran yayınları
        let screens: Vec<(PeerId, String, Arc<FrameSlot>, bool, u32)> = {
            let rx = self.h.receivers.lock();
            people
                .iter()
                .filter_map(|p| {
                    let x = rx.get(&(p.id, Kind::Screen))?;
                    Some((p.id, p.name.to_string(), x.slot.clone(), x.failed.load(Ordering::Relaxed), x.kbps.load(Ordering::Relaxed)))
                })
                .collect()
        };
        let cam_focus = self.focus.filter(|f| {
            f.kind == Kind::Camera && people.iter().any(|p| p.id == f.who && p.cam.is_some())
        });
        let big = screens.iter().find(|x| self.focus == Some(Focus { who: x.0, kind: Kind::Screen })).or(screens.first());
        if cam_focus.is_none() {
            self.focus = big.map(|b| Focus { who: b.0, kind: Kind::Screen });
        }

        let mut tiles = Tiles::new();
        if let Some(f) = cam_focus {
            if let Some(p) = people.iter().find(|p| p.id == f.who)
                && let Some(c) = &p.cam
            {
                let c = c.clone();
                self.big_video(ui, area, f, p.name, &c, false, 0);
            }
        } else if let Some((id, name, slot, failed, kbps)) = big {
            let mut main = area;
            if !self.full {
                let strip = (area.height() * 0.2).clamp(64.0, 120.0);
                main.max.y -= strip + GAP;
                let w = (strip * 1.5).min((area.width() - GAP * (people.len().max(1) - 1) as f32) / people.len().max(1) as f32);
                for (i, p) in people.iter().enumerate() {
                    let x = area.left() + i as f32 * (w + GAP);
                    let rc = Rect::from_min_size(pos2(x, area.bottom() - strip), vec2(w, strip));
                    self.tile(ui, rc, p, s);
                    tiles.insert(p.id, rc);
                }
            }
            self.big_video(ui, main, Focus { who: *id, kind: Kind::Screen }, name, slot, *failed, *kbps);
        } else if people.is_empty() {
            self.lonely(ui, area, r);
        } else {
            for (rc, p) in grid(area, people.len()).into_iter().zip(&people) {
                self.tile(ui, rc, p, s);
                tiles.insert(p.id, rc);
            }
        }

        if inside && !self.full {
            self.my_share(ui, area, s);
        }
        let mut b = ui.available_rect_before_wrap();
        b.min.y = b.max.y - bar + 8.0;
        let idle = self.full && self.moved.elapsed() > Duration::from_millis(2200);
        if idle {
            ui.ctx().set_cursor_icon(CursorIcon::None);
        } else {
            if self.full {
                ui.ctx().request_repaint_after(Duration::from_millis(300));
            }
            self.controls(ui, b, s, r, inside);
        }
    }

    fn lonely(&mut self, ui: &mut Ui, area: Rect, r: &RoomView) {
        ui.painter().rect_filled(area, CornerRadius::same(18), PANEL);
        let mut c = ui.new_child(egui::UiBuilder::new().max_rect(area.shrink(28.0)).layout(egui::Layout::bottom_up(egui::Align::Min)));
        if primary(&mut c, "Davet kodunu kopyala").clicked() {
            c.ctx().copy_text(r.invite.clone());
            self.dialog = dialogs::Dialog::Invite(r.id);
        }
        c.add_space(6.0);
        c.label(RichText::new("Kodu gönderdiğin kişi uygulamaya yapıştırınca burada görünür.").font(metin(15.0)).color(SOLUK));
        c.label(RichText::new("Oda hazır, bir arkadaş eksik").font(isim(34.0)));
    }

    fn tile(&mut self, ui: &mut Ui, rc: Rect, p: &Person, s: &State) {
        let on = p.voice.room.is_some();
        let id = ui.scope_id().with(("kisi", p.id));
        let res = ui.interact(rc, id, Sense::click());
        let lit = ui.ctx().animate_value_with_time(id.with("isik"), if on && !p.voice.muted { p.level } else { 0.0 }, 0.07);
        let round = CornerRadius::same((rc.height() * 0.11).clamp(10.0, 20.0) as u8);
        // Uzakta → sönük, içeride susuyor → koyu, konuşuyor → yanıyor
        let base = if !on { mix(p.color, ZEMIN, 0.80) } else { mix(p.color, ZEMIN, 0.58) };
        let fill = mix(base, p.color, lit);
        ui.painter().rect_filled(rc, round, fill);
        let mut over_video = false;
        if let Some(slot) = &p.cam {
            let (f, next) = slot.take();
            if let Some(n) = next {
                ui.ctx().request_repaint_after(n);
            }
            if let Some((n, f)) = f {
                over_video = true;
                let inner = rc.shrink(3.0);
                // Kutuyu doldur, taşan kenarı kırp.
                let k = (inner.width() / f.w as f32).max(inner.height() / f.h as f32);
                let full = Rect::from_center_size(inner.center(), vec2(f.w as f32 * k, f.h as f32 * k));
                let mut c = ui.new_child(egui::UiBuilder::new().max_rect(inner));
                c.set_clip_rect(inner.intersect(ui.clip_rect()));
                video::paint(&c, full, key_of(&p.id, Kind::Camera), n, f, p.me, 0.0);
                ui.painter().rect_stroke(rc, round, Stroke::new(3.0, fill), StrokeKind::Inside);
            }
        }
        let small = rc.height() < 150.0;
        let fs = if small { 17.0 } else { (rc.height() * 0.15).clamp(24.0, 46.0) };
        let pad = if small { 10.0 } else { 18.0 };
        let ink = if over_video {
            YAZI
        } else if lit > 0.45 {
            KOYU_YAZI
        } else if on {
            mix(p.color, YAZI, 0.72)
        } else {
            mix(p.color, SOLUK, 0.5)
        };
        let name = if p.me && !small { format!("{} (sen)", p.name) } else { p.name.to_string() };
        let mut job = egui::text::LayoutJob::simple_singleline(name, isim(fs), ink);
        job.wrap = egui::text::TextWrapping::truncate_at_width(rc.width() - pad * 2.0 - if on { fs * 1.2 } else { 0.0 });
        let g = ui.painter().layout_job(job);
        let at = pos2(rc.left() + pad, rc.bottom() - pad * 0.8 - g.size().y);
        if over_video {
            let b = Rect::from_min_size(at, g.size()).expand2(vec2(8.0, 3.0));
            ui.painter().rect_filled(b, CornerRadius::same(8), Color32::from_black_alpha(130));
        }
        let gw = g.size().x;
        ui.painter().galley(at, g, ink);
        let mut x = at.x + gw + 10.0;
        let cy = at.y + fs * 0.62;
        let mut mark = |glyph: &str| {
            ui.painter().text(pos2(x, cy), Align2::LEFT_CENTER, glyph, ikon(fs * 0.72), ink);
            x += fs * 0.95;
        };
        if on && p.voice.deaf {
            mark(ic::SPEAKER_SLASH);
        } else if on && p.voice.muted {
            mark(ic::MICROPHONE_SLASH);
        }
        let sub = if p.flaky {
            Some(("Bağlantı koptu, tekrar deneniyor".to_string(), SARI))
        } else if !on && !p.me {
            let online = p.note.is_some() || s.rooms.iter().any(|r| r.members.iter().any(|m| m.id == p.id && m.link.is_some()));
            Some((if online { "Çevrimiçi".into() } else { "Kapalı".into() }, ink))
        } else {
            p.note.clone().map(|n| (n, if over_video { YAZI } else { ink }))
        };
        if let Some((t, c)) = sub
            && !small
        {
            ui.painter().text(rc.left_top() + vec2(pad, pad * 0.8), Align2::LEFT_TOP, t, metin(13.5), c);
        }

        // İzlemediğim ekran yayını
        if !p.me && p.voice.screen.is_some() && !self.h.receivers.lock().contains_key(&(p.id, Kind::Screen)) {
            let sz = if small { vec2(rc.width() - 16.0, 30.0) } else { vec2(150.0, 38.0) };
            let b = Rect::from_center_size(rc.center() - vec2(0.0, if small { 12.0 } else { 0.0 }), sz);
            let btn = egui::Button::new(RichText::new("Ekranını izle").font(kalin(14.0)).color(SARI_YAZI)).fill(SARI).corner_radius(9);
            if ui.put(b, btn).clicked() {
                self.focus = Some(Focus { who: p.id, kind: Kind::Screen });
                self.h.send(Cmd::Watch(p.id, Kind::Screen, true));
            }
        }
        if p.cam.is_some() && res.double_clicked() {
            self.focus = Some(Focus { who: p.id, kind: Kind::Camera });
        }
        if res.hovered() {
            ui.painter().rect_stroke(rc, round, Stroke::new(2.0, p.color.gamma_multiply(0.8)), StrokeKind::Inside);
        }
        if !p.me {
            egui::Popup::menu(&res).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                ui.set_width(236.0);
                ui.label(RichText::new(p.name).font(isim(20.0)));
                if let Some(l) = s.rooms.iter().flat_map(|r| &r.members).find(|m| m.id == p.id).and_then(|m| m.link) {
                    let mut t = link_text(l);
                    if let Some(f) = t.get(..1).map(str::to_uppercase) {
                        t.replace_range(..1, &f);
                    }
                    soft(ui, t);
                }
                if on {
                    if let Some(a) = self.h.audio.peer(&p.id) {
                        soft(ui, format!("Ses gecikme payı {} ms", a.delay.load(Ordering::Relaxed)));
                    }
                }
                ui.add_space(4.0);
                ui.label("Ses düzeyi");
                let k = p.id.to_string();
                let mut v = s.cfg.peer_gain.get(&k).copied().unwrap_or(1.0) * 100.0;
                if ui.add(egui::Slider::new(&mut v, 0.0..=250.0).suffix("%").fixed_decimals(0)).changed() {
                    let mut c = s.cfg.clone();
                    c.peer_gain.insert(k, v / 100.0);
                    self.h.send(Cmd::SetConfig(Box::new(c)));
                }
            });
        }
    }

    fn big_video(&mut self, ui: &mut Ui, area: Rect, f: Focus, name: &str, slot: &Arc<FrameSlot>, failed: bool, kbps: u32) {
        let id = ui.scope_id().with("buyuk");
        let res = ui.interact(area, id, Sense::click());
        if !self.full {
            ui.painter().rect_filled(area, CornerRadius::same(14), Color32::BLACK);
        }
        let (fr, next) = slot.take();
        if let Some(n) = next {
            ui.ctx().request_repaint_after(n);
        }
        let mut line = String::new();
        if let Some((n, fr)) = fr {
            let (w, h) = (fr.w, fr.h);
            let to = video::contain(area, w, h);
            let mirror = f.who == self.h.net.ep.id();
            video::paint(ui, to, key_of(&f.who, f.kind), n, fr, mirror, if self.full { 0.0 } else { 14.0 });
            let q = match h.max(w * 9 / 16) {
                2000.. => "4K".to_string(),
                x => format!("{x}p"),
            };
            line = format!("{q}, saniyede {} kare", slot.fps());
            if kbps > 0 {
                line += &format!(", {:.1} Mbps", kbps as f32 / 1000.0).replace('.', ",");
            }
        } else {
            let t = if failed { "Bu bilgisayar yayını açamadı".to_string() } else { format!("{name} ekranını açıyor") };
            ui.painter().text(area.center(), Align2::CENTER_CENTER, t, kalin(17.0), SOLUK);
        }
        let awake = self.moved.elapsed() < Duration::from_millis(2200);
        if awake && (res.hovered() || self.full) {
            let p = area.left_top() + vec2(12.0, 12.0);
            let g = ui.painter().layout_no_wrap(if line.is_empty() { name.into() } else { format!("{name}: {line}") }, kalin(13.0), YAZI);
            let b = Rect::from_min_size(p, g.size() + vec2(20.0, 12.0));
            ui.painter().rect_filled(b, CornerRadius::same(8), Color32::from_black_alpha(170));
            ui.painter().galley(p + vec2(10.0, 6.0), g, YAZI);
            ui.ctx().request_repaint_after(Duration::from_millis(400));
            let r2 = Rect::from_min_size(area.right_top() + vec2(-92.0, 8.0), vec2(84.0, 40.0));
            let mut c = ui.new_child(egui::UiBuilder::new().max_rect(r2).layout(egui::Layout::right_to_left(egui::Align::Center)));
            let bg = Color32::from_black_alpha(170);
            let (g, t) = if self.full { (ic::CORNERS_IN, "Tam ekrandan çık") } else { (ic::CORNERS_OUT, "Tam ekran") };
            if icon_btn(&mut c, g, t, 36.0, bg, YAZI).clicked() {
                self.set_full(ui.ctx(), !self.full);
            }
            let hint = if f.kind == Kind::Screen { "İzlemeyi bırak" } else { "Küçült" };
            if icon_btn(&mut c, ic::X, hint, 36.0, bg, YAZI).clicked() {
                if self.full {
                    self.set_full(ui.ctx(), false);
                }
                self.focus = None;
                if f.kind == Kind::Screen {
                    self.h.send(Cmd::Watch(f.who, Kind::Screen, false));
                }
            }
        }
        if res.double_clicked() {
            self.set_full(ui.ctx(), !self.full);
        }
    }

    /// "Ekranın yayında" şeridi: neyi, hangi kalitede, kaç kişiye.
    fn my_share(&mut self, ui: &mut Ui, area: Rect, s: &State) {
        let opening = s.opening.contains(&Kind::Screen);
        let live = s.shares.get(&Kind::Screen).map(|x| x.live.clone());
        if live.is_none() && !opening {
            return;
        }
        let t = match &live {
            None => "Ekran paylaşımı açılıyor".to_string(),
            Some(l) => {
                let n = l.watchers.load(Ordering::Relaxed);
                if n == 0 {
                    "Ekranın yayında, henüz izleyen yok".into()
                } else {
                    let (w, h) = (l.w.load(Ordering::Relaxed), l.h.load(Ordering::Relaxed));
                    let q = match h.max(w * 9 / 16) {
                        2000.. => "4K".to_string(),
                        x => format!("{x}p"),
                    };
                    format!(
                        "Ekranın yayında: {q} {}, {} Mbps, {n} kişi izliyor",
                        l.fps.load(Ordering::Relaxed),
                        format!("{:.1}", l.kbps.load(Ordering::Relaxed) as f32 / 1000.0).replace('.', ",")
                    )
                }
            }
        };
        egui::Area::new(egui::Id::unique("yayinim")).fixed_pos(area.left_top() + vec2(12.0, 12.0)).order(egui::Order::Middle).show(ui.ctx(), |ui| {
            Frame::new().fill(SARI).corner_radius(10).inner_margin(Margin { left: 14, right: 6, top: 5, bottom: 5 }).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(t).font(kalin(13.5)).color(SARI_YAZI));
                    let b = egui::Button::new(RichText::new("Durdur").font(kalin(13.5)).color(SARI))
                        .fill(SARI_YAZI)
                        .corner_radius(7)
                        .min_size(vec2(0.0, 28.0));
                    if ui.add(b).clicked() {
                        self.h.send(Cmd::StopShare(Kind::Screen));
                    }
                });
            });
        });
    }

    fn controls(&mut self, ui: &mut Ui, b: Rect, s: &State, r: &RoomView, inside: bool) {
        if !inside {
            let mut c = ui.new_child(egui::UiBuilder::new().max_rect(b).layout(egui::Layout::left_to_right(egui::Align::Center)));
            if primary(&mut c, "Odaya gir").clicked() {
                self.h.send(Cmd::JoinVoice(r.id));
            }
            let names: Vec<&str> = r.members.iter().filter(|m| m.voice.room == Some(r.id)).map(|m| m.name.as_str()).collect();
            let t = match names[..] {
                [] => "Mikrofonun açılır, arkadaşların duyar.".to_string(),
                [a] => format!("{a} içeride."),
                _ => format!("{} içeride.", names.join(", ")),
            };
            c.add_space(6.0);
            soft(&mut c, t);
            return;
        }
        let n = 5.0;
        let sz = 46.0;
        let w = n * sz + (n - 1.0) * 12.0 + 24.0;
        let box_ = Rect::from_center_size(b.center(), vec2(w, 58.0));
        if self.full {
            ui.painter().rect_filled(box_, CornerRadius::same(29), Color32::from_black_alpha(190));
        }
        let mut c = ui.new_child(
            egui::UiBuilder::new().max_rect(box_.shrink2(vec2(12.0, 6.0))).layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        c.spacing_mut().item_spacing.x = 12.0;
        let off = |on: bool| if on { (YUZEY, YAZI) } else { (YAZI, ZEMIN) };
        let (bg, fg) = off(!s.my.muted);
        let (g, t) = if s.my.muted { (ic::MICROPHONE_SLASH, "Mikrofonu aç (M)") } else { (ic::MICROPHONE, "Mikrofonu kapat (M)") };
        if icon_btn(&mut c, g, t, sz, bg, fg).clicked() {
            self.h.send(Cmd::SetMuted(!s.my.muted));
        }
        let (bg, fg) = off(!s.my.deaf);
        let (g, t) = if s.my.deaf { (ic::SPEAKER_SLASH, "Sesi aç") } else { (ic::HEADPHONES, "Sesi ve mikrofonu kapat") };
        if icon_btn(&mut c, g, t, sz, bg, fg).clicked() {
            self.h.send(Cmd::SetDeaf(!s.my.deaf));
        }
        let live = |on: bool| if on { (SARI, SARI_YAZI) } else { (YUZEY, YAZI) };
        let cam = s.shares.contains_key(&Kind::Camera) || s.opening.contains(&Kind::Camera);
        let (bg, fg) = live(cam);
        if icon_btn(&mut c, ic::VIDEO_CAMERA, if cam { "Kamerayı kapat" } else { "Kamerayı aç" }, sz, bg, fg).clicked() {
            self.h.send(if cam {
                Cmd::StopShare(Kind::Camera)
            } else {
                Cmd::Share(Kind::Camera, crate::video::Target::Camera(s.cfg.camera.clone()))
            });
        }
        let scr = s.shares.contains_key(&Kind::Screen) || s.opening.contains(&Kind::Screen);
        let (bg, fg) = live(scr);
        if icon_btn(&mut c, ic::MONITOR_ARROW_UP, if scr { "Paylaşımı durdur" } else { "Ekran paylaş" }, sz, bg, fg).clicked() {
            if scr {
                self.h.send(Cmd::StopShare(Kind::Screen));
            } else {
                self.dialog = dialogs::Dialog::share(&self.h);
            }
        }
        if icon_btn(&mut c, ic::SIGN_OUT, "Odadan çık", sz, KIRMIZI, KOYU_YAZI).clicked() {
            if self.full {
                self.set_full(ui.ctx(), false);
            }
            self.h.send(Cmd::LeaveVoice);
        }
        if let Some(e) = self.h.audio.shared.error.lock().as_ref() {
            ui.painter().text(box_.center_top() - vec2(0.0, 4.0), Align2::CENTER_BOTTOM, e, kalin(13.5), KIRMIZI);
        }
    }
}
