#!/usr/bin/env bash
# 公開パッケージ（fandhe-db-engine の .crate）の圧縮後サイズ検査（`make package-size-check` の実体）。
# crates.io の既定の上限（10 MiB）は `cargo publish --dry-run` では検出されないため、
# `cargo package` で実際に作った .crate のバイト数を閾値と比べる。CI では test-default-build が呼ぶ。
# 使い方: scripts/check_package_size.sh（引数なし）
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "${DIR}/lib.sh"

readonly PACKAGE="fandhe-db-engine"
# crates.io の既定の上限（10 MiB）
readonly CRATES_IO_LIMIT=10485760
# 閾値は上限の 80%（8 MiB）。上限に届く前に気づける余裕を残す。環境変数では緩められない定数
readonly THRESHOLD=8388608

[ "$#" -eq 0 ] || { echo "usage: $(basename "$0")" >&2; exit 2; }
command -v cargo >/dev/null || die "cargo is required"
command -v jq >/dev/null || die "jq is required"

cd "${ROOT_DIR}"
cargo package -p "${PACKAGE}" --no-verify --allow-dirty >&2

meta="$(cargo metadata --no-deps --format-version 1)"
version="$(jq -r --arg p "${PACKAGE}" '.packages[] | select(.name == $p) | .version' <<<"${meta}")"
target_dir="$(jq -r '.target_directory' <<<"${meta}")"
crate="${target_dir}/package/${PACKAGE}-${version}.crate"
[ -n "${version}" ] && [ -f "${crate}" ] || die "package file not found: ${crate}"

size="$(wc -c <"${crate}" | tr -d '[:space:]')"
case "${size}" in '' | *[!0-9]*) die "cannot read package size: ${crate}" ;; esac

echo "${PACKAGE} ${version}: ${size} bytes (threshold ${THRESHOLD}, crates.io limit ${CRATES_IO_LIMIT})"
if [ "${size}" -gt "${THRESHOLD}" ]; then
    {
        echo "ERROR: packaged crate exceeds the size threshold: ${size} > ${THRESHOLD} bytes"
        echo "Options: review 'include' in crates/engine/Cargo.toml, reconsider test-only files under src/,"
        echo "or (owner decision) ask crates.io to raise max_upload_size / split the crate."
        echo "See README \"crates.io への公開\"."
    } >&2
    exit 1
fi
