# fetch_move_main_parity.tsv の「main の結果」列の採取記録

`fetch_move_main_parity.tsv` は `sql::cursor::motion_parity` が読む互換性比較表で、列は
「文・main の結果・本実装の結果」の 3 列。列 1 の改行・タブは `\n`・`\t` に書く。
ヘッダ行は足さない（テストが行数と 3 列の分解を検査するため）。

## 採取コミット

- `4fe153f7c940325fd9962decca99a72b46b6d831`（`FROM`／`IN` を省いた形の受理を入れる前の main。Issue #3598 の merge-base）
- 列 2 の採取元はこのコミットに固定する。生成軸を変えても、新しい行や手書きの行を足しても動かさない。

## 禁止

- 列 2 を、現在のコードの `outcome_of_tokens`、またはこのコミットより後のビルドから作らない。
  区切り語必須の検証が省略形の検出と構文解析の部品を共有しており、将来の回帰が基準列にも写って比較で見逃すため。
- テスト中の「補わない経路の結果 = main 列」の照合は検査であり、列の採取元ではない。

## 採取手順

1. ディスク上の一時ディレクトリ（`/tmp` の tmpfs は避ける）に `git worktree add --detach <dir> 4fe153f7c940325fd9962decca99a72b46b6d831` で作る。`CARGO_TARGET_DIR` は `<dir>` の下に置く。
2. `<dir>/crates/engine/src/sql/cursor.rs` の末尾へ次の一時テストを貼る（コミットしない）。
3. 入力は現在の TSV の列 1（`cut -f1`）。生成軸を変えたときは、現行ツリーで `cases()` を同じエスケープでダンプした一覧を使う。
4. `HARVEST_IN=<入力> HARVEST_OUT=<出力> cargo test -p fandhe-db-engine --lib main_column_harvest -- --ignored` で採取し、出力の列 2 をそのまま使う。列 3 は現行ツリーの `outcome` で求める。
5. 照合: `cut -f1,2 fetch_move_main_parity.tsv | diff - <出力>` の出力が空であること。
6. `git worktree remove --force <dir>` で消す。

列 1 にバックスラッシュをそのまま含む文を足すときは、エスケープの規則をテスト側と採取側で同時に拡張する。

```rust
#[cfg(test)]
mod main_column_harvest {
    use super::*;

    fn lex(sql: &str) -> Result<Vec<Token>, crate::sql::lexer::LexError> {
        if sql.contains('$') {
            crate::sql::lexer::tokenize_with_params(sql)
        } else {
            crate::sql::lexer::tokenize_marked(sql)
        }
    }

    fn outcome_main(sql: &str) -> String {
        let tokens = match lex(sql) {
            Ok(t) => t,
            Err(_) => return "LEXERR".to_string(),
        };
        let limits = crate::result_limits::ResultLimits::default();
        let r = match tokens.first() {
            Some(Token::Ident(h)) if h.eq_ignore_ascii_case("FETCH") => {
                validate_fetch_tokens(&tokens, &limits)
            }
            Some(Token::Ident(h)) if h.eq_ignore_ascii_case("MOVE") => {
                validate_move_tokens(&tokens, &limits)
            }
            _ => return "NOTMOTION".to_string(),
        };
        match r {
            Ok(CursorStatement::Fetch { name, direction })
            | Ok(CursorStatement::Move { name, direction }) => format!("OK {name} {direction:?}"),
            Ok(other) => format!("OTHER {other:?}"),
            Err(e) => format!("ERR {} {}", e.wire_code(), e),
        }
    }

    #[test]
    #[ignore]
    fn harvest() {
        let input = std::fs::read_to_string(std::env::var("HARVEST_IN").unwrap()).unwrap();
        let mut out = String::new();
        for key in input.lines() {
            let sql = key.replace("\\n", "\n").replace("\\t", "\t");
            out.push_str(&format!("{key}\t{}\n", outcome_main(&sql)));
        }
        std::fs::write(std::env::var("HARVEST_OUT").unwrap(), out).unwrap();
    }
}
```

## 照合記録

| 実施日 | Issue | 行数 | 採取コミット | `cut -f1,2` と採取結果の diff |
| ------ | ----- | ---- | ------------ | ----------------------------- |
| 2026-12-11 | #3618 | 3712 | `4fe153f7c940325fd9962decca99a72b46b6d831` | 空（全行一致） |

Issue #3598 でも同じコミットで 3712 行の全行一致を確認している。
