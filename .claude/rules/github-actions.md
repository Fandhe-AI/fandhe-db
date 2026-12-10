---
paths:
  - ".github/workflows/**"
  - ".github/actions/**"
---

# GitHub Actions 編集ルール

## 目的

ワークフロー数・ジョブ数・実行時間（課金分数）を増やさず、必須チェックを壊さない。
CI は PR ごとに走るため、遅いジョブはそのまま開発速度の低下になる。
ただし PR の待ち時間（最長のジョブ）を縮めるための並列化は、ジョブ数・課金分数が増えても優先する
（オーナー判断 2026-11-30。例: 下の「rust-ci の cargo test から外す結合テスト」）。
`lefthook` と重複する検査の扱いは [git-hooks](./git-hooks.md) を参照する（CI 側が正）。

## runner 方針

- 本リポは **public**。runner は GitHub ホステッド（`ubuntu-latest`）を既定とする
- 例外 1: `detect-features.yml` の `detect-apple` は `macos-latest`（Apple Silicon 実機での feature 検出が目的の OS 要件）。PR では起動せず、main への push と `workflow_dispatch` だけで実行する（2026-12-08 の利用者の決定。PR の CI は ubuntu だけにする。PR で検査ゼロになるのは受容済み）
- 例外 2（組織承認済み。codex は 2026-08-07、antigravity は 2026-12-05、local LLM は 2026-12-06）: `ai-review.yml` が呼ぶ reusable workflow
  （`ai-review-multi.yml`）の review ジョブ（provider: codex・antigravity・local LLM）は、provider ごとの self-hosted の専用 runner
  （非 root・sudo なし・docker.sock なし・PAT なし・1 ランナー 1 provider。ラベルは provider 名、local LLM は `llm`）。
  fork PR では reusable workflow 側が fail-closed で実行を拒否する。適用条件・例外が及ばない範囲は
  Fandhe-AI/actions の `ai-review/docs/runner-exception.md` に従い、ここへ書き写さない。
  この例外（provider 専用 runner）は review ジョブに閉じる。
  これ以外のジョブでは（例外 3 の `gha-light-public` を除き）`self-hosted` を使わない
  （public リポで self-hosted を使うと、fork PR 経由で任意コードが self-hosted runner 上で実行されるリスクがある。
  `bench.yml` の self-hosted 経路は過去の指摘で撤去済み）
- 例外 3（別枠。組織承認済み 2026-12-10〔AI レビューの `preflight`・`post_feedback`・集約の `ai-review-gate` は 2026-12-09〕。
  例外 2 の review ジョブの例外とは別の、限定的な許可）: 軽量の job は、軽量ランナーの public 用（ラベル `gha-light-public`）で動かしてよい。
  条件・適用範囲は Fandhe-AI/actions の `docs/runner-policy.md` §3 に従い、ここへ書き写さない
  （要点: cargo・node・pip などの取得やビルド、Docker・sudo・apt・`GITHUB_TOKEN` 以外の secrets・公開や release を使わない軽い job だけ。
  標準ライブラリだけの bash・python3 の検査・単体テストは可）。書いてよい場所は次の 2 つだけ。AGENTS.md「CI・ワークフローの改変（P1）」にも同じ一覧がある（変えるときは両方）。
  - `ai-review.yml`（wrapper）の `post-feedback-runner: gha-light-public`（preflight・post_feedback）と `gate-runner: gha-light-public`（gate）
  - 次の job の `runs-on: gha-light-public`（単独のラベル。`self-hosted` や配列では書かない）。`ci.yml` の `change-log-oracle`・`test-bundles`
    （shard の結果を集める集約ジョブ）・`core-api-check`・`sort-determinism-check`・`rejection-pin-check`・`scripts-test`
    （cargo を使わない bash・python3 の検査）、`main-red-notify.yml` の `notify`・`notify-detect-features`、`ai-review.yml` の `skip-guard`
    （bash と `gh api` だけの判定。ai-review を呼ぶ部分の `uses`・`with` はこの例外で変えない）
  `runner`・`runner-label`・`runner-json` など他の runner 宣言と、上に挙げない job（shard・cargo・Docker・ビルド成果物や cache を取り込む job など）は、
  従来どおり GitHub ホステッドだけ。対象を足すときは AGENTS.md「CI・ワークフローの改変（P1）」とこの一覧を先に変える。
