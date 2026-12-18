use poimen_cli::CliError;
use std::process::ExitCode;

fn main() -> ExitCode {
    match poimen_cli::run_cli(std::env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Message(msg)) => {
            eprintln!("error: {msg}");
            ExitCode::from(1)
        }
        Err(CliError::JsonRuntime { code, message }) => {
            let err = serde_json::json!({
                "ok": false,
                "error": { "code": code, "message": message },
            });
            eprintln!("{err}");
            ExitCode::from(1)
        }
        Err(CliError::Usage {
            json: true,
            message,
        }) => {
            let err = serde_json::json!({
                "ok": false,
                "error": { "code": "usage_error", "message": message },
            });
            eprintln!("{err}");
            ExitCode::from(2)
        }
        Err(CliError::Usage {
            json: false,
            message,
        }) => {
            eprintln!("usage: {message}");
            ExitCode::from(2)
        }
    }
}
