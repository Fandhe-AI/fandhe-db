//! セッションの設定（`SHOW`・`SET`・`RESET`・`current_setting`・`set_config`）と接続情報を返す関数
//! （SQL-43。Issue #4528・#4529）。
//!
//! - 公開する設定の一覧は [`SETTINGS`] だけ（許可リスト）。一覧に無いキーは、禁止キーと未知のキーを
//!   区別せず固定文言で拒否する。
//! - 読み取り関数（`version`・`current_database`・`current_setting`・`pg_is_in_recovery`）は
//!   [`SessionInfoScope`] がある文脈（`FROM` なし `SELECT` の実行と Describe）だけで束縛できる。
//!   無い文脈は `0A000`（fail-closed）。
//! - `set_config` は単独項目の専用形だけを最上位の実行入口が解釈し、それ以外は束縛段の `42601` に落ちる。

use std::rc::Rc;

use crate::notice::MinMessages;
use crate::sql::allowlist::{SqlSurfaceError, ValidatedConstSelect};
use crate::sql::transaction::TxnAccessMode;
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

/// `SHOW`・`current_setting` で公開する設定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKey {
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
    StandardConformingStrings,
    TransactionReadOnly,
    DefaultTransactionReadOnly,
    IntervalStyle,
    ClientMinMessages,
    ExtraFloatDigits,
    ApplicationName,
}

impl SettingKey {
    /// 正規の綴り（`SHOW` の結果列名）。
    pub fn name(self) -> &'static str {
        SETTINGS
            .iter()
            .find(|(_, k)| *k == self)
            .map_or("", |(n, _)| *n)
    }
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
    (
        "standard_conforming_strings",
        SettingKey::StandardConformingStrings,
    ),
    ("transaction_read_only", SettingKey::TransactionReadOnly),
    (
        "default_transaction_read_only",
        SettingKey::DefaultTransactionReadOnly,
    ),
    ("IntervalStyle", SettingKey::IntervalStyle),
    ("client_min_messages", SettingKey::ClientMinMessages),
    ("extra_float_digits", SettingKey::ExtraFloatDigits),
    ("application_name", SettingKey::ApplicationName),
];

/// 名前（ASCII の大小無視・完全一致）から公開キーを引く。
pub(crate) fn lookup(name: &str) -> Option<SettingKey> {
    SETTINGS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, k)| *k)
}

/// 汎用の `SET`・`RESET` で変更できるキーか。認証・テナント・ロール・RLS に関わる設定は含めない。
pub(crate) fn general_settable(key: SettingKey) -> bool {
    matches!(
        key,
        SettingKey::StandardConformingStrings
            | SettingKey::IntervalStyle
            | SettingKey::ClientMinMessages
            | SettingKey::ExtraFloatDigits
            | SettingKey::ApplicationName
    )
}

/// `set_config` で変更できるキーか（汎用の `SET` の対象に `TimeZone` を足したもの）。
fn settable(key: SettingKey) -> bool {
    key == SettingKey::TimeZone || general_settable(key)
}

/// `extra_float_digits` の既定値。
const DEFAULT_EXTRA_FLOAT_DIGITS: u8 = 1;
/// `application_name` の保存長の上限（バイト。PostgreSQL の識別子の上限と同じ）。
const MAX_APPLICATION_NAME_BYTES: usize = 63;

/// 汎用の `SET` で変えられる値の写し。`None` は既定値（`application_name` は起動パラメータの値）。受理値が 1 つだけの設定
/// （`IntervalStyle`・`standard_conforming_strings`）は状態を持たない。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GeneralSettings {
    pub(crate) client_min_messages: MinMessages,
    extra_float_digits: Option<u8>,
    application_name: Option<String>,
}

impl GeneralSettings {
    pub(crate) fn extra_float_digits(&self) -> u8 {
        self.extra_float_digits
            .unwrap_or(DEFAULT_EXTRA_FLOAT_DIGITS)
    }

    /// `SET` した値。`None` は未設定（起動パラメータの値が有効）。
    pub(crate) fn application_name(&self) -> Option<&str> {
        self.application_name.as_deref()
    }