- reusable workflow（`Fandhe-AI/actions`）には `runner-label: ubuntu-latest` / `runner-json: '"ubuntu-latest"'` / `post-feedback-runner: ubuntu-latest` を、その workflow が持つ入力に応じて明示する（`ai-review.yml` は `post-feedback-runner` と `gate-runner` だけで、両方とも例外 3 により `gha-light-public` にしてよい。review ジョブの runner は呼び出し先が provider ごとに持つ）
- 第三者 action は SHA 固定（`# vX.Y.Z` コメント付き）。`@latest` を許すのは `Fandhe-AI/actions` のみ（AGENTS.md「CI・ワークフローの改変」）
- 例外: `release.yml` が呼ぶ `Fandhe-AI/actions` の `crates-release.yml` は 40 桁 SHA で固定し、更新は `release.yml` の PR で行う
  （Fandhe-AI/actions の `docs/crates-release.md` §7.2）。この reusable workflow は `runner-label` 等の入力を持たない
  （package・verify・publish は `ubuntu-latest` 固定、build は `build-runners` の既定 `["ubuntu-latest"]`）。
  呼び出しジョブの `permissions` はそのまま呼ばれる側の publish ジョブの権限になるため、`auth` に合わせて最小にする。
  `auth: oidc`（crates.io の Trusted Publishing）は `contents: read` と `id-token: write` の 2 つだけで `secrets:` を渡さず、
  `auth: token` は `contents: read` だけで `CARGO_REGISTRY_TOKEN` を `secrets:` で名指しして渡す（`inherit` は使わない）。
  `id-token: write` はこのジョブにだけ付け、他のジョブ・workflow には付けない（AGENTS.md「CI・ワークフローの改変」の例外）

## 必須チェックと集約ジョブ

必須チェックは ruleset（`gh api repos/Fandhe-AI/fandhe-db/rulesets`）で管理されている。
branch protection（classic）は未設定。主なジョブ名:

| 区分 | 必須チェック名 |
| ---- | -------------- |
| `ci.yml` の独立ジョブ | `test-default-build`・`crash-test`（Issue #2157 のバックアップ復元の段は前提ターゲットとして同ジョブで実行。新規ジョブなし）・`crash-test-interrupt`・`crash-test-cross-table`・`crash-test-unique-index`・`crash-test-partitioned-dml`・`crash-test-temp-table`・`crash-test-view-write`・`crash-test-sequence`・`crash-test-gin-index`・`change-log-oracle`（2 つの shard ジョブ `change-log-oracle (shard 1)`・`(shard 2)` の集約。shard のジョブ名も必須。autoMerge の G0 が client-only チェックの不在を求めるため、2026-12-01 にオーナー承認で追加）・`test-bundles`（下の「rust-ci の cargo test から外す結合テスト」。3 つの shard ジョブ `test-bundles (engine)`・`(wire-server)`・`(clippy)` の集約。shard のジョブ名も必須。同じ理由で 2026-12-01 にオーナー承認で追加）・`tmp-leak-check`・`core-api-check`・`sort-determinism-check`・`rejection-pin-check`・`scripts-test`・`simd-codegen-check`・`cross-check` |
| `ci.yml` の reusable（lint-docs） | `lint-docs / markdownlint`・`lint-docs / yamllint`・`lint-docs / editorconfig-checker`・`lint-docs / commitlint`・`lint-docs / lint-docs-complete`（集約） |
| `ci.yml` の reusable（rust-ci） | `rust-ci / cargo fmt --check`・`rust-ci / cargo clippy`・`rust-ci / cargo test`・`rust-ci / cargo deny check`・`rust-ci / rust-base-ci-complete`（集約） |
| `ai-review.yml` | `skip-guard`・`ai-review / ai-review-gate`（集約。ruleset では App ID 15368 に束縛） |

- `detect-features.yml` は PR で起動せず PR の HEAD に check-run が出ないため、必須チェックに入れない（2026-12-08 に利用者の承認で `detect-changes`・`detect-apple` を外した。入れると全 PR が pending のままマージ不能になる）
- **ジョブ名（reusable は `<呼び出しジョブ ID> / <内部ジョブ名>`）を変えると必須チェックが pending のままマージ不能になる**。
  改名・削除・追加は ruleset 側の更新が必要なため、PR 本文に「ユーザー判断事項」として明記する（ruleset は Claude が変更しない。
  例外は、ユーザー（オーナー）がチェック名を明示して承認した必須チェック名の**追加**だけ。その名前の check が main の push の run で
  一度成功してから、ruleset を GET して保存 → 変更 → PUT 前の差分が `required_status_checks` への指定名 1 件の追加だけで
  それ以外（`enforcement`・`conditions`・ほかの rules・ほかの必須チェック）が変わらないことを確かめて PUT → GET し直して同じ差分であること・
  `strict` が false のまま・bypass が 0 件のままを確かめる。削除・改名は Claude が行わない）
