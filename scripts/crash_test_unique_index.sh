#!/usr/bin/env bash
# Issue #1070（TABLE-16・TASK-204）の永続一意索引・クラッシュ耐性回帰テスト。
#
# `crates/engine/examples/crash_tool_unique_index.rs`（write/verify サブコマンド）を使い、
# `docs (code TEXT UNIQUE)` への INSERT（＝行ストア `user_rows/{table}` と永続一意索引
# `user_uniq/{table}` を同一 write トランザクションでコミット）を行っているプロセスを
# SIGKILL で強制終了させ、再オープン後に索引と行データが整合していることを検証する
# 反復を行う。2 テーブル横断トランザクションを検証する `scripts/crash_test_cross_table.sh`
# （TASK-90）と構成（セット × 反復回数の 2 段構成。セットごとに新規 DB を作り直す）は
# 同じだが、あちらは `ROWS_TABLE`（SQL 表層が触れない旧テーブル）しか書かないため
# UNIQUE 制約の検証には使えない（本スクリプトのツール自身のドキュメント参照）。
# Issue #1616（INDEX-9）で、`CREATE UNIQUE INDEX` 由来の一意制約を持つ 2 つ目の表
# `docs_uidx (code TEXT)` も同じ書き込み・検証の対象に加えた（ツールが両表へ INSERT し、
# verify が両表へ同じオラクルを適用する。本スクリプトのロジックは変えない）。
# Issue #1649（INDEX-10）で、式索引（`((100 / n))`・`((lower(code)))`）を持つ 3 つ目の表
# `docs_xidx (n INTEGER, code TEXT)` を加えた（verify が、再起動後も式の評価失敗が `22012` で拒否
# され、コミット済みの全行が式を評価できることを確かめる。本スクリプトのロジックは変えない）。
# Issue #1651（INDEX-9・INDEX-10）で、同じ表へ一意の式索引 `((lower(code)))` を加えた（verify が
# 式一意仕様を含む永続一意索引の生存を読み取り専用で確かめ、大文字小文字違いの再挿入が `23505` で
# 拒否されることを確かめる。本スクリプトのロジックは変えない）。
# Issue #1654（INDEX-11）で、部分索引（`((100 / n)) WHERE n > 0`・`(code) WHERE 100 / (n + 5) > 1`）を
# 持つ 4 つ目の表 `docs_pidx (n INTEGER, code TEXT)` を加えた（ツールが入退場の UPDATE を含めて書き、
# verify が、再起動後も述語の評価失敗が `22012` で拒否され、コミット済みの全行で述語が評価でき、
# 述語外の行が永続化されていることを確かめる。本スクリプトのロジックは変えない）。
# Issue #2202（TABLE-23）で、採番方式の表（暗黙の `id` を持たず rowid を内部採番する SQL `CREATE TABLE`）
# の `docs_pk`（複合 PRIMARY KEY＋UNIQUE。`ON CONFLICT` の UPSERT を含む）と PK なしの `docs_nopk` を
# 加えた（verify が、`k`／`seq` の連続性・PK／UNIQUE 重複の `23505`・点検索を確かめ、従来方式から移行済みの
# 表の `id` 契約も確かめる。本スクリプトのロジックは変えない）。
# Issue #3182（TABLE-17・TABLE-23）で、採番方式の親の `id` 列を参照する FK の親子表 `docs_idfk_parent`・
# `docs_idfk_child`（ON DELETE CASCADE の連鎖削除を含む）を加えた（verify が、連続性・孤児ゼロ・連鎖の原子性・
# FK／PK 違反の拒否を確かめる。本スクリプトのロジックは変えない）。
# Makefile の crash-test-unique-index ターゲット・CI の crash-test-unique-index
# ジョブから呼ばれる。
#
# 使い方: scripts/crash_test_unique_index.sh [セット数（既定 2）] [反復回数（既定 10）]

set -u

