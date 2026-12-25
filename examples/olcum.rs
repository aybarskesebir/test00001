//! İki uçlu ağ ölçümü. Ayrı ağ alanlarında çalıştırılır:
//! `olcum tr 10.9.0.1 10.9.0.2 sure genislik yukseklik fps` / `olcum it ...`
//! Ortak saat sayesinde ağızdan kulağa gecikme doğrudan ölçülür.

use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
use telsiz::{
    audio::Fake,
    core::{self, Cmd, Opts},
    proto::{Kind, PeerId},
    store::{Config, Noise, Store},
    video::Target,
};

fn ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

fn main() {
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).with_writer(std::io::stderr).try_init();
    let a: Vec<String> = std::env::args().collect();
    let tr = a[1] == "tr";
    let n = |i: usize, d: u32| a.get(i).and_then(|x| x.parse().ok()).unwrap_or(d);
    let (secs, w, h, fps) = (n(4, 20), n(5, 1280), n(6, 720), n(7, 30));
    let dir = PathBuf::from(format!("/tmp/olcum-{}", a[1]));
    let _ = std::fs::remove_dir_all(&dir);
    let s = Store::open(dir.clone()).unwrap();
    s.save_config(&Config { name: a[1].clone(), noise: Noise::Off, echo: false, agc: false, sounds: false, share_audio: false, ..Default::default() }).unwrap();
    // Türkiye tarafı 200 ms'de bir "tık" ve sürekli ince ton üretir.
    let heard: Arc<Mutex<Vec<(f64, f32)>>> = Arc::default();
    let hd = heard.clone();
    let mut k = 0u64;
    let handle = core::start(
        Opts {
            dir: dir.clone(),
            downloads: dir,
            local_only: true,
            fake_audio: Some(Fake {
                mic: Box::new(move |b| {
                    let t = ms();
                    for (i, x) in b.iter_mut().enumerate() {
                        let at = t + i as f64 / 48.0;
                        let on = tr && at % 500.0 < 120.0;
                        *x = if on { (k as f32 * 0.09).sin() * 0.5 } else { 0.0 };
                        k += 1;
                    }
                }),
                speaker: Box::new(move |b| {
                    let t = ms();
                    let mut v = hd.lock();
                    for (i, c) in b.chunks(96).enumerate() {
                        v.push((t + i as f64, c.iter().fold(0f32, |a, x| a.max(x.abs()))));
                    }
                }),
            }),
        },
        Arc::new(|| {}),
    )
    .unwrap();
    let port = handle.net.ep.bound_sockets().iter().find(|s| s.is_ipv4()).unwrap().port();
    let _ = std::fs::remove_file(format!("/tmp/olcum-adr-{}", a[1]));
    std::fs::write(format!("/tmp/olcum-adr-{}", a[1]), format!("{} {port}", handle.net.ep.id())).unwrap();
    let other = if tr { "it" } else { "tr" };
    std::thread::sleep(Duration::from_millis(1500));
    let txt = std::fs::read_to_string(format!("/tmp/olcum-adr-{other}")).unwrap();
    let (id, p) = txt.split_once(' ').unwrap();
    let peer: PeerId = id.parse().unwrap();
    handle.net.hints.lock().insert(peer, vec![format!("{}:{p}", a[3]).parse().unwrap()]);
    let nap = |x| std::thread::sleep(Duration::from_millis(x));
    if tr {
        handle.send(Cmd::CreateRoom("oda".into()));
        nap(300);
        std::fs::write("/tmp/olcum-davet", &handle.state.lock().rooms[0].invite).unwrap();
    } else {
        nap(800);
        handle.send(Cmd::JoinInvite(std::fs::read_to_string("/tmp/olcum-davet").unwrap()));
    }
    let t0 = Instant::now();
    while handle.state.lock().rooms.first().is_none_or(|r| r.members.iter().all(|m| m.link.is_none())) {
        nap(20);
        assert!(t0.elapsed() < Duration::from_secs(20), "bağlanamadı");
    }
    let r = handle.state.lock().rooms[0].id;
    handle.send(Cmd::JoinVoice(r));
    nap(3000);
    if tr {
        handle.send(Cmd::Share(Kind::Screen, Target::Test { w, h, fps }));
    }
    nap(4000);
    heard.lock().clear();
    let t0 = Instant::now();
    let (mut last, mut gaps, mut prev, mut shown) = (0, vec![], Instant::now(), 0);
    let mut sizes = vec![];
    let mut rep = Instant::now();
    while t0.elapsed() < Duration::from_secs(secs as u64) {
        nap(2);
        if !tr {
            let rx = handle.receivers.lock().get(&(peer, Kind::Screen)).cloned();
            if let Some(x) = rx {
                if let (Some((id, f)), _) = x.slot.take()
                    && id != last
                {
                    last = id;
                    shown += 1;
                    gaps.push(prev.elapsed().as_millis() as u32);
                    prev = Instant::now();
                    if sizes.last() != Some(&(f.w, f.h)) {
                        sizes.push((f.w, f.h));
                    }
                }
                if rep.elapsed() > Duration::from_secs(4) {
                    rep = Instant::now();
                    let l = handle.state.lock().rooms[0].members[0].link;
                    let au = handle.audio.peer(&peer);
                    println!(
                        "  {:>2} sn: {:?} {} fps {} kbps | rtt {:?} ms | ses payı {} ms, telafi edilemeyen ‰{}",
                        t0.elapsed().as_secs(),
                        x.slot.size().unwrap_or_default(),
                        x.slot.fps(),
                        x.kbps.load(Ordering::Relaxed),
                        l.map(|l| l.rtt_ms),
                        au.as_ref().map_or(0, |a| a.delay.load(Ordering::Relaxed)),
                        au.as_ref().map_or(0, |a| a.loss.load(Ordering::Relaxed)),
                    );
                }
            }
        }
    }
    if !tr {
        gaps.sort_unstable();
        let q = |p: usize| gaps.get(gaps.len() * p / 100).copied().unwrap_or(0);
        println!("GÖRÜNTÜ {:.1} fps, kare arası ortanca {} ms, %99 {} ms, en uzun {} ms, boyutlar {:?}", shown as f32 / secs as f32, q(50), q(99), gaps.last().unwrap_or(&0), sizes);
        // Tıkların başlangıcını bul: sessizlikten sonra ilk ses.
        let v = heard.lock();
        let (mut lat, mut quiet, mut holes) = (vec![], 0, 0);
        let mut on = 0;
        for (t, x) in v.iter() {
            if *x > 0.12 {
                if quiet > 200 {
                    lat.push(t % 500.0);
                    on = 0;
                }
                if (3..40).contains(&quiet) && on > 5 {
                    holes += 1;
                }
                on += 1;
                quiet = 0;
            } else {
                quiet += 1;
            }
        }
        lat.sort_by(f64::total_cmp);
        let q = |p: usize| lat.get(lat.len() * p / 100).copied().unwrap_or(-1.0);
        println!("SES {} / {} tık geldi, ağızdan kulağa ortanca {:.0} ms, %95 {:.0} ms, tık içi kesinti {holes}", lat.len(), secs * 2, q(50), q(95));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    handle.send(Cmd::Quit(tx));
    let _ = rx.recv_timeout(Duration::from_secs(2));
    std::process::exit(0);
}
