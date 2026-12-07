# 回帰ベンチ・Recall ゲートの閾値注入: 設計判断記録

- ステータス: Proposed（閾値の対応整理・設定手順の確立。2026-12-08 に閾値の置き場所を
  Environment variables へ戻した（下記「追記（2026-12-08）」参照）。`workflow_dispatch`
  による疎通確認はリポジトリ管理者作業。実施後、別コミットで Accepted に更新する）
- 対応: Issue #286（`ci: 回帰ベンチ・Recall ゲートの閾値注入を variables から secrets へ移行`）。
  PR #299 の codex-review P0 指摘を受け、`bench.yml` の閾値 secrets は repo レベルから
  Environment `bench-gate`（`recall-gate` と同じく main 限定 deployment branch policy 付き）
  へ再移設した。2026-12-08 のオーナー判断で、両 Environment とも secrets から
  variables へ戻した（下記「Environment `bench-gate` variables」参照）
- 前提: TASK-127・TASK-130・TASK-83（`.github/workflows/bench.yml`）、
  TASK-104・TASK-108・TASK-112・TASK-113（`.github/workflows/recall.yml`）。既存 ADR
  （`hybrid-recall-regression.md`・`rerank-recall-regression.md`・
  `query-planning-recall-regression.md`・`core5-contrast-engine.md`）はいずれも
  「Actions variables／secrets の実値設定はマージ後のリポジトリ管理者作業」と明記して
  おり、本 ADR はその作業の実行手順・対応表を一箇所に集約するもの

## 目的

`bench.yml`・`recall.yml` は spec 由来の数値基準を GitHub Actions の Environment
`bench-gate`／`recall-gate` の variables から注入する設計で、未設定時は
fail-closed で red になる。

当初は Actions variables（`vars.*`）から注入していたが、2026-08-29 の
`workflow_dispatch` 実行で、`run` ステップに渡す `env:` ブロックが GitHub Actions
のログへ**値付きでそのまま出力される**ことを確認した。これにより repo/environment
variables に設定した閾値（spec 由来の非公開数値）が public な Actions ログへ
そのまま印字されてしまう（`.claude/rules/spec-confidentiality.md` P0 違反）。
当該 run のログは削除済み。対策として、値が自動的に `***` へマスクされる
**secrets**（repo secrets／Environment `recall-gate` の secrets）へ参照を切り替えた
（本コミット）。

本 ADR は閾値の変数名と spec ポインタ・受理形式（本リポの Rust 実装が検証する
範囲）の対応を一箇所にまとめ、設定手順を確立する（上の段落は Issue #286 時点の経緯。
現在の置き場所は下記「追記（2026-12-08）」参照）。**実際の値の設定・`workflow_dispatch` による疎通確認は
本コミットのスコープ外**（下記「申し送り」参照。GitHub 設定変更は他の並列作業と
共有される repository-wide な状態変更であり、レビュー未了の変更として実行しない）。

**追記（PR #299 codex-review P0 指摘）**: `bench.yml` を repo レベルの secrets へ
移行した直後、`workflow_dispatch` は任意の ref を選んで起動でき、選択した ref の
`run` ステップがそのまま実行される点を突かれると、write 権限者が別ブランチで
`run` ステップを書き換えて `workflow_dispatch` した場合に repo レベルの secrets を
任意の処理（外部送信を含む）へ渡せてしまう、との指摘を受けた。secrets のログ
マスクは Actions のログ出力にのみ効くもので、書き換えられた `run` ステップが
secrets を別経路へ渡すこと自体は防がない。`recall.yml` は元々 Environment
`recall-gate`（main 限定 deployment branch policy）でこの経路を塞いでいたため、
`bench.yml` も同じ形へ揃えた: Environment `bench-gate`（main 限定）を新設し、
`bench.yml` の閾値 secrets を使う全 job（`bench-simd`・`bench-contrast`・
`bench-batch`・`bench-c1`）に `environment: bench-gate` を指定した。main 以外の
ref から `workflow_dispatch` した run は Environment `bench-gate` にアクセス
できないため、閾値 secrets を取得できない。

