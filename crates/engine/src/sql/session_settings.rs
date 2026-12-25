//! セッションの設定と接続情報を返す関数（`version`・`current_database`・`current_setting`・
//! `set_config`。SQL-43・Issue #4528）。
//!
//! - 公開する設定の一覧は [`SETTINGS`] だけ（許可リスト）。一覧に無いキーは、禁止キーと未知のキーを
//!   区別せず固定文言で拒否する。
//! - 読み取り 3 関数は [`SessionInfoScope`] がある文脈（`FROM` なし `SELECT` の実行と Describe）だけで
//!   束縛できる。無い文脈は `0A000`（fail-closed）。
//! - `set_config` は単独項目の専用形だけを最上位の実行入口が解釈し、それ以外は束縛段の `42601` に落ちる。

use std::rc::Rc;

use crate::sql::allowlist::{SqlSurfaceError, ValidatedConstSelect};
use crate::sql::udf_call::{BoundExpr, Expr, ExprType};

/// `server_version` の公告値（起動時の ParameterStatus と共通）。
pub const SERVER_VERSION: &str = "14.0";
/// `server_version_num` の値（[`SERVER_VERSION`] に対応）。
pub const SERVER_VERSION_NUM: &str = "140000";
/// `client_encoding` の値。
pub const CLIENT_ENCODING: &str = "UTF8";
/// 接続がデータベース名を指定しないか、指定が識別子の規則に合わないときの `current_database()`。
pub const DEFAULT_DATABASE_NAME: &str = "fandhe_db";
/// `version()` の固定値。クレートの版・ホスト・ビルド情報は載せない。
const VERSION_TEXT: &str = "PostgreSQL 14.0 (fandhe-db)";

/// `current_setting` で公開する設定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingKey {
    ServerVersion,
    ServerVersionNum,
    ClientEncoding,
    TimeZone,
    SearchPath,
    StatementTimeout,
    RowSecurity,
    HnswEfSearch,
    HnswIterativeScan,
    HnswMaxScanTuples,
}

/// 公開する設定の名前とキー。
pub(crate) const SETTINGS: &[(&str, SettingKey)] = &[
    ("server_version", SettingKey::ServerVersion),
    ("server_version_num", SettingKey::ServerVersionNum),
    ("client_encoding", SettingKey::ClientEncoding),
    ("TimeZone", SettingKey::TimeZone),
    ("search_path", SettingKey::SearchPath),
    ("statement_timeout", SettingKey::StatementTimeout),
    ("row_security", SettingKey::RowSecurity),
    ("hnsw.ef_search", SettingKey::HnswEfSearch),
    ("hnsw.iterative_scan", SettingKey::HnswIterativeScan),
    ("hnsw.max_scan_tuples", SettingKey::HnswMaxScanTuples),
];

/// 名前（ASCII の大小無視・完全一致）から公開キーを引く。
fn lookup(name: &str) -> Option<SettingKey> {
    SETTINGS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, k)| *k)
}

/// `set_config` で変更できるキーか。認証・テナント・ロール・RLS に関わる設定は含めない。
fn settable(key: SettingKey) -> bool {
    matches!(key, SettingKey::TimeZone)
}

/// 1 文の間だけ有効な、読み取り 3 関数が返す値の写し。
#[derive(Debug)]
pub(crate) struct SessionInfo {
    pub(crate) database: String,
    pub(crate) settings: Vec<(SettingKey, String)>,
}

thread_local! {
    static SESSION_INFO: std::cell::RefCell<Option<Rc<SessionInfo>>> =
        const { std::cell::RefCell::new(None) };
}

/// [`SessionInfo`] を現スレッドの束縛へ渡す RAII ガード。drop で直前の値へ戻す。
pub(crate) struct SessionInfoScope {
    prev: Option<Rc<SessionInfo>>,
}

impl SessionInfoScope {
    pub(crate) fn enter(info: SessionInfo) -> Self {
        let prev = SESSION_INFO.with(|c| c.replace(Some(Rc::new(info))));
        SessionInfoScope { prev }
    }

    /// 外側の文の値を隠す（ルーチン本体の中の文へ漏らさない）。
    pub(crate) fn mask() -> Self {
        let prev = SESSION_INFO.with(|c| c.replace(None));
        SessionInfoScope { prev }
    }
}

impl Drop for SessionInfoScope {
    fn drop(&mut self) {
        let prev = self.prev.take();
        SESSION_INFO.with(|c| c.replace(prev));
    }
}

/// 読み取り 3 関数の名前か（小文字化済みの名前）。
pub(crate) fn is_session_info_fn_name(lower: &str) -> bool {
    matches!(lower, "version" | "current_database" | "current_setting")
}

fn unsupported_here() -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: "session information functions are only supported in a SELECT without FROM"
            .to_string(),
    }
}

