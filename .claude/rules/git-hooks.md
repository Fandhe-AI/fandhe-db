---
paths:
  - "lefthook.yml"
---

# Git hooks（lefthook）編集ルール

## 目的

フックはコミットのたびに実行されるため、遅いフックはそのまま開発速度の低下になる。
フックはローカルでの早期検知専用であり、CI の代替ではない。**開発速度を落とさないことを最優先**し、
重い検査・網羅的な検査は CI（`.github/workflows/ci.yml`）に任せる。

フックで強制しないだけで、ローカルの品質規約（[coding-rust](./coding-rust.md) の `cargo fmt`・
`cargo clippy` を通してからコミットする等）自体は変わらない。push 前に CI 相当を手元で確かめたい場合は
任意で以下を実行する。

| コマンド | 内容 |
| -------- | ---- |
| `make ci` | CI（`ci.yml`）と同等のチェックを一括実行（C++17 コンパイラ必須。CLAUDE.md の Conventions 参照） |
| `make fmt-check` | `cargo fmt --check` のみ |
| `make lint` | `cargo clippy -D warnings` のみ（`--all-features` のため同じく C++17 コンパイラ必須） |
| `make lint-docs` | markdownlint・yamllint・editorconfig-checker・commitlint |

## 時間予算

| フック | 予算 | 判定方法 |
| ------ | ---- | -------- |
| pre-commit | 通常のコミット（staged のみ）で全ジョブ合計 1 秒未満 | 実コミット時の `summary: (done in N seconds)`。最悪ケースとして `lefthook run pre-commit --all-files` も計測する |
| commit-msg | 即時（外部コマンド・ネットワーク不可） | 実コミット時に表示される commit-msg の summary（メッセージファイルを引数に取るため `--all-files` では計測しない） |
| pre-push・post-checkout・post-merge 等 | 原則追加しない | 追加する場合は理由と実測値を PR 本文に記載する |

`--all-files` は全追跡ファイル（約 3,000 件・`.rs` 約 700 件）を対象にする最悪ケースで、
実際のコミットはこれより大幅に速い。`--all-files` の値は下記「明示的な例外」の rustfmt-check が
支配的になるため、新しいジョブの追加時はジョブ別の所要時間（summary 下の各行）で判断する。

## フックに置かないもの（→ `ci.yml` へ）

- テストスイート・ビルド・clippy（`rust-ci` の `cargo test`・`cargo clippy`、crash-test 系・`test-default-build` 等の各ジョブ）
- 依存監査（`rust-ci` の `cargo deny check`）
- リポジトリ全体を走査する lint（`lint-docs` の markdownlint・yamllint・editorconfig-checker。`make ci`・`make lint-docs` 全体の呼び出しを含む）
- 依存パッケージのインストール・ネットワークアクセス（`npx`・`uvx` 経由のツール取得を含む）
- `ci.yml` のジョブと同じコマンドを同じ範囲で実行するもの

## フックに置いてよいもの

- `{staged_files}` に限定し、`glob` / `exclude` で対象を絞った 1 秒未満の検査
- CI ではコミット単位で検知できない、または push 後では遅いもの
  - secrets-guard: 資格情報ファイルはリモートへ送る前に止める必要がある（CI に同等の検査は無い）
  - conventional-commits（commit-msg）: CI の commitlint（`lint-docs`）は `pull_request` でのみ実行され、
    push 済みの中間コミットは PR refs に残るため、作成時点で形式を揃える
  - body-max-line-length（commit-msg）: 同じ理由で本文の行長を作成時点で揃える（下記「明示的な例外」）

### 明示的な例外

- pre-commit の rustfmt-check は CI の `rust-ci` の `cargo fmt --check`（`make fmt-check`）と重複するが、
  staged の `.rs` に限定しており通常のコミットでは十分速いため維持する（2026-10-11 計測・決定）
  - 計測値: 一般的なファイル 5 件で 0.03 秒、`.rs` 27 件のコミットで 0.03 秒。
    rustfmt は `mod` 宣言を辿るため crate ルートを含むと伸び、`crates/engine/src/lib.rs` 単体で約 1.2 秒
  - `--all-files`（`.rs` 約 700 件）では約 7.3 秒かかるが、全ファイルを staged にするコミットは想定しない
  - Claude の編集は PostToolUse フック（`.claude/settings.json`）で整形済みのため、本ジョブは主に手編集の検知用