- 集約ジョブ（`lint-docs-complete`・`rust-base-ci-complete`）は reusable 側にある。新しい reusable を呼ぶ場合は集約ジョブを必須に加える
- **ai-review の必須は集約ジョブ `ai-review / ai-review-gate`（integration_id 15368）1 本だけ**（オーナー決定 2026-12-06・12-07）。
  provider ごとの `ai-review / codex / *`・`ai-review / antigravity / *`・`ai-review / local-llm / *` は必須に入れない
  （provider の追加・削除は `Fandhe-AI/actions` 側の変更だけで起き、列挙すると追随のたびに ruleset の PUT が要るため。gate は codex・antigravity の結果を `needs` で集約し、local LLM は完走して P0/P1 を出したときだけ落とす。それ以外は未実施として通す。詳細は下の「除外の根拠」）。
  autoMerge の G0 は PR HEAD の全 check-run が必須であることを要求し、本リポは shard のジョブ名まで必須に入れてそれを満たしているが（下のチェックリスト 4）、例外はこの provider 別だけで、
  implement-issue-tree の args `coveredChecks` で「gate が代表するチェック」として宣言し G0 の判定から外す（Fandhe-AI/agent-cli-skills#1126）。
  それ以外のジョブを `coveredChecks` で外さない
  - autoMerge で実行するときの宣言（外部チェックは無い）: `"externalChecks": []` と `"coveredChecks": [{"gate": {"app": "github-actions", "context": "ai-review / ai-review-gate"}, "covers": ["ai-review / codex / *", "ai-review / antigravity / *", "ai-review / local-llm / *", "ai-review / local-llm"]}]`
    （local LLM のジョブが走らず `skipped` になると、内部ジョブ名の無い `ai-review / local-llm` だけが出るため、完全一致でも宣言する。`/ *` は後ろに ` / ` が続く名前にしか当たらない）
  - 除外が効く条件: gate が必須に App ID 束縛で載り、HEAD で success し、PR が `.github` を変えていないとき。どれかを満たさなければ従来どおり辞退する（fail-closed）。
    `coveredChecks` を持たない版の implement-issue-tree でも止まる（スキルは `update-external.yml` の「エージェントスキルを最新に更新」PR で入る）
  - 除外の根拠は人の判断: gate は codex・antigravity を `needs` で集約し、local LLM は `needs` に入れず、gate のステップが同じ run の結果（総括レビュー末尾の隠しマーカー）を最大 30 分ポーリングで読む。local LLM が完走して P0/P1 を出したときだけ gate を落とし、時間切れ・接続不可・失敗・skipped・`local-llm: false`・結果が読めない・30 分以内に結果が出ない場合は未実施として gate を通す（Fandhe-AI/actions#512）。
    gate の `needs` の中身は呼び出し先（`ai-review-multi.yml@latest`）の版で変わり G0 は検出できない。その変更は Fandhe-AI/actions 側のレビューと `multi-gate.test.mjs` で扱う
- 条件付きジョブが `skipped` になる場合、GitHub は必須チェックを満たしたものとして扱う。逆に **reusable workflow を呼ぶジョブ自体を `if:` で skipped にすると、内部ジョブの必須チェック名が報告されず pending になる**ため、`rust-ci`・`lint-docs` の呼び出しには `if:` を付けない

### rust-ci の cargo test から外す結合テスト（束ね先）

reusable の rust-ci の test ジョブのコマンド（`cargo test --workspace --all-features`）は共有側（Fandhe-AI/actions）で固定されている。
本リポの中だけで PR の待ち時間を縮めるため、engine・wire-server の束ね先（`crates/<crate>/tests/<束ね先>/main.rs`。
README「engine の結合テストの束ね方と個別実行」・「wire-server の結合テストの束ね方と個別実行」）の結合テストは、
次の条件をすべて満たす形に限り rust-ci の既定の選択から外し、`ci.yml` の別ジョブで流してよい（検査の弱体化には当たらない。
オーナー判断 2026-12-01）。

- 外し方は、その crate の `Cargo.toml` の `[[test]]` に `test = false` を付けることだけ。`cargo test` が既定で選ばなくなる。
  単体テスト（lib・bin）・doc test・束ね先でない結合テスト・example は rust-ci に残す
- 外した target は、必須チェックの集約ジョブを持つ専用ジョブ（`test-bundles`。shard ジョブの名前も必須チェックに入っている）で
  `--workspace --all-features` のまま `--test <名前>` で名指しして流す。`-p` で crate を選ばない（依存の feature の解決が変わり、
  rust-ci と別の構成を検査することになるため）
- 集約ジョブは `needs` + `if: always()` で、shard のジョブの `needs.<id>.result` が `success` のときだけ成功する
  （skipped・cancelled・failure は失敗。`change-log-oracle` と同じ形）。集約・shard のどちらにもジョブ単位の `if:` を付けない
  （外した target はこのジョブだけが検査するため、どの PR でも必ず起動する）。変更パスによる省略は、下の「docs だけの PR の step の省略」で
  shard の step を省くことだけ（shard は起動して success で終わり、集約の判定は変えない。2026-12-10 ユーザー承認）
- `test = false` の target は `cargo clippy --all-targets` の対象からも外れるため、同じ集約の clippy の shard で
  `cargo clippy --workspace --all-features --test <名前>… -- -D warnings` を流して補う
- 振り分けは `scripts/` のスクリプト（`scripts/test_bundles.sh`。`make test-bundles SHARD=<shard>`）が `cargo metadata --no-deps` から毎回作り、手書きの一覧を持たない。
  「束ね先であること」と「`test = false` であること」が target ごとに一致しない、shard が空、などのときは
  何も流さずに失敗する（fail-closed。束ね先を足して `test = false` を付け忘れた・単独の target に誤って付けた、を CI で止める）
