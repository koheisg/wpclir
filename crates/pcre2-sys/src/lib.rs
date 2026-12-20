#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]

pub use crate::bindings::*;

#[rustfmt::skip]
mod bindings;

// PCRE2_UNSET is a size_t macro that bindgen does not emit.
pub const PCRE2_UNSET: usize = usize::MAX;