**追記（2026-12-08）**: 数値基準・実測値は公開可とするオーナー判断（2026-08-29、
`.claude/rules/spec-confidentiality.md`）により、上の「閾値を public ログへ出さない」ために
secrets へ移した理由は当たらなくなった。2026-12-08 のオーナー判断で、閾値は Environment
`bench-gate`／`recall-gate` の **variables**（`vars.*`）へ戻した。閾値は `env:` ブロックとして
Actions ログに表示される。Environment（main 限定 deployment branch policy）・`if`・
`checkout ref: main` の構成は据え置く。`RERANK_RECALL_MIN_R20_IMPROVEMENT` は参照箇所が無いため
variable を作らず廃止した。旧 secrets（17 件）は variables での動作確認後に削除する。

例外: `bench-rls-timing` ジョブ（Issue #2080。判定基準は本リポで決めた公開値）は閾値の variables を使わない
ため `environment: bench-gate` を付けない。判定結果は終了コードに反映せず既定ゲートに含めない
（`rls-timing-bench.md` 参照）。

## variable ↔ spec ポインタ対応

値の正は Environment の variables（`gh variable list --env bench-gate`／
`gh variable list --env recall-gate` で確認できる）とし、本 ADR には重複記載しない
（二重管理を避けるため）。設定時は `docs/spec` の該当ビヘイビア ID の記述を直接参照すること。

### Environment `bench-gate` variables（`.github/workflows/bench.yml`）

repo レベルではなく Environment `bench-gate`（deployment branch
policy で `main` のみに制限）に置く（上記「追記」参照。`.github/workflows/
recall.yml` が `recall-gate` で採用済みの実行境界と同一方針）。

| variable | spec ポインタ | 受理形式（実装の検証規則） |
| -------- | -------------- | -------------------------- |
| `BENCH_MAX_P95_MS` | `docs/spec/04-behavior/core-engine.md` CORE-3・`search.md` SEARCH-4（TASK-127） | 正の整数（ms） |
| `BENCH_MIN_RECALL` | `core-engine.md` CORE-4（TASK-127） | `(0.0, 1.0]` |
| `BENCH_MAX_CONTRAST_RATIO` | `core-engine.md` CORE-5（TASK-127。`harness/accept.rs::parse_contrast_ratio_limit`） | 有限・正の浮動小数点 |
| `BENCH_BATCH_MAX_DEGRADATION_PCT` | `core-engine.md` CORE-7 改訂＋`05-tasks.md` TASK-130（動的窓の単発 p95 劣化上限） | 0 以上の有限浮動小数点（%） |
| `BENCH_SQL_C1_MAX_P95_MS` | `sql-surface.md` SQL-1（TASK-83） | 正の整数（ms） |
| `BENCH_SQL_C1_MIN_RECALL` | `sql-surface.md` SQL-1（TASK-83。参照実装との Top-20 一致率） | `(0.0, 1.0]` |
| `BENCH_CORE6_MIN_IMPROVEMENT_PCT`（任意） | `core-engine.md` CORE-6（TASK-130） | 正の浮動小数点（%）。`BENCH_CORE6` opt-in 時のみ読まれる |
| `BENCH_CORE16_MIN_IMPROVEMENT_PCT`（任意） | `core-engine.md` CORE-16（TASK-130） | 正の浮動小数点（%）。`BENCH_CORE16` opt-in 時のみ読まれる |

上記のうち `bench-simd`・`bench-contrast`・`bench-batch` の 3 job は
schedule／workflow_dispatch の両方で実行され、`BENCH_MAX_P95_MS`・
`BENCH_MIN_RECALL`・`BENCH_MAX_CONTRAST_RATIO`・`BENCH_BATCH_MAX_DEGRADATION_PCT`
の 4 variables が揃わない限り fail-closed で red のままとなる（週次 schedule を
green にするための必須 variables はこの 4 つ）。

一方 `bench-c1` job は `workflow_dispatch` 限定（`if: github.event_name ==
'workflow_dispatch' && github.ref == 'refs/heads/main'`）で **schedule には
含まれない**。`BENCH_SQL_C1_MAX_P95_MS`・
`BENCH_SQL_C1_MIN_RECALL` の 2 variables は `workflow_dispatch` で `bench-c1` を
明示的に起動したときにのみ必要であり、週次 schedule の red 状態には無関係
（未設定でも schedule は red のまま変化しない）。