- `test = false` を付けるのは、集約ジョブの名前が ruleset の必須に入った後にする（付けた時点から、外した target は
  その集約ジョブだけが検査するため）。先に外す側のジョブだけを足し、rust-ci と重複して流す期間を挟む。
  重複期間か外した後かは `scripts/test_bundles.sh` の段階の定数（`BUNDLES_TEST_FALSE`）で明示し、段階と `test` フラグが
  一致しない束ね先があれば失敗する（重複期間に先に外す・外した後に付け忘れる、のどちらも止める）。
  `test = false` を付ける PR の本文には、集約ジョブの名前が ruleset の必須に入っていることの確認結果
  （`gh api repos/Fandhe-AI/fandhe-db/rulesets/<id>` の `required_status_checks` の該当行）を載せる
- `make test`・`make lint`（`make ci`）は手元で外した target も含めて全体を流す

## 発火条件の方針

- `push` は default ブランチ（`main`）のみ。PR は `pull_request` で拾い、同一コミットの二重実行を作らない
- `concurrency`: group は `${{ github.workflow }}-${{ github.event.pull_request.number || github.ref }}`（PR 番号を含める。head_ref のみだと fork 間で同名ブランチの別 PR が cancel し合う）。
  `ci.yml` の `cancel-in-progress` は PR と main への push（`${{ github.event_name == 'pull_request' || (github.event_name == 'push' && github.ref == 'refs/heads/main') }}`）。
  main は squash だけの一直線の履歴で最新の commit を必ず全体検査し、最新の run が赤なら `main-red-notify.yml` が Issue で知らせる（組織の CI 方針 Fandhe-AI/actions#227）。
  release・schedule・`workflow_dispatch`・Issue を書き込む workflow（`release.yml`・`sync-issue-behavior-ids.yml`・`update-external.yml`）は cancel しない。
  `detect-features.yml`（main への push と `workflow_dispatch` だけ）は `cancel-in-progress: false`（実行 1 本＋最新 1 本の待ち。連続マージでも実行中の commit の macOS の結果を残す。2026-12-08 の利用者の決定）
- **必須チェックを含む workflow に workflow 単位の `paths` / `paths-ignore` を付けない**（対象外 PR で check が生成されず pending のままマージ不能になる）。
  ジョブ内で変更検知する場合は Fandhe-AI/actions の `changed-paths`（判定できないときは全体実行に倒す）を使う（下の「docs だけの PR の step の省略」）
- **検証ジョブの skip 化・弱体化は AGENTS.md「CI・ワークフローの改変」で P1 扱い**。例外は下の「docs だけの PR の step の省略」
  （オーナー判断 2026-12-09。AGENTS.md の同項の例外）だけ。ジョブ単位で省く旧案（`ci-changes` ジョブ + `if:`）は codex review の P1 指摘のとおり採用しない。
  同様に既存の workflow のジョブへの `permissions` の追加（`pull-requests: read` 等）も P1 のため、既存の `contents: read` の範囲で実現する
  （例外は下の `main-red-notify.yml`。PR のコードを動かさない別 workflow の notify ジョブだけに Issue の操作の権限を付ける）
- draft PR は現状スキップしない（draft でも CI の早期フィードバックを得る運用）。スキップする場合は `ready_for_review` を `types` に含める
- schedule: `bench.yml`（毎週月曜 03:00 UTC）・`recall.yml`（毎週月曜 04:00 UTC）・`toolchain-canary.yml`（毎週月曜 05:00 UTC）・`update-external.yml`（毎日 00:07 UTC）。頻度を上げない。`merge_group` は使っていない（merge queue 未使用）
- `workflow_run`: `main-red-notify.yml` は `ci.yml`（`CI`）と `detect-features.yml`（`Detect features (Apple Silicon)`）の main への
  push の run の完了で起動し、最新の run が success 以外なら Issue を起票し、success に戻ったら close する（Fandhe-AI/actions の
  `main-red-issue`。監視する workflow ごとに別のジョブ `notify`・`notify-detect-features`）。check-run は既定ブランチの commit に付き
  PR の HEAD には出ないため、必須チェックにしない。監視する workflow は ID（`gh api repos/Fandhe-AI/fandhe-db/actions/workflows/<file>.yml --jq .id`）で
  固定し、監視する workflow の `name:` か ID が変わったら `workflows:`・`if`・`workflow-id`・`workflow-name` を同時に直す。concurrency は付けない
  （待機枠の置き換えで完了通知を取りこぼす）。権限は workflow 全体を `permissions: {}` にし、notify の各ジョブだけに Issue の起票・close に
  要る `actions: read`・`contents: read`・`issues: write` を付ける（checkout しない。workflow_run は既定ブランチの定義だけが動く）。
  監視先を足すには AGENTS.md「CI・ワークフローの改変」の例外を先に変える

### docs だけの PR の step の省略

オーナー判断 2026-12-09（GitHub ホステッド runner の同時実行の枠を空けるため。AGENTS.md「CI・ワークフローの改変」の例外）。
PR の変更がすべて下の skip 対象に一致したときだけ、重いジョブの checkout と判定より後の step を省く。ジョブは起動して success で
終わるため、必須チェックの名前は毎回報告され、集約ジョブの判定も変わらない。

