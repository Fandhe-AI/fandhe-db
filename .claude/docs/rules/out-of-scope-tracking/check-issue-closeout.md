# 突合スクリプト（`scripts/check_issue_closeout.sh`）のオプションと既知の限界

[out-of-scope-tracking](../../../rules/out-of-scope-tracking.md)「親 Issue close 前の突合」から移した参照データ。出力ごとの対処と終了コードの扱いは元の rule にある。

## オプション

- `--verbose`: OK の項目も出す。Claude Code の生成表示行を除外した節は `EXCLUDED` 行（種別・件数・節の出現順のみ。見出しは出さない）で示す。`--verbose` が無くても、除外が起きた PR は `EXCLUDED` 行（PR 番号と件数のみ）で示す
- `--check-closed`: close 済み Issue を指す `tracked:` 注記を列挙する（書式は `docs/design/rejection-pin-annotation.md` の D2・D10）。親番号と併用できる
- `--repo OWNER/NAME`: 対象リポ。`--max-hops N`: 辿る深さ（0〜3、既定 1）。`--max-nodes N`: 走査する Issue 数の上限（1〜5000、既定 500）

## 既知の限界

- 「前例 #N」のような受け皿ではない言及も参照として数える
- 「対応しない」旨の項目も UNTRACKED になる
- 見出しに「対象外」も "out of scope" も含まない節は拾わない
- 除外するのは、既定の 1 行に完全一致する Claude Code の生成表示行だけ。形の違う行は項目として数える
- 他の App の自動要約は除外しない（生成元を fail-closed に確認できないため。UNTRACKED は close 時に人が判断する）
