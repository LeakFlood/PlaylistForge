#!/usr/bin/env bash
# Build a macOS distribution package (x86_64 or aarch64) for auto_download_ytb_playlist.
# No universal2 binary is produced.
# Usage:
#   ./scripts/build-portable-macos.sh
#   ./scripts/build-portable-macos.sh --yt-dlp /path/to/yt-dlp --ffmpeg /path/to/ffmpeg --ffprobe /path/to/ffprobe
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

YT_DLP_PATH=""
FFMPEG_PATH=""
FFPROBE_PATH=""
DENO_PATH=""
TOOLS_DIR=""
SKIP_ARCHIVE=0

usage() {
  cat <<'EOF'
Usage: build-portable-macos.sh [options]

Options:
  --yt-dlp PATH       Explicit yt-dlp binary
  --ffmpeg PATH       Explicit ffmpeg binary
  --ffprobe PATH      Explicit ffprobe binary
  --deno PATH         Explicit Deno binary (>= 2.3.0)
  --tools-dir DIR     Look for yt-dlp/ffmpeg/ffprobe/deno in DIR first
  --skip-archive      Do not create the .tar.gz
  -h, --help          Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --yt-dlp) YT_DLP_PATH="${2:-}"; shift 2 ;;
    --ffmpeg) FFMPEG_PATH="${2:-}"; shift 2 ;;
    --ffprobe) FFPROBE_PATH="${2:-}"; shift 2 ;;
    --deno) DENO_PATH="${2:-}"; shift 2 ;;
    --tools-dir) TOOLS_DIR="${2:-}"; shift 2 ;;
    --skip-archive) SKIP_ARCHIVE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 1 ;;
  esac
done

host_arch="$(uname -m)"
case "$host_arch" in
  x86_64) arch="x86_64" ;;
  arm64|aarch64) arch="aarch64" ;;
  *)
    echo "ERROR: unsupported macOS architecture: $host_arch" >&2
    exit 1
    ;;
esac

platform_label="macos-${arch}"

resolve_binary() {
  local name="$1"
  local explicit="$2"
  if [[ -n "$explicit" ]]; then
    if [[ ! -f "$explicit" ]]; then
      echo "ERROR: $name not found at $explicit" >&2
      exit 1
    fi
    printf '%s\n' "$(cd "$(dirname "$explicit")" && pwd)/$(basename "$explicit")"
    return
  fi
  if [[ -n "$TOOLS_DIR" && -f "$TOOLS_DIR/$name" ]]; then
    printf '%s\n' "$(cd "$TOOLS_DIR" && pwd)/$name"
    return
  fi
  if [[ -f "$REPO_ROOT/vendor/bin/$name" ]]; then
    printf '%s\n' "$REPO_ROOT/vendor/bin/$name"
    return
  fi
  if command -v "$name" >/dev/null 2>&1; then
    command -v "$name"
    return
  fi
  echo "ERROR: required binary '$name' not found (explicit path, --tools-dir, vendor/bin, or PATH)." >&2
  exit 1
}

sha256_file() {
  shasum -a 256 "$1" | awk '{print $1}'
}

validate_deno_version() {
  local line version major minor patch
  line="$("$1" --version | head -n 1)"
  version="${line#deno }"
  version="${version%% *}"
  IFS=. read -r major minor patch <<< "$version"
  if [[ ! "$major" =~ ^[0-9]+$ || ! "$minor" =~ ^[0-9]+$ || ! "$patch" =~ ^[0-9]+$ ]] ||
     (( major < 2 || (major == 2 && minor < 3) )); then
    echo "ERROR: Deno >= 2.3.0 required, got: $line" >&2
    exit 1
  fi
}

expect_arch_token() {
  case "$arch" in
    x86_64) echo "x86_64" ;;
    aarch64) echo "arm64" ;;
  esac
}

assert_mach_arch() {
  local path="$1"
  local label="$2"
  local allow_universal="${3:-0}"
  local info
  info="$(file -b "$path")"
  echo "file $label: $info"
  local want
  want="$(expect_arch_token)"
  if echo "$info" | grep -qi "universal"; then
    if [[ "$allow_universal" == "1" ]]; then
      echo "NOTE: $label is a universal binary (accepted for this tool only)."
      return
    fi
    echo "ERROR: refusing universal/fat binary for $label (no universal2 packaging yet): $info" >&2
    exit 1
  fi
  if ! echo "$info" | grep -q "$want"; then
    echo "ERROR: architecture mismatch for $label: expected $want, got: $info" >&2
    exit 1
  fi
}

echo "==> cargo build --release"
cargo build --release

app_src="$REPO_ROOT/target/release/auto_download_ytb_playlist"
if [[ ! -f "$app_src" ]]; then
  echo "ERROR: missing release binary: $app_src" >&2
  exit 1
fi

yt_dlp="$(resolve_binary yt-dlp "$YT_DLP_PATH")"
ffmpeg="$(resolve_binary ffmpeg "$FFMPEG_PATH")"
ffprobe="$(resolve_binary ffprobe "$FFPROBE_PATH")"
deno="$(resolve_binary deno "$DENO_PATH")"

