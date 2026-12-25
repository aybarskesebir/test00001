#!/bin/bash
# İki mimariyi tek uygulamada birleştirip dmg yapar.
# Kullanım: bundle.sh <sürüm> <telsiz-arm64> <telsiz-x86_64>
set -euo pipefail
cd "$(dirname "$0")/../.."
V=$1; APP=dist/Telsiz.app
rm -rf dist && mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
lipo -create "$2" "$3" -output "$APP/Contents/MacOS/telsiz"
sed "s/VERSION/$V/" packaging/mac/Info.plist > "$APP/Contents/Info.plist"

I=dist/Telsiz.iconset; mkdir -p $I
for s in 16 32 128 256 512; do
  sips -z $s $s assets/icon-1024.png --out $I/icon_${s}x${s}.png >/dev/null
  sips -z $((s*2)) $((s*2)) assets/icon-1024.png --out $I/icon_${s}x${s}@2x.png >/dev/null
done
iconutil -c icns $I -o "$APP/Contents/Resources/Telsiz.icns"; rm -rf $I

# Geliştirici sertifikası yok, yerel imza. Gereksinimi ada bağlıyoruz ki
# her güncellemede mikrofon/ekran izni yeniden sorulmasın.
codesign --force --sign - --identifier app.telsiz.desktop \
  -r='designated => identifier "app.telsiz.desktop"' "$APP"
codesign --verify --strict --verbose=2 "$APP"

R=dist/dmg; mkdir -p $R && cp -R "$APP" $R/ && ln -s /Applications $R/Applications
hdiutil create -volname Telsiz -srcfolder $R -ov -format UDZO dist/Telsiz.dmg >/dev/null
rm -rf $R; ls -lh dist
