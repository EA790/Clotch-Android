#!/bin/sh
# Build a release APK for Android without Gradle.
#
# Android has no standard "cargo builds an APK" step, and adding Gradle would
# pull in the whole Android plugin ecosystem for an app with two Java classes.
# aapt2, d8 and apksigner, which ship with the SDK build-tools, are enough:
#
#   libheavi.so  <- cargo (cdylib) for one ABI
#   classes.dex  <- javac + d8 on android/java
#   resources    <- aapt2 link, which also produces the binary manifest
#   APK          <- zip, then apksigner
#
# Usage:
#   ./scripts/build-apk.sh              # arm64-v8a debug, unsigned
#   ./scripts/build-apk.sh --release    # release build
#   ./scripts/build-apk.sh --abi x86_64 # emulator ABI
#
# Output: dist/clotch-<abi>-<profile>.apk

set -eu

cd "$(dirname "$0")/.."

ABI="${ABI:-arm64-v8a}"
PROFILE="debug"
CARGO_FLAGS=""

# Hand-rolled because POSIX sh has no getopt here and one flag is enough.
while [ "$#" -gt 0 ]; do
  case "$1" in
    --release) PROFILE="release"; CARGO_FLAGS="--release" ;;
    --debug)   PROFILE="debug";   CARGO_FLAGS="" ;;
    --abi)     ABI="${2:?--abi needs a value}"; shift ;;
    --abi=*)   ABI="${1#--abi=}" ;;
    -h|--help)
      sed -n '2,18p' "$0" | sed 's/^# \?//'
      exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 1 ;;
  esac
  shift
done

# The SDK lives somewhere different on every machine: this workspace keeps it in
# ~/android-sdk, CI images export ANDROID_HOME, and the Android SDK convention
# is ANDROID_SDK_ROOT. Accept whichever is set.
if [ -n "${ANDROID_HOME:-}" ]; then
  SDK="$ANDROID_HOME"
elif [ -n "${ANDROID_SDK_ROOT:-}" ]; then
  SDK="$ANDROID_SDK_ROOT"
else
  SDK="$HOME/android-sdk"
fi

# The NDK is a single directory; its version is part of the path, so pick the
# newest installed one rather than pinning a version CI may not have.
if [ -n "${NDK_HOME:-}" ] && [ -d "${NDK_HOME:-/nonexistent}" ]; then
  NDK="$NDK_HOME"
elif [ -n "${ANDROID_NDK_HOME:-}" ] && [ -d "${ANDROID_NDK_HOME:-/nonexistent}" ]; then
  NDK="${ANDROID_NDK_HOME}"
elif [ -d "$SDK/ndk" ]; then
  NDK="$SDK/ndk/$(ls "$SDK/ndk" | sort -V | tail -1)"
else
  NDK="$SDK/ndk/${NDK_VERSION:-27.0.12077973}"
fi
NDK_VER="$(basename "$NDK")"

# build-tools and platform are versioned directories too.
if [ -d "$SDK/build-tools" ]; then
  BT_DIR="$(ls "$SDK/build-tools" | sort -V | tail -1)"
else
  BT_DIR="34.0.0"
fi
BT="$SDK/build-tools/$BT_DIR"
if [ -d "$SDK/platforms" ]; then
  PLAT_DIR="$(ls "$SDK/platforms" | grep -E '^android-[0-9]+$' | sort -V | tail -1)"
else
  PLAT_DIR="android-34"
fi
PLATFORM="$SDK/platforms/$PLAT_DIR/android.jar"
MIN_SDK=26