    /// 値を検証して適用する（`None` は既定値）。失敗時は何も変えない。
    ///
    /// PostgreSQL では有効だが対応できない値は `0A000`、それ以外の不正値は `22023`。
    /// 汎用の `SET` の対象外のキーは `42601`。いずれの文言にも入力値を載せない。
    pub(crate) fn apply(
        &mut self,
        key: SettingKey,
        value: Option<&str>,
    ) -> Result<(), SqlSurfaceError> {
        let invalid = |detail: &'static str| SqlSurfaceError::InvalidParameterValue { detail };
        let unsupported = || SqlSurfaceError::FeatureNotSupported {
            detail: format!("this value of {} is not supported", key.name()),
        };
        match key {
            SettingKey::IntervalStyle => match value.map(str::to_ascii_lowercase).as_deref() {
                None | Some("postgres") => {}
                Some("postgres_verbose" | "sql_standard" | "iso_8601") => return Err(unsupported()),
                Some(_) => return Err(invalid("invalid value for parameter \"IntervalStyle\"")),
            },
            SettingKey::StandardConformingStrings => {
                if let Some(v) = value {
                    // PostgreSQL の設定値の真偽は前後の空白を許さない。
                    let parsed = (v.trim() == v)
                        .then(|| crate::sql::params::parse_pg_bool(v))
                        .flatten();
                    match parsed {
                        Some(true) => {}
                        Some(false) => return Err(unsupported()),
                        None => return Err(invalid(
                            "parameter \"standard_conforming_strings\" requires a Boolean value",
                        )),
                    }
                }
            }
            SettingKey::ClientMinMessages => {
                self.client_min_messages = match value.map(str::to_ascii_lowercase).as_deref() {
                    None | Some("notice") => MinMessages::Notice,
                    Some("warning") => MinMessages::Warning,
                    Some("error") => MinMessages::Error,
                    Some(
                        "debug5" | "debug4" | "debug3" | "debug2" | "debug1" | "debug" | "log"
                        | "info",
                    ) => return Err(unsupported()),
                    Some(_) => {
                        return Err(invalid(
                            "invalid value for parameter \"client_min_messages\"",
                        ))
                    }
                };
            }
            SettingKey::ExtraFloatDigits => {
                self.extra_float_digits = match value {
                    None => None,
                    Some(v) => match v.trim().parse::<i64>() {
                        Ok(n @ 1..=3) => u8::try_from(n).ok(),
                        Ok(-15..=0) => return Err(unsupported()),
                        _ => {
                            return Err(invalid(
                                "invalid value for parameter \"extra_float_digits\"",
                            ))
                        }
                    },
                };
            }
            SettingKey::ApplicationName => {
                self.application_name = value.map(clean_application_name);
            }
            _ => return Err(SqlSurfaceError::unsupported("unsupported SET variable")),
        }
        Ok(())
    }
}

