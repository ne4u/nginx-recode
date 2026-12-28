//! Keeps a panic from ending the worker process.
//!
//! nginx calls the filters through C, which a panic cannot cross: Rust would
//! abort, and every connection of the worker with it. So whatever can panic
//! runs inside [`guard`], and the caller goes on with the original response.

use core::cell::RefCell;
use core::panic::AssertUnwindSafe;
use std::panic::{catch_unwind, set_hook};

thread_local! {
    /// The last panic of this thread: what and where.
    static LAST: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Notes panics for [`guard`] instead of writing them to stderr, where they
/// would miss nginx's error log.
pub fn install() {
    set_hook(Box::new(|info| {
        LAST.with(|last| *last.borrow_mut() = Some(info.to_string()));
    }));
}

/// Runs `f`, and returns what a panic said if there was one.
///
/// What `f` was changing may be left half done: drop it and do not go on with it.
pub fn guard<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|_| {
        LAST.with(|last| last.borrow_mut().take())
            .unwrap_or_else(|| "unknown panic".to_owned())
            .replace('\n', " ")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_is_returned_with_its_place() {
        install();
        assert_eq!(guard(|| 7), Ok(7));

        let said = guard(|| -> u32 { panic!("bad image {}", 3) }).unwrap_err();
        assert!(said.contains("bad image 3"), "{said}");
        assert!(said.contains("src/guard.rs:"), "{said}");
        assert!(!said.contains('\n'), "{said}");

        assert_eq!(guard(|| 8), Ok(8));
    }
}
