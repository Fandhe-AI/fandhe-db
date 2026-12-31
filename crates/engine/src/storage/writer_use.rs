//! 書き込みの占有を取る目的（SQL-40 のポインタ。Issue #4675。一覧: `docs/design/privilege-check-paths.md` の
//! 「占有を取る入口の一覧」節）。
//!
//! 役割: `Storage` の占有の入口が必須の引数で受け取り、占有の直後に、実行中の文の権限を判定し直すかを決める。新しい
//! 呼び出し元は、文の書き込みか、文の権限では動かない処理かを選ばないとコンパイルできない。
//!
//! 契約:
//! - 利用者の文から届きうる処理は [`WriterUse::Statement`] を渡す。迷ったらこちらにする（文の中でなければ何も判定しない）。
//! - [`WriterUse::Internal`] は、文の権限で動かない処理だけが渡す。値を足したら設計記録の表にも足す（試験が突き合わせる）。

/// 列挙と、試験用の全件の並び `ALL` を 1 か所から作る。
macro_rules! enum_with_all {
    ($(#[$meta:meta])* $name:ident { $($(#[$doc:meta])* $variant:ident,)+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum $name {
            $($(#[$doc])* $variant,)+
        }

        #[cfg(test)]
        impl $name {
            pub(crate) const ALL: &'static [Self] = &[$(Self::$variant,)+];
        }
    };
}
pub(crate) use enum_with_all;

/// 占有を取る目的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriterUse {
    /// 文の書き込み（文から呼ばれうる書き込みの API を含む）。文の区間が決めたとおりに判定し直す。
    Statement,
    /// 文の権限で動かない処理。文の区間の中でも判定し直さない。理由は動作を変えず、読み手と一覧の試験へ伝える。
    #[allow(dead_code)]
    Internal(InternalUse),
}

enum_with_all! {
    /// 文の権限で動かない処理の理由。
    InternalUse {
        /// OID の払い出しの先取り。文の書き込みは、この後に自分の占有で判定される。
        OidHeadroom,
        /// DB を開くときの、保存形式の移行と欠けた付帯情報の補充。
        OpenMigration,
        /// 変更ログ・復元・昇格・OID の下限についての、DB ファイルを操作する運用者の処理。
        FileAdmin,
        /// 起動時の、users ファイルとロールの対応の反映。
        RoleSync,
        /// 一時表専用の DB。ほかのセッションからは見えない。
        TempStore,
    }
}