# cc-rs looks for `aarch64-linux-android-clang`, but the NDK only ships
# `aarch64-linux-android26-clang` (the API level is in the name). These shims
# bridge the two names and are generated per machine, so nothing has to be
# committed for a specific NDK path.
WRAP="$HOME/.cargo/ndk-wrappers"
mkdir -p "$WRAP"
NDK_BIN="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
make_shim() {
  name="$1"; target="$2"
  printf '#!/bin/sh\nexec "%s/%s" "$@"\n' "$NDK_BIN" "$target" > "$WRAP/$name"
  chmod +x "$WRAP/$name"
}
make_shim aarch64-linux-android-clang        "aarch64-linux-android$MIN_SDK-clang"
make_shim aarch64-linux-android-clang++      "aarch64-linux-android$MIN_SDK-clang++"
make_shim aarch64-linux-android-ar           llvm-ar
make_shim armv7a-linux-androideabi-clang     "armv7a-linux-androideabi$MIN_SDK-clang"
make_shim armv7a-linux-androideabi-clang++   "armv7a-linux-androideabi$MIN_SDK-clang++"
make_shim armv7a-linux-androideabi-ar        llvm-ar
make_shim i686-linux-android-clang           "i686-linux-android$MIN_SDK-clang"
make_shim i686-linux-android-clang++         "i686-linux-android$MIN_SDK-clang++"
make_shim i686-linux-android-ar              llvm-ar
make_shim x86_64-linux-android-clang         "x86_64-linux-android$MIN_SDK-clang"
make_shim x86_64-linux-android-clang++       "x86_64-linux-android$MIN_SDK-clang++"
make_shim x86_64-linux-android-ar            llvm-ar

case "$ABI" in
  arm64-v8a)   TRIPLE=aarch64-linux-android;   ENV_ABI=aarch64 ;;
  armeabi-v7a) TRIPLE=armv7-linux-androideabi; ENV_ABI=armv7 ;;
  x86)         TRIPLE=i686-linux-android;      ENV_ABI=i686 ;;
  x86_64)      TRIPLE=x86_64-linux-android;    ENV_ABI=x86_64 ;;
  *) echo "unknown ABI: $ABI" >&2; exit 1 ;;
esac

for tool in aapt2 d8 apksigner zipalign; do
  if [ ! -x "$BT/$tool" ]; then
    echo "missing $BT/$tool (install build-tools;34.0.0)" >&2
    exit 1
  fi
done

echo "==> cargo build ($TRIPLE, $PROFILE)"
./scripts/android-env.sh "$ENV_ABI" cargo build $CARGO_FLAGS --target "$TRIPLE" --lib

SO="target/$TRIPLE/$PROFILE/libheavi.so"
if [ ! -f "$SO" ]; then
  echo "expected $SO to exist" >&2
  exit 1
fi

rm -rf dist/stage
mkdir -p dist/stage/lib/"$ABI" dist/stage/classes dist/res

