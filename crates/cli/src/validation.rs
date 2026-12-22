//! A foreground launcher keeps a pipe to a supervisor in the same binary.
//! Closing that pipe cancels either a queue wait or a running process scope.
use crate::CliError;
use poimen_daemon::validation::{Failure, acquire, fingerprint};
use poimen_holder::process_scope::{ProcessScope, ScopeMode};
use poimen_protocol::holder::HolderCleanupCapability;
use poimen_sdk::{
    ResourceGovernor, SessionId, ValidationJob, ValidationLimits, ValidationMode, ValidationStop,
};
use serde_json::json;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

struct Options<'a> {
    inputs: Vec<PathBuf>,
    command: &'a [String],
    timeout: Duration,
    exclusive: bool,
    mode: Option<ValidationMode>,
}

fn options(args: &[String]) -> Option<Options<'_>> {
    let split = args.iter().position(|s| s == "--")?;
    let command = &args[split + 1..];
    if command.first()?.is_empty() {
        return None;
    }
    let mut flags = args[..split].iter();
    let (mut timeout, mut workers, mut concurrent, mut mode) = (None, None, None, None);
    let mut exclusive = false;
    let mut inputs = vec![];
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--input" => inputs.push(PathBuf::from(flags.next()?)),
            "--timeout-ms" if timeout.is_none() => {
                timeout = Some(flags.next()?.parse::<u64>().ok()?)
            }
            "--workers" if workers.is_none() => workers = Some(flags.next()?.parse().ok()?),
            "--max-concurrent" if concurrent.is_none() => {
                concurrent = Some(flags.next()?.parse().ok()?)
            }
            "--exclusive" if !exclusive => exclusive = true,
            "--strict" if mode.is_none() => mode = Some(ValidationMode::Strict),
            "--adaptive" if mode.is_none() => mode = Some(ValidationMode::Adaptive),
            _ => return None,
        }
    }
    if workers.is_some() || concurrent.is_some() {
        if mode.is_some() {
            return None;
        }
        mode = Some(ValidationMode::Explicit(ValidationLimits::new(
            workers?,
            concurrent?,
        )?));
    }
    if inputs.is_empty() || timeout == Some(0) {
        return None;
    }
    Some(Options {
        inputs,
        command,
        timeout: Duration::from_millis(timeout.unwrap_or(600_000)),
        exclusive,
        mode,
    })
}

pub(super) fn launch(args: &[String]) -> Result<(), CliError> {
    options(args).ok_or_else(|| CliError::Usage {
        json: true,
        message: "validate requires --input FILE, compatible limits, a positive timeout and -- CMD"
            .into(),
    })?;
    let failed = || CliError::Message("validation supervisor unavailable".into());
    let mut child = Command::new(std::env::current_exe().map_err(|_| failed())?)
        .arg("__validation-supervisor")
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| failed())?;
    // Take stdin before wait(): Child::wait would otherwise close it.
    let mut control = child.stdin.take().ok_or_else(failed)?;
    if serde_json::to_writer(&mut control, args).is_err() || control.write_all(b"\n").is_err() {
        drop(control);
        let _ = child.wait();
        return Err(failed());
    }
    let status = child.wait().map_err(|_| failed())?;
    drop(control);
    if status.success() {
        Ok(())
    } else {
        Err(CliError::Message("validation did not succeed".into()))
    }
}

fn result(report: serde_json::Value, success: bool) -> ExitCode {
    let _ = writeln!(std::io::stdout().lock(), "{report}");
    if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn outcome(error: Failure) -> &'static str {
    match error {
        Failure::InvalidInput => "invalid_input",
        Failure::UnsafeRuntime => "unsafe_runtime",
        Failure::QueueFull => "queue_full",
        Failure::Stopped(ValidationStop::Cancelled) => "cancelled",
        Failure::Stopped(ValidationStop::Deadline) => "timeout",
        Failure::Stopped(ValidationStop::InputChanged) => "input_changed",
    }
}

