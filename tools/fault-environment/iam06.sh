#!/usr/bin/env bash
# Client assets for the opt-in IAM-06 drill. This script owns its downloads and browser profile root.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
scratch="$(mktemp -d)"
trap 'rm -rf -- "${scratch}"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

case "$(uname -s):$(uname -m)" in
  Darwin:arm64)
    bw_platform=macos-arm64
    bw_sha=d0e50916faa4bbc26d6f59bbd8986ea0d2f42a5b3a6180d422852ff6a965ee25
    chrome_platform=mac-arm64
    chrome_sha=b08e7beaf02a19e2ee5ed6955f9c3853ab9176cd5bb57ba87afbb82e9f81cc29
    ;;
  Linux:x86_64)
    bw_platform=linux
    bw_sha=bfc7643cbc20f970bf04b994f96489703fcf77217a2384f1743e43848363b0ba
    chrome_platform=linux64
    chrome_sha=77a6442fd3c8acd3bef9e1067fc26f5ef464277d22f0e8cb58dc3e4077a3e458
    ;;
  *) echo "IAM-06 has pinned client assets for macOS arm64 and Linux x86_64." >&2; exit 2 ;;
esac

download() {
  local url="$1" file="$2" sha="$3"
  curl --fail --silent --show-error --location --retry 2 --max-time 180 -o "${scratch}/${file}" "$url"
  (cd "${scratch}" && printf '%s  %s\n' "$sha" "$file" | shasum -a 256 --check --status)
}

bw=2026.11.0
web=2026.11.5
chrome=159.0.8154.6
download "https://github.com/bitwarden/clients/releases/download/cli-v${bw}/bw-bit-${bw_platform}-${bw}.zip" bw.zip "$bw_sha"
download "https://github.com/dani-garcia/bw_web_builds/releases/download/v${web}/bw_web_v${web}.tar.gz" web.tar.gz \
  fe02e89015cc97632db06f9f785c189dc421f021f4cbfc9749ef0162ca52c99d
download "https://cdn.playwright.dev/builds/cft/${chrome}/${chrome_platform}/chrome-headless-shell-${chrome_platform}.zip" \
  chrome.zip "$chrome_sha"
unzip -q "${scratch}/bw.zip" -d "${scratch}"
tar -xzf "${scratch}/web.tar.gz" -C "${scratch}"
unzip -q "${scratch}/chrome.zip" -d "${scratch}"

mkdir "${scratch}/playwright"
cp "${here}/../../playwright/"package{,-lock}.json "${scratch}/playwright/"
(cd "${scratch}/playwright" && npm ci --ignore-scripts --no-audit --no-fund --cache "${scratch}/npm-cache")

export VW_IAM06_ASSETS="$scratch"
export VW_IAM06_CHROME="${scratch}/chrome-headless-shell-${chrome_platform}/chrome-headless-shell"
# Keep client cache/profile scratch under the same owned directory.
export TMPDIR="$scratch"
node "${here}/iam06.mjs" &
child=$!
trap 'kill -INT "$child" 2>/dev/null || true; wait "$child" || true; exit 130' INT
trap 'kill -TERM "$child" 2>/dev/null || true; wait "$child" || true; exit 143' TERM
wait "$child"
