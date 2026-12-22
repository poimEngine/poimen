use poimen_sdk::{
    CommunityGovernor, ScheduledWork, ValidationHeadroom, ValidationInput, ValidationJob,
    ValidationLimits, ValidationMode, ValidationQueueReason, ValidationReason, ValidationStop,
    plan_validation,
};
use std::time::{Duration, Instant};

#[test]
fn services_bypass_slots_and_the_community_default_is_strict() {
    assert!(ScheduledWork::Service.validation().is_none());
    let mut memory = ValidationHeadroom {
        host_bytes: Some(900),
        ancestor_bytes: Some(500),
        budget_bytes: Some(700),
    };
    assert_eq!(memory.usable_bytes(), Some(500));
    memory.host_bytes = None;
    assert_eq!(memory.usable_bytes(), None);
    let fallback = plan_validation(
        &CommunityGovernor::default(),
        ValidationMode::Adaptive,
        memory,
    );
    assert_eq!(fallback.limits, ValidationLimits::STRICT);
    assert_eq!(fallback.reason, ValidationReason::CommunityFallback);
    assert!(ValidationLimits::new(1, 0).is_none());
    assert!(ValidationLimits::new(0, 1).is_none());
}

#[test]
fn retries_keep_input_deadline_and_a_shared_cancellation_signal() {
    let now = Instant::now();
    let deadline = now + Duration::from_secs(5);
    let id = ValidationInput([1; 32]);
    let original = ValidationJob::new(ValidationMode::Adaptive, false, id, deadline);
    let queued = ScheduledWork::Validation(original.clone());
    let waiting = queued.validation().unwrap();
    assert_eq!(waiting.deadline(), deadline);
    assert_eq!(waiting.check(now, id), Ok(()));
    assert_eq!(waiting.check(deadline, id), Err(ValidationStop::Deadline));
    assert_eq!(
        waiting.check(now, ValidationInput([2; 32])),
        Err(ValidationStop::InputChanged)
    );
    original.cancel();
    assert_eq!(waiting.check(now, id), Err(ValidationStop::Cancelled));
}

#[test]
fn exclusivity_is_symmetric_and_active_limits_cannot_be_raised_by_a_new_job() {
    let limits = ValidationLimits::new(3, 2).unwrap();
    let mode = ValidationMode::Explicit(limits);
    let plan = plan_validation(
        &CommunityGovernor::default(),
        mode,
        ValidationHeadroom::default(),
    );
    let job = |exclusive| {
        ValidationJob::new(
            mode,
            exclusive,
            ValidationInput([1; 32]),
            Instant::now() + Duration::from_secs(1),
        )
    };
    assert_eq!(plan.limits, limits);
    assert_eq!(job(false).queue_reason(&plan, &[(limits, false)]), None);
    assert_eq!(
        job(false).queue_reason(&plan, &[(limits, true)]),
        Some(ValidationQueueReason::Exclusive)
    );
    assert_eq!(
        job(true).queue_reason(&plan, &[(limits, false)]),
        Some(ValidationQueueReason::Exclusive)
    );
    assert_eq!(
        job(false).queue_reason(&plan, &[(limits, false); 2]),
        Some(ValidationQueueReason::AtCapacity)
    );
    assert_eq!(
        job(false).queue_reason(&plan, &[(ValidationLimits::STRICT, false)]),
        Some(ValidationQueueReason::AtCapacity)
    );
}
