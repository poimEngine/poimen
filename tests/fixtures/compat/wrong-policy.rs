// A policy built against the wrong byte type must fail at the SDK boundary.
use poimen_sdk::ValidationHeadroom;

fn main() {
    let _ = ValidationHeadroom {
        host_bytes: Some(4096_u32),
        ancestor_bytes: None,
        budget_bytes: None,
    };
}
