//! Statics initialized on first use, which a browser's main thread can read while a worker
//! initializes them.
//!
//! std's `OnceLock` and `LazyLock` make every other thread wait for the one that initializes
//! them, and a browser's main thread may not wait: `Atomics.wait` traps there, and the page stops.
//! In a browser, these compute the value on every thread that finds it missing, keep the first
//! one stored and drop the others, so nobody waits. Use them for values that are cheap to compute
//! and the same on every thread, such as paths. Natively, they are std's.

#[cfg(not(target_family = "wasm"))]
pub use std::sync::{LazyLock, OnceLock};

#[cfg(target_family = "wasm")]
pub use web::{LazyLock, OnceLock};

#[cfg(target_family = "wasm")]
mod web {
    use std::ops::Deref;

    use once_cell::race::OnceBox;

    pub struct OnceLock<T>(OnceBox<T>);

    impl<T> OnceLock<T> {
        pub const fn new() -> Self {
            Self(OnceBox::new())
        }

        pub fn get(&self) -> Option<&T> {
            self.0.get()
        }

        /// Computes the value if it is missing, even when another thread is computing it too:
        /// the first value stored wins.
        pub fn get_or_init(&self, init: impl FnOnce() -> T) -> &T {
            self.0.get_or_init(|| Box::new(init()))
        }

        pub fn set(&self, value: T) -> Result<(), T> {
            self.0.set(Box::new(value)).map_err(|value| *value)
        }
    }

    impl<T> Default for OnceLock<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Unlike std's, its initializer may run once per thread that finds the value missing.
    pub struct LazyLock<T, F = fn() -> T> {
        cell: OnceBox<T>,
        init: F,
    }

    impl<T, F: Fn() -> T> LazyLock<T, F> {
        pub const fn new(init: F) -> Self {
            Self {
                cell: OnceBox::new(),
                init,
            }
        }
    }

    impl<T, F: Fn() -> T> Deref for LazyLock<T, F> {
        type Target = T;

        fn deref(&self) -> &T {
            self.cell.get_or_init(|| Box::new((self.init)()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LazyLock, OnceLock};

    #[test]
    fn the_first_value_stays() {
        let cell = OnceLock::new();
        assert_eq!(cell.get(), None);
        assert_eq!(cell.get_or_init(|| 1), &1);
        assert_eq!(cell.get_or_init(|| 2), &1);
        assert_eq!(cell.set(3), Err(3));
        assert_eq!(cell.get(), Some(&1));

        static LAZY: LazyLock<String> = LazyLock::new(|| "lazy".to_string());
        assert_eq!(LAZY.as_str(), "lazy");
    }
}
