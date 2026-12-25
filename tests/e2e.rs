//! Gerçek ağ yığını üzerinden uçtan uca denemeler: her "bilgisayar" ayrı bir
//! çekirdek, ses kartı yerine sahte uçlar, ekran yerine sentetik görüntü.
#![cfg(target_os = "linux")]

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use telsiz::{
    audio::Fake,
    core::{self, Cmd, Handle, Opts},
    proto::{Body, Kind, RoomId},
    store::{Config, Noise, Quality, Store},
    video::{Target, VideoFrame},
};

struct Pc {
    h: Handle,
    heard: Arc<Mutex<Vec<f32>>>,
    talk: Arc<AtomicBool>,
    dir: PathBuf,
}

impl Drop for Pc {
    fn drop(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.h.send(Cmd::Quit(tx));
        let _ = rx.recv_timeout(Duration::from_secs(3));
    }
}

fn boot(name: &str, dir: PathBuf, hz: f32) -> Pc {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let s = Store::open(dir.clone()).unwrap();
    s.save_config(&Config {
        name: name.into(),
        noise: Noise::Off,
        echo: false,
        agc: false,
        sounds: false,
        quality: Quality::Auto,
        ..Default::default()
    })
    .unwrap();
    std::fs::create_dir_all(dir.join("indirilen")).unwrap();
    let heard = Arc::new(Mutex::new(vec![]));
    let talk = Arc::new(AtomicBool::new(true));
    let (hd, tk) = (heard.clone(), talk.clone());
    let mut n = 0u64;
    let h = core::start(
        Opts {
            dir: dir.clone(),
            downloads: dir.join("indirilen"),
            local_only: true,
            fake_audio: Some(Fake {
                mic: Box::new(move |b| {
                    for x in b {
                        let on = tk.load(Ordering::Relaxed) as u8 as f32;
                        *x = (n as f32 / 48_000.0 * hz * std::f32::consts::TAU).sin() * 0.3 * on;
                        n = (n + 1) % 48_000_000;
                    }
                }),
                speaker: Box::new(move |b| hd.lock().extend(b.iter().step_by(2))),
            }),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    Pc { h, heard, talk, dir }
}

fn tmp(n: &str) -> PathBuf {
    std::env::temp_dir().join(format!("telsiz-e2e-{n}-{}", rand::random::<u32>()))
}

/// Keşif sunucusu olmadan: herkes herkesin adresini bilsin.
fn introduce(pcs: &[&Pc]) {
    for a in pcs {
        for b in pcs {
            let port = b.h.net.ep.bound_sockets().iter().find(|s| s.is_ipv4()).unwrap().port();
            a.h.net.hints.lock().insert(b.h.net.ep.id(), vec![([127, 0, 0, 1], port).into()]);
        }
    }
}

fn wait(what: &str, secs: f32, mut f: impl FnMut() -> bool) -> f32 {
    let t = Instant::now();
    while t.elapsed().as_secs_f32() < secs {
        if f() {
            return t.elapsed().as_secs_f32();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("olmadı ({secs} sn): {what}");
}

fn room(p: &Pc) -> RoomId {
    p.h.state.lock().rooms[0].id
}
fn invite(p: &Pc) -> String {
    p.h.state.lock().rooms[0].invite.clone()
}
fn online(p: &Pc) -> usize {
    p.h.state.lock().rooms.first().map_or(0, |r| r.members.iter().filter(|m| m.link.is_some()).count())
}
fn texts(p: &Pc) -> Vec<String> {
    let s = p.h.state.lock();
    s.rooms[0]
        .log
        .msgs
        .iter()
        .filter_map(|m| match &m.body {
            Body::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}
/// Son `ms` içindeki `hz` bileşeninin genliği
fn tone(p: &Pc, hz: f32, ms: usize) -> f32 {
    let h = p.heard.lock();
    let v = &h[h.len().saturating_sub(ms * 48)..];
    if v.is_empty() {
        return 0.0;
    }
    let (mut a, mut b) = (0.0, 0.0);
    for (i, x) in v.iter().enumerate() {
        let w = i as f32 / 48_000.0 * hz * std::f32::consts::TAU;
        a += x * w.sin();
        b += x * w.cos();
    }
    2.0 * (a * a + b * b).sqrt() / v.len() as f32
}

fn pair(tag: &str) -> (Pc, Pc) {
    let a = boot("Aybars", tmp(&format!("{tag}a")), 500.0);
    let b = boot("Damla", tmp(&format!("{tag}b")), 900.0);
    introduce(&[&a, &b]);
    a.h.send(Cmd::CreateRoom("Bizim oda".into()));
    wait("oda kuruldu", 2.0, || !a.h.state.lock().rooms.is_empty());
    b.h.send(Cmd::JoinInvite(format!("al: {}", invite(&a))));
    let t = wait("bağlandılar", 8.0, || online(&a) == 1 && online(&b) == 1);
    eprintln!("bağlanma: {t:.2} sn");
    (a, b)
}

#[test]
fn chat_history_and_strangers() {
    let (a, b) = pair("chat");
    assert_eq!(a.h.state.lock().rooms[0].members[0].name, "Damla");
    assert_eq!(b.h.state.lock().rooms[0].members[0].name, "Aybars");
    let r = room(&a);
    a.h.send(Cmd::Send(r, "selam".into()));
    b.h.send(Cmd::Send(r, "ciao 🍕".into()));
    wait("mesajlar", 3.0, || texts(&a).len() == 2 && texts(&b).len() == 2);
    assert_eq!(b.h.state.lock().rooms[0].unread, 0, "kendi yazdığın okundu sayılır");

    // Üçüncü kişi sonradan geliyor; geçmişi görmeli, Damla'yı Aybars'tan öğrenmeli.
    let c = boot("Can", tmp("chatc"), 700.0);
    introduce(&[&a, &b, &c]);
    c.h.send(Cmd::JoinInvite(invite(&a)));
    wait("üçü de bağlı", 10.0, || online(&a) == 2 && online(&b) == 2 && online(&c) == 2);
    wait("geçmiş geldi", 3.0, || texts(&c) == texts(&a));

    // Damla kapatıp açıyor; kapalıyken yazılanlar gelmeli.
    let dir = b.dir.clone();
    drop(b);
    wait("çevrimdışı göründü", 15.0, || online(&a) == 1);
    for i in 0..250 {
        a.h.send(Cmd::Send(r, format!("sen yokken {i}")));
    }
    c.h.send(Cmd::Send(r, "ben de buradaydım".into()));
    let b = boot("Damla", dir, 900.0);
    introduce(&[&a, &b, &c]);
    wait("kaçırdıkları geldi", 15.0, || texts(&b).len() == 253);
    assert!(b.h.state.lock().rooms[0].unread > 0);
    wait("hepsinde aynı sıra", 5.0, || texts(&b) == texts(&a) && texts(&c) == texts(&a));

    // Silme
    a.h.send(Cmd::Delete(r, 1));
    wait("silindi", 3.0, || b.h.state.lock().rooms[0].log.deleted.len() == 1);

    // Yabancı: adresi biliyor ama oda anahtarı yok.
    let x = boot("Yabancı", tmp("chatx"), 100.0);
    introduce(&[&a, &x]);
    x.h.send(Cmd::CreateRoom("sahte".into()));
    wait("oda", 2.0, || !x.h.state.lock().rooms.is_empty());
    let addr = x.h.net.addr_of(a.h.net.ep.id(), None);
    let _g = x.h.rt.enter();
    x.h.net.dial(addr);
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(online(&x), 0);
    assert_eq!(online(&a), 2);
}

#[test]
fn voice_flows_and_mute_works() {
    let (a, b) = pair("ses");
    let r = room(&a);
    a.h.send(Cmd::JoinVoice(r));
    std::thread::sleep(Duration::from_millis(400));
    assert!(tone(&b, 500.0, 200) < 0.01, "odada olmayan duymamalı");
    b.h.send(Cmd::JoinVoice(r));
    wait("Damla Aybars'ı duyuyor", 3.0, || tone(&b, 500.0, 200) > 0.2);
    wait("Aybars Damla'yı duyuyor", 3.0, || tone(&a, 900.0, 200) > 0.2);
    assert!(tone(&a, 500.0, 200) < 0.01, "kendi sesini duymamalı");

    // Ses gecikmesi: sus, karşıda ne kadar sonra kesiliyor?
    a.talk.store(false, Ordering::Relaxed);
    let t = wait("kesildi", 2.0, || tone(&b, 500.0, 20) < 0.02);
    eprintln!("ağızdan kulağa (yerel ağ): ~{:.0} ms", t * 1000.0);
    assert!(t < 0.25);
    a.talk.store(true, Ordering::Relaxed);
    wait("geri geldi", 2.0, || tone(&b, 500.0, 100) > 0.2);

    a.h.send(Cmd::SetMuted(true));
    wait("susturuldu", 2.0, || tone(&b, 500.0, 100) < 0.01);
    a.h.send(Cmd::SetMuted(false));
    wait("açıldı", 2.0, || tone(&b, 500.0, 100) > 0.2);
    b.h.send(Cmd::SetDeaf(true));
    wait("sağır", 2.0, || tone(&b, 500.0, 100) < 0.001 && tone(&a, 900.0, 100) < 0.01);
    b.h.send(Cmd::SetDeaf(false));
    b.h.send(Cmd::LeaveVoice);
    wait("çıktı", 2.0, || a.h.state.lock().rooms[0].members[0].voice.room.is_none());

    // Damla'nın uygulaması çat diye kapanırsa
    b.h.send(Cmd::JoinVoice(r));
    wait("yine duyuyor", 3.0, || tone(&b, 500.0, 200) > 0.2);
}

fn code(f: &VideoFrame) -> u16 {
    let mut v = 0u16;
    f.planes.with(&mut |y, ys, _, _| {
        for b in 0..16 {
            v |= u16::from(y[8 * ys + b * 16 + 8] > 128) << b;
        }
    });
    v
}

#[test]
fn screen_share_reaches_friend() {
    let (a, b) = pair("ekran");
    let r = room(&a);
    a.h.send(Cmd::JoinVoice(r));
    b.h.send(Cmd::JoinVoice(r));
    a.h.send(Cmd::Share(Kind::Screen, Target::Test { w: 1280, h: 720, fps: 60 }));
    let ida = a.h.net.ep.id();
    let slot = {
        let mut s = None;
        let t = wait("yayın açıldı", 5.0, || {
            s = b.h.receivers.lock().get(&(ida, Kind::Screen)).map(|r| r.slot.clone());
            s.as_ref().is_some_and(|s| s.take().0.is_some())
        });
        eprintln!("ilk kare: {t:.2} sn");
        s.unwrap()
    };
    let (mut codes, mut last, t0) = (vec![], 0, Instant::now());
    while t0.elapsed() < Duration::from_secs(4) {
        if let (Some((id, f)), _) = slot.take()
            && id != last
        {
            last = id;
            codes.push(code(&f));
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    let fps = codes.len() as f32 / 4.0;
    let back = codes.windows(2).filter(|w| w[1].wrapping_sub(w[0]) > 30).count();
    eprintln!("720p60: {fps:.0} fps gösterildi, geri sarma {back}");
    assert_eq!(back, 0);
    assert!(fps > 40.0, "{fps}");
    wait("bilgisayarın sesi de geliyor", 3.0, || tone(&b, 440.0, 200) > 0.1);

    // Kapatınca karşıda da kapanmalı; kamera ayrı yaşar.
    a.h.send(Cmd::Share(Kind::Camera, Target::Camera(None)));
    wait("kamera da açık", 4.0, || {
        b.h.receivers.lock().get(&(ida, Kind::Camera)).is_some_and(|r| r.slot.take().0.is_some())
    });
    a.h.send(Cmd::StopShare(Kind::Screen));
    wait("ekran kapandı", 3.0, || !b.h.receivers.lock().contains_key(&(ida, Kind::Screen)));
    assert!(b.h.receivers.lock().contains_key(&(ida, Kind::Camera)));
    b.h.send(Cmd::LeaveVoice);
    wait("çıkınca izleme biter", 3.0, || b.h.receivers.lock().is_empty());
}

#[test]
fn files_arrive_intact() {
    let (a, b) = pair("dosya");
    let r = room(&a);
    let big = a.dir.join("tatil videosu.mp4");
    let data: Vec<u8> = (0..30_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    std::fs::write(&big, &data).unwrap();
    a.h.send(Cmd::SendFile(r, big));
    let meta = {
        let mut m = None;
        wait("dosya mesajı", 5.0, || {
            m = b.h.state.lock().rooms[0].log.msgs.iter().find_map(|x| match &x.body {
                Body::File(f) => Some(f.clone()),
                _ => None,
            });
            m.is_some()
        });
        m.unwrap()
    };
    assert!(b.h.state.lock().files.is_empty(), "büyük dosya sorulmadan inmemeli");
    b.h.send(Cmd::Fetch(r, meta.clone()));
    let t = wait("indi", 20.0, || b.h.state.lock().files.contains_key(&meta.hash));
    eprintln!("30 MB: {t:.1} sn");
    let p = b.h.state.lock().files[&meta.hash].clone();
    assert_eq!(p.file_name().unwrap(), "tatil videosu.mp4");
    assert!(std::fs::read(&p).unwrap() == data);

    // Görsel kendiliğinden iner.
    let img = a.dir.join("foto.png");
    image::RgbImage::from_fn(640, 480, |x, y| image::Rgb([x as u8, y as u8, 90])).save(&img).unwrap();
    a.h.send(Cmd::SendFile(r, img));
    wait("görsel indi", 6.0, || b.h.state.lock().files.len() == 2);
}

#[test]
fn survives_crash_and_returns_to_voice() {
    let (a, b) = pair("cokme");
    let r = room(&a);
    a.h.send(Cmd::JoinVoice(r));
    b.h.send(Cmd::JoinVoice(r));
    a.h.send(Cmd::Share(Kind::Screen, Target::Test { w: 640, h: 360, fps: 30 }));
    let ida = a.h.net.ep.id();
    let seen = |b: &Pc| b.h.receivers.lock().get(&(ida, Kind::Screen)).is_some_and(|r| r.slot.take().0.is_some());
    wait("yayın", 5.0, || seen(&b));
    // Hat kopuyor (Wi-Fi değişti gibi): bağlantıyı alttan kes.
    let conn = b.h.net.ep.remote_info(ida);
    let _ = b.h.rt.block_on(conn);
    b.h.net.receivers.lock().clear();
    let links = a.h.audio.shared.sent.load(Ordering::Relaxed);
    assert!(links > 0);
    a.h.send(Cmd::Watch(ida, Kind::Screen, true));
    b.h.send(Cmd::Watch(ida, Kind::Screen, true));
    wait("yayın geri geldi", 6.0, || seen(&b));
}
