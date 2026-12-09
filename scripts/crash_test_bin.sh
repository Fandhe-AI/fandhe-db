# shellcheck shell=bash
# crash_test*.sh が検査対象の release バイナリを用意するためのヘルパー（source 専用）。
#
# 呼び出し元は REPO_ROOT を定義してから source し、`BIN="${CRASH_BIN_DIR}/..."` でパスを作り、
# `crash_bin_build <cargo build の引数…>` を従来の `cargo build` の位置で呼ぶ。バイナリの有無・実行可能は
# 従来どおり呼び出し元が確かめる。set -e 等のシェル設定は変えない（呼び出し元は kill/wait の終了コードを
# 明示判定するため set -e を避けている）。
#
# - 既定（FANDHE_DB_PREBUILT_BIN_DIR が未設定・空）: 引数のまま `cargo build` し、CRASH_BIN_DIR は target/release
# - FANDHE_DB_PREBUILT_BIN_DIR が空でない: ビルドせず、そのディレクトリ（scripts/crash_test_prebuild.sh が作った tar の
#   展開先。target/release と同じ並び）の既成バイナリを使う。CI の crash-test 系ジョブが 1 回のビルドを共有するための経路。
#   manifest.txt の commit が作業ツリーの HEAD と一致し、追跡ファイルに HEAD との差分が無いときだけ使い、
#   満たさなければ失敗する（cargo build へは戻らない）

if [ -n "${FANDHE_DB_PREBUILT_BIN_DIR:-}" ]; then
    CRASH_BIN_DIR="${FANDHE_DB_PREBUILT_BIN_DIR}"
else
    CRASH_BIN_DIR="${REPO_ROOT}/target/release"
fi

# crash_bin_build <cargo build の引数…>: 既定はビルドし、既成バイナリを使うときは対応を確かめる。失敗時は非 0 を返す
crash_bin_build() {
    if [ -z "${FANDHE_DB_PREBUILT_BIN_DIR:-}" ]; then
        (cd "${REPO_ROOT}" && cargo build "$@")
        return
    fi
    local manifest="${CRASH_BIN_DIR}/manifest.txt"
    local built head
    if [ ! -f "${manifest}" ]; then
        echo "ERROR: prebuilt manifest not found at ${manifest}" >&2
        return 1
    fi
    built="$(sed -n 's/^commit=//p' "${manifest}")"
    if ! head="$(git -C "${REPO_ROOT}" rev-parse HEAD)"; then
        echo "ERROR: cannot resolve HEAD of ${REPO_ROOT}" >&2
        return 1
    fi
    if [ -z "${built}" ] || [ "${built}" != "${head}" ]; then
        echo "ERROR: prebuilt binaries are for commit ${built:-unknown}, but HEAD is ${head}" >&2
        return 1
    fi
    if ! git -C "${REPO_ROOT}" diff --quiet HEAD --; then
        echo "ERROR: tracked files differ from HEAD; the prebuilt binaries do not match the working tree" >&2
        return 1
    fi
    echo "using prebuilt binaries in ${CRASH_BIN_DIR} (commit ${built}); skipped: cargo build $*"
}
