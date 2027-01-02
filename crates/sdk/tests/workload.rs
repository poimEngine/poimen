use poimen_sdk::{AdmissionRequest, CommunityGovernor, ResourceRole, WorkloadClass};

#[test]
fn existing_governors_preserve_role_estimates_and_measured_local_peaks() {
    let base = AdmissionRequest {
        role: ResourceRole::Worker,
        estimated_bytes: 128 << 20,
    };
    for class in [
        WorkloadClass::Unknown,
        WorkloadClass::Pty,
        WorkloadClass::IdleAdapter,
        WorkloadClass::RemoteApiStream,
        WorkloadClass::ToolWorker,
    ] {
        assert_eq!(
            base.clone()
                .for_workload(&CommunityGovernor::default(), class, None),
            base
        );
        let measured =
            base.clone()
                .for_workload(&CommunityGovernor::default(), class, Some(196 << 20));
        assert_eq!(measured.estimated_bytes, 196 << 20);
        assert_eq!(measured.role, base.role);
    }
}
