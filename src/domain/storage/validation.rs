//! Canonical envelope validity depends on the complete bytes, independently of privacy policy.

use sha2::{Digest, Sha256};
use std::{cell::RefCell, collections::HashSet};

const MAX_ENTRIES: usize = 65536;
thread_local! {
    static VALIDATED: RefCell<HashSet<[u8; 32]>> = RefCell::new(HashSet::new());
    #[cfg(test)]
    static DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn fingerprint(line: &str) -> Option<[u8; 32]> {
    #[cfg(test)]
    if DISABLED.with(std::cell::Cell::get) {
        return None;
    }
    Some(Sha256::digest(line.as_bytes()).into())
}

pub(super) fn contains(key: &[u8; 32]) -> bool {
    VALIDATED.with(|cache| cache.borrow().contains(key))
}

pub(super) fn remember(key: [u8; 32]) {
    VALIDATED.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(key);
    });
}

#[cfg(test)]
pub(super) fn without<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            DISABLED.with(|disabled| disabled.set(self.0));
        }
    }
    let _restore = Restore(DISABLED.with(|disabled| disabled.replace(true)));
    f()
}

#[cfg(test)]
pub(super) fn clear() {
    VALIDATED.with(|cache| cache.borrow_mut().clear());
}