`BENCH_CORE6`・`BENCH_CORE16`・`BENCH_DEDICATED_ENV`（opt-in フラグ・専有環境
フラグ）は数値基準ではなく 0/1 フラグのため、Environment ではなく
repo variables（`vars.*`）に置く（`.github/workflows/bench.yml` 参照）。
`BENCH_CORE16_DIAG`（Issue #313・CORE-16 の Apple GPU〔Metal〕fail 切り分け用
規模スイープ診断の opt-in フラグ。`docs/design/core16-f16-resident-gate.md`
参照）も同様に非機密であり、`bench.yml` へは注入しない（`BENCH_VERBOSE` と
同じく手動実行〔`make bench-batch`〕専用の opt-in とし CI では設定しない）。
`BENCH_BATCH_METRIC`（Issue #2005。CORE-6／CORE-16 の GPU 経路と CPU 対照の構築
metric。`inner_product`〔既定〕・`l2`・`cosine` の 3 択で数値基準を含まない）も
同様に repo variable（`vars.BENCH_BATCH_METRIC`）として
`bench.yml` の `bench-batch` へ注入する。未設定・空は内積で、allowlist 外（`l1` 含む）は
`batch_bench` が fail-closed で拒否する。閾値は metric によらず既存の閾値 variables を使う。

`RECALL_ENGINE`（Issue #412・ADR `docs/design/ann-index-adoption.md` B 案の
受け入れ条件 3。`crates/engine/tests/fixtures/recall_engine.rs::RecallEngine`）
も同様に非機密の opt-in フラグ（値は `brute_force`／`hnsw`／`hnsw_f16`
〔Issue #515。HNSW 索引ノードの f16 常駐 opt-in・Issue #514〕／`hnsw_i8`
〔Issue #523。HNSW 索引ノードの I8（SQ8）常駐 opt-in・Issue #521・#522〕の
4 択で数値基準を含まない）であり、`BENCH_CORE6`／`BENCH_CORE16` と同じ
扱いとする。`recall.yml` は `strategy.matrix.recall_engine`
（`[brute_force, hnsw, hnsw_f16, hnsw_i8]`）で job を 4 系列に固定し、
各 job が `matrix.recall_engine` を 3 gate step の `env:` へそのまま渡す。
`workflow_dispatch`・`schedule` いずれのトリガでも全系列の job が毎回実行
される（旧来の `workflow_dispatch.inputs.recall_engine` は撤去済み。
Issue #412 PR #438）。

### Environment `recall-gate` variables（`.github/workflows/recall.yml`）

| variable | spec ポインタ | 受理形式 |
| -------- | -------------- | -------- |
| `HYBRID_RECALL_MIN_R20_SMALL` | `search.md` SEARCH-1（TASK-104） | `(0.0, 1.0]` |
| `HYBRID_RECALL_MIN_R20_LARGE` | `search.md` SEARCH-2（TASK-104。クエリ展開あり・決定的スタブ。Issue #306） | `(0.0, 1.0]` |
| `HYBRID_RECALL_MIN_R100_LARGE` | `search.md` SEARCH-2（TASK-104。クエリ展開あり・決定的スタブ。Issue #306） | `(0.0, 1.0]` |
| `RERANK_RECALL_MIN_R20_LARGE` | `search.md` SEARCH-7（TASK-108。絶対下限。非劣化 `after_hits20 >= baseline_hits20` とあわせてブロッキング条件） | `(0.0, 1.0]` |
| `QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT` | `query-planning.md` PLAN-1（TASK-112。改善幅。pt → 小数換算） | `[0.0, 1.0]` |
| `QUERY_PLANNING_RECALL_MIN_R20_DIRECT` | `query-planning.md` PLAN-2（TASK-112） | `(0.0, 1.0]` |
| `QUERY_PLANNING_RECALL_MIN_R20_DIRECT_LARGE` | `query-planning.md` PLAN-3 → `search.md` SEARCH-2 のスケール条件付き基準（TASK-113） | `(0.0, 1.0]` |
| `QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT_DEGRADED` | spec に対応値なし（本リポ独自の劣化展開シナリオ用回帰基準。`docs/design/query-planning-recall-regression.md` 参照） | `[0.0, 1.0]` |

