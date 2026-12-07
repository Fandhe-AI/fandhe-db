#!/usr/bin/env bash
# TASK-84（対応 Issue #61。ポインタ: docs/spec/05-tasks.md TASK-84）の
# ソート非決定性再混入検知チェック。
#
# 動機（詳細は非公開 PoC-10 側の管轄のため本文へ転記しない。ポインタ:
# `docs/spec/03-poc/query-protocol-comparison`。判断の全体像は
# `docs/design/rrf-tie-break-determinism.md` 参照）: `sort_unstable_by`/
# `sort_unstable_by_key`/`select_nth_unstable_by(_key)`（同点要素の相対順序を
# 保証しない不安定ソート API）が `crates/engine/src`・`crates/wire-server/src`
# へ再混入していないかを、`cargo` を使わない軽量な `grep` ベースで検知する
# （`check_core_api.sh` と同様、rust-ci ジョブとは独立に実行できる）。
#
# 検知対象（コメント・文字列リテラル・char リテラルは除外し、実コードのみを
# 走査する。詳細は scan_dir 内コメント参照）:
#   - `sort_unstable_by` / `sort_unstable_by_key`
#   - `select_nth_unstable_by` / `select_nth_unstable_by_key`
# への**識別子としての参照そのもの**を検知対象とする（直後に `(` を伴う呼び出し
# だけでなく、`let f = <[T]>::sort_unstable_by;` のような関数アイテムとしての
# 参照経由の再混入も見逃さないため。codex-review P1 指摘対応。判断根拠は
# `docs/design/rrf-tie-break-determinism.md` 参照）。
#
# `partial_cmp(...).unwrap()/.expect(...)` は当初検知対象に含める案もあったが、
# 安定ソート（`sort_by`）と組み合わせた「非有限値が来たら panic で止める」テスト
# 用途（例: ベンチマーク計測のような score ordering と無関係な数値比較）でも
# 出現するため誤検知が多く、対象から外した（判断根拠は
# `docs/design/rrf-tie-break-determinism.md` 参照）。
#
# 許可が必要な正当ケース（例: 整数 id 列など全順序を持つ値への `sort_unstable`
# 相当）は、検知位置と同じ行の**行コメント**（`//` 以降）に
# `sort-determinism: allow <理由>` マーカーを付けることで個別に除外できる
# （`check_core_api.sh` の `--update` のような自動更新機構は持たない。除外は
# 都度コードレビューでマーカーごと承認する運用とする）。文字列リテラル中の
# マーカーやコード部分に現れるマーカー文字列は許可として扱わない（codex-review
# P1 指摘対応。詳細は scan_dir 内コメント参照）。
#
# `crates/engine/src` に現状 0 件であることの根拠・維持すべき不変条件は
# `docs/design/rrf-tie-break-determinism.md` を参照。
#
# `--self-test` は検知パターン自体の回帰テストモード。実ソースを使わずその場で
# 用意した fixture に対して「検知すべきケースを見逃さない」「許可マーカー付きの行は
# 誤検知しない」「コメント・文字列リテラル中の一致は誤検知しない」ことを検証する
# （make sort-determinism-check・CI の sort-determinism-check ジョブから呼ばれる）。
#
# 使い方: scripts/check_sort_determinism.sh [--self-test]

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

MODE="check"
if [ "${1:-}" = "--self-test" ]; then
  MODE="self-test"
elif [ "${1:-}" != "" ]; then
  echo "ERROR: unknown argument: ${1}" >&2
  echo "usage: $(basename "$0") [--self-test]" >&2
  exit 1
fi