echo "==> compiling Java"
# `--release 8` keeps the dex small and is accepted by every API level we target.
# `--release 8` supplies the JDK's java.lang.invoke (needed for lambdas) while
# `-classpath` supplies the Android API; `-bootclasspath android.jar` instead
# hides LambdaMetafactory and every lambda fails to compile.
javac --release 8 -classpath "$PLATFORM" \
  -d dist/stage/classes \
  android/java/app/clotch/*.java 2>&1 | grep -v "bootstrap class path\|source value 8\|target value 8\|deprecat" || true

echo "==> dexing"
"$BT/d8" --lib "$PLATFORM" --min-api "$MIN_SDK" --output dist/stage \
  $(find dist/stage/classes -name '*.class')

echo "==> linking resources"
mkdir -p dist/stage/res/values dist/stage/res/mipmap-xxxhdpi
cat > dist/stage/res/values/strings.xml <<'XML'
<?xml version="1.0" encoding="utf-8"?>
<resources>
    <string name="app_name">Clotch</string>
</resources>
XML
# The launcher icon is generated by tools/icons.sh into artifacts/icons.
ICON=artifacts/icons/ic_launcher-xxxhdpi.png
if [ -f "$ICON" ]; then
  cp "$ICON" dist/stage/res/mipmap-xxxhdpi/ic_launcher.png
else
  echo "warning: $ICON missing; shipping without a launcher icon" >&2
fi

"$BT/aapt2" compile --dir dist/stage/res -o dist/stage/res.zip
"$BT/aapt2" link \
  -o dist/stage/base.apk \
  -I "$PLATFORM" \
  --manifest android/AndroidManifest.xml \
  --min-sdk-version "$MIN_SDK" \
  --target-sdk-version 34 \
  --java dist/stage/gen \
  dist/stage/res.zip

echo "==> packaging"
cp "$SO" dist/stage/lib/"$ABI"/libheavi.so

# openh264 (used for H.264 decoding in the editor) is built against the NDK's
# shared C++ runtime, so the APK must ship it too. Without this the library
# fails to dlopen with "libc++_shared.so not found" and the activity dies in
# onCreate.
NDK_LIB="$NDK/toolchains/llvm/prebuilt/linux-x86_64/sysroot/usr/lib"
CXX_SRC="$NDK_LIB/$TRIPLE/libc++_shared.so"
if [ ! -f "$CXX_SRC" ]; then
  # The 32-bit triples use their ABI name, not the Rust triple.
  case "$TRIPLE" in
    armv7-linux-androideabi) CXX_SRC="$NDK_LIB/arm-linux-androideabi/libc++_shared.so" ;;
    i686-linux-android)      CXX_SRC="$NDK_LIB/i686-linux-android/libc++_shared.so" ;;
  esac
fi
if [ -f "$CXX_SRC" ]; then
  cp "$CXX_SRC" dist/stage/lib/"$ABI"/libc++_shared.so
else
  echo "warning: libc++_shared.so not found for $ABI; the APK will fail to load" >&2
fi

# `aapt2 link` already wrote a valid APK containing AndroidManifest.xml and the
# resources. Assets are added to that same archive rather than zipping it as a
# nested file: `java.util.jar` and `aapt2`'s output can be mixed because
# `classes.dex` and `lib/` are stored, not re-compressed, by `jar`.
JAR="jar"
if [ -n "${JAVA_HOME:-}" ] && [ -x "$JAVA_HOME/bin/jar" ]; then
  JAR="$JAVA_HOME/bin/jar"
fi
cp dist/stage/base.apk dist/app-unsigned.apk
( cd dist/stage && "$JAR" uf ../app-unsigned.apk classes.dex lib )

# Signing.
#
# Android only installs an update over an existing app when both APKs are
# signed with the same key. A fresh throwaway key per build meant every new
# version had to be uninstalled first, losing the user's clips and settings.
# The project therefore carries one permanent release key and signs every
# build with it.
#
# The keystore is deliberately NOT in Git: it is the app's identity, and
# anyone holding it could publish updates that Android accepts as ours.
# Back it up separately and keep the password out of the repository.
KEYSTORE="${CLOTCH_KEYSTORE:-android/clotch-release.keystore}"
KS_PASS="${CLOTCH_KEYSTORE_PASS:-rdr1899}"
KEY_ALIAS="${CLOTCH_KEY_ALIAS:-clotch}"
KEY_PASS="${CLOTCH_KEY_PASS:-$KS_PASS}"

KEYTOOL="keytool"
if [ -n "${JAVA_HOME:-}" ] && [ -x "$JAVA_HOME/bin/keytool" ]; then
  KEYTOOL="$JAVA_HOME/bin/keytool"
fi

if [ ! -f "$KEYSTORE" ]; then
  echo "==> no release key at $KEYSTORE, creating one"
  mkdir -p "$(dirname "$KEYSTORE")"
  "$KEYTOOL" -genkeypair -v -keystore "$KEYSTORE" -storetype PKCS12 \
    -storepass "$KS_PASS" -keypass "$KEY_PASS" \
    -alias "$KEY_ALIAS" -keyalg RSA -keysize 4096 -validity 10000 \
    -dname "CN=Clotch, OU=Android, O=ShutBerry, L=Giza, ST=Giza, C=EG"
fi

"$BT/zipalign" -f 4 dist/app-unsigned.apk dist/app-aligned.apk

OUT="dist/clotch-$ABI-$PROFILE.apk"
"$BT/apksigner" sign \
  --ks "$KEYSTORE" --ks-pass "pass:$KS_PASS" --key-pass "pass:$KEY_PASS" \
  --ks-key-alias "$KEY_ALIAS" \
  --min-sdk-version "$MIN_SDK" \
  --out "$OUT" dist/app-aligned.apk

"$BT/apksigner" verify --min-sdk-version "$MIN_SDK" "$OUT"
echo "==> built $OUT"
ls -lh "$OUT"
