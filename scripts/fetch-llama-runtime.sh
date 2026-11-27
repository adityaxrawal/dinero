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
set -euo pipefail

TAG="b10068"
case "$(uname -m)" in
  arm64)  ASSET="llama-${TAG}-bin-macos-arm64.tar.gz"; SHA="13aa2d40c76ad1dcb8ebeec5f0d2814bf3b2f84a66935c7d4dc6f7cca8e38d68" ;;
  x86_64) ASSET="llama-${TAG}-bin-macos-x64.tar.gz";   SHA="73a63a0fdcfd8d0625fe20aa8f2af62e3d6437c6380b46129ca1a9abacbde0d5" ;;
  *) echo "fetch-llama-runtime: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/src-tauri/binaries/llama"
# llama-server and every library it links through @rpath (@loader_path).
FILES=(llama-server libllama-server-impl.dylib libllama-common.0.dylib libmtmd.0.dylib
       libllama.0.dylib libggml.0.dylib libggml-cpu.0.dylib libggml-blas.0.dylib
       libggml-metal.0.dylib libggml-rpc.0.dylib libggml-base.0.dylib)

if [ "$(cat "$DEST/.version" 2>/dev/null)" = "$ASSET" ]; then
  exit 0
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
echo "fetch-llama-runtime: downloading $ASSET"
curl -fsSL "https://github.com/ggml-org/llama.cpp/releases/download/${TAG}/${ASSET}" -o "$WORK/$ASSET"
echo "$SHA  $WORK/$ASSET" | shasum -a 256 -c - >/dev/null \
  || { echo "fetch-llama-runtime: SHA-256 mismatch for $ASSET" >&2; exit 1; }
tar -xzf "$WORK/$ASSET" -C "$WORK"

rm -rf "$DEST"
mkdir -p "$DEST"
for f in "${FILES[@]}"; do
  # -L: the versioned names are symlinks in the release; ship real files.
  cp -L "$WORK/llama-${TAG}/$f" "$DEST/$f"
done
chmod 755 "$DEST/llama-server"
echo "$ASSET" > "$DEST/.version"
echo "fetch-llama-runtime: installed $TAG into src-tauri/binaries/llama"