# `dir` 配下（存在しなければスキップ）の `*.rs` を対象に、非決定的ソート API の
# 識別子参照を検知する。マッチ行を stdout へ出力し、1 件も無ければ何も出力しない
# （呼び出し側が出力有無で成否判定する）。
#
# 完全な lexer/parser は持たない軽量チェックだが、単純な「行頭 `//` だけを除外
# して正規表現を全体適用する」実装は、ブロックコメント (`/* ... */`) や文字列
# リテラル中の `sort_unstable_by` を実コードとして誤検知する。そのため以下の
# 2 段階で処理する:
#
#   1. `mask_non_code` (perl): ファイル全体を走査し、行コメント (`//...`)・
#      ブロックコメント（`/* ... */`、ネスト対応）・文字列リテラル
#      （通常/バイト/C 文字列 `"..."`/`b"..."`/`c"..."` と `r"..."`/`br#"..."#`/
#      `cr#"..."#` 等の raw 文字列）・char
#      リテラル (`'x'`, `'\n'` 等。ライフタイム `'a` とは非貪欲マッチで区別)
#      の中身を、行・桁位置を保ったまま半角スペースへ置換した `masked` テキストと、
#      各文字が「行コメント内 (`L`)」か「それ以外 (`O`)」かを同じ長さ・同じ
#      行数で記録した `kind` 分類文字列を同時に構築する（改行はいずれも保持し、
#      行番号・桁位置の対応関係を崩さない）。`kind` は文字列リテラル・
#      ブロックコメント中に現れる `sort-determinism: allow` を実際の行コメント
#      と区別するために使う（2 回目の codex-review P1 指摘対応。文字列中の
#      マーカーで実コードを誤って許可してしまう問題の修正）。
#   2. `masked` テキストに対して、API 名の**識別子としての参照そのもの**を単語
#      境界 (`\b`) で走査する（呼び出し `(...)` の有無を問わない。関数アイテム
#      経由の参照 `<[T]>::sort_unstable_by` のような直接呼び出しを伴わない
#      再混入も見逃さないため。1 回目の codex-review P1 指摘対応）。
#      各マッチについて、マッチと同じ行の `kind` 分類でマッチ終端より後ろに
#      行コメント (`L`) が始まる位置があり、かつその行コメント部分（元テキスト
#      から取得。文字列リテラル等でマスクされていない生のコメント文字列）に
#      `sort-determinism: allow ` 形式のマーカーが含まれる場合のみ許可済みと
#      判定する。文字列リテラル中や、行コメントより手前のコード部分に現れる
#      同一文字列は許可として扱わない。
#
# fail-closed: `find`・`perl` の失敗（構文エラー・実行不能・読み取り失敗等）を
# 握り潰さず scan_dir の非ゼロ終了として呼び出し元へ伝播する（従来は
# `perl ... | sed ...` を素通しし、末尾の `sed` が成功すれば `set -u` のみでは
# パイプライン全体が成功扱いになっていた。`pipefail`（ファイル先頭で有効化）に
# 加え、本関数内では `find`/`perl` を個別にコマンド置換で実行し `$?` を明示
# チェックすることで、process substitution 経由でも失敗を確実に検知する）。
scan_dir() {
  local dir="$1"
  if [ ! -d "${dir}" ]; then
    return 0
  fi

  local file_list
  file_list="$(find "${dir}" -type f -name '*.rs')"
  local find_status=$?
  if [ "${find_status}" -ne 0 ]; then
    echo "ERROR: find failed under ${dir} (exit ${find_status})" >&2
    return 1
  fi
  if [ -z "${file_list}" ]; then
    return 0
  fi

  local file
  while IFS= read -r file; do
    local out
    out="$(perl -0777 -ne '
      # 行コメント・ブロックコメント・文字列/char リテラルの中身を、行・桁位置を
      # 保ったまま半角スペースへ置換した $out と、各文字が行コメント内
      # (`"L"`) かそれ以外 (`"O"`) かを同じ長さ・同じ行数で記録した $kind を
      # 返す。$out は API 識別子検知用、$kind は許可マーカーが実際の行コメント
      # 内にあるかどうかの判定用（文字列/ブロックコメント中のマーカーとの
      # 区別に使う）。
      sub mask_non_code {
        my ($s) = @_;
        my $out = "";
        my $kind = "";
        pos($s) = 0;
        my $len = length($s);
        while (pos($s) < $len) {
          if ($s =~ /\G\/\/[^\n]*/gc) {
            $out .= (" " x length($&));
            $kind .= ("L" x length($&));
          } elsif ($s =~ /\G\/\*/gc) {
            my $depth = 1;
            $out .= "  ";
            $kind .= "OO";
            while ($depth > 0 && pos($s) < $len) {
              if ($s =~ /\G\/\*/gc) { $depth++; $out .= "  "; $kind .= "OO"; }
              elsif ($s =~ /\G\*\//gc) { $depth--; $out .= "  "; $kind .= "OO"; }
              elsif ($s =~ /\G(\n)/gc) { $out .= "\n"; $kind .= "\n"; }
              elsif ($s =~ /\G./gcs) { $out .= " "; $kind .= "O"; }
              else { last; }
            }
          } elsif ($s =~ /\G(?:b|c)?r(#*)"/gc) {
            my $hashes = $1;
            $out .= (" " x length($&));
            $kind .= ("O" x length($&));
            my $closing = "\"" . $hashes;
            while (pos($s) < $len) {
              if ($s =~ /\G\Q$closing\E/gc) { $out .= (" " x length($closing)); $kind .= ("O" x length($closing)); last; }
              elsif ($s =~ /\G(\n)/gc) { $out .= "\n"; $kind .= "\n"; }
              elsif ($s =~ /\G./gcs) { $out .= " "; $kind .= "O"; }
              else { last; }
            }
          } elsif ($s =~ /\G(?:b|c)?"/gc) {
            $out .= (" " x length($&));
            $kind .= ("O" x length($&));
            while (pos($s) < $len) {
              if ($s =~ /\G\\(.)/gcs) {
                # エスケープシーケンス（`\n` 等）を 2 文字消費する。第 2 文字が
                # 改行そのもの（行末 `\` による Rust の行継続エスケープ）の場合は
                # 半角スペースへ潰さず改行として保持しないと、マスク後テキストの
                # 行数が元テキストとずれてしまう（`.` が `/s` 修飾子で改行にも
                # マッチするための復元漏れ。self-test fixture では未再現の実
                # ソースで顕在化したバグ）。$kind も同じ位置に実改行を入れて
                # 行数を揃える。
                $out .= " " . ($1 eq "\n" ? "\n" : " ");
                $kind .= "O" . ($1 eq "\n" ? "\n" : "O");
              }
              elsif ($s =~ /\G"/gc) { $out .= " "; $kind .= "O"; last; }
              elsif ($s =~ /\G(\n)/gc) { $out .= "\n"; $kind .= "\n"; }
              elsif ($s =~ /\G./gcs) { $out .= " "; $kind .= "O"; }
              else { last; }
            }
          } elsif ($s =~ /\G'"'"'(?:\\.|[^'"'"'\\\n])'"'"'/gc) {
            $out .= (" " x length($&));
            $kind .= ("O" x length($&));
          } elsif ($s =~ /\G(\n)/gc) {
            $out .= "\n";
            $kind .= "\n";
          } elsif ($s =~ /\G(.)/gcs) {
            $out .= $1;
            $kind .= "O";
          } else {
            last;
          }
        }
        return ($out, $kind);
      }

      my $orig = $_;
      my ($masked, $kind) = mask_non_code($orig);
      my @lines = split /\n/, $orig, -1;
      my @masked_lines = split /\n/, $masked, -1;
      my @kind_lines = split /\n/, $kind, -1;
      if (scalar(@lines) != scalar(@masked_lines) || scalar(@lines) != scalar(@kind_lines)) {
        die "mask_non_code produced a different line count than the input (masking bug)\n";
      }

      my $joined = "";
      my @lineno_of_pos;
      my @line_start;
      my $cum = 0;
      for my $i (0 .. $#masked_lines) {
        my $ln = $i + 1;
        push @line_start, $cum;
        my $text = $masked_lines[$i] . "\n";
        push @lineno_of_pos, ($ln) x length($text);
        $joined .= $text;
        $cum += length($text);
      }

      # API 名の識別子そのものを検知する（呼び出し `(...)` の有無を問わない。
      # 関数アイテム経由の参照も検知対象に含めるため）。
      while ($joined =~ /\b(sort_unstable_by(?:_key)?|select_nth_unstable_by(?:_key)?)\b/gs) {
        my $match_start = $-[0];
        my $match_end = $+[0];
        my $ln = $lineno_of_pos[$match_start];
        my $col_end = $match_end - $line_start[$ln - 1];

        my $allowed = 0;
        my $kind_line = $kind_lines[$ln - 1];
        my $comment_idx = index($kind_line, "L");
        if ($comment_idx != -1 && $comment_idx >= $col_end) {
          my $comment_text = substr($lines[$ln - 1], $comment_idx);
          if ($comment_text =~ /sort-determinism: allow /) {
            $allowed = 1;
          }
        }
        next if $allowed;
        print "$ln:$lines[$ln - 1]\n";
      }
    ' "${file}")"
    local perl_status=$?
    if [ "${perl_status}" -ne 0 ]; then
      echo "ERROR: perl scan failed for ${file} (exit ${perl_status})" >&2
      return 1
    fi
    if [ -n "${out}" ]; then
      printf '%s\n' "${out}" | sed "s#^#${file}:#"
    fi
  done <<<"${file_list}"
}

if [ "${MODE}" = "self-test" ]; then
  tmp="$(mktemp -d)" || {
    echo "ERROR: mktemp -d failed" >&2
    exit 1
  }
  failed=0

  # fixture 1: 検知すべきケース（コメント外の sort_unstable_by 呼び出し）。
  cat >"${tmp}/detect_me.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    v.sort_unstable_by(|a, b| a.cmp(b));
}
EOF
  # fixture 2: 検知すべきケース（select_nth_unstable_by_key）。
  cat >"${tmp}/detect_select_nth.rs" <<'EOF'
