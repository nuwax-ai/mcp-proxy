#!/usr/bin/env bash
# Build one platform slice of @nuwax-ai/deploy-installer vendor binaries.
#
# Usage: build-nuwax-platform-binaries.sh <rust-target> <vendor-key>
#   e.g. build-nuwax-platform-binaries.sh x86_64-unknown-linux-gnu linux-x64
#
# Only the binary/so slice goes here (into npm/deploy-installer/vendor/<key>/);
# templates + manifest/package.json stamping live in stamp-nuwax-manifest.sh.
# Voice-cli companion libs must sit next to the binary (mac @loader_path/@rpath,
# linux RPATH=$ORIGIN) — same directory layout on both platforms.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PKG="$ROOT/npm/deploy-installer"
TARGET="${1:?usage: build-nuwax-platform-binaries.sh <rust-target> <vendor-key>}"
VENDOR_KEY="${2:?usage: build-nuwax-platform-binaries.sh <rust-target> <vendor-key>}"

case "$TARGET:$VENDOR_KEY" in
  aarch64-apple-darwin:darwin-arm64) ;;
  x86_64-unknown-linux-gnu:linux-x64) ;;
  x86_64-pc-windows-msvc:windows-x64) ;;
  *)
    echo "unsupported target:vendor-key pair: $TARGET:$VENDOR_KEY" >&2
    echo "supported: aarch64-apple-darwin:darwin-arm64 | x86_64-unknown-linux-gnu:linux-x64 | x86_64-pc-windows-msvc:windows-x64" >&2
    exit 1
    ;;
esac

# voice-cli 额外 cargo features（默认空 = CPU bundle；darwin-arm64 默认 tensa）。
#   darwin-arm64 默认 VOICE_CLI_FEATURES=tensa → macOS Metal tensa（方案 A：内嵌二进制直接带 tensa）
#   Linux GPU 档（CUDA bundle）不由本脚本产出：按 MAINTAINER 配方用 --features cuda,tensa-cuda 构建
# macOS 内嵌二进制默认带 tensa（Metal）：GPU 构建默认后端即 tensa，模型未就绪时加载期自动回退
# whisper/kokoro，故对无模型用户行为与 CPU 二进制一致（方案 A：不新增档位）。
if [[ "$VENDOR_KEY" == darwin-arm64 ]]; then
  VOICE_CLI_FEATURES="${VOICE_CLI_FEATURES-tensa}"
else
  VOICE_CLI_FEATURES="${VOICE_CLI_FEATURES:-}"
fi
VOICE_CLI_CARGO_ARGS=()
if [[ -n "$VOICE_CLI_FEATURES" ]]; then
  VOICE_CLI_CARGO_ARGS=(--features "$VOICE_CLI_FEATURES")
fi
# tensa（macOS）编译需 Xcode 的 `xcrun metal`：CLT 不带，xcode-select 指向 CLT 时切 DEVELOPER_DIR
if [[ "$VENDOR_KEY" == darwin-* && " $VOICE_CLI_FEATURES " == *" tensa "* ]] \
  && [[ -z "${DEVELOPER_DIR:-}" ]] \
  && [[ "$(xcode-select -p 2>/dev/null)" == *CommandLineTools ]] \
  && [[ -d /Applications/Xcode.app/Contents/Developer ]]; then
  export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
  echo "==> DEVELOPER_DIR=$DEVELOPER_DIR (CLT has no metal compiler)"
fi

echo "==> Building deploy-installer + document-parser ($TARGET)"
cd "$ROOT"
cargo build --release -p deploy-installer -p document-parser --target "$TARGET"

# voice-cli：Windows 上尝试构建，失败降级
# 2026-11-03 实测：默认 feature 下 Windows 可正常构建并跑通全部 STT 接口
# （VS2022 BuildTools + Windows SDK + CMake； SenseVoice 迁移到 sherpa-onnx 通道后
#  transcribe-rs 的 ort 已从默认依赖树移除，Windows 链接面变小）。降级路径保留为安全网。
VOICE_CLI_BUILT=1
if [[ "$VENDOR_KEY" == windows-* ]]; then
  if ! cargo build --release -p voice-cli --target "$TARGET" "${VOICE_CLI_CARGO_ARGS[@]}"; then
    echo "WARN: voice-cli Windows build failed — shipping deploy-installer + document-parser only" >&2
    VOICE_CLI_BUILT=0
  fi
else
  cargo build --release -p voice-cli --target "$TARGET" "${VOICE_CLI_CARGO_ARGS[@]}"
fi

echo "==> Copying binaries into vendor/$VENDOR_KEY"
DEST="$PKG/vendor/$VENDOR_KEY"
mkdir -p "$DEST"
REL="target/$TARGET/release"
EXE_SUFFIX=""
[[ "$VENDOR_KEY" == windows-* ]] && EXE_SUFFIX=".exe"
cp "$REL/deploy-installer$EXE_SUFFIX" "$DEST/"
cp "$REL/document-parser$EXE_SUFFIX" "$DEST/"
if [[ "$VOICE_CLI_BUILT" == 1 ]]; then
  cp "$REL/voice-cli$EXE_SUFFIX" "$DEST/"
fi

# voice-cli companion shared libs: must sit next to the binary on all platforms
# （Windows DLL 同目录解析是默认行为；DLL 清单以构建产物为准，glob 拷贝）
if [[ "$VENDOR_KEY" == darwin-* ]]; then
  # libonnxruntime 用未版本号名：sherpa 1.13.8 起预编译包只带未版本名
  # （1.13.3 时代的 libonnxruntime.1.24.4.dylib 已不存在）
  COMPANION_LIBS=(libsherpa-onnx-c-api.dylib libonnxruntime.dylib)
elif [[ "$VENDOR_KEY" == windows-* ]]; then
  COMPANION_LIBS=()
  for dll in "$REL"/*.dll; do
    [[ -f "$dll" ]] && COMPANION_LIBS+=("$(basename "$dll")")
  done
  if [[ "$VOICE_CLI_BUILT" == 1 && ${#COMPANION_LIBS[@]} -eq 0 ]]; then
    echo "WARN: no DLLs found in $REL (voice-cli may fail to start)" >&2
  fi
else
  COMPANION_LIBS=(libsherpa-onnx-c-api.so libsherpa-onnx-cxx-api.so libonnxruntime.so)
fi
for lib in "${COMPANION_LIBS[@]}"; do
  if [[ -f "$REL/$lib" ]]; then
    cp "$REL/$lib" "$DEST/"
  else
    echo "WARN: missing $REL/$lib (voice-cli may fail to start)" >&2
  fi
done

# linux 切片 strip 控制包体积（mac/windows 切片保持原样）
if [[ "$VENDOR_KEY" == linux-* ]]; then
  echo "==> Stripping linux slice"
  strip "$DEST"/*
fi

chmod +x "$DEST"/*

echo "==> vendor/$VENDOR_KEY ready: $(ls "$DEST" | tr '\n' ' ')"