echo "==> Checking architectures (no mixing of native binaries)"
assert_mach_arch "$app_src" "app" 0
# Official yt-dlp_macos is often universal; allow it without mixing native ffmpeg/app arches.
assert_mach_arch "$yt_dlp" "yt-dlp" 1
assert_mach_arch "$ffmpeg" "ffmpeg" 0
assert_mach_arch "$ffprobe" "ffprobe" 0
assert_mach_arch "$deno" "deno" 0

dist_root="$REPO_ROOT/dist"
out_dir="$dist_root/auto-download-${platform_label}"
rm -rf "$out_dir"
mkdir -p "$out_dir/licenses"

cp "$app_src" "$out_dir/auto_download_ytb_playlist"
cp "$yt_dlp" "$out_dir/yt-dlp"
cp "$ffmpeg" "$out_dir/ffmpeg"
cp "$ffprobe" "$out_dir/ffprobe"
cp "$deno" "$out_dir/deno"
cp "$REPO_ROOT/portable/README.txt" "$out_dir/README.txt"
cp -r "$REPO_ROOT/portable/licenses/." "$out_dir/licenses/"
cp "$REPO_ROOT/LICENSE" "$out_dir/licenses/PROJECT-LICENSE"

chmod +x \
  "$out_dir/auto_download_ytb_playlist" \
  "$out_dir/yt-dlp" \
  "$out_dir/ffmpeg" \
  "$out_dir/ffprobe" \
  "$out_dir/deno"

ffmpeg_license_status="MISSING - FFmpeg LICENSE not found beside the source binary"
for candidate in \
  "$(dirname "$ffmpeg")/LICENSE" \
  "$(dirname "$ffmpeg")/LICENSE.txt" \
  "$(dirname "$(dirname "$ffmpeg")")/LICENSE" \
  "$(dirname "$(dirname "$ffmpeg")")/LICENSE.txt"
do
  if [[ -f "$candidate" ]]; then
    cp "$candidate" "$out_dir/licenses/FFMPEG-LICENSE"
    rm -f "$out_dir/licenses/MISSING.txt"
    ffmpeg_license_status="Included as licenses/FFMPEG-LICENSE (copied from $candidate)"
    echo "Copied FFmpeg LICENSE from $candidate"
    break
  fi
done
if [[ "$ffmpeg_license_status" == MISSING* ]]; then
  echo "ERROR: $ffmpeg_license_status; refusing an incomplete redistributable package" >&2
  exit 1
fi

echo "==> Verifying packaged binaries"
"$out_dir/yt-dlp" --version
"$out_dir/ffmpeg" -version | head -n 5
"$out_dir/ffprobe" -version | head -n 3
"$out_dir/deno" --version | head -n 1
validate_deno_version "$out_dir/deno"

if command -v otool >/dev/null 2>&1; then
  echo "==> otool -L (ffmpeg)"
  otool -L "$out_dir/ffmpeg" || true
fi

yt_version="$("$out_dir/yt-dlp" --version 2>&1 | head -n 1 | tr -d '\r')"
ff_version="$("$out_dir/ffmpeg" -version 2>&1 | head -n 1 | tr -d '\r')"
fp_version="$("$out_dir/ffprobe" -version 2>&1 | head -n 1 | tr -d '\r')"
deno_version="$("$out_dir/deno" --version 2>&1 | head -n 1 | tr -d '\r')"
ff_config="$("$out_dir/ffmpeg" -version 2>&1 | grep -m1 'configuration:' || true)"
[[ -n "$ff_config" ]] || ff_config="(configuration line unavailable)"
retrieved="$(date -u +%Y-%m-%d)"

cat > "$out_dir/THIRD_PARTY_VERSIONS.txt" <<EOF
THIRD_PARTY_VERSIONS
====================
Platform / arch : ${platform_label}
Packaged on     : ${retrieved}

auto_download_ytb_playlist
  path     : auto_download_ytb_playlist
  SHA-256  : $(sha256_file "$out_dir/auto_download_ytb_playlist")

yt-dlp
  version  : ${yt_version}
  source   : ${yt_dlp}
  path     : yt-dlp
  SHA-256  : $(sha256_file "$out_dir/yt-dlp")
  license  : licenses/yt-dlp.txt (Unlicense summary)

FFmpeg
  version  : ${ff_version}
  source   : ${ffmpeg}
  path     : ffmpeg
  SHA-256  : $(sha256_file "$out_dir/ffmpeg")
  config   : ${ff_config}
  license  : ${ffmpeg_license_status}

ffprobe
  version  : ${fp_version}
  source   : ${ffprobe}
  path     : ffprobe
  SHA-256  : $(sha256_file "$out_dir/ffprobe")

Deno
  version  : ${deno_version}
  source   : ${deno}
  path     : deno
  SHA-256  : $(sha256_file "$out_dir/deno")
  license  : licenses/DENO-LICENSE (MIT)

macOS notes
  Package is not signed or notarized. Gatekeeper may require a manual allow.
EOF

if [[ "$SKIP_ARCHIVE" -eq 0 ]]; then
  archive="$dist_root/auto-download-${platform_label}.tar.gz"
  rm -f "$archive"
  tar -C "$dist_root" -czf "$archive" "auto-download-${platform_label}"
  echo "Archive: $archive"
fi

echo "Done: $out_dir"
