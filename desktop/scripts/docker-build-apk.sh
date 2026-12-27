#!/usr/bin/env bash
set -euo pipefail

# Fast cached Docker builder for the innernet Android APK.
# Uses persistent Docker volumes for Cargo registry, Cargo target, Gradle, and pnpm
# so subsequent rebuilds only recompile changed files (~30-60s instead of ~15m).
#
# Usage:
#   ./desktop/scripts/docker-build-apk.sh [release|debug] [aarch64|x86_64]

MODE="${1:-release}"
ARCH="${2:-aarch64}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
IMAGE_NAME="innernet-android-builder"

cd "${REPO_ROOT}"

# Build the base SDK/NDK/Rust image only if it does not exist yet.
if ! docker image inspect "${IMAGE_NAME}" >/dev/null 2>&1; then
  echo "Building base Docker image ${IMAGE_NAME} (one-time setup)..."
  docker build -f Dockerfile.android -t "${IMAGE_NAME}" .
fi

mkdir -p "${REPO_ROOT}/dist-android"

echo "Running cached Android APK build (${MODE}, ${ARCH})..."
docker run --rm \
  -v "${REPO_ROOT}:/workspace" \
  -v "${REPO_ROOT}/dist-android:/out" \
  -v "innernet-android-cargo-registry:/root/.cargo/registry" \
  -v "innernet-android-cargo-git:/root/.cargo/git" \
  -v "innernet-android-gradle:/root/.gradle" \
  -v "innernet-android-target:/workspace/desktop/src-tauri/target" \
  -v "innernet-android-node-modules:/workspace/desktop/node_modules" \
  -w /workspace \
  "${IMAGE_NAME}" \
  /workspace/desktop/scripts/build-android-apk.sh "${MODE}" "${ARCH}"