- 判定: Fandhe-AI/actions の `changed-paths@latest` を checkout（`fetch-depth: 2`。テストマージの commit の親を読むため）の直後、
  PR のコードを動かす step より前に置く。消費側の `if` は `github.base_ref != 'main' || steps.paths.outputs.run != 'false'`
  （出力が欠けたとき・main 以外を向き先とする PR・main への push は全体実行。skip の check-run は head の commit に付くため、
  別のブランチ向けの結果で main の必須チェックを満たさないようにする）。rust-ci は reusable の `skip-globs`・`always-run-globs` 入力に、
  向き先が main の PR のときだけ同じ一覧を渡す。ジョブ単位の `if:`・判定用のジョブと `needs`・workflow の `paths` は使わない
- 省く: rust-ci の fmt・clippy・test（reusable 側。cargo deny は reusable 側が省かない）、独立ジョブの `test-default-build`・
  crash-test 系 9 本・`tmp-leak-check`・`change-log-oracle (shard N)`・`test-bundles (engine|wire-server|clippy)`・`simd-codegen-check`・`cross-check`
  （`test-bundles` の shard は 2026-12-10 ユーザー承認。集約の `test-bundles` は従来どおり shard の結果だけを見る）
- 省かない: lint-docs（全ジョブ）、rust-ci の cargo deny、集約の `test-bundles`・`change-log-oracle`、
  `core-api-check`・`sort-determinism-check`・`rejection-pin-check`・`scripts-test`（数十秒で済み、`rejection-pin-check`・`scripts-test` は
  `docs/design` や `scripts/` を読む）、`ai-review.yml`（`skip-guard` を含む）
- skip 対象（`ci.yml` の `CHANGED_PATHS_SKIP_GLOBS` と rust-ci の `skip-globs` は同じ一覧）: `.claude/**`・`CLAUDE.md`・`AGENTS.md`・
  `README.md`・`CHANGELOG.md`・`docs/design/**`。常時実行（`always-run-globs`）: `.claude/hooks/**`・`.claude/settings*.json`（挙動を持つ）と
  `docs/design/tls-scram-design.md`（wire-server の結合テスト `tls_auth` が読み、`tmp-leak-check` もそれを流す）。
  `crates/**`（`crates/*/docs/**` は結合テストが読む）・`docs/spec`（submodule）・`.agents/**`・`skills-lock.json` は入れない。
  `.github/**`・`.gitmodules` は changed-paths の組み込みで常に全体実行
- skip 対象を足すときは、そのパスをテスト・スクリプト・ビルドが読まないことを `git grep`（`include_str!`・`CARGO_MANIFEST_DIR` からの相対パス・
  `scripts/` の読み込み）で確かめる。読むものは入れないか `always-run-globs` に入れる
- ruleset の strict は無効なので、skip した PR の後で base に入った変更との組み合わせは PR では検査されない。
  main への push の全体実行（新しい push で置き換えられたときは main の先端の run）で拾う前提

## ジョブ・ワークフローを追加するときのチェックリスト

1. 新しいワークフローを作らず、既存ワークフローへのジョブ追加を優先する（ワークフロー数を増やさない）。
   例外の `main-red-notify.yml` は、`ci.yml`・`detect-features.yml` の run の完了を `workflow_run` で受けるため別ワークフローにしている（上の「発火条件の方針」）
2. 必須にするジョブ名は ruleset の更新が要る。命名は既存ジョブ（kebab-case）に揃える
3. 独立ジョブ（生の steps）は `permissions: contents: read`・`timeout-minutes`・SHA 固定の `actions/checkout`（`fetch-depth` は既定の 1 のまま。ただし `rejection-pin-check` は `origin/main` との merge-base を取るため `fetch-depth: 0`、上の「docs だけの PR の step の省略」で step を省くジョブは `fetch-depth: 2`。submodule は取得しない）にする。
   重いジョブを足すときは、同節の「省く」「省かない」のどちらに入れるかを決める（迷ったら省かない）
4. 不要な `needs` を作らない（独立ジョブは並列）。ジョブを matrix で分割するときは、`strategy.fail-fast: false` にし、
   既存の必須チェック名を持つ集約ジョブ（`needs` + `if: always()` で、`needs.<id>.result` が `success` のときだけ成功）を置いて
   ruleset を変えずに済ませる（例: `change-log-oracle-shard` と集約の `change-log-oracle`）。ただし shard（matrix）のジョブ名も autoMerge の G0 のため必須に入っているので、shard の増減・改名で matrix の値を変えると必須チェックが pending のままマージ不能になり、ruleset の更新が要る。shard の名前を必須に足すときは上の「必須チェックと集約ジョブ」の手順（main の push で成功してから 1 件ずつ追加）に従う。分割は target 単位にし、
   全 target がちょうど 1 つの shard に入ることを実行前に検査する（`scripts/change_log_oracle.sh`）。逆に、セットアップ（checkout・toolchain）が実行時間を支配する小さなジョブは統合を検討する
   例外として crash-test 系は、必須チェックの `crash-test-gin-index` が release バイナリを 1 回だけビルドして artifact で渡し、他の 8 ジョブは
   `needs` + `if: ${{ !cancelled() }}` で受け取る（`ci.yml` の「crash-test 系の共有ビルド」。取得に失敗したら失敗し、自分でビルドし直さない）。
   crash-test 系のジョブを足すときは同じ消費側の形にし、使う example を `scripts/crash_test_prebuild.sh` の一覧に足す