fn f(v: &mut [i32], k: usize) {
    v.select_nth_unstable_by_key(k, |x| *x);
}
EOF
  # fixture 4: 検知すべきケース（API 名と `(` の間に改行を挟んだ呼び出し。
  # 行単位の `grep -E` では回避できてしまっていた 2 回目の codex-review P1
  # 指摘の再現ケース）。
  cat >"${tmp}/detect_multiline.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    v.sort_unstable_by
        (|a, b| a.cmp(b));
}
EOF
  # fixture 5: 検知すべきケース（API 名と `(` の間に空白のみを挟んだ呼び出し）。
  cat >"${tmp}/detect_whitespace.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    v.sort_unstable_by   (|a, b| a.cmp(b));
}
EOF
  # fixture 7: 検知すべきケース（API 名と `(` の間にブロックコメントを挟んだ
  # 呼び出し。テキスト走査ではコメントを挟む呼び出しを検知漏れしうるという
  # codex-review P2 指摘の再現ケース）。
  cat >"${tmp}/detect_block_comment_split.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    v.sort_unstable_by /* score-order tie-break */ (|a, b| a.cmp(b));
}
EOF
  # fixture 10: 検知すべきケース（行末 `\` による Rust の行継続エスケープを
  # 含む文字列リテラルの直後に実コードがある場合。マスク処理が改行を正しく
  # 保持できず行番号がずれるバグの再現ケース。この呼び出し自体は文字列の外の
  # 実コードなので検知しなければならない）。
  cat >"${tmp}/detect_after_string_continuation.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    let _msg = "foo \
        bar";
    v.sort_unstable_by(|a, b| a.cmp(b));
}
EOF
  # fixture 11: 検知すべきケース（turbofish 付き呼び出し・単一行）。
  cat >"${tmp}/detect_turbofish.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    v.sort_unstable_by::<_>(|a, b| a.cmp(b));
}
EOF
  # fixture 12: 検知すべきケース（turbofish 付き呼び出し・複数引数の
  # ジェネリクスかつ複数行）。
  cat >"${tmp}/detect_turbofish_multiline.rs" <<'EOF'
