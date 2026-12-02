#!/bin/sh
# Run a command with the Android NDK toolchain configured.
#
#   ./scripts/android-env.sh aarch64 cargo build --release --target aarch64-linux-android
#   ./scripts/android-env.sh armv7   cargo build --release --target armv7-linux-androideabi
#
# Android target triples contain '-', and no POSIX shell can `export` a name
# with a hyphen (`export: not a valid identifier`), while cc-rs looks up exactly
# `CC_aarch64-linux-android`. So the variables are handed to the child process
# through env(1) instead of being exported into this shell.
#
# The NDK ships versioned compilers (aarch64-linux-android26-clang) and cc-rs
# looks for unversioned names, hence the shims in ~/.cargo/ndk-wrappers.

set -eu

ABI="${1:-aarch64}"
shift || true
if [ "$#" -eq 0 ]; then
  set -- sh
fi

if [ -n "${ANDROID_HOME:-}" ]; then
  SDK="$ANDROID_HOME"
elif [ -n "${ANDROID_SDK_ROOT:-}" ]; then
  SDK="$ANDROID_SDK_ROOT"
else
  SDK="$HOME/android-sdk"
fi

# Prefer an explicitly configured NDK, then whichever version is installed.
if [ -n "${NDK_HOME:-}" ] && [ -d "${NDK_HOME:-/nonexistent}" ]; then
  NDK_ROOT="$NDK_HOME"
elif [ -n "${ANDROID_NDK_HOME:-}" ] && [ -d "${ANDROID_NDK_HOME:-/nonexistent}" ]; then
  NDK_ROOT="$ANDROID_NDK_HOME"
elif [ -d "$SDK/ndk" ]; then
  NDK_ROOT="$SDK/ndk/$(ls "$SDK/ndk" | sort -V | tail -1)"
else
  NDK_ROOT="$SDK/ndk/${NDK_VERSION:-27.0.12077973}"
fi
NDK="$NDK_ROOT/toolchains/llvm/prebuilt/linux-x86_64/bin"
API="${ANDROID_API:-26}"
WRAP="$HOME/.cargo/ndk-wrappers"

case "$ABI" in
  aarch64) TARGET=aarch64-linux-android;   TRIPLE=aarch64-linux-android ;;
  armv7)   TARGET=armv7-linux-androideabi; TRIPLE=armv7a-linux-androideabi ;;
  i686)    TARGET=i686-linux-android;      TRIPLE=i686-linux-android ;;
  x86_64)  TARGET=x86_64-linux-android;    TRIPLE=x86_64-linux-android ;;
  *) echo "unknown abi: $ABI (use aarch64, armv7, i686 or x86_64)" >&2; exit 1 ;;
esac

if [ ! -x "$WRAP/$TRIPLE-clang" ]; then
  echo "missing compiler shim $WRAP/$TRIPLE-clang" >&2
  echo "create it with: printf '#!/bin/sh\\nexec \"%s/%s-clang\" \"\$@\"\\n' '$NDK' '$TRIPLE' > $WRAP/$TRIPLE-clang" >&2
  exit 1
fi

UPPER=$(echo "$TARGET" | tr 'a-z' 'A-Z' | tr '-' '_')

exec env \
  ANDROID_HOME="$SDK" \
  ANDROID_NDK_HOME="$NDK_ROOT" \
  NDK_HOME="$NDK_ROOT" \
  "CC_$TARGET=$WRAP/$TRIPLE-clang" \
  "CXX_$TARGET=$WRAP/$TRIPLE-clang++" \
  "AR_$TARGET=$WRAP/$TRIPLE-ar" \
  "CARGO_TARGET_${UPPER}_LINKER=$WRAP/$TRIPLE-clang" \
  "$@"