# `kill -9` は 137、`wait` はシグナル終了したプロセスの終了コードを返すため、
# set -e はそれらと相性が悪い（意図せずスクリプトを止めてしまう）。
# 検証結果は都度 fail-closed に明示チェックする。

SETS="${1:-2}"
ITERATIONS="${2:-10}"
if ! [[ "${SETS}" =~ ^[0-9]+$ ]] || [ "${SETS}" -lt 1 ]; then
  echo "ERROR: sets must be a positive integer, got: ${SETS}" >&2
  exit 1
fi
if ! [[ "${ITERATIONS}" =~ ^[0-9]+$ ]] || [ "${ITERATIONS}" -lt 1 ]; then
  echo "ERROR: iterations must be a positive integer, got: ${ITERATIONS}" >&2
  exit 1
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# 検査対象のバイナリの用意（既定は cargo build。CI は FANDHE_DB_PREBUILT_BIN_DIR で共有ビルドを使う）
# shellcheck source=crash_test_bin.sh
source "${REPO_ROOT}/scripts/crash_test_bin.sh" || { echo "ERROR: cannot load crash_test_bin.sh" >&2; exit 1; }
BIN="${CRASH_BIN_DIR}/examples/crash_tool_unique_index"

echo "building crash_tool_unique_index (release)"
if ! crash_bin_build --release -p fandhe-db-engine --example crash_tool_unique_index; then
  echo "ERROR: failed to build crash_tool_unique_index" >&2
  exit 1
fi
if [ ! -x "${BIN}" ]; then
  echo "ERROR: crash_tool_unique_index binary not found at ${BIN}" >&2
  exit 1
fi

# 進捗行（COMMITTED ...）が出るまでの最大待機（100ms 単位。値 300 = 30 秒）。実際に
# 書き込みが始まっていない状態で kill しても回帰テストとして意味が無いため、
# 開始同期をここで取る（コールド runner での初回コミット遅延を見込んだ余裕。
# `crash_test_cross_table.sh` と同方針）。
WRITE_START_TIMEOUT_TENTHS=300

total_iterations=$((SETS * ITERATIONS))
completed=0