5. チェックの中身は `Makefile`/`scripts/` の共通コマンド（`make <target>`）を呼ぶ。CI 独自にロジックを書かない（[makefile](./makefile.md)）。`ci` ターゲットとの対応も保つ
6. cargo ビルドを伴うジョブは `CARGO_INCREMENTAL=0`（`ci.yml` は workflow の `env:`）。reusable の rust-ci は `cache: true` で cargo キャッシュを使う。独立ジョブはキャッシュを持たない（例外は rust-ci の test・clippy のキャッシュを restore だけする `change-log-oracle-shard`・`test-bundles-shard`。下の「キャッシュ方針」）ため、重いビルドを足す前に reusable 側（Fandhe-AI/actions）への取り込みを検討する
7. lefthook と同じ検査を CI にも置くのは可（CI が正）。逆にフックへ重い検査を足さない
8. 追加後に `actionlint` と `yamllint` を通し、PR 上の実測所要時間を PR 本文に記載する

## 計測方法

```bash
gh run list --workflow ci.yml --limit 30 --json databaseId,conclusion,createdAt,updatedAt,event
gh run view <run-id> --json jobs --jq '.jobs[] | "\(.name)\t\((.completedAt|fromdate)-(.startedAt|fromdate))s\t\(.conclusion)"'
```

### 棚卸し結果（2026-10-11・直近 30 件程度）

| ワークフロー | トリガー | 中央値 / 最大（秒） | 備考 |
| ------------ | -------- | ------------------- | ---- |
| `ci.yml` | pull_request / push(main) | 895 / 1089（PR）・877 / 1108（main） | クリティカルパスは `rust-ci / cargo test`（約 740 秒）。clippy 約 290 秒、独立ジョブは 5〜230 秒 |
| `ai-review.yml` | pull_request | 97 / 264 | |
| `detect-features.yml` | pull_request | 8 / 39 | 対象外 PR は `detect-changes` のみ |
| `bench.yml` | schedule | 239 / 256 | |
| `recall.yml` | schedule | 266 / 374 | |
| `update-external.yml` | schedule | 99 / 124 | |
| `sync-issue-behavior-ids.yml` | push(main)・手動 | 73（push）・1118（手動） | |
| `release.yml` | 手動 | 139 / 279 | |
| `toolchain-canary.yml` | schedule | 未計測（実行履歴なし） | |

## キャッシュ方針

### 前提（上限と予算）

- リポジトリの Actions キャッシュ上限は **10 GB**（Org 設定も 10 GB）。超えると最終アクセスの古いものから LRU で追い出され、
  7 日間アクセスの無いエントリも削除される
- Org の Actions 予算は **$0（超過不可）**。10 GB を超える上限は使えない（上げても 10 GB を超えた時点でキャッシュが読み取り専用になる）。
  **10 GB の中でヒット率を最大化する**（重複保存を作らない・効かないキャッシュを持たない）。上限・予算の変更はユーザー判断
- 現状（2026-10-11）: 約 2.6 GB・11 件。すべて `rust-ci` の cargo レジストリ・`target`・cargo-deny 本体（GitHub ホステッドの ubuntu runner）

### 本リポで触れる範囲

- キャッシュを保存するのは reusable の `rust-ci`（`Fandhe-AI/actions` の `rust-base-ci.yml`）だけ。独立ジョブはキャッシュを持たない（上のチェックリスト 6）
- 例外: `change-log-oracle-shard`（`change-log-oracle` の分割の各 shard）は、cargo test の対象（`-p fandhe-db-engine --all-features`）の依存の成果物が rust-ci の test と一致するため、
  rust-ci が main で保存した test のキャッシュを `actions/cache/restore` で**読むだけ**にする（保存しないので件数・容量は増えない）。
  キーは共有側の test の key / restore-keys の形式（`fandhe-db-<OS>-test-v5-<rustc の版>-<Cargo.lock のハッシュ>`）を `ci.yml` に写しており、
  共有側が形式を変えると cache miss になるだけで検査は変わらない（miss は `::warning::` で知らせる）。共有側の test のキーを変える PR が
  入ったら（`v5` の bump・prefix・rustc の版の作り方）、`ci.yml` の `change-log-oracle-shard` の key・restore-keys・rustc の版の step を同じ形に直す
- 例外: `test-bundles-shard`（上の「rust-ci の cargo test から外す結合テスト」の各 shard）も同じ理由で、test の shard は rust-ci の test の
  キャッシュを、clippy の shard は rust-ci の clippy のキャッシュ（`fandhe-db-<OS>-clippy-v5-<rustc の版>-<Cargo.lock のハッシュ>`）を
  `actions/cache/restore` で**読むだけ**にする（`--workspace --all-features` のまま target を選ぶので依存の成果物は rust-ci と一致する。保存しない。
  読むのは rust-ci が main の push で保存したキャッシュで、PR・fork の run からは保存されない）。
  共有側の test・clippy のキーを変える PR が入ったら、`change-log-oracle-shard` と同じく key・restore-keys・rustc の版の step を同じ形に直す
