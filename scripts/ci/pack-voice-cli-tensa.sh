#!/usr/bin/env bash
# Build + pack the voice-cli **tensa GPU bundle for macOS (Apple Silicon, Metal)**.
#
# Linux 的 GPU 档（CUDA bundle）走方案 A：在现有 cuda 打包流程上加 `tensa-cuda` feature
# （见 doc/MAINTAINER.md「Linux CUDA / tensa」），不单独出包。
#
# Output:
#   dist/voice-cli/v{VERSION}/voice-cli-tensa-darwin-arm64-{VERSION}.tar.gz (+ .meta.json)
#
# Usage:
#   bash scripts/ci/pack-voice-cli-tensa.sh [VERSION]
#   bash scripts/ci/pack-voice-cli-tensa.sh --src <staging-dir> [VERSION]   # 只打包不构建
#
# macOS 构建前置：Command Line Tools 不带 `metal` 编译器。若 `xcode-select -p` 指向 CLT，
# 脚本自动设 `DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer`（可用环境变量覆盖）。
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OSS_PREFIX="uploads/voice-cli"
PUBLIC_BASE="https://nuwa-packages.oss-rg-china-mainland.aliyuncs.com/${OSS_PREFIX}"
log() {
  printf '==> %s\n' "$*"
}
die() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

SRC_DIR=""
BUILD=1
POSITIONAL=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --src)
      SRC_DIR="${2:-}"
      [[ -n "$SRC_DIR" ]] || die "--src requires a path"
      BUILD=0
      shift 2
      ;;
    -h | --help)
      sed -n '2,18p' "$0"
      exit 0
      ;;
    *)
      POSITIONAL+=("$1")
      shift
      ;;
  esac
done
PLATFORM="darwin-arm64"
VERSION_ARG="${POSITIONAL[0]:-}"
RUST_TARGET="aarch64-apple-darwin"
FEATURES="tensa"
COMPANION=(libsherpa-onnx-c-api.dylib libonnxruntime.dylib)

# 默认版本取 manifest assetVersion（同 cuda pack 脚本；发版前先 bump assetVersion）
MANIFEST_JSON="$ROOT/npm/deploy-installer/vendor/templates/manifest.json"
ASSET_VERSION="$(MANIFEST_JSON="$MANIFEST_JSON" node -e \
  "console.log(JSON.parse(require('fs').readFileSync(process.env.MANIFEST_JSON,'utf8')).assetVersion || '')")"
VERSION="${VERSION_ARG:-$ASSET_VERSION}"
VERSION="${VERSION%%-*}"
[[ -n "$ASSET_VERSION" ]] || die "manifest.json has no assetVersion"
[[ "$VERSION" == "$ASSET_VERSION" ]] || \
  die "version $VERSION != manifest assetVersion $ASSET_VERSION (bump assetVersion first)"

ARCHIVE_NAME="voice-cli-tensa-${PLATFORM}-${VERSION}.tar.gz"
OUTPUT_DIR="$ROOT/dist/voice-cli/v${VERSION}"
OUTPUT_PATH="$OUTPUT_DIR/$ARCHIVE_NAME"
STAGE_DIR="$OUTPUT_DIR/${PLATFORM}-tensa"

if [[ "$BUILD" == 1 ]]; then
  log "voice-cli tensa ${PLATFORM} build (features: ${FEATURES})"
  if [[ -z "${DEVELOPER_DIR:-}" ]] \
    && [[ "$(xcode-select -p 2>/dev/null)" == *CommandLineTools ]] \
    && [[ -d /Applications/Xcode.app/Contents/Developer ]]; then
    export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
    log "DEVELOPER_DIR=$DEVELOPER_DIR (CLT has no metal compiler)"
  fi
  cd "$ROOT"
  cargo build --release -p voice-cli --features "$FEATURES" --target "$RUST_TARGET"
  REL="target/$RUST_TARGET/release"
  rm -rf "$STAGE_DIR"
  mkdir -p "$STAGE_DIR"
  cp "$REL/voice-cli" "$STAGE_DIR/"
  for lib in "${COMPANION[@]}"; do
    [[ -f "$REL/$lib" ]] || die "missing $REL/$lib"
    cp "$REL/$lib" "$STAGE_DIR/"
  done
  SRC_DIR="$STAGE_DIR"
fi

REQUIRED=(voice-cli "${COMPANION[@]}")
[[ -d "$SRC_DIR" ]] || die "source dir not found: $SRC_DIR"
for f in "${REQUIRED[@]}"; do
  [[ -f "$SRC_DIR/$f" ]] || die "missing $SRC_DIR/$f"
done

log "voice-cli tensa ${PLATFORM} pack"
echo "  version: $VERSION"
echo "  source:  $SRC_DIR"
echo "  output:  $OUTPUT_PATH"
echo "  OSS:     oss://nuwa-packages/${OSS_PREFIX}/v${VERSION}/${ARCHIVE_NAME}"
echo
mkdir -p "$OUTPUT_DIR"
STAGING="$(mktemp -d "${TMPDIR:-/tmp}/voice-tensa-pack.XXXXXX")"
cleanup() {
  rm -rf "$STAGING"
}
trap cleanup EXIT
for f in "${REQUIRED[@]}"; do
  cp "$SRC_DIR/$f" "$STAGING/"
  chmod +x "$STAGING/$f" 2>/dev/null || true
done
log "archive → $OUTPUT_PATH"
COPYFILE_DISABLE=1 tar -czf "$OUTPUT_PATH" -C "$STAGING" "${REQUIRED[@]}"
SHA="$(shasum -a 256 "$OUTPUT_PATH" | awk '{print $1}')"
SIZE="$(stat -f%z "$OUTPUT_PATH" 2>/dev/null || stat -c%s "$OUTPUT_PATH")"
FILES_JSON=$(printf '"%s",' "${REQUIRED[@]}" | sed 's/,$//')
cat >"${OUTPUT_PATH}.meta.json" <<EOF
{
  "version": "${VERSION}",
  "platform": "${PLATFORM}-tensa",
  "archive": "${ARCHIVE_NAME}",
  "sha256": "${SHA}",
  "size_bytes": ${SIZE},
  "files": [${FILES_JSON}],
  "oss_object_key": "${OSS_PREFIX}/v${VERSION}/${ARCHIVE_NAME}",
  "public_url": "${PUBLIC_BASE}/v${VERSION}/${ARCHIVE_NAME}"
}
EOF
log "size: $(du -h "$OUTPUT_PATH" | awk '{print $1}')"
log "metadata → ${OUTPUT_PATH}.meta.json"
echo
echo "✅ pack complete"
