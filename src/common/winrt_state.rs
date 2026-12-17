use std::sync::atomic::{AtomicU64, Ordering};

// Keep the callback generation and its fields in one CAS word. The low
// 16 bits hold the MTU, followed by the connected bit and 47 generation bits.
const CONNECTED: u64 = 1 << 16;
const NEXT_GENERATION: u64 = 1 << 17;
const GENERATION: u64 = !(NEXT_GENERATION - 1);

pub(crate) struct LinkState(AtomicU64);

impl LinkState {
    pub(crate) fn new(mtu: u16) -> Self {
        Self(AtomicU64::new(u64::from(mtu)))
    }

    pub(crate) fn advance(&self) -> u64 {
        let old = self.0.fetch_add(NEXT_GENERATION, Ordering::AcqRel);
        old.wrapping_add(NEXT_GENERATION) & GENERATION
    }

    pub(crate) fn generation(&self) -> u64 {
        self.0.load(Ordering::Acquire) & GENERATION
    }

    pub(crate) fn connected(&self) -> bool {
        self.0.load(Ordering::Acquire) & CONNECTED != 0
    }

    pub(crate) fn mtu(&self) -> u16 {
        self.0.load(Ordering::Acquire) as u16
    }

    fn update(&self, generation: u64, mask: u64, value: u64) -> bool {
        let mut state = self.0.load(Ordering::Acquire);
        while state & GENERATION == generation {
            let next = (state & !mask) | value;
            match self
                .0
                .compare_exchange_weak(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(current) => state = current,
            }
        }
        false
    }

    pub(crate) fn set_connected(&self, generation: u64, connected: bool) -> bool {
        self.update(generation, CONNECTED, if connected { CONNECTED } else { 0 })
    }

    pub(crate) fn set_mtu(&self, generation: u64, mtu: u16) -> bool {
        self.update(generation, u16::MAX.into(), mtu.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_callbacks_cannot_overwrite_a_reused_link() {
        let link = LinkState::new(23);
        let first = link.advance();
        assert!(link.set_connected(first, true));
        let closing = link.advance();
        assert!(!link.set_connected(first, false));
        assert!(link.set_connected(closing, false));
        let second = link.advance();
        assert_eq!(link.generation(), second);
        assert!(link.set_mtu(second, 247));
        assert!(link.set_connected(second, true));
        assert!(!link.set_connected(first, false));
        assert!(!link.set_mtu(first, 23));
        assert!(link.connected());
        assert_eq!(link.mtu(), 247);
        assert!(link.set_connected(second, false));
        assert!(!link.set_connected(first, true));
        assert!(!link.connected());
    }
}
