#!/usr/bin/env bash
# Puts the pinned llama.cpp server and the libraries it loads into
# src-tauri/binaries/llama/, which the app bundles beside its own code.
#
# The app used to download and unpack this release into its data folder at
# runtime. Executing that unverifiable binary from
# ~/Library/Application Support/com.dinero.app made Gatekeeper revoke the app's
# open database files (audit C1, dinero-docs/audits/scan-pipeline-audit-2026-11-27.md),
# so the runtime now ships with the app instead. Idempotent: does nothing when
# the pinned version is already in place.
#
# Usage:
#   scripts/fetch-llama-runtime.sh              # host architecture (arm64 or x86_64)
#   scripts/fetch-llama-runtime.sh --universal  # fat arm64 + x86_64 binaries via lipo
set -euo pipefail

TAG="b10068"
ARM64_ASSET="llama-${TAG}-bin-macos-arm64.tar.gz"
ARM64_SHA="13aa2d40c76ad1dcb8ebeec5f0d2814bf3b2f84a66935c7d4dc6f7cca8e38d68"
X64_ASSET="llama-${TAG}-bin-macos-x64.tar.gz"
X64_SHA="73a63a0fdcfd8d0625fe20aa8f2af62e3d6437c6380b46129ca1a9abacbde0d5"

UNIVERSAL=false
if [ "${1:-}" = "--universal" ]; then
  UNIVERSAL=true
elif [ "$#" -gt 0 ]; then
  echo "fetch-llama-runtime: unknown argument '$1' (expected --universal)" >&2
  exit 1
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/src-tauri/binaries/llama"
# llama-server and every library it links through @rpath (@loader_path).
FILES=(llama-server libllama-server-impl.dylib libllama-common.0.dylib libmtmd.0.dylib
       libllama.0.dylib libggml.0.dylib libggml-cpu.0.dylib libggml-blas.0.dylib
       libggml-metal.0.dylib libggml-rpc.0.dylib libggml-base.0.dylib)

if [ "$UNIVERSAL" = true ]; then
  STAMP="universal-${TAG}"
else
  case "$(uname -m)" in
    arm64)  STAMP="$ARM64_ASSET" ;;
    x86_64) STAMP="$X64_ASSET" ;;
    *) echo "fetch-llama-runtime: unsupported architecture $(uname -m)" >&2; exit 1 ;;
  esac
fi

if [ "$(cat "$DEST/.version" 2>/dev/null)" = "$STAMP" ]; then
  exit 0
fi

# When building a universal release, beforeBuildCommand (`pnpm build`) runs
# fetch-llama-runtime.sh with no flag. If universal binaries are already in
# place, never downgrade them back to a single host architecture.
if [ "$UNIVERSAL" = false ] && [ "$(cat "$DEST/.version" 2>/dev/null)" = "universal-${TAG}" ]; then
  exit 0
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

fetch_and_extract() {
  local asset="$1" sha="$2" outdir="$3"
  mkdir -p "$outdir"
  echo "fetch-llama-runtime: downloading $asset"
  curl -fsSL "https://github.com/ggml-org/llama.cpp/releases/download/${TAG}/${asset}" -o "$WORK/$asset"
  echo "$sha  $WORK/$asset" | shasum -a 256 -c - >/dev/null \
    || { echo "fetch-llama-runtime: SHA-256 mismatch for $asset" >&2; exit 1; }
  tar -xzf "$WORK/$asset" -C "$outdir"
}

rm -rf "$DEST"
mkdir -p "$DEST"

if [ "$UNIVERSAL" = true ]; then
  fetch_and_extract "$ARM64_ASSET" "$ARM64_SHA" "$WORK/arm64"
  fetch_and_extract "$X64_ASSET" "$X64_SHA" "$WORK/x64"
  for f in "${FILES[@]}"; do
    # Resolve symlinks with real inputs before lipo; copy single-arch files if
    # a library only exists on one architecture (e.g. Metal).
    arm_file="$WORK/arm64/llama-${TAG}/$f"
    x64_file="$WORK/x64/llama-${TAG}/$f"
    if [ -e "$arm_file" ] && [ -e "$x64_file" ]; then
      lipo -create -output "$DEST/$f" "$arm_file" "$x64_file"
    elif [ -e "$arm_file" ]; then
      cp -L "$arm_file" "$DEST/$f"
    elif [ -e "$x64_file" ]; then
      cp -L "$x64_file" "$DEST/$f"
    else
      echo "fetch-llama-runtime: missing $f in both arm64 and x64 archives" >&2
      exit 1
    fi
  done
  chmod 755 "$DEST/llama-server"
  echo "$STAMP" > "$DEST/.version"
  echo "fetch-llama-runtime: installed universal $TAG into src-tauri/binaries/llama"
else
  case "$(uname -m)" in
    arm64)  fetch_and_extract "$ARM64_ASSET" "$ARM64_SHA" "$WORK/host" ;;
    x86_64) fetch_and_extract "$X64_ASSET" "$X64_SHA" "$WORK/host" ;;
  esac
  for f in "${FILES[@]}"; do
    # -L: the versioned names are symlinks in the release; ship real files.
    # Skip arch-specific libraries absent from this archive (e.g. Metal on x64).
    if [ -e "$WORK/host/llama-${TAG}/$f" ]; then
      cp -L "$WORK/host/llama-${TAG}/$f" "$DEST/$f"
    fi
  done
  chmod 755 "$DEST/llama-server"
  echo "$STAMP" > "$DEST/.version"
  echo "fetch-llama-runtime: installed $TAG into src-tauri/binaries/llama"
fi