for set_no in $(seq 1 "${SETS}"); do
  echo "### set ${set_no}/${SETS} ==="

  WORKDIR="$(mktemp -d)"
  # セットごとに新規 DB を作り直す。set のトラップはこのセットのループを抜ける
  # たびに実行され、次セットの WORKDIR 再代入前に前セットの WORKDIR を必ず片付ける
  # （`crash_test_cross_table.sh` と同方針）。
  # shellcheck disable=SC2064
  trap "rm -rf '${WORKDIR}'" EXIT
  DB_PATH="${WORKDIR}/crash_test_unique_index.redb"
  WRITE_LOG="${WORKDIR}/write.log"

  last_rows=0
  # 連鎖削除まで成功した一時組の通番（write.log の確認済み進捗行から累積。カンマ区切り）。
  completed_tseqs=""

  for i in $(seq 1 "${ITERATIONS}"); do
    echo "=== set ${set_no}/${SETS} iteration ${i}/${ITERATIONS} ==="

    : > "${WRITE_LOG}"
    "${BIN}" write "${DB_PATH}" >>"${WRITE_LOG}" 2>&1 &
    writer_pid=$!

    # 書き込みが実際に進み始めるまでポーリングする（タイムアウト付き。fail-closed）。
    waited=0
    started=false
    while [ "${waited}" -lt "${WRITE_START_TIMEOUT_TENTHS}" ]; do
      if grep -q "^COMMITTED " "${WRITE_LOG}" 2>/dev/null; then
        started=true
        break
      fi
      if ! kill -0 "${writer_pid}" 2>/dev/null; then
        # writer が同期点に到達する前に終了した（起動失敗など）。
        break
      fi
      sleep 0.1
      waited=$((waited + 1))
    done

    if [ "${started}" != "true" ]; then
      timeout_ms=$((WRITE_START_TIMEOUT_TENTHS * 100))
      echo "ERROR: writer did not report progress within ${timeout_ms}ms (set ${set_no} iteration ${i})" >&2
      kill -9 "${writer_pid}" 2>/dev/null
      wait "${writer_pid}" 2>/dev/null
      rm -rf "${WORKDIR}"
      trap - EXIT
      exit 1
    fi

    # コミット中に kill が当たる確率を上げるための短いランダム待機（10〜300ms。
    # `crash_tool_unique_index write` は 1 バッチごとに 20ms スロットリングして
    # いるため、この待機幅でも累積行数が `SCAN_LIMIT`〔10000〕に達しない）。
    wait_ms=$((10 + RANDOM % 291))
    sleep "0.$(printf '%03d' "${wait_ms}")"

    if ! kill -9 "${writer_pid}" 2>/dev/null; then
      echo "ERROR: kill -9 failed for writer pid ${writer_pid} at set ${set_no} iteration ${i} (writer may have already exited on its own); this iteration cannot verify SIGKILL crash resilience" >&2
      cat "${WRITE_LOG}" >&2
      rm -rf "${WORKDIR}"
      trap - EXIT
      exit 1
    fi

    wait "${writer_pid}" 2>/dev/null
    writer_status=$?
    # `wait` は SIGKILL で終了したプロセスに対して 128+9=137 を返す。それ以外は
    # SIGKILL を検証できていない反復であり、テストの目的を満たさないため拒否する。
    if [ "${writer_status}" -ne 137 ]; then
      echo "ERROR: writer pid ${writer_pid} did not terminate via SIGKILL at set ${set_no} iteration ${i} (wait exit status=${writer_status}, expected 137)" >&2
      cat "${WRITE_LOG}" >&2
      rm -rf "${WORKDIR}"
      trap - EXIT
      exit 1
    fi

    # kill 前に完全に書き切られた全進捗行の idfk_tdone を累積する（切れた行は `$` 固定でマッチしない）。
    # 後続の反復の verify でも、これらの組が親子とも存在しないことを確かめる。
    new_tseqs="$(grep -o '^COMMITTED batch=[0-9]* rows=[0-9]* idfk_parent=[0-9]* idfk_child=[0-9]* idfk_tdone=[0-9]*$' "${WRITE_LOG}" | sed -n 's/.* idfk_tdone=\([0-9]*\)$/\1/p' | paste -sd, -)"
    if [ -n "${new_tseqs}" ]; then
      completed_tseqs="${completed_tseqs:+${completed_tseqs},}${new_tseqs}"
    fi

    verify_output="$("${BIN}" verify "${DB_PATH}" "${completed_tseqs}")"
    echo "${verify_output}"

    if [[ "${verify_output}" != RESULT\ ok=true* ]]; then
      echo "ERROR: verify failed at set ${set_no} iteration ${i}: ${verify_output}" >&2
      rm -rf "${WORKDIR}"
      trap - EXIT
      exit 1
    fi

    rows="$(echo "${verify_output}" | sed -n 's/.*rows=\([0-9]*\).*/\1/p')"
    if ! [[ "${rows}" =~ ^[0-9]+$ ]]; then
      echo "ERROR: could not parse row count from verify output: ${verify_output}" >&2
      rm -rf "${WORKDIR}"
      trap - EXIT
      exit 1
    fi

    # write.log の最後に完全に書き切られた `COMMITTED batch=<seq> rows=<total>` 行から
    # 「kill 前に確認済みだった行数（acked）」を取り出す。`$` でパターンを終端に固定
    # しているため、kill が出力の途中で当たって行が切れた場合はマッチせず 1 つ前の
    # 完全な行が採用される（acked は実際より小さくなることはあっても大きくならない
    # ＝false-fail しない。`crash_test_cross_table.sh` と同方針）。
    # 行は `COMMITTED batch=<seq> rows=<total> idfk_parent=<n> idfk_child=<n>`（FK 親子表の確認済み件数を併記）。
    acked_line="$(grep -o '^COMMITTED batch=[0-9]* rows=[0-9]* idfk_parent=[0-9]* idfk_child=[0-9]* idfk_tdone=[0-9]*$' "${WRITE_LOG}" | tail -1)"
    acked="$(echo "${acked_line}" | sed -n 's/.* rows=\([0-9]*\) .*/\1/p')"
    acked_idfk_parent="$(echo "${acked_line}" | sed -n 's/.* idfk_parent=\([0-9]*\) .*/\1/p')"
    acked_idfk_child="$(echo "${acked_line}" | sed -n 's/.* idfk_child=\([0-9]*\) .*/\1/p')"
    idfk_parent="$(echo "${verify_output}" | sed -n 's/.* idfk_parent=\([0-9]*\).*/\1/p')"
    idfk_child="$(echo "${verify_output}" | sed -n 's/.* idfk_child=\([0-9]*\).*/\1/p')"
    if ! [[ "${idfk_parent}" =~ ^[0-9]+$ && "${idfk_child}" =~ ^[0-9]+$ ]]; then
      echo "ERROR: could not parse FK table counts from verify output: ${verify_output}" >&2
      rm -rf "${WORKDIR}"
      trap - EXIT
      exit 1
    fi
    if [ -n "${acked_idfk_parent}" ] && [ -n "${acked_idfk_child}" ]; then
      # 確認済みの FK 親子表の件数を下回れば、確認済みの最終バッチが（親子の末尾が揃って消える場合を含め）失われている。
      if [ "${idfk_parent}" -lt "${acked_idfk_parent}" ] || [ "${idfk_child}" -lt "${acked_idfk_child}" ]; then
        echo "ERROR: FK table counts (parent=${idfk_parent} child=${idfk_child}) are below the last acknowledged commit (parent=${acked_idfk_parent} child=${acked_idfk_child}), data loss suspected (set ${set_no} iteration ${i})" >&2
        rm -rf "${WORKDIR}"
        trap - EXIT
        exit 1
      fi
    fi
    if [ -n "${acked}" ]; then
      # 「started」で確認した COMMITTED はコミット成功後にのみ出力されるため、
      # 再オープン後の rows はその時点で確認済みだった acked 行数を下回ってはならない
      # （下回れば、確認済みのはずのコミットが失われたことになる＝data loss）。
      if [ "${rows}" -lt "${acked}" ]; then
        echo "ERROR: row count ${rows} is below the last acknowledged commit (rows=${acked} from write.log), data loss suspected (set ${set_no} iteration ${i})" >&2
        rm -rf "${WORKDIR}"
        trap - EXIT
        exit 1
      fi
    fi

    # "started" が true な時点で write は kill 前に少なくとも 1 回 COMMITTED を
    # 出力済み（＝1 バッチのコミットが実際に成功した後にのみ出力される同期点を通過済み）
    # なので、rows は必ず last_rows より真に増えているはずである。
    if [ "${rows}" -le "${last_rows}" ]; then
      echo "ERROR: row count did not increase across restarts (${last_rows} -> ${rows}) despite a committed batch, data loss suspected (set ${set_no} iteration ${i})" >&2
      rm -rf "${WORKDIR}"
      trap - EXIT
      exit 1
    fi
    last_rows="${rows}"
    completed=$((completed + 1))
  done

  # 空虚な成功（DB 未作成・0 行のまま検証をすり抜ける）を拒否する。
  if [ "${last_rows}" -le 0 ]; then
    echo "ERROR: final row count for set ${set_no} is not positive (${last_rows})" >&2
    rm -rf "${WORKDIR}"
    trap - EXIT
    exit 1
  fi

  rm -rf "${WORKDIR}"
  trap - EXIT
done

if [ "${completed}" -ne "${total_iterations}" ]; then
  echo "ERROR: completed ${completed} iterations, expected ${total_iterations}" >&2
  exit 1
fi

echo "crash_test_unique_index.sh: OK (${SETS} sets x ${ITERATIONS} iterations = ${completed} SIGKILL reps)"
