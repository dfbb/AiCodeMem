//! 自定义 AIMD 并发闸门：实际并发由 `limit - in_flight` 判定，与 permit 池解耦。
//! 限流时即使所有请求 in-flight 也能立即减半 limit（裸 Semaphore 的
//! forget_permits 做不到）。RAII `GatePermit` 保证归还，move 进 spawn_blocking
//! 闭包使实际并发严格受 limit 约束（外层 task 取消也不会提前放行）。
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// 并发起点/上限；下限恒为 1。
pub const MAX_CONCURRENCY: usize = 8;

/// permit 结算分类。`Ok` = 网络往返成功（加性增计数）；`Throttled` = 限流/过载
/// （乘性减）；`Other` = 内容错误/panic/未结算（只归还，不动 limit）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    Ok,
    Throttled,
    Other,
}

struct GateState {
    limit: usize,
    in_flight: usize,
    consecutive_ok: usize,
}

pub struct AimdGate {
    inner: Mutex<GateState>,
    notify: Notify,
}

impl AimdGate {
    /// 起始 limit（生产传 `MAX_CONCURRENCY`）。返回 `Arc` 以便 permit 持有。
    pub fn new(start: usize) -> Arc<Self> {
        let start = start.clamp(1, MAX_CONCURRENCY);
        Arc::new(Self {
            inner: Mutex::new(GateState { limit: start, in_flight: 0, consecutive_ok: 0 }),
            notify: Notify::new(),
        })
    }

    pub fn limit(&self) -> usize { self.inner.lock().unwrap().limit }
    pub fn in_flight(&self) -> usize { self.inner.lock().unwrap().in_flight }

    /// 阻塞直到 `in_flight < limit`，占一个名额并返回 RAII permit。
    /// 无丢唤醒：先 `notified().enable()` 注册 waiter，再检查状态。
    pub async fn acquire(self: &Arc<Self>) -> GatePermit {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable(); // 立即注册；此后的 notify_waiters 不会丢
            {
                let mut st = self.inner.lock().unwrap();
                if st.in_flight < st.limit {
                    st.in_flight += 1;
                    return GatePermit {
                        gate: Arc::clone(self),
                        settlement: Mutex::new(Settlement::Other),
                    };
                }
            } // drop lock
            notified.await;
        }
    }

    /// permit 归还时按结算分类更新状态并唤醒等待者。
    fn release(&self, s: Settlement) {
        {
            let mut st = self.inner.lock().unwrap();
            st.in_flight = st.in_flight.saturating_sub(1);
            match s {
                Settlement::Ok => {
                    st.consecutive_ok += 1;
                    if st.consecutive_ok >= st.limit && st.limit < MAX_CONCURRENCY {
                        st.limit += 1;
                        st.consecutive_ok = 0;
                    }
                }
                Settlement::Throttled => {
                    st.consecutive_ok = 0;
                    if st.limit > 1 {
                        st.limit = st.limit.div_ceil(2); // 向上取整，>=1
                    }
                }
                Settlement::Other => { /* 不动 limit / consecutive_ok */ }
            }
        }
        self.notify.notify_waiters();
    }

    // --- 仅测试用：直接操纵状态机，绕过 async acquire ---
    #[cfg(test)]
    fn test_incr_in_flight(&self) {
        self.inner.lock().unwrap().in_flight += 1;
    }
    #[cfg(test)]
    fn test_release(&self, s: Settlement) {
        self.release(s);
    }
}

/// RAII permit。**必须 move 进 spawn_blocking 闭包**，在 `chat()` 结束后调
/// `settle` 再 drop——permit 与真实网络调用同生命周期，杜绝取消导致的超发。
pub struct GatePermit {
    gate: Arc<AimdGate>,
    settlement: Mutex<Settlement>,
}

impl GatePermit {
    /// 设定结算分类（默认 `Other`）。可多次调用，以最后一次为准。
    pub fn settle(&self, s: Settlement) {
        *self.settlement.lock().unwrap() = s;
    }
}

impl Drop for GatePermit {
    fn drop(&mut self) {
        let s = *self.settlement.lock().unwrap();
        self.gate.release(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_halves_limit_even_with_all_permits_in_flight() {
        // 关键用例（spec 第 3 条）：多个 permit 在 in-flight 时降级，limit 立即减半。
        let g = AimdGate::new(8);
        // 手动占满：模拟 8 个 in-flight（不经 acquire 的 await，直接测状态机）。
        for _ in 0..8 { g.test_incr_in_flight(); }
        assert_eq!(g.limit(), 8);
        assert_eq!(g.in_flight(), 8);
        // 一个 in-flight 以 Throttled 结算：limit 8 -> 4，in_flight 8 -> 7。
        g.test_release(Settlement::Throttled);
        assert_eq!(g.limit(), 4, "限流后 limit 立即减半，与可用 permit 无关");
        assert_eq!(g.in_flight(), 7);
    }

    #[test]
    fn additive_increase_after_enough_consecutive_ok() {
        let g = AimdGate::new(8);
        // 先降到 2：两次 throttle（8->4->2）。每次先 incr 再 release。
        g.test_incr_in_flight(); g.test_release(Settlement::Throttled); // 8->4
        g.test_incr_in_flight(); g.test_release(Settlement::Throttled); // 4->2
        assert_eq!(g.limit(), 2);
        // 需要 limit(=2) 次连续 ok 才 +1。
        g.test_incr_in_flight(); g.test_release(Settlement::Ok); // consecutive_ok=1
        assert_eq!(g.limit(), 2);
        g.test_incr_in_flight(); g.test_release(Settlement::Ok); // consecutive_ok=2 -> +1 -> limit=3, reset
        assert_eq!(g.limit(), 3);
    }

    #[test]
    fn other_settlement_does_not_change_limit() {
        let g = AimdGate::new(8);
        g.test_incr_in_flight();
        g.test_release(Settlement::Other);
        assert_eq!(g.limit(), 8);
        assert_eq!(g.in_flight(), 0);
    }

    #[test]
    fn limit_floor_is_one() {
        let g = AimdGate::new(2);
        g.test_incr_in_flight(); g.test_release(Settlement::Throttled); // 2 -> (2+1)/2=1
        assert_eq!(g.limit(), 1);
        g.test_incr_in_flight(); g.test_release(Settlement::Throttled); // 1 -> stays 1
        assert_eq!(g.limit(), 1);
    }

    #[tokio::test]
    async fn acquire_blocks_when_full_and_wakes_on_release() {
        let g = AimdGate::new(1);
        let p1 = g.acquire().await;         // in_flight=1, limit=1 -> full
        assert_eq!(g.in_flight(), 1);
        let g2 = g.clone();
        let waiter = tokio::spawn(async move {
            let _p = g2.acquire().await;    // 应阻塞，直到 p1 释放
            42
        });
        // 让 waiter 先跑到阻塞点。
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "容量满时 acquire 应阻塞");
        drop(p1);                            // 释放 -> notify_waiters
        let v = waiter.await.unwrap();
        assert_eq!(v, 42);
    }

    #[tokio::test]
    async fn permit_drop_settles_and_returns_in_flight() {
        let g = AimdGate::new(8);
        {
            let p = g.acquire().await;
            p.settle(Settlement::Ok);
            assert_eq!(g.in_flight(), 1);
        } // drop -> release
        assert_eq!(g.in_flight(), 0);
    }
}
