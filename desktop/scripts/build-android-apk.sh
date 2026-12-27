#!/usr/bin/env bash
set -euo pipefail

# Builds the innernet Android APK (ARM64 release + self-signed by default, ready for private sideloading).
# Usage:
#   ./desktop/scripts/build-android-apk.sh [release|debug] [aarch64|x86_64]

MODE="${1:-release}"
ARCH="${2:-aarch64}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DESKTOP_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
OUT_DIR="${OUT_DIR:-/out}"
KEYSTORE_PATH="${KEYSTORE_PATH:-${OUT_DIR}/innernet-selfsigned.keystore}"
KEY_ALIAS="${KEY_ALIAS:-innernet}"
KEY_PASS="${KEY_PASS:-innernet-private-key}"

cd "${DESKTOP_DIR}"

echo "[1/5] Installing frontend dependencies..."
pnpm install --frozen-lockfile || pnpm install

if [ ! -d "${DESKTOP_DIR}/src-tauri/gen/android" ]; then
  echo "[2/5] Initializing Tauri Android project..."
  pnpm tauri android init --ci
else
  echo "[2/5] Tauri Android project already initialized."
fi

echo "[3/5] Applying innernet Android VpnService overlay..."
"${SCRIPT_DIR}/apply-android-overlay.sh"

echo "[4/5] Building Android APK (${MODE}, target=${ARCH})..."
if [ "${MODE}" = "release" ]; then
  pnpm tauri android build --apk --target "${ARCH}"
else
  pnpm tauri android build --apk --debug --target "${ARCH}"
fi

APK_DIR="${DESKTOP_DIR}/src-tauri/gen/android/app/build/outputs/apk"
APK_PATH="$(find "${APK_DIR}" -path "*/${MODE}/*" -name "*.apk" | head -n 1 || true)"
if [ -z "${APK_PATH}" ]; then
  APK_PATH="$(find "${APK_DIR}" -name "*.apk" | head -n 1 || true)"
fi

if [ -z "${APK_PATH}" ]; then
  echo "Error: No APK file found under ${APK_DIR}" >&2
  exit 1
fi

echo "Raw APK generated: ${APK_PATH}"

if [ "${MODE}" = "release" ]; then
  echo "[5/5] Aligning and self-signing release APK..."
  mkdir -p "$(dirname "${KEYSTORE_PATH}")"

  if [ ! -f "${KEYSTORE_PATH}" ]; then
    echo "Generating reusable self-signed keystore at ${KEYSTORE_PATH}..."
    keytool -genkeypair -v \
      -keystore "${KEYSTORE_PATH}" \
      -storepass "${KEY_PASS}" \
      -keypass "${KEY_PASS}" \
      -alias "${KEY_ALIAS}" \
      -keyalg RSA \
      -keysize 2048 \
      -validity 10000 \
      -dname "CN=innernet-private, OU=Personal, O=innernet, L=Local, S=Local, C=US"
  else
    echo "Reusing existing self-signed keystore at ${KEYSTORE_PATH}."
  fi

  BUILD_TOOLS_DIR="$(find "${ANDROID_HOME}/build-tools" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1)"
  ALIGNED_APK="/tmp/innernet-aligned.apk"
  SIGNED_APK="${OUT_DIR}/innernet-android-${ARCH}-release-signed.apk"

  "${BUILD_TOOLS_DIR}/zipalign" -f -p 4 "${APK_PATH}" "${ALIGNED_APK}"
  mkdir -p "${OUT_DIR}"
  "${BUILD_TOOLS_DIR}/apksigner" sign \
    --ks "${KEYSTORE_PATH}" \
    --ks-key-alias "${KEY_ALIAS}" \
    --ks-pass "pass:${KEY_PASS}" \
    --key-pass "pass:${KEY_PASS}" \
    --out "${SIGNED_APK}" \
    "${ALIGNED_APK}"
  rm -f "${ALIGNED_APK}"

  "${BUILD_TOOLS_DIR}/apksigner" verify "${SIGNED_APK}"
  echo "Signed release APK ready: ${SIGNED_APK}"
  ls -lh "${SIGNED_APK}"
else
  echo "[5/5] Exporting debug APK..."
  if [ -d "${OUT_DIR}" ]; then
    DEST="${OUT_DIR}/innernet-android-${ARCH}-debug.apk"
    cp "${APK_PATH}" "${DEST}"
    echo "Debug APK ready: ${DEST}"
    ls -lh "${DEST}"
  fi
fi