- commit-msg の body-max-line-length は CI の commitlint（`lint-docs`）の
  `local/body-max-line-length-with-exemptions`（本文 1 行 100 文字・URL を含む行は免除）と重複するが、
  次の理由で維持する（2026-12-05 計測・決定）
  - 自動実装のエージェントが CI で落ちてから直す空回りが多い（修正 23 件）。コミットの時点で止める
  - CI は `pull_request` でのみ実行され、push 済みの中間コミットは PR refs に残る（conventional-commits と同じ理由）
  - 文字数は bash の `${#var}` を UTF-8 ロケールで数える（mawk はバイト数、gawk・`wc -m` はロケール次第のため）。
    UTF-8 ロケールで正しく数えられることを確かめられない環境では判定せずに通す
    （fail-closed の例外。誤った拒否を避け、CI の commitlint が最終的な検査として残る）
  - メッセージファイルを読めない・`git stripspace` が失敗したといった異常は拒否する（fail-closed）。
    Git は必ずメッセージファイルを渡すため、読めないのは異常である
  - Git が保存する本文に合わせて数える。自動実装のエージェントは `-m`・`-F` で書くため、
    編集しないときの Git の既定の cleanup（`whitespace`）を基準にする
    - コメント行・scissors 行は Git のコメント文字（`core.commentChar` / `core.commentString`。
      未設定は `#`、複数文字も可）で判定する。`auto` は手元で文字を決められないため判定せずに通す
    - 末尾の空白・CR は Git が保存前に除くため、`git stripspace`（`-s` なし）に通してから数える。
      git 本体の呼び出しで、外部ツールの取得ではない。呼び出しは設定の読み出しと合わせて 2 回で、行数に比例しない。
      `commit.cleanup=verbatim` は末尾の空白も残すため stripspace に通さない
    - コメント文字で始まる行は、`commit.cleanup=strip` と明示されているときだけ数えない（未設定でも数える）
    - scissors 行で打ち切るのは、`commit.cleanup` が未設定・`default`・`strip`・`scissors` のときと、
      `whitespace`・`verbatim` で scissors 行より後に `diff --git` で始まる行がある（`-v` の差分が付いた）とき。
      Git は `-v` なら cleanup によらず差分を除くため、後者を打ち切らないと差分の長い行で誤って拒否する
  - 判定のずれ（CI の commitlint が最終的な検査として残る）
    - 通す側: 未設定などで `-m`・`-F` の本文に scissors と同じ行を書いた場合、Git は残すが本検査は打ち切る
    - 拒否する側（副作用）: エディタで書くと Git はテンプレートのコメント行を消すが、本検査は数える。
      変更ファイルの一覧の行（`#<TAB>modified:   <パス>`）は、パスが 86 文字を超えると 100 文字を超える。
      本リポでは 654 件（大半は `docs/design/bench-data`。直近 30 日の変更は 12 件。2026-12-05 計測）が該当する。
      止まった場合は `-m`・`-F` で書くか、`commit.cleanup=strip` を設定する
    - 拒否する側: `commit.cleanup` の設定をコマンドラインの `--cleanup`（`strip` 等）で上書きした場合
  - lefthook（2.3.1 で確認）は `{1}` を引用せずに埋め込み、`{1}` を囲む引用符も取り除く。
    `"{1}"` では空白を含むパスが分割されるため、区切りを引用した here-document の中に `{1}` を置いて
    `read -r` で読む（conventional-commits も同じ）
  - commitlint 側の digest による免除（過去の 2 件）は再現しない
  - 計測値（2026-12-05 再計測）: `lefthook run commit-msg` でジョブ単体 4 ms（commit-msg 全体 8 ms）。
    日本語 90 字 × 1 万行の本文で約 0.33 秒（git の呼び出しを足す前の版は同じ入力で約 0.22 秒）

## 書き方の規約

- `pre-commit` の `parallel: true` を維持する（直列化しない）
- `{staged_files}` と `glob` / `exclude` で対象を絞る
- staged ファイル数・diff 行数に比例してプロセスを起動するループ（ファイルごとに `grep` を起動する等）は
  書かない。全件を 1 回の処理で判定する（secrets-guard は awk 1 本の判定に置き換えて
  `--all-files` で約 11.8 秒 → 0.03 秒になった。2026-10-11 計測）
- 検査の高速化・書き換えでは検出範囲と fail-closed（判定できない場合は拒否する側に倒す）を維持する
  - `grep` は「一致なし」（終了状態 1）とエラー（2 以上）を区別できる形で使う。`grep` パイプラインの出力の有無だけで
    判定すると、`grep` の失敗が「該当なし」になり fail-open になる（secrets-guard は awk の終了状態で判定している）
- cargo 系ジョブは `Cargo.toml`・ツールの有無を判定してスキップできるようにする（既存の rustfmt-check と同方針）
- 条件付き実行が必要な場合は lefthook の `skip` / `only` を使ってよい
  （`.claude/skills/lefthook/references/examples/skip.md`）

## 検査を追加するときの判断手順

1. その検査は `ci.yml` で既に実施されているか
    - 実施済みで、staged 限定にしても 1 秒以上かかる → フックに入れない
2. staged ファイルに限定できるか
    - できない → CI へ置く
3. CI へ置く場合は `ci.yml` にジョブを追加する
    - 既存ジョブと同様、第三者 action は SHA 固定で参照する（AGENTS.md「CI・ワークフローの改変（P1）」）
    - 必須チェック（branch protection）への登録はユーザー作業のため、PR 本文に明記する
4. 編集後に以下を実行し、ジョブ別の所要時間と summary をユーザーへ報告する
   （staged 想定で 1 秒以上かかるなら構成を見直す）

```bash
time lefthook run pre-commit --all-files
```

## バイパス禁止

遅いからといって `--no-verify` や `LEFTHOOK=0` で回避しない。遅いフックはフック側を直す
（検査を CI へ移す・staged 限定にする・対象 glob を絞る）。
