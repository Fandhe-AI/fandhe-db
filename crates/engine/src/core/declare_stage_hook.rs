//! `DECLARE` の途中へ割り込む試験専用フック（スレッドローカル。本番の表面には出ない）。

use std::cell::RefCell;

/// 割り込める段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeclareStage {
    /// 読み取り Tx を開く前。
    Entered,
    /// 読み取り源の確定後・検証の前。
    ReadSourceOpened,
    /// 検証の直後・ゲートの前。
    Validated,
    /// 再検査の記録の取得後・行の生成の前。
    PremiseCaptured,
}

type Hook = Box<dyn FnMut(DeclareStage)>;

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// 解除用ガード。drop でフックを外す。
pub(crate) struct HookGuard;

impl Drop for HookGuard {
    fn drop(&mut self) {
        HOOK.with(|h| *h.borrow_mut() = None);
    }
}

/// このスレッドのフックを設定する。
pub(crate) fn install(hook: impl FnMut(DeclareStage) + 'static) -> HookGuard {
    HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    HookGuard
}

/// 段に達したことを通知する。フックは呼び出し中だけ取り出し、再入しても二重借用にしない。
pub(crate) fn fire(stage: DeclareStage) {
    let taken = HOOK.with(|h| h.borrow_mut().take());
    if let Some(mut f) = taken {
        f(stage);
        HOOK.with(|h| {
            let mut slot = h.borrow_mut();
            if slot.is_none() {
                *slot = Some(f);
            }
        });
    }
}