`DEGRADED` を含む全 8 variables が揃わない限り `recall-regression` job は
strict モード（`*_REQUIRE_THRESHOLDS=1`）により fail-closed で red のままとなる
（`crates/engine/tests/query_planning_recall.rs::resolve_gate_threshold_with` は
strict モード時、`DEGRADED` を含め未設定の変数を検出した時点で `panic!` する）。
そのため **オーナーは `DEGRADED` の採用可否によらず、strict モードの必須条件
として全 8 variables の値を確定・設定する**（下記「設定手順」参照）。`DEGRADED` の
副検査を他 7 variables の回帰検知から独立させたい場合（別 job・非 strict 経路への
分離等）は本 ADR のスコープ外とし、別 Issue で扱う。`RERANK_RECALL_MIN_R20_
IMPROVEMENT` は SEARCH-7 改訂（2026-08-31・fandhe-db-spec#8）で判定から除外
された（`recall.yml` は不読・`rerank_recall.rs` は同名変数を参照しない）ため
この一覧・strict モードの必須条件からは対象外であり、variable も作らない（廃止）。
旧 secret は他の旧 secrets と同じく、variables での動作確認後に削除する（未読のため
残っていても red 化はしない）。

## 意図的に据え置く事項

- **`PRECISION_EVAL_MIN_TOP1_ACC` / `PRECISION_EVAL_MIN_MRR10` /
  `PRECISION_EVAL_MAX_FALSE_RETURN`（TASK-163・SEARCH-10）は設定しない**。
  spec（SEARCH-10）は目標値未確定の間はこれらを必達基準に含めない方針であり、
  確定はユーザー確認を要するとしている。`docs/design/precision-eval-regression.md`・
  README も同じ申し送りを持つ。仮置き値を週次 strict ゲートへ入れることは
  spec の申し送りと矛盾するため、
  安全側（設定しない・`recall.yml` へ未接続のまま）に倒す。
- **TASK-116（ティア別レイテンシ・PLAN-4/6/7）は対象外**。常駐 Ollama が必要で
  GitHub ホステッド runner に CI 経路が無く、repo variables／secrets でもない
  （`BENCH_TIER_*` は `make bench-tier` の実行時 env）。
  `docs/design/tier-latency-acceptance.md` の目標値確定はオーナーが承認済み計測環境で実施する。
- **`BENCH_CORE6` / `BENCH_CORE16` の opt-in フラグは有効化しない**。GitHub
  ホステッド runner に GPU が無く、有効化すると必ず `pass=false` で red になる。
  下限値の 2 variables（`BENCH_CORE6_MIN_IMPROVEMENT_PCT` / `BENCH_CORE16_MIN_IMPROVEMENT_PCT`）
  は opt-in しない限り読まれないため、先行設定するかは管理者判断に委ねる。
- **`bench-c1` の Conditional Go 条件7 判定（`BENCH_DEDICATED_ENV=1`）は有効化
  しない**。GitHub ホステッド runner は専有環境の自己申告に該当せず、
  `docs/design/c1-p95-dedicated-env-reverification.md` の既定方針どおり運用者が
  専有環境で直接実行する。

## 設定手順（リポジトリ管理者作業）

値は公開可のため、`gh variable set` の `--body` で直接渡してよい。1 variable ずつ
次を実行する（`NAME` を対象の variable 名、`<値>` を spec の該当ビヘイビア ID の値に
置き換える）。

```bash
# Environment bench-gate variables（bench.yml）: --env bench-gate を付ける
gh variable set NAME --env bench-gate --body "<値>"

# Environment recall-gate variables（recall.yml）: --env recall-gate を付ける
# DEGRADED を含む全 8 variables を、DEGRADED の採用可否によらず設定する
gh variable set NAME --env recall-gate --body "<値>"

gh variable list --env bench-gate
gh variable list --env recall-gate
```

同名の repo レベル variable は置かない（Environment 側が未設定のとき repo レベルの値へ
フォールバックし、fail-closed が崩れるため）。

対象の variable 名（environment `bench-gate` variables）:

- `BENCH_MAX_P95_MS`
- `BENCH_MIN_RECALL`
- `BENCH_MAX_CONTRAST_RATIO`
- `BENCH_BATCH_MAX_DEGRADATION_PCT`
- `BENCH_SQL_C1_MAX_P95_MS`
- `BENCH_SQL_C1_MIN_RECALL`
- `BENCH_CORE6_MIN_IMPROVEMENT_PCT`（任意）
- `BENCH_CORE16_MIN_IMPROVEMENT_PCT`（任意）