fn f(v: &mut [(i32, i32)]) {
    v.select_nth_unstable_by_key::<_, _>(
        0,
        |x| x.0,
    );
}
EOF
  # fixture 13: 検知すべきケース（型引数内に `>` を含むネストした turbofish）。
  cat >"${tmp}/detect_turbofish_nested.rs" <<'EOF'
use std::cmp::Ordering;

fn f(v: &mut Vec<i32>, cmp: fn(&Vec<i32>, &Vec<i32>) -> Ordering) {
    let mut vv: Vec<Vec<i32>> = vec![v.clone()];
    vv.sort_unstable_by::<fn(&Vec<i32>, &Vec<i32>) -> Ordering>(cmp);
}
EOF
  # fixture 14: 検知すべきケース（呼び出しを伴わない関数アイテムとしての
  # 参照。`(` を要求する旧パターンでは検知漏れになっていたという 5 回目の
  # codex-review P1 指摘の再現ケース）。
  cat >"${tmp}/detect_function_item_reference.rs" <<'EOF'
fn f() {
    let sort = <[i32]>::sort_unstable_by;
    let mut v = vec![3, 1, 2];
    sort(&mut v, |a, b| a.cmp(b));
}
EOF
  # fixture 15: 検知すべきケース（呼び出しと**同一行**の文字列リテラル中に
  # 許可マーカーと同じ文字列を埋め込んで検知を回避しようとするケース。
  # マスク前の行全体に対する素朴な文字列一致では、同一行に文字列リテラルが
  # あるだけで誤って許可扱いになっていたという 6 回目の codex-review P1
  # 指摘の再現ケース。マーカーは行コメントではなく文字列リテラル中にあるため
  # 許可されず、検知されなければならない。レビュー指摘対応: 当初のこの fixture
  # は偽マーカーが呼び出しの次行にあり、同一行での回避を再現できていなかった
  # ため同一行へ修正した）。
  cat >"${tmp}/detect_string_marker_bypass.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    let _s = "sort-determinism: allow fake marker inside a string literal"; v.sort_unstable_by(|a, b| a.cmp(b));
}
EOF
  # fixture 18: 検知すべきケース（fixture 15 と同種の回避だが、偽マーカーが
  # 呼び出しの次の行の文字列リテラル中にあるケース。マーカー探索が呼び出し
  # 行以外の行の文字列内容まで許可判定に取り込まないことを確認する）。
  cat >"${tmp}/detect_string_marker_bypass_next_line.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    v.sort_unstable_by(|a, b| a.cmp(b));
    let _s = "sort-determinism: allow fake marker inside a string literal";
}
EOF
  # fixture 3: 検知してはならないケース（コメント行・許可マーカー・整数の
  # sort_unstable（引数なし、パターン対象外）・文字列全体としての言及）。
  cat >"${tmp}/allowed.rs" <<'EOF'
