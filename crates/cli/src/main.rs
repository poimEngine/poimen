fn main() -> std::process::ExitCode {
    poimen_cli::main_with_governor(Box::<poimen_sdk::CommunityGovernor>::default())
}
