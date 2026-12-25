#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
PROFILE="fast"
if [[ "${1:-}" == "--release" ]]; then
  PROFILE="release"
elif [[ "${1:-}" == "--fast" ]]; then
  PROFILE="fast"
fi

if [[ -z "${ANDROID_HOME:-}" || ! -f "$ANDROID_HOME/platforms/android-35/android.jar" ]]; then
  if [[ -f "/home/clansty/Android/Sdk/platforms/android-35/android.jar" ]]; then
    ANDROID_HOME="/home/clansty/Android/Sdk"
  fi
fi
ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$ANDROID_HOME/ndk/29.0.14206865}"
BUILD_TOOLS="${ANDROID_BUILD_TOOLS:-$ANDROID_HOME/build-tools/35.0.0}"
PLATFORM_JAR="${ANDROID_PLATFORM_JAR:-$ANDROID_HOME/platforms/android-35/android.jar}"
API_LEVEL="${ANDROID_API_LEVEL:-31}"

[[ -f "$PLATFORM_JAR" ]] || { echo "缺少 android.jar: $PLATFORM_JAR" >&2; exit 1; }
[[ -x "$BUILD_TOOLS/d8" ]] || { echo "缺少 d8: $BUILD_TOOLS/d8" >&2; exit 1; }
[[ -d "$ANDROID_NDK_HOME" ]] || { echo "缺少 NDK: $ANDROID_NDK_HOME" >&2; exit 1; }

OUT_DIR="$ROOT_DIR/target/android"
STAGE_DIR="$OUT_DIR/module"
CLASSES_DIR="$OUT_DIR/agent-classes"
DEX_DIR="$OUT_DIR/agent-dex"

rm -rf "$STAGE_DIR" "$CLASSES_DIR" "$DEX_DIR"
mkdir -p "$STAGE_DIR/bin" "$STAGE_DIR/webroot" "$CLASSES_DIR" "$DEX_DIR"

echo "=== [1/3] 编译 capture-agent.dex ==="
javac --release 11 \
  -cp "$PLATFORM_JAR" \
  -d "$CLASSES_DIR" \
  "$ROOT_DIR"/android-agent/src/ren/onekb/openuuyc/agent/*.java

# shellcheck disable=SC2046
"$BUILD_TOOLS/d8" \
  --min-api 29 \
  --lib "$PLATFORM_JAR" \
  --output "$DEX_DIR" \
  $(find "$CLASSES_DIR" -name '*.class')

cp "$DEX_DIR/classes.dex" "$STAGE_DIR/bin/capture-agent.dex"

echo "=== [2/3] 交叉编译 openuuyc-android (profile=$PROFILE, arm64-v8a) ==="
export ANDROID_NDK_HOME
export ANDROID_HOME
export CARGO_PROFILE_FAST_CODEGEN_UNITS=256

cd "$ROOT_DIR"
if [[ "$PROFILE" == "release" ]]; then
  cargo ndk -t arm64-v8a --platform "$API_LEVEL" build --release --bin openuuyc-android
  BIN_PATH="$ROOT_DIR/target/aarch64-linux-android/release/openuuyc-android"
else
  cargo ndk -t arm64-v8a --platform "$API_LEVEL" build --profile fast --bin openuuyc-android
  BIN_PATH="$ROOT_DIR/target/aarch64-linux-android/fast/openuuyc-android"
fi
cp "$BIN_PATH" "$STAGE_DIR/bin/openuuyc-android"

echo "=== [3/3] 打包 Magisk / KernelSU 模块 zip ==="
cp "$ROOT_DIR"/packaging/android/module/* "$STAGE_DIR/"
cp "$ROOT_DIR/packaging/android/webroot/index.html" "$STAGE_DIR/webroot/index.html"
chmod 755 "$STAGE_DIR/service.sh" "$STAGE_DIR/action.sh" "$STAGE_DIR/customize.sh" "$STAGE_DIR/uninstall.sh" "$STAGE_DIR/bin/openuuyc-android"
chmod 644 "$STAGE_DIR/bin/capture-agent.dex"

ZIP_PATH="$OUT_DIR/openuuyc-android-module.zip"
rm -f "$ZIP_PATH"
(cd "$STAGE_DIR" && zip -r9 "$ZIP_PATH" .)

echo "完成: $ZIP_PATH"
ls -lh "$ZIP_PATH" "$STAGE_DIR/bin/openuuyc-android" "$STAGE_DIR/bin/capture-agent.dex"