// v.sort_unstable_by(|a, b| a.cmp(b)); コメント内は対象外
fn f(ids: &mut Vec<u64>, v: &mut Vec<i32>) {
    ids.sort_unstable(); // 引数なし sort_unstable は本チェックの対象パターン外
    v.sort_unstable_by(|a, b| a.cmp(b)); // sort-determinism: allow 全順序の整数比較のみ
}
EOF
  # fixture 6: 検知してはならないケース（複数行にわたる呼び出しで、識別子が
  # 現れる行自体の行コメントに許可マーカーがある場合。マーカー検索が
  # マスク後の行コメント分類を正しく参照することの確認）。
  cat >"${tmp}/allowed_multiline.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    v.sort_unstable_by // sort-determinism: allow 全順序の整数比較のみ
        (|a, b| a.cmp(b));
}
EOF
  # fixture 8: 検知してはならないケース（文字列リテラル中の言及。テキスト
  # 走査ではコメント・文字列リテラルを実コードと区別できないという
  # codex-review P2 指摘の再現ケース）。
  cat >"${tmp}/allowed_string_literal.rs" <<'EOF'
fn f() -> &'static str {
    "call v.sort_unstable_by(|a, b| a.cmp(b)) is forbidden by lint"
}
EOF
  # fixture 9: 検知してはならないケース（ブロックコメント中の言及。単一行・
  # 複数行の両方を確認する）。
  cat >"${tmp}/allowed_block_comment.rs" <<'EOF'
fn f(v: &mut Vec<i32>) {
    /* do not call v.sort_unstable_by(|a, b| a.cmp(b)) here */
    /* multi-line block comment mentioning
       v.sort_unstable_by(|a, b| a.cmp(b))
       across several lines */
    v.sort_by(|a, b| a.cmp(b));
}
EOF

  # fixture 16: 検知してはならないケース（C 文字列リテラル `c"..."` 中の
  # 言及。`b?"..."` のみを扱う旧実装では `c"..."` の接頭辞 `c` を認識できず、
  # マスクされずに実コードとして誤検知していたという codex-review P1
  # 指摘の再現ケース）。
  cat >"${tmp}/allowed_c_string_literal.rs" <<'EOF'
fn f() {
    let _s = c"sort_unstable_by";
}
EOF
  # fixture 17: 検知してはならないケース（raw C 文字列リテラル
  # `cr#"..."#` 中の言及。ハッシュ付き raw 文字列の閉じタグ判定も含めて
  # 正しくマスクされることを確認する）。
  cat >"${tmp}/allowed_raw_c_string_literal.rs" <<'EOF'