- キー設計・restore-keys・保存前 prune は**共有側で決まる**。本リポの `ci.yml` から変えられるのは `cache`（`true`）・
  `cache-key-prefix`（`fandhe-db`）・`cache-save` だけ。キーや保存条件を変えたいときは、本リポに独自の `actions/cache` を足さず共有側へ PR を出す
  （上の `change-log-oracle-shard` の restore は共有側のキーを読むだけで、キーも保存条件も変えない）
- 共有側の改善（キーに rustc の版を入れる・キーの入力をルートの `Cargo.lock` に絞る・restore / save の分割と
  `cache-save` 入力の追加）は [Fandhe-AI/actions#165](https://github.com/Fandhe-AI/actions/pull/165) で対応済み（2026-10-11 マージ、`@latest` に反映）
- **保存は main の push だけ**: `rust-ci` の `with:` に `cache-save: ${{ github.ref == 'refs/heads/main' }}` を渡し済み。
  PR は restore のみで、main の blob に exact hit するか restore-keys で部分復元する（PR の 2 回目以降の push も自分の保存は使えない）。
  `ci.yml` は `push: branches: [main]` でも走り、key が変わったとき（ルートの `Cargo.lock` か rustc の版の変更）に main で保存される
- 本リポに新しくキャッシュを足す場合（他のワークフロー・独立ジョブ）も保存は main の push だけにする。`actions/cache` なら
  restore は全イベントで `actions/cache/restore`（`id: <id>`）、保存は `actions/cache/save` に
  `if: github.event_name == 'push' && github.ref == 'refs/heads/main' && steps.<id>.outputs.cache-hit != 'true'` と
  `key: ${{ steps.<id>.outputs.cache-primary-key }}` を付ける。`Swatinem/rust-cache` なら `save-if: ${{ github.ref == 'refs/heads/main' }}`。
  `actions/setup-node` の `cache:` のような一体型は PR でも保存する点に注意する

### キャッシュを追加・変更するときの指針

- **入れる前・残す前に効果を測る**: 復元にも時間がかかる。ジョブログで依存の再ビルド数（`Compiling` / `Checking` 行）・`downloaded` 件数・
  復元の秒数を見て、節約が復元時間を上回ることを確かめる。self-hosted runner ではツールチェーン・パッケージストア・`CARGO_TARGET_DIR` が
  ジョブをまたいで残り、GitHub のキャッシュが無意味になることがある（他リポジトリの実例: mirror-ui は pnpm キャッシュの復元に
  1 ジョブ平均 75 秒かけて `downloaded 0` だったため撤去、team-hub は `Swatinem/rust-cache` が保存する `./target` と runner の
  `CARGO_TARGET_DIR` が食い違い registry しか保存されていなかったため撤去）。本リポで self-hosted を使うジョブにはキャッシュを付けない
- **キーの設計**: 中身のハッシュ（lockfile 等）をキーにし、`github.sha`・`run_id` など毎回変わる値は入れない。
  `hashFiles('**/Cargo.lock')` のような再帰 glob は使わず、ビルド対象に本当に入るルートの lockfile を指定する（下表の 2 行目の事故）。
  `target/` のようなビルド成果物を入れるならキーにツールチェーンの版（`rustc -vV` の release・commit-hash）を入れる（下表の 1 行目の事故）。
  restore-keys で前方一致の部分復元を効かせ、キーが変わっても cold にしない
- **サイズを抑える**: 1 世代の合計が 10 GB に余裕をもって収まるようにする。`rust-ci` は共有側が `CARGO_INCREMENTAL=0` と
  保存前の workspace メンバー成果物の prune を行う（`ci.yml` の独立ジョブも `CARGO_INCREMENTAL=0`）。キャッシュ種別を増やすときは
  1 件のサイズ × 種別 × OS × キーが変わる頻度（1 日あたり）× 7 日で見積もる
- **追い出されても hit する設計を保つ**: 上限に達しても、毎回読まれる main の最新キャッシュは LRU の最後まで残る。キーの切り替えで
  古い世代が追い出されても新しい世代が保存済みならミスにならない。この状態を保てていれば上限を上げる必要はない
- **PR 本文に書く**: ワークフローにキャッシュを追加・変更する PR では、効果の計測・保存を main に限ったこと・キーの設計・
  サイズの見積もりを確認したことを PR 本文に書く

### 旧キーの既知の問題と対応（2026-10-11）

[#165](https://github.com/Fandhe-AI/actions/pull/165) 以前のキーは `fandhe-db-Linux-{fmt|clippy-v3|test-v3|deny}-<hashFiles('**/Cargo.lock')>`。#165 以降は
`fandhe-db-Linux-{clippy|test}-v4-<rustc の release>-<commit-hash 先頭 12 桁>-<hashFiles('Cargo.lock')>`・`fandhe-db-Linux-{fmt|deny}-<hashFiles('Cargo.lock')>`。

| 問題 | 影響 | 対応 |
| ---- | ---- | ---- |
| キーに rustc の識別が無い（`rust-toolchain.toml` は `channel = "stable"`） | runner イメージの更新で rustc が変わっても旧 rustc の blob に exact hit し続ける。exact hit では保存し直されないため、`Cargo.lock` が変わるまで clippy / test が依存を毎回全再ビルドする | #165 で clippy / test のキーに rustc の版を追加 |
| `**/Cargo.lock` が `.agents/skills/make/samples/projects/*/Cargo.lock`（`.claude/skills/make` symlink 経由も）を拾う | ビルドに関係しないスキル同期 PR だけでキーが変わる | #165 でルートの `Cargo.lock` のみに変更 |
| PR からも保存する | `Cargo.lock`（上記サンプル含む）を変える PR ごとに main と同内容の blob（約 0.9 GB）が `refs/pull/<N>/merge` に重複保存される | `cache-save` で main のみ保存に変更済み |
| fmt ジョブにも target を含むキャッシュがある | `cargo fmt` は保存対象のパスを作らないため毎回 miss し、保存時に "Path Validation Error" の警告が出る（無害） | 共有側で fmt のキャッシュを外す（[Fandhe-AI/actions#166](https://github.com/Fandhe-AI/actions/pull/166) で対応中） |

### 実測（2026-10-11）

| 項目 | 変更前 | 変更後 |
| ---- | ------ | ------ |
| キャッシュ使用量 | 21 件・約 4.4 GB（旧 prefix `vector-db-*` 9 件・`fandhe-db-*` の PR スコープ 9 件を含む） | 8 件・2.24 GB（旧 prefix・旧 rustc の main キャッシュ・古い PR スコープを削除） |
| clippy / test が再ビルドした依存（`Compiling` / `Checking` 行） | 135 | 2 |
| `rust-ci / cargo clippy` ジョブ時間 | 3.9〜4.9 分（4 run） | 1.4 分 |
| `rust-ci / cargo test` ジョブ時間 | 12.2〜17.6 分（4 run） | 14.7 分（ばらつきの範囲内。workspace メンバーの optimized ビルドが支配的） |

- 経緯: runner イメージ 20260927 では依存の再ビルドは 2 件だったが、20261004 への更新後は main のキャッシュ（10-08 作成）に exact hit したまま
  毎回 135 件を再ビルドしていた。旧キャッシュを削除し、新しいイメージで main のキャッシュを作り直した後は 2 件に戻った
- 変更後も PR スコープ（#2288・#2290）に main と同一キーの blob が 5 件（約 1.3 GB）残っている。`cache-save` を main のみにした以降の PR は
  保存しないため、この重複は作られなくなる（7 日で消える）

### runner イメージ更新後に再ビルドが増えたとき

[Fandhe-AI/actions#165](https://github.com/Fandhe-AI/actions/pull/165) で clippy / test のキーに rustc の版が入ったため、通常は rustc の更新で新しいキーに切り替わり、この手順は不要。
それでも exact hit なのに再ビルドが多い場合（rustc 以外の runner イメージの変化など）は、次の手順で古い main キャッシュを手動で削除する。

1. 症状の確認: `rust-ci / cargo clippy` のログが `Cache restored from key: <primary key と同じキー>`（exact hit）なのに、
   `Compiling` / `Checking` 行が数件ではなく 100 件超になっている。runner イメージは `Set up job` の `Runner Image` 節の `Version` で分かる
2. 一覧: `gh cache list -R Fandhe-AI/fandhe-db --ref refs/heads/main --sort created_at --limit 50`（作成日時がイメージ更新より前のものが対象）
3. 削除: `gh cache delete <cache-id> -R Fandhe-AI/fandhe-db`（キー指定なら `gh cache delete <key> --ref refs/heads/main -R Fandhe-AI/fandhe-db`）。
   PR スコープの残骸は `gh cache delete --all --ref refs/pull/<N>/merge -R Fandhe-AI/fandhe-db` で消せる
4. 次の main push の CI が restore-keys で部分復元（または miss）→ 依存を 1 回再ビルド → 新しいキャッシュを保存する。
   PR は main のキャッシュを読むため、main で作り直されるまでは再ビルドが続く

ログの取得は `gh run view <run-id> --log --job <job-id>` でジョブ単位に絞る（REST API の上限は Org 内で共有）。
使用量は `gh api repos/Fandhe-AI/fandhe-db/actions/cache/usage`、一覧（key・サイズ・ref）は `gh cache list -R Fandhe-AI/fandhe-db -L 100` で確認できる。
ヒットの判定はジョブログの `Cache restored from key:`（primary key と一致なら exact、それ以外は restore-keys の部分復元）・
`Cache not found`（miss）・`Cache saved with key:`（保存）で行う。キャッシュは共有状態なので、削除は読むジョブが無いことを確かめてから行う。
