# Telsiz

Küçük arkadaş grupları için hep açık oda: ses, kamera, 4K 60 ekran paylaşımı, yazışma ve dosya.
Rust ile yazıldı, içinde tarayıcı yok. Mac (Intel + Apple Silicon) ve Windows.

**İndir:** [Mac](../../releases/latest/download/Telsiz.dmg) · [Windows](../../releases/latest/download/Telsiz.exe)

## Nasıl çalışıyor

- **Bağlantı:** bilgisayarlar birbirine doğrudan, uçtan uca şifreli QUIC hattıyla bağlanır ([iroh](https://iroh.computer)). Modem izin vermezse bir aktarma sunucusundan geçer; o da içeriği göremez. Hesap, sunucu, aylık ücret yok.
- **Oda:** davet kodunda odanın gizli anahtarı var. Kodu bilen girer, bilmeyen odanın varlığını bile öğrenemez.
- **Ses:** Opus 48 kHz, 96 kbps. Her paket bir öncekini de taşır, tek tük kayıplar duyulmaz. WebRTC yankı engelleme, isteğe bağlı RNNoise.
- **Görüntü:** donanımda HEVC ya da H.264 (Mac'te VideoToolbox, Windows'ta Media Foundation). Bit hızı hattın gecikmesine göre saniyede on kez ayarlanır; hat dolunca önce görüntü kısılır, ses değil.
- **Mesajlar:** her bilgisayarda durur, imzalıdır. Kapalıyken yazılanlar açılınca eşitlenir.

## Klasörler

| Yer | Ne |
|---|---|
| `src/core.rs` | odalar, üyeler, kim kimi izliyor |
| `src/net.rs`, `src/proto.rs` | bağlantı ve eşler arası dil |
| `src/audio/` | ses motoru |
| `src/video/` | yakalama, kodlama, uyarlamalı kalite |
| `src/ui/` | arayüz (egui + wgpu) |
| `tests/e2e.rs` | sahte bilgisayarlarla uçtan uca testler |

## Geliştirme

```sh
cargo run                                  # uygulama
cargo test -- --test-threads=1             # testler
cargo run --example demo -- ekran          # sahte arkadaşlarla arayüz (Linux)
```

Yeni sürüm: `Cargo.toml`'daki `version`'ı artır, build bitince Actions > **yayinla** > Run workflow.

Ayarlar ve kayıt dosyası: Mac'te `~/Library/Application Support/Telsiz`, Windows'ta `%APPDATA%\Telsiz`.
Sorun olursa oradaki `telsiz.log` yeterli.
