#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::sync::{Arc, OnceLock};

use telsiz::{core, store::Store, ui};

fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,telsiz=info"));
    let dir = Store::default_dir();
    let _ = std::fs::create_dir_all(&dir);
    // Sorun olursa bu dosyayı göndermek yeter.
    let log = std::fs::File::create(dir.join("telsiz.log"));
    match log {
        Ok(f) if std::env::var_os("TELSIZ_KONSOL").is_none() => {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(std::sync::Mutex::new(f)).try_init();
        }
        _ => {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
        }
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |i| {
        log::error!("çöktü: {i}");
        hook(i);
    }));

    let ctx: Arc<OnceLock<eframe::egui::Context>> = Arc::default();
    let c = ctx.clone();
    let opts = core::Opts {
        dir,
        downloads: core::downloads_dir(),
        local_only: std::env::var_os("TELSIZ_YEREL").is_some(),
        fake_audio: None,
    };
    let h = match core::start(
        opts,
        Arc::new(move || {
            if let Some(c) = c.get() {
                c.request_repaint();
            }
        }),
    ) {
        Ok(h) => h,
        Err(e) => {
            log::error!("başlatılamadı: {e:#}");
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Telsiz açılamadı")
                .set_description(format!("{e:#}"))
                .show();
            return;
        }
    };
    let r = eframe::run_native(
        "Telsiz",
        ui::options(),
        Box::new(move |cc| {
            let _ = ctx.set(cc.egui_ctx.clone());
            Ok(Box::new(ui::App::new(cc, h)))
        }),
    );
    if let Err(e) = r {
        log::error!("pencere açılamadı: {e}");
    }
}
