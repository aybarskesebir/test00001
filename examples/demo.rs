//! Arayüzü sahte arkadaşlarla açar (Linux'ta geliştirme ve ekran görüntüsü için).
//! `cargo run --example demo -- <sahne>`; sahneler: bos, lobi, ses, ekran, kamera

use std::{path::PathBuf, sync::Arc, time::Duration};

use telsiz::{
    audio::Fake,
    core::{self, Cmd, Handle, Opts},
    proto::Kind,
    store::{Config, Store},
    ui,
    video::Target,
};

fn boot(name: &str, hue: u8, talk: f32, repaint: core::Repaint) -> Handle {
    let dir: PathBuf = std::env::temp_dir().join(format!("telsiz-demo-{}", rand::random::<u32>()));
    let s = Store::open(dir.clone()).expect("dizin");
    s.save_config(&Config { name: name.into(), hue, noise: telsiz::store::Noise::Off, echo: false, agc: false, ..Default::default() }).expect("ayar");
    let mut n = 0u64;
    core::start(
        Opts {
            dir: dir.clone(),
            downloads: dir,
            local_only: true,
            fake_audio: Some(Fake {
                mic: Box::new(move |b| {
                    for x in b {
                        let t = n as f32 / 48_000.0;
                        let e = ((t * 5.0).sin() * (t * 1.7 + talk).sin()).max(0.0);
                        *x = (1..14).map(|h| (t * 880.0 * h as f32).sin() / h as f32).sum::<f32>() * 0.18 * e * talk.min(1.0);
                        n += 1;
                    }
                }),
                speaker: Box::new(|_| {}),
            }),
        },
        repaint,
    )
    .expect("çekirdek")
}

/// Mac ve Windows'ta gerçek ekran, Linux'ta sentetik görüntü
fn screen() -> Target {
    if cfg!(target_os = "linux") {
        return Target::Test { w: 1920, h: 1080, fps: 30 };
    }
    let v = telsiz::video::list_screens().expect("ekran listesi");
    println!("ekranlar: {v:?}");
    v[0].target.clone()
}

fn main() -> eframe::Result {
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).try_init();
    let scene = std::env::args().nth(1).unwrap_or("ses".into());
    let slot: Arc<std::sync::OnceLock<eframe::egui::Context>> = Arc::default();
    let s = slot.clone();
    let rp: core::Repaint = Arc::new(move || {
        if let Some(c) = s.get() {
            c.request_repaint();
        }
    });
    let me = boot(if scene == "ilk" { "" } else { "Aybars" }, 5, 0.0, rp);
    let quiet: core::Repaint = Arc::new(|| {});
    let mut pals = vec![];
    if !matches!(scene.as_str(), "ilk" | "odasiz" | "bos") {
        pals = vec![boot("Damla", 0, 1.3, quiet.clone()), boot("Can", 3, 0.0, quiet.clone())];
    }
    let all: Vec<&Handle> = std::iter::once(&me).chain(&pals).collect();
    for a in &all {
        for b in &all {
            let port = b.net.ep.bound_sockets().iter().find(|s| s.is_ipv4()).map_or(0, |s| s.port());
            a.net.hints.lock().insert(b.net.ep.id(), vec![([127, 0, 0, 1], port).into()]);
        }
    }
    if !matches!(scene.as_str(), "ilk" | "odasiz") {
        if !pals.is_empty() {
            me.send(Cmd::CreateRoom("Oyun gecesi".into()));
        }
        me.send(Cmd::CreateRoom("Bizim oda".into()));
    }
    let nap = |ms| std::thread::sleep(Duration::from_millis(ms));
    nap(300);
    if !pals.is_empty() {
        let (r, code) = {
            let s = me.state.lock();
            (s.rooms[1].id, s.rooms[1].invite.clone())
        };
        for p in &pals {
            p.send(Cmd::JoinInvite(code.clone()));
        }
        nap(2500);
        let say = |h: &Handle, t: &str| {
            h.send(Cmd::Send(r, t.into()));
            nap(120);
        };
        say(&pals[0], "ciao! sesim geliyor mu");
        say(&me, "çok net geliyor, Discord'dan iyi");
        say(&pals[0], "Torino'da kar yağıyor ❄️ fotoğraf atıyorum");
        let img = std::env::temp_dir().join("torino.png");
        let g = image::RgbImage::from_fn(900, 560, |x, y| {
            let m = 300.0 + 90.0 * ((x as f32) * 0.011).sin() + 40.0 * ((x as f32) * 0.037).sin();
            let snow = (x.wrapping_mul(7919) ^ y.wrapping_mul(104729)) % 977 < 6;
            if snow { image::Rgb([250, 250, 255]) } else if y as f32 > m { image::Rgb([214, 226, 236]) } else { image::Rgb([96 + (y / 6) as u8, 128 + (y / 6) as u8, 160 + (y / 8) as u8]) }
        });
        let _ = g.save(&img);
        pals[0].send(Cmd::SendFile(r, img));
        nap(500);
        say(&pals[1], "akşam oyun var mı? şuna bakın https://store.steampowered.com");
        let doc = std::env::temp_dir().join("bütçe planı ocak.xlsx");
        let _ = std::fs::write(&doc, vec![7u8; 2_340_000]);
        me.send(Cmd::SendFile(r, doc));
        nap(300);
        say(&me, "21.30 gibi");
        if scene != "lobi" {
            me.send(Cmd::JoinVoice(r));
        }
        pals[0].send(Cmd::JoinVoice(r));
        if scene == "kamera" {
            pals[0].send(Cmd::Share(Kind::Camera, Target::Camera(None)));
            me.send(Cmd::Share(Kind::Camera, Target::Camera(None)));
        }
        if scene == "ekran" {
            pals[1].send(Cmd::JoinVoice(r));
            pals[1].send(Cmd::SetMuted(true));
            // Gerçekteki gibi pencere açıkken başlasın.
            let d = pals[0].clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                d.send(Cmd::Share(Kind::Screen, screen()));
            });
        }
        if scene == "yayinim" {
            me.send(Cmd::Share(Kind::Screen, Target::Test { w: 1280, h: 720, fps: 30 }));
        }
    }
    let (st, rx, id) = (pals.first().map(|p| p.state.clone()), me.receivers.clone(), pals.first().map(|p| p.net.ep.id()));
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        let (Some(st), Some(id)) = (&st, id) else { return };
        for (k, v) in &st.lock().shares {
            use std::sync::atomic::Ordering::Relaxed;
            let l = &v.live;
            println!("gönderen {k:?}: {}x{}@{} {} kbps hevc={} izleyen={}", l.w.load(Relaxed), l.h.load(Relaxed), l.fps.load(Relaxed), l.kbps.load(Relaxed), l.hevc.load(Relaxed), l.watchers.load(Relaxed));
        }
        if let Some(r) = rx.lock().get(&(id, Kind::Screen)) {
            println!("izleyen: {:?} {} fps {} kbps", r.slot.size(), r.slot.fps(), r.kbps.load(std::sync::atomic::Ordering::Relaxed));
        }
    });
    eframe::run_native(
        "Telsiz",
        ui::options(),
        Box::new(move |cc| {
            let _ = slot.set(cc.egui_ctx.clone());
            let _keep = pals;
            std::mem::forget(_keep);
            Ok(Box::new(ui::App::new(cc, me)))
        }),
    )
}
