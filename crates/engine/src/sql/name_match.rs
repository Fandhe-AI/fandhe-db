//! 名前の候補から 1 つを選ぶ照合。綴りどおりの名前を優先し、無ければ大小だけ違う候補が 1 つのときだけ選ぶ
//! （規則と、使わない箇所の理由は `docs/design/identifier-case-folding.md` §9）。

/// [`find_name`] の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameMatch<T> {
    /// 綴りどおりの候補か、大小だけ違うただ 1 つの候補。
    Found(T),
    /// 大小を無視しても当たらない。
    Missing,
    /// 綴りどおりの候補が無く、大小だけ違う候補が複数ある。並び順で選ばず、呼び出し側が拒否する。
    Ambiguous,
}

/// `items` から `name` に当たるものを選ぶ。
pub(crate) fn find_name<T>(
    items: impl IntoIterator<Item = T>,
    name_of: impl Fn(&T) -> &str,
    name: &str,
) -> NameMatch<T> {
    let mut variant = None;
    let mut ambiguous = false;
    for item in items {
        let candidate = name_of(&item);
        if candidate == name {
            return NameMatch::Found(item);
        }
        if candidate.eq_ignore_ascii_case(name) {
            if variant.is_some() {
                ambiguous = true;
            } else {
                variant = Some(item);
            }
        }
    }
    match variant {
        _ if ambiguous => NameMatch::Ambiguous,
        Some(item) => NameMatch::Found(item),
        None => NameMatch::Missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(items: &[&'a str], name: &str) -> NameMatch<&'a str> {
        find_name(items.iter().copied(), |s| s, name)
    }

    #[test]
    fn exact_spelling_wins_regardless_of_order() {
        assert_eq!(find(&["Val", "val"], "val"), NameMatch::Found("val"));
        assert_eq!(find(&["Val", "VAL", "val"], "val"), NameMatch::Found("val"));
        assert_eq!(find(&["val", "Val"], "Val"), NameMatch::Found("Val"));
    }

    #[test]
    fn a_case_variant_is_used_only_when_it_is_the_only_one() {
        assert_eq!(find(&["n", "Val"], "val"), NameMatch::Found("Val"));
        assert_eq!(find(&["Val", "val"], "VAL"), NameMatch::Ambiguous);
        assert_eq!(find(&["n"], "val"), NameMatch::Missing);
    }
}