fn f() {
    let _s = cr#"sort_unstable_by"#;
}
EOF

  local_detected="$(scan_dir "${tmp}")"
  scan_status=$?
  if [ "${scan_status}" -ne 0 ]; then
    echo "FAIL: scan_dir exited non-zero (${scan_status}) during self-test fixture scan" >&2
    rm -rf "${tmp}"
    exit 1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_me.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect sort_unstable_by in detect_me.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_select_nth.rs.*select_nth_unstable_by_key"; then
    echo "FAIL: self-test did not detect select_nth_unstable_by_key in detect_select_nth.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_multiline.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect sort_unstable_by split across lines in detect_multiline.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_whitespace.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect sort_unstable_by with whitespace before '(' in detect_whitespace.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_block_comment_split.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect sort_unstable_by split by a block comment in detect_block_comment_split.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_after_string_continuation.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect sort_unstable_by after a string literal with a line-continuation escape in detect_after_string_continuation.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_turbofish.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect turbofish-qualified sort_unstable_by::<_>(...) in detect_turbofish.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_turbofish_multiline.rs.*select_nth_unstable_by_key"; then
    echo "FAIL: self-test did not detect multiline turbofish-qualified select_nth_unstable_by_key::<_, _>(...) in detect_turbofish_multiline.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_turbofish_nested.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect nested-turbofish-qualified sort_unstable_by::<fn(&Vec<i32>, &Vec<i32>) -> Ordering>(...) in detect_turbofish_nested.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_function_item_reference.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect a call-less function item reference to sort_unstable_by in detect_function_item_reference.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_string_marker_bypass.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect sort_unstable_by guarded by a fake allow marker inside a string literal in detect_string_marker_bypass.rs" >&2
    failed=1
  fi
  if ! printf '%s\n' "${local_detected}" | grep -q "detect_string_marker_bypass_next_line.rs.*sort_unstable_by"; then
    echo "FAIL: self-test did not detect sort_unstable_by guarded by a fake allow marker inside a string literal on the next line in detect_string_marker_bypass_next_line.rs" >&2
    failed=1
  fi
  if printf '%s\n' "${local_detected}" | grep -q "allowed.rs\|allowed_multiline.rs\|allowed_string_literal.rs\|allowed_block_comment.rs\|allowed_c_string_literal.rs\|allowed_raw_c_string_literal.rs"; then
    echo "FAIL: self-test false-positive on allowed*.rs (comment / allow-marker / string literal / sort_unstable without comparator should not match)" >&2
    echo "--- detected ---" >&2
    printf '%s\n' "${local_detected}" >&2
    failed=1
  fi

  rm -rf "${tmp}"
  if [ "${failed}" -ne 0 ]; then
    echo "FAIL: scripts/check_sort_determinism.sh --self-test" >&2
    exit 1
  fi
  echo "ok: scripts/check_sort_determinism.sh --self-test"
  exit 0
fi

FOUND="$(
  scan_dir "${REPO_ROOT}/crates/engine/src" &&
    scan_dir "${REPO_ROOT}/crates/wire-server/src"
)"
FOUND_STATUS=$?
if [ "${FOUND_STATUS}" -ne 0 ]; then
  echo "ERROR: scan_dir failed (exit ${FOUND_STATUS}); sort-determinism check could not be" >&2
  echo "completed. Failing closed (see scripts/check_sort_determinism.sh scan_dir)." >&2
  exit 1
fi

if [ -n "${FOUND}" ]; then
  echo "ERROR: non-deterministic sort API (re)introduced. Score-ordered Top-k must use a" >&2
  echo "stable sort with an explicit tie-break (see docs/design/rrf-tie-break-determinism.md)." >&2
  echo "If the usage is provably safe (e.g. sorting a totally-ordered integer key with no" >&2
  echo "tie-sensitive payload), mark the line with '// sort-determinism: allow <reason>'." >&2
  echo "" >&2
  printf '%s\n' "${FOUND}" >&2
  exit 1
fi

echo "ok: no non-deterministic sort API found in crates/engine/src, crates/wire-server/src"
