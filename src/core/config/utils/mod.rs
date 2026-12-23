pub mod check;
pub mod manager;
pub mod proxy;
pub use check::*;
pub use manager::*;
pub use proxy::*;

#[inline(always)]
#[must_use]
pub fn true_fn() -> bool { true }
