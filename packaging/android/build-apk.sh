#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"

ANDROID_SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-/usr/local/lib/android/sdk}}"
if [[ ! -d "$ANDROID_SDK" ]]; then
  echo "ANDROID_HOME / ANDROID_SDK_ROOT not found: $ANDROID_SDK" >&2
  exit 1
fi

BUILD_TOOLS_DIR="$(find "$ANDROID_SDK/build-tools" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1)"
PLATFORM_DIR="$(find "$ANDROID_SDK/platforms" -mindepth 1 -maxdepth 1 -type d -name 'android-*' | sort -V | tail -n 1)"
if [[ -z "$BUILD_TOOLS_DIR" || -z "$PLATFORM_DIR" ]]; then
  echo "Android SDK build-tools or platform jar missing under $ANDROID_SDK" >&2
  exit 1
fi

ANDROID_JAR="$PLATFORM_DIR/android.jar"
AAPT2="$BUILD_TOOLS_DIR/aapt2"
D8="$BUILD_TOOLS_DIR/d8"
ZIPALIGN="$BUILD_TOOLS_DIR/zipalign"
APKSIGNER="$BUILD_TOOLS_DIR/apksigner"

echo "Using build-tools: $BUILD_TOOLS_DIR"
echo "Using platform:    $PLATFORM_DIR"

# 1. Build native arm64-v8a library
cargo ndk -t arm64-v8a --platform 26 build --release -p vectorcraft-android

SO_PATH="$ROOT_DIR/target/aarch64-linux-android/release/libvectorcraft_android.so"
if [[ ! -f "$SO_PATH" ]]; then
  echo "Expected native shared library not found at $SO_PATH" >&2
  exit 1
fi

WORK_DIR="$ROOT_DIR/target/android-apk-build"
OUT_DIR="$ROOT_DIR/dist/android"
rm -rf "$WORK_DIR"
mkdir -p "$WORK_DIR/classes" "$WORK_DIR/dex" "$WORK_DIR/res/mipmap-mdpi" "$WORK_DIR/res/mipmap-xhdpi" "$WORK_DIR/res/mipmap-xxhdpi" "$WORK_DIR/res/mipmap-xxxhdpi" "$WORK_DIR/lib/arm64-v8a" "$OUT_DIR"

# 2. Prepare app icons
cp "$ROOT_DIR/assets/app-icon/hicolor/48x48/apps/ai.storyteller.vectorcraft.png"   "$WORK_DIR/res/mipmap-mdpi/ic_launcher.png"
cp "$ROOT_DIR/assets/app-icon/hicolor/128x128/apps/ai.storyteller.vectorcraft.png" "$WORK_DIR/res/mipmap-xhdpi/ic_launcher.png"
cp "$ROOT_DIR/assets/app-icon/hicolor/256x256/apps/ai.storyteller.vectorcraft.png" "$WORK_DIR/res/mipmap-xxhdpi/ic_launcher.png"
cp "$ROOT_DIR/assets/app-icon/hicolor/512x512/apps/ai.storyteller.vectorcraft.png" "$WORK_DIR/res/mipmap-xxxhdpi/ic_launcher.png"

# 3. Compile Java activity and convert to DEX
javac --release 11 -cp "$ANDROID_JAR" -d "$WORK_DIR/classes" \
  "$ROOT_DIR/packaging/android/java/ai/storyteller/vectorcraft/VectorCraftActivity.java"

find "$WORK_DIR/classes" -name '*.class' -print0 | xargs -0 "$D8" --min-api 26 --lib "$ANDROID_JAR" --output "$WORK_DIR/dex"

# 4. Compile & link resources + AndroidManifest.xml
"$AAPT2" compile --dir "$WORK_DIR/res" -o "$WORK_DIR/res.zip"
"$AAPT2" link \
  -o "$WORK_DIR/unaligned.apk" \
  --manifest "$ROOT_DIR/packaging/android/AndroidManifest.xml" \
  -I "$ANDROID_JAR" \
  "$WORK_DIR/res.zip" \
  --auto-add-overlay

# 5. Add classes.dex and uncompressed 16KB-page-alignable arm64-v8a .so
cp "$WORK_DIR/dex/classes.dex" "$WORK_DIR/classes.dex"
cp "$SO_PATH" "$WORK_DIR/lib/arm64-v8a/libvectorcraft_android.so"

(
  cd "$WORK_DIR"
  zip -u "$WORK_DIR/unaligned.apk" classes.dex
  zip -u -0 "$WORK_DIR/unaligned.apk" lib/arm64-v8a/libvectorcraft_android.so
)

# 6. Align to 16 KB page boundary for Android 15+ tablets & sign
"$ZIPALIGN" -P 16 -f 4 "$WORK_DIR/unaligned.apk" "$WORK_DIR/aligned.apk"

KEYSTORE="$WORK_DIR/debug.keystore"
keytool -genkeypair -v -keystore "$KEYSTORE" -storepass android -alias androiddebugkey \
  -keypass android -keyalg RSA -keysize 2048 -validity 10000 \
  -dname "CN=VectorCraft Tablet Debug,O=Storytold,C=US" >/dev/null 2>&1

OUT_APK="$OUT_DIR/vectorcraft-android-tablet-arm64.apk"
"$APKSIGNER" sign \
  --ks "$KEYSTORE" \
  --ks-pass pass:android \
  --ks-key-alias androiddebugkey \
  --key-pass pass:android \
  --out "$OUT_APK" \
  "$WORK_DIR/aligned.apk"

"$APKSIGNER" verify --verbose "$OUT_APK"
echo "Built APK: $OUT_APK"