/// `SET`・`set_config`・起動パラメータ（`SessionState::apply_startup_application_name`）が共有する。
/// PostgreSQL 17 と同じ順で正規化する: 63 バイトで文字境界に切り詰めてから、印字可能 ASCII 以外の
/// バイトを `\xNN` にする。
pub(crate) fn clean_application_name(value: &str) -> String {
    let mut end = value.len().min(MAX_APPLICATION_NAME_BYTES);
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let mut out = String::new();
    for b in value.bytes().take(end) {
        if (b' '..=b'~').contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

/// `transaction_read_only` の値。`txn_mode` は実行中の Tx のモード、`default_mode` はセッションの既定。
/// Tx の外の文は `storage::read_only_scope` の値を先に見て、区間の外だけ `default_mode` を使う。
pub(crate) fn transaction_read_only(
    is_replica: bool,
    txn_mode: Option<TxnAccessMode>,
    default_mode: Option<TxnAccessMode>,
) -> bool {
    is_replica
        || match txn_mode {
            Some(mode) => mode == TxnAccessMode::ReadOnly,
            None => crate::storage::read_only_scope::current()
                .unwrap_or(default_mode == Some(TxnAccessMode::ReadOnly)),
        }
}

/// 1 文の間だけ有効な、読み取り関数が返す値の写し。
#[derive(Debug)]
pub(crate) struct SessionInfo {
    pub(crate) database: String,
    pub(crate) settings: Vec<(SettingKey, String)>,
    pub(crate) in_recovery: bool,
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

/// 読み取り関数の名前か（小文字化済みの名前）。
pub(crate) fn is_session_info_fn_name(lower: &str) -> bool {
    matches!(
        lower,
        "version" | "current_database" | "current_setting" | "pg_is_in_recovery"
    )
}

pub(crate) fn unsupported_here() -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: "session information functions are only supported in a SELECT without FROM"
            .to_string(),
    }
}

/// `version()`・`current_database()`・`current_setting(<文字列|NULL>)`・`pg_is_in_recovery()` を
/// 束縛時の定数へ解決する。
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
        // 真偽の定数は `NULL IS [NOT] DISTINCT FROM NULL` で表す。
        "pg_is_in_recovery" => Ok((
            BoundExpr::IsDistinctFrom {
                negated: info.in_recovery,
                lhs: Box::new(BoundExpr::Null),
                rhs: Box::new(BoundExpr::Null),
            },
            ExprType::Bool,
        )),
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

/// `set_config` の専用形（投影が 3 引数の呼び出し 1 項目だけで、他の句も評価だけする式キーも無い）。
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
        // 専用形は束縛段を通らないので、式キーを持つ文は通常の束縛へ回して拒否する（fail-closed）。
        || !validated.hidden_keys.is_empty()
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

/// 専用形の引数を検査し、対象のキーと適用する値（`None` は既定へ戻す）を返す。
///
/// 判定順は、キー（`42601`。他の引数より先）→ 引数の形（`42601`）→ `is_local`（真は `0A000`。
/// セッション設定へ格下げしない）。値の妥当性は呼び出し元が通す `SET` の実行腕が検査する。
pub(crate) fn check_set_config(
    form: &SetConfigForm<'_>,
) -> Result<(SettingKey, Option<String>), SqlSurfaceError> {
    // 束縛段の拒否と同じ文言（専用形かどうかを応答で区別させない）。
    let rejected = || SqlSurfaceError::unsupported("set_config is not supported");
    let key = match form.key {
        Expr::String(k) => lookup(k).filter(|k| settable(*k)).ok_or_else(rejected)?,
        _ => return Err(rejected()),
    };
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
    Ok((key, value))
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
    fn settable_keys_are_an_explicit_list() {
        let general = [
            "standard_conforming_strings",
            "IntervalStyle",
            "client_min_messages",
            "extra_float_digits",
            "application_name",
        ];
        for (name, key) in SETTINGS {
            assert_eq!(general_settable(*key), general.contains(name), "{name}");
            assert_eq!(
                settable(*key),
                *name == "TimeZone" || general.contains(name),
                "{name}"
            );
            assert_eq!(key.name(), *name);
        }
    }

    #[test]
    fn application_name_is_truncated_then_escaped() {
        assert_eq!(clean_application_name("a b~\t\u{7f}"), "a b~\\x09\\x7f");
        assert_eq!(
            clean_application_name(&format!("{}é", "a".repeat(62))),
            "a".repeat(62)
        );
        assert_eq!(
            clean_application_name(&"é".repeat(40)),
            "\\xc3\\xa9".repeat(31)
        );
    }

    /// tracked: #3562
    #[test]
    fn rejected_values_leave_the_settings_unchanged() {
        use SettingKey::*;
        let mut s = GeneralSettings::default();
        for (key, value, code) in [
            (IntervalStyle, "iso_8601", "0A000"),
            (IntervalStyle, "bogus", "22023"),
            (IntervalStyle, " postgres", "22023"),
            (StandardConformingStrings, "off", "0A000"),
            (StandardConformingStrings, "o", "22023"),
            (StandardConformingStrings, " on ", "22023"),
            (ClientMinMessages, "info", "0A000"),
            (ClientMinMessages, "debug", "0A000"),
            (ClientMinMessages, "fatal", "22023"),
            (ExtraFloatDigits, "0", "0A000"),
            (ExtraFloatDigits, "-15", "0A000"),
            (ExtraFloatDigits, "4", "22023"),
            (ExtraFloatDigits, "-16", "22023"),
            (ExtraFloatDigits, "", "22023"),
            (TransactionReadOnly, "on", "42601"),
        ] {
            let err = s.apply(key, Some(value)).expect_err(value);
            assert_eq!(err.wire_code(), code, "{key:?} {value}");
        }
        assert_eq!(s, GeneralSettings::default());
    }

    #[test]
    fn standard_conforming_strings_on_matches_the_lexer() {
        use crate::sql::lexer::{tokenize, Token};
        assert_eq!(
            tokenize("'a\\nb'").expect("tokenize"),
            vec![Token::StringLiteral("a\\nb".to_string())]
        );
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
            in_recovery: false,
        });
        {
            let _mask = SessionInfoScope::mask();
            assert!(bind_session_info_fn("version", &[]).is_err());
        }
        assert!(bind_session_info_fn("version", &[]).is_ok());
    }
}
