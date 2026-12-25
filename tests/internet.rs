//! Gerçek internet üzerinden: iki kopya yalnız davet koduyla birbirini
//! bulabiliyor mu? Keşif ve aktarma sunucularına erişim ister, o yüzden
//! `--ignored` ile çalışır (derleme hattında koşuyor).

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use telsiz::{
    audio::Fake,
    core::{self, Cmd, Handle, NetStatus, Opts},
    proto::Body,
    store::{Config, Store},
};

fn boot(name: &str) -> Handle {
    let dir: PathBuf = std::env::temp_dir().join(format!("telsiz-net-{name}-{}", rand::random::<u32>()));
    let s = Store::open(dir.clone()).unwrap();
    s.save_config(&Config { name: name.into(), ..Default::default() }).unwrap();
    let fake = Fake { mic: Box::new(|_| {}), speaker: Box::new(|_| {}) };
    core::start(Opts { dir: dir.clone(), downloads: dir, local_only: false, fake_audio: Some(fake) }, Arc::new(|| {})).unwrap()
}

fn wait(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(secs), "olmadı ({secs} sn): {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("{what}: {:.1} sn", t.elapsed().as_secs_f32());
}

#[test]
#[ignore = "internet ister"]
fn invite_code_is_enough() {
    let (a, b) = (boot("Bir"), boot("Iki"));
    wait("aktarma sunucusuna ulaşıldı", 30, || a.state.lock().net == NetStatus::Online && b.state.lock().net == NetStatus::Online);
    a.send(Cmd::CreateRoom("oda".into()));
    wait("oda", 3, || !a.state.lock().rooms.is_empty());
    let code = a.state.lock().rooms[0].invite.clone();
    println!("davet kodu {} karakter", code.len());
    b.send(Cmd::JoinInvite(code));
    let link = |h: &Handle| h.state.lock().rooms.first().and_then(|r| r.members.first().and_then(|m| m.link));
    wait("davetle bağlandılar", 40, || link(&a).is_some() && link(&b).is_some());
    let r = a.state.lock().rooms[0].id;
    b.send(Cmd::Send(r, "merhaba".into()));
    wait("mesaj geldi", 10, || a.state.lock().rooms[0].log.msgs.iter().any(|m| m.body == Body::Text("merhaba".into())));
    std::thread::sleep(Duration::from_secs(4));
    println!("bağlantı: {:?}", link(&a));
    assert!(link(&a).unwrap().direct, "aynı makinede doğrudan yol bulunmalıydı");
}
