#!/bin/bash
# Builds "Repak Lab.app" (universal: Apple Silicon + Intel) and RepakLab-macOS.dmg, on macOS.
#
#   packaging/macos/make-dmg.sh <arm64 binary> <x86_64 binary> <version> <staging dir with the docs> <out dir>
#
# The staging dir holds the licence files and notices that go into the .dmg beside the app
# (release.yml fills it). Needs: lipo, codesign, tiffutil (Xcode command-line tools) and create-dmg (brew).
# The app is not signed with an Apple Developer ID or notarised (project decision); it gets an ad-hoc
# signature, which Apple Silicon needs before it runs any code at all.
set -euo pipefail

ARM=$1
X86=$2
VERSION=$3
DOCS=$4
OUT=$5
HERE=$(cd "$(dirname "$0")" && pwd)
ICONS="$HERE/../icons"

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
APP="$WORK/Repak Lab.app"

mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
lipo -create -output "$APP/Contents/MacOS/repak-lab" "$ARM" "$X86"
lipo -info "$APP/Contents/MacOS/repak-lab"
chmod 755 "$APP/Contents/MacOS/repak-lab"
sed "s/@VERSION@/$VERSION/g" "$HERE/Info.plist" > "$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist"
cp "$ICONS/repak-lab.icns" "$APP/Contents/Resources/repak-lab.icns"
printf 'APPL????' > "$APP/Contents/PkgInfo"

codesign --force --deep --sign - "$APP"
codesign --verify --verbose=2 "$APP"

# The window background, 1x + 2x in one TIFF so Retina screens get the sharp one.
tiffutil -cathidpicheck "$HERE/dmg-background.png" "$HERE/dmg-background@2x.png" -out "$WORK/background.tiff"

SRC="$WORK/dmg"
mkdir -p "$SRC/Licences"
mv "$APP" "$SRC/"
cp "$DOCS"/* "$SRC/Licences/"

mkdir -p "$OUT"
DMG="$OUT/RepakLab-macOS.dmg"
rm -f "$DMG"
# create-dmg drives Finder through AppleScript to lay the window out; on CI runners that sometimes
# times out, so it gets a few tries.
for attempt in 1 2 3; do
    if create-dmg \
        --volname "Repak Lab $VERSION" \
        --volicon "$ICONS/repak-lab.icns" \
        --background "$WORK/background.tiff" \
        --window-pos 200 120 \
        --window-size 660 400 \
        --icon-size 112 \
        --text-size 13 \
        --icon "Repak Lab.app" 170 190 \
        --app-drop-link 490 190 \
        --icon "Licences" 330 300 \
        --hide-extension "Repak Lab.app" \
        --no-internet-enable \
        "$DMG" "$SRC"; then
        break
    fi
    echo "create-dmg failed (attempt $attempt)" >&2
    rm -f "$DMG"
    if [ "$attempt" = 3 ]; then exit 1; fi
    sleep 10
done

hdiutil verify "$DMG"
ls -l "$DMG"
