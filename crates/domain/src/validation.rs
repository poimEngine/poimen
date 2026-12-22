//! Finite validation limits. Only jobs submitted explicitly for validation
//! use these values. They are independent of terminal and service limits.

use std::num::NonZeroU16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ValidationMode {
    #[default]
    Strict,
    Adaptive,
    Explicit(ValidationLimits),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidationLimits {
    pub workers: NonZeroU16,
    pub max_concurrent: NonZeroU16,
}

impl ValidationLimits {
    pub const STRICT: Self = Self {
        workers: NonZeroU16::MIN,
        max_concurrent: NonZeroU16::MIN,
    };

    pub fn new(workers: u16, max_concurrent: u16) -> Option<Self> {
        Some(Self {
            workers: NonZeroU16::new(workers)?,
            max_concurrent: NonZeroU16::new(max_concurrent)?,
        })
    }
}