対象の variable 名（environment `recall-gate` variables）:

- `HYBRID_RECALL_MIN_R20_SMALL`
- `HYBRID_RECALL_MIN_R20_LARGE`
- `HYBRID_RECALL_MIN_R100_LARGE`
- `RERANK_RECALL_MIN_R20_LARGE`
- `QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT`
- `QUERY_PLANNING_RECALL_MIN_R20_DIRECT`
- `QUERY_PLANNING_RECALL_MIN_R20_DIRECT_LARGE`
- `QUERY_PLANNING_RECALL_MIN_INTENT_IMPROVEMENT_DEGRADED`（strict モードの必須条件として設定する）

Environment `bench-gate`／`recall-gate` の旧 secrets（上記 16 件と
`RERANK_RECALL_MIN_R20_IMPROVEMENT` の計 17 件）は、variables での `workflow_dispatch`
疎通確認の後に、オーナー承認を得て `gh secret delete NAME --env <env>` で削除し、
二重管理・古い値の混在を避ける。repo レベルに同名の secrets・variables を置いていた
場合も同様に削除する。

設定後は必ず以下を確認する:

1. `gh api repos/Fandhe-AI/fandhe-db/environments/bench-gate/deployment-branch-policies`
   / `gh api repos/Fandhe-AI/fandhe-db/environments/recall-gate/deployment-branch-policies`
   で branch policy が `main` のみに制限されたままであること
   （`hybrid-recall-regression.md` の実行境界設計を参照）
2. `gh workflow run bench.yml --ref main` / `gh workflow run recall.yml --ref main`
   を実行し、`gh run view <id>` で各 job・step が **skip ではなく実行**され、
   strict モード（`*_REQUIRE_THRESHOLDS=1`。recall.yml のみ）で pass したことを
   `pass=`/`pass_*=` 行で確認する。閾値未達（red）の場合は spec 値を変更せず、
   pass/fail の状態を記録する（fail-closed を維持する）。閾値は `env:` ブロック
   として値付きでログに表示される（公開可のため問題ない）。`recall.yml` は 3 つの gate step
   （`Run recall-regression` / `Run rerank-regression` /
   `Run query-planning-regression`）を独立に実行し、job の最終判定は末尾の
   `Evaluate recall gates` step が 3 step の `outcome` を AND 集約して行う
   （Issue #311・`docs/design/recall-gate-independent-evaluation.md`）。
   `Evaluate recall gates` step の `gate=<name> outcome=<...>` 行と最終
   `pass=true|false` 行で、3 ゲートそれぞれの pass/fail を確認し、#301 に記録する
3. 別ブランチ（`main` 以外）から `bench.yml`/`recall.yml` を `workflow_dispatch`
   した場合、`environment: bench-gate`/`environment: recall-gate` を指定した
   job が Environment 保護により実行拒否される（またはスキップされる）ことを
   確認する（codex-review P0 指摘で問題になった経路が塞がれていることの確認）

## 申し送り（本コミットのスコープ外）

- Environment `bench-gate`／`recall-gate` の旧 secrets 17 件の削除（variables での
  疎通確認後・オーナー承認後。上記「設定手順」参照）
- `workflow_dispatch` による strict モード疎通確認と run の記録（main 以外の ref
  からの `workflow_dispatch` が Environment 保護で拒否されることの確認を含む）
- `PRECISION_EVAL_*`（TASK-163・SEARCH-10）目標値確定と `recall.yml` への接続
- TASK-116（PLAN-4/6/7）の `make bench-tier` 実測と ADR の Accepted 化
- `BENCH_CORE6` / `BENCH_CORE16` の GPU 搭載ホストでの opt-in 有効化
- `bench-c1`（TASK-83 条件7）の専有環境での最終判定
- Issue #311（`recall.yml` の 3 ゲート独立評価・AND 集約）のマージ後
  `workflow_dispatch` 疎通確認と、3 ゲートそれぞれの pass/fail の #301 への記録
  （`docs/design/recall-gate-independent-evaluation.md` 参照）
