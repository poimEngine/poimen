//! Scheduling contracts for finite work. Policies receive only headroom,
//! never a command, input path, cancellation handle or process handle.
use crate::ResourceGovernor;
pub use poimen_domain::validation::{ValidationLimits, ValidationMode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Remaining bytes after commitments. Use host availability as the cgroup
/// value when there is no tighter ancestor limit. Unknown stays unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ValidationHeadroom {
    pub host_bytes: Option<u64>,
    pub ancestor_bytes: Option<u64>,
    pub budget_bytes: Option<u64>,
}

impl ValidationHeadroom {
    pub fn usable_bytes(self) -> Option<u64> {
        Some(
            self.host_bytes?
                .min(self.ancestor_bytes?)
                .min(self.budget_bytes?),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationProfile {
    Strict,
    Balanced,
    Explicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationReason {
    Explicit,
    Strict,
    CommunityFallback,
    UnknownHeadroom,
    InsufficientHeadroom,
    SufficientHeadroom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidationPlan {
    pub limits: ValidationLimits,
    pub profile: ValidationProfile,
    pub reason: ValidationReason,
}

impl ValidationPlan {
    pub fn strict(reason: ValidationReason) -> Self {
        Self {
            limits: ValidationLimits::STRICT,
            profile: ValidationProfile::Strict,
            reason,
        }
    }
}

/// A policy is consulted only for adaptive jobs. An explicit operator choice
/// cannot be silently reduced or raised by an external implementation.
pub fn plan_validation(
    governor: &dyn ResourceGovernor,
    mode: ValidationMode,
    memory: ValidationHeadroom,
) -> ValidationPlan {
    match mode {
        ValidationMode::Strict => ValidationPlan::strict(ValidationReason::Strict),
        ValidationMode::Adaptive => governor.adaptive_validation(memory),
        ValidationMode::Explicit(limits) => ValidationPlan {
            limits,
            profile: ValidationProfile::Explicit,
            reason: ValidationReason::Explicit,
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationQueueReason {
    AtCapacity,
    Exclusive,
    Memory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationStop {
    Cancelled,
    Deadline,
    InputChanged,
}

/// Opaque identity calculated by the execution owner from the selected inputs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ValidationInput(pub [u8; 32]);

/// Clone the same job when it waits. Its original deadline, input fingerprint
/// and cancellation signal survive retries. Commands stay in the execution layer.
#[derive(Clone)]
pub struct ValidationJob {
    mode: ValidationMode,
    exclusive: bool,
    input: ValidationInput,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

impl ValidationJob {
    pub fn new(
        mode: ValidationMode,
        exclusive: bool,
        input: ValidationInput,
        deadline: Instant,
    ) -> Self {
        Self {
            mode,
            exclusive,
            input,
            deadline,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn mode(&self) -> ValidationMode {
        self.mode
    }
    pub fn exclusive(&self) -> bool {
        self.exclusive
    }
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub fn input(&self) -> ValidationInput {
        self.input
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn check(&self, now: Instant, input: ValidationInput) -> Result<(), ValidationStop> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(ValidationStop::Cancelled)
        } else if now >= self.deadline {
            Err(ValidationStop::Deadline)
        } else if input != self.input {
            Err(ValidationStop::InputChanged)
        } else {
            Ok(())
        }
    }

    /// Check all active limits, including a stricter job that started earlier.
    /// This is a pure decision. The caller must hold the shared permit lock
    /// until it has installed the new claim.
    pub fn queue_reason(
        &self,
        plan: &ValidationPlan,
        active: &[(ValidationLimits, bool)],
    ) -> Option<ValidationQueueReason> {
        if !active.is_empty() && (self.exclusive || active.iter().any(|(_, exclusive)| *exclusive))
        {
            return Some(ValidationQueueReason::Exclusive);
        }
        let limit = active
            .iter()
            .fold(plan.limits.max_concurrent, |limit, (limits, _)| {
                limit.min(limits.max_concurrent)
            });
        (active.len() >= usize::from(limit.get())).then_some(ValidationQueueReason::AtCapacity)
    }
}

/// Persistent services stay on the ordinary session-admission path.
#[derive(Clone)]
pub enum ScheduledWork {
    Service,
    Validation(ValidationJob),
}

impl ScheduledWork {
    pub fn validation(&self) -> Option<&ValidationJob> {
        match self {
            Self::Service => None,
            Self::Validation(job) => Some(job),
        }
    }
}