pub(super) fn supervise(governor: &dyn ResourceGovernor) -> ExitCode {
    let start = Instant::now();
    let fail = |label: &str| {
        result(
            json!({"outcome":label,"queue_ms":start.elapsed().as_millis(),"workers":0}),
            false,
        )
    };
    let mut request = String::new();
    if std::io::stdin().read_line(&mut request).is_err() {
        return fail("invalid_request");
    }
    let Ok(args) = serde_json::from_str::<Vec<String>>(&request) else {
        return fail("invalid_request");
    };
    let Some(opts) = options(&args) else {
        return fail("invalid_request");
    };
    let Some(end) = start.checked_add(opts.timeout) else {
        return fail("invalid_timeout");
    };
    let Ok(root) = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    ) else {
        return fail("invalid_config");
    };
    let Ok(settings) = poimen_config::load(&root, None, poimen_local::current_uid()) else {
        return fail("invalid_config");
    };
    let mode = opts.mode.unwrap_or(settings.config.validation);
    let Ok(input) = fingerprint(&opts.inputs) else {
        return fail("invalid_input");
    };
    let job = ValidationJob::new(mode, opts.exclusive, input, end);
    let lost = || poimen_local::disconnected(&std::io::stdin()).unwrap_or(true);
    let permit = match acquire(&job, governor, lost) {
        Ok(p) => p,
        Err(e) => return fail(outcome(e)),
    };
    let plan = permit.plan;
    let workers = plan.limits.workers.get();
    let Ok(exe) = std::env::current_exe() else {
        return fail("launch_failed");
    };
    let Ok(mut child) = Command::new(exe)
        .arg("__validation-exec")
        .args(opts.command)
        .env("POIMEN_VALIDATION_WORKERS", workers.to_string())
        .env("CARGO_BUILD_JOBS", workers.to_string())
        .env("RUST_TEST_THREADS", workers.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    else {
        return fail("launch_failed");
    };
    let scope = ProcessScope::attach(
        SessionId::new(u64::from(child.id())),
        child.id(),
        ScopeMode::Auto,
    );
    let cleanup = match scope.capability() {
        HolderCleanupCapability::CgroupV2Delegated => "cgroup_v2_delegated",
        HolderCleanupCapability::ProcessGroupLimited { .. } => "process_group_limited",
    };
    // Only the helper exists at this point. Revalidate *after* waiting and
    // attaching the process scope, immediately before releasing user code.
    let mut barrier = child.stdin.take().unwrap();
    let mut code = None;
    let mut status = if lost() {
        "cancelled"
    } else if fingerprint(&opts.inputs).ok() != Some(input) {
        "input_changed"
    } else if Instant::now() >= end {
        "timeout"
    } else if barrier.write_all(b"G").is_err() {
        "launch_failed"
    } else {
        loop {
            if lost() {
                break "cancelled";
            }
            if Instant::now() >= end {
                break "timeout";
            }
            match child.try_wait() {
                Ok(Some(exit)) => {
                    code = exit.code();
                    break if exit.success() { "passed" } else { "failed" };
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break "launch_failed",
            }
        }
    };
    drop(barrier);
    if scope.finish_validation(&mut child).is_err() {
        status = "cleanup_failed";
    }
    let report = json!({
        "outcome":status, "exit_code":code,"queue_ms":permit.queued_for.as_millis(),
        "workers":workers, "max_concurrent":plan.limits.max_concurrent.get(),
        "exclusive":opts.exclusive, "cleanup":cleanup,
        "profile":format!("{:?}",plan.profile), "reason":format!("{:?}",plan.reason),
        "wait_reason":permit.last_wait.map(|r|format!("{r:?}")),
    });
    drop(permit);
    result(report, status == "passed")
}

pub(super) fn execute() -> ExitCode {
    let mut go = [0];
    if std::io::stdin().read_exact(&mut go).is_err() || go != [b'G'] {
        return ExitCode::FAILURE;
    }
    let mut args = std::env::args().skip(2);
    let Some(program) = args.next() else {
        return ExitCode::FAILURE;
    };
    let _ = Command::new(program).args(args).stdin(Stdio::null()).exec();
    ExitCode::from(127)
}
