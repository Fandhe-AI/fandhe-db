# context-budget.md と上流の雛形の違い

`.claude/rules/context-budget.md` が上流の雛形（Fandhe-AI/agent-cli-skills の `skills/init-claude/assets/rules/context-budget.md`）と違い移動先を `.claude/docs/` にしているのは、`.claude/**` が `ci.yml` の `CHANGED_PATHS_SKIP_GLOBS` に入り、ルートの `docs/` は入らず重いジョブが走るため（#4431 で導入し、#4433 の雛形の更新でも残した）。