/// `version()`・`current_database()`・`current_setting(<文字列|NULL>)` を束縛時の定数へ解決する。
///
/// 引数の個数違いは `42883`、一覧に無いキーは `42704`、定数でない引数・2 引数形・スコープの無い
/// 文脈は `0A000`。いずれの文言にも入力値を載せない。
pub(crate) fn bind_session_info_fn(
    lower_name: &str,
    args: &[Expr],
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let arity_ok = match lower_name {
        "current_setting" => matches!(args.len(), 1 | 2),
        _ => args.is_empty(),
    };
    if !arity_ok {
        return Err(SqlSurfaceError::undefined_function(format!(
            "function {lower_name} does not exist with this number of arguments"
        )));
    }
    let info = SESSION_INFO
        .with(|c| c.borrow().clone())
        .ok_or_else(unsupported_here)?;
    let text = |s: &str| (BoundExpr::Text(s.to_string()), ExprType::Text);
    match lower_name {
        "version" => Ok(text(VERSION_TEXT)),
        "current_database" => Ok(text(&info.database)),
        _ => match args {
            [arg] if is_null(arg) => Ok((BoundExpr::Null, ExprType::Text)),
            [Expr::String(name)] => lookup(name)
                .and_then(|key| info.settings.iter().find(|(k, _)| *k == key))
                .map(|(_, v)| text(v))
                .ok_or(SqlSurfaceError::UndefinedSetting),
            _ => Err(SqlSurfaceError::FeatureNotSupported {
                detail: "this form of current_setting is not supported".to_string(),
            }),
        },
    }
}

fn is_null(e: &Expr) -> bool {
    match e {
        Expr::Null => true,
        Expr::Ident(n) => n.eq_ignore_ascii_case("null"),
        _ => false,
    }
}

/// `set_config` の専用形（投影が 3 引数の呼び出し 1 項目だけで、他の句が無い）。
pub(crate) struct SetConfigForm<'a> {
    key: &'a Expr,
    value: &'a Expr,
    is_local: &'a Expr,
    /// 結果列の名前（別名が無ければ `set_config`）。
    pub(crate) column: String,
}

/// 検証済みの `FROM` なし `SELECT` が `set_config` の専用形なら返す。当たらない文は束縛段が拒否する。
pub(crate) fn set_config_form(validated: &ValidatedConstSelect) -> Option<SetConfigForm<'_>> {
    if validated.where_clause().is_some()
        || validated.having().is_some()
        || validated.limit().is_some()
        || validated.offset().is_some()
    {
        return None;
    }
    let [item] = validated.items() else {
        return None;
    };
    if item.aggregate().is_some() {
        return None;
    }
    let Expr::Call { name, args } = item.expr() else {
        return None;
    };
    let [key, value, is_local] = args.as_slice() else {
        return None;
    };
    name.eq_ignore_ascii_case("set_config")
        .then(|| SetConfigForm {
            key,
            value,
            is_local,
            column: item.alias().unwrap_or("set_config").to_string(),
        })
}

/// 専用形の引数を検査し、適用する値（`None` は既定へ戻す）を返す。
///
/// 判定順は、キー（`42601`。他の引数より先）→ 引数の形（`42601`）→ `is_local`（真は `0A000`。
/// セッション設定へ格下げしない）。値の妥当性は呼び出し元が通す `SET` の実行腕が検査する。
pub(crate) fn check_set_config(
    form: &SetConfigForm<'_>,
) -> Result<Option<String>, SqlSurfaceError> {
    // 束縛段の拒否と同じ文言（専用形かどうかを応答で区別させない）。
    let rejected = || SqlSurfaceError::unsupported("set_config is not supported");
    match form.key {
        Expr::String(k) if lookup(k).is_some_and(settable) => {}
        _ => return Err(rejected()),
    }
    let value = match form.value {
        Expr::String(v) => Some(v.clone()),
        v if is_null(v) => None,
        _ => return Err(rejected()),
    };
    let is_local = match form.is_local {
        e if is_null(e) => false,
        Expr::Ident(n) if n.eq_ignore_ascii_case("true") => true,
        Expr::Ident(n) if n.eq_ignore_ascii_case("false") => false,
        Expr::String(s) => crate::sql::params::parse_pg_bool(s).ok_or_else(rejected)?,
        _ => return Err(rejected()),
    };
    if is_local {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "set_config with is_local = true is not supported".to_string(),
        });
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_is_exact_and_ascii_case_insensitive() {
        assert_eq!(lookup("timezone"), Some(SettingKey::TimeZone));
        assert_eq!(lookup("TIMEZONE"), Some(SettingKey::TimeZone));
        for name in [
            "",
            " TimeZone",
            "TimeZone ",
            "role",
            "session_authorization",
            "fandhe_db.tenant",
            "search_mode",
            "restore_generation",
        ] {
            assert_eq!(lookup(name), None, "{name}");
        }
    }

    #[test]
    fn only_time_zone_is_settable() {
        for (name, key) in SETTINGS {
            assert_eq!(settable(*key), *name == "TimeZone", "{name}");
        }
    }

    #[test]
    fn version_text_matches_the_announced_server_version() {
        assert_eq!(
            VERSION_TEXT,
            format!("PostgreSQL {SERVER_VERSION} (fandhe-db)")
        );
    }

    #[test]
    fn mask_hides_the_outer_values_until_dropped() {
        let _outer = SessionInfoScope::enter(SessionInfo {
            database: "d".to_string(),
            settings: Vec::new(),
        });
        {
            let _mask = SessionInfoScope::mask();
            assert!(bind_session_info_fn("version", &[]).is_err());
        }
        assert!(bind_session_info_fn("version", &[]).is_ok());
    }
}
