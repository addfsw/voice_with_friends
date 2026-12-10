use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Счётчик сохраняет отключение, даже если оно пришло пока рабочий поток открывал устройство.
#[derive(Default)]
pub(crate) struct ReopenState {
    epoch: AtomicU64,
    closed: AtomicBool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reopen {
    Wait,
    Open(u64),
    Closed,
}

impl ReopenState {
    pub(crate) fn disconnected(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Решение об открытии и закрытие сериализуются мьютексом самого потока AAudio.
    pub(crate) fn next(&self, handled: u64) -> Reopen {
        if self.closed.load(Ordering::SeqCst) {
            return Reopen::Closed;
        }
        let requested = self.epoch.load(Ordering::SeqCst);
        if requested == handled { Reopen::Wait } else { Reopen::Open(requested) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_cancels_pending_reopen() {
        let state = ReopenState::default();
        state.disconnected();
        state.close();
        assert_eq!(state.next(0), Reopen::Closed);
        state.disconnected();
        assert_eq!(state.next(0), Reopen::Closed);
    }

    #[test]
    fn disconnect_during_reopen_is_processed_again() {
        let state = ReopenState::default();
        state.disconnected();
        let Reopen::Open(first) = state.next(0) else { panic!() };
        state.disconnected();
        let Reopen::Open(second) = state.next(first) else { panic!() };
        assert_ne!(first, second);
        assert_eq!(state.next(second), Reopen::Wait);
    }
}
