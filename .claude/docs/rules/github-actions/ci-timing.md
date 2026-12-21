# CI の所要時間の計測方法と棚卸し結果

[github-actions](../../../rules/github-actions.md)「計測方法」から移した参照データ。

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
