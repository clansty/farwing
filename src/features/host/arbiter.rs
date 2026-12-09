//! 跨版本被控会话互斥仲裁。
//!
//! 物理机器只有一套屏幕采集、虚拟屏、键鼠注入、音频和剪贴板资源。
//! 国内版与国际版可以同时在线待命，但同一时刻只允许其中一端持有被控连接；
//! 同一版本内允许主桌面与终端并存（重入同一个版）。

use std::sync::{Arc, LazyLock, Mutex};

use crate::account::edition::Edition;

#[derive(Default)]
struct State {
    owner: Option<Edition>,
    leases: usize,
}

static ARBITER: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

pub(crate) struct Guard {
    edition: Edition,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut state = ARBITER.lock().unwrap_or_else(|e| e.into_inner());
        if state.owner == Some(self.edition) {
            state.leases = state.leases.saturating_sub(1);
            if state.leases == 0 {
                state.owner = None;
            }
        }
    }
}

/// 尝试为指定版本获取本机被控占用权；若另一版本正在被控中则返回 `None`。
pub(crate) fn try_acquire(edition: Edition) -> Option<Arc<Guard>> {
    let mut state = ARBITER.lock().unwrap_or_else(|e| e.into_inner());
    match state.owner {
        None => {
            state.owner = Some(edition);
            state.leases = 1;
            Some(Arc::new(Guard { edition }))
        }
        Some(current) if current == edition => {
            state.leases = state.leases.saturating_add(1);
            Some(Arc::new(Guard { edition }))
        }
        Some(_) => None,
    }
}

/// 判断另一版本是否正在占用本机被控资源。
pub(crate) fn busy_for(edition: Edition) -> bool {
    let state = ARBITER.lock().unwrap_or_else(|e| e.into_inner());
    state.owner.is_some_and(|current| current != edition)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arbiter_allows_same_edition_and_blocks_other_until_dropped() {
        // 测试按串行运行；若之前无持有者，则可验证互斥与释放。
        let g1 = try_acquire(Edition::Domestic).expect("first domestic guard");
        let g2 = try_acquire(Edition::Domestic).expect("reentrant domestic guard");
        assert!(busy_for(Edition::International));
        assert!(try_acquire(Edition::International).is_none());

        drop(g1);
        assert!(busy_for(Edition::International));
        assert!(try_acquire(Edition::International).is_none());

        drop(g2);
        assert!(!busy_for(Edition::International));
        let g3 = try_acquire(Edition::International).expect("intl guard after domestic release");
        assert!(busy_for(Edition::Domestic));
        drop(g3);
    }
}
