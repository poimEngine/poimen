//! A foreground launcher keeps a pipe to a supervisor in the same binary.
//! Closing that pipe cancels either a queue wait or a running process scope.
//!
//! Both `poimen validate` (silent finite validation) and `poimen run-checks` / MCP `poimen_run_checks`
//! (#553) share this exact supervisor, admission queue, worker limits, timeout, and `ProcessScope`
//! process-tree cleanup.
use crate::CliError;
use poimen_daemon::validation::{Failure, acquire, fingerprint};
use poimen_holder::process_scope::{ProcessScope, ScopeMode};
use poimen_protocol::holder::HolderCleanupCapability;
use poimen_sdk::{
    ResourceGovernor, SessionId, ValidationInput, ValidationJob, ValidationLimits, ValidationMode,
    ValidationStop,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_CHECK_TIMEOUT_MS: u64 = 120_000;
pub const MIN_CHECK_TIMEOUT_MS: u64 = 1_000;
pub const MAX_CHECK_TIMEOUT_MS: u64 = 600_000;
pub const DEFAULT_CHECK_MAX_OUTPUT_BYTES: usize = 16 * 1024;
pub const MIN_CHECK_MAX_OUTPUT_BYTES: usize = 256;
pub const MAX_CHECK_MAX_OUTPUT_BYTES: usize = 64 * 1024;

struct CheckWire {
    command: Vec<String>,
    cwd: Option<String>,
    inputs: Vec<String>,
    timeout_ms: u64,
    max_output_bytes: usize,
    exclusive: bool,
    mode: Option<String>,
}

impl CheckWire {
    fn to_json(&self) -> Value {
        json!({
            "checks": true,
            "command": self.command,
            "cwd": self.cwd,
            "inputs": self.inputs,
            "timeout_ms": self.timeout_ms,
            "max_output_bytes": self.max_output_bytes,
            "exclusive": self.exclusive,
            "mode": self.mode,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        if !obj.get("checks")?.as_bool()? {
            return None;
        }
        let command: Vec<String> = obj
            .get("command")?
            .as_array()?
            .iter()
            .map(|x| x.as_str().map(str::to_owned))
            .collect::<Option<_>>()?;
        let inputs: Vec<String> = obj
            .get("inputs")?
            .as_array()?
            .iter()
            .map(|x| x.as_str().map(str::to_owned))
            .collect::<Option<_>>()?;
        Some(Self {
            command,
            cwd: obj.get("cwd").and_then(Value::as_str).map(str::to_owned),
            inputs,
            timeout_ms: obj.get("timeout_ms")?.as_u64()?,
            max_output_bytes: obj.get("max_output_bytes")?.as_u64()? as usize,
            exclusive: obj.get("exclusive")?.as_bool()?,
            mode: obj.get("mode").and_then(Value::as_str).map(str::to_owned),
        })
    }
}

struct Options {
    inputs: Vec<PathBuf>,
    command: Vec<String>,
    cwd: Option<PathBuf>,
    timeout: Duration,
    exclusive: bool,
    mode: Option<ValidationMode>,
    capture_bytes: Option<usize>,
    checks_format: bool,
}

fn options(args: &[String]) -> Option<Options> {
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
        command: command.to_vec(),
        cwd: None,
        timeout: Duration::from_millis(timeout.unwrap_or(600_000)),
        exclusive,
        mode,
        capture_bytes: None,
        checks_format: false,
    })
}

fn parse_checks_args(args: &[String]) -> Result<CheckWire, CliError> {
    const USAGE: &str = "usage: poimen run-checks [--cwd DIR] [--timeout-ms MS] [--max-output-bytes N] [--input FILE]... [--strict|--adaptive] [--exclusive] -- <CMD> [ARGS...]";
    let Some(split) = args.iter().position(|s| s == "--") else {
        return Err(CliError::Usage {
            json: true,
            message: USAGE.into(),
        });
    };
    let command = &args[split + 1..];
    if command.is_empty() || command[0].is_empty() {
        return Err(CliError::Usage {
            json: true,
            message: USAGE.into(),
        });
    }
    let mut cwd: Option<String> = None;
    let mut inputs: Vec<String> = Vec::new();
    let mut timeout_ms = DEFAULT_CHECK_TIMEOUT_MS;
    let mut max_output_bytes = DEFAULT_CHECK_MAX_OUTPUT_BYTES;
    let mut exclusive = false;
    let mut mode: Option<String> = None;
    let mut i = 0;
    while i < split {
        match args[i].as_str() {
            "--cwd" => {
                let v = args.get(i + 1).ok_or_else(|| CliError::Usage {
                    json: true,
                    message: "--cwd requires a directory path".into(),
                })?;
                cwd = Some(v.clone());
                i += 2;
            }
            "--input" => {
                let v = args.get(i + 1).ok_or_else(|| CliError::Usage {
                    json: true,
                    message: "--input requires a file path".into(),
                })?;
                inputs.push(v.clone());
                i += 2;
            }
            "--timeout-ms" => {
                let v = args.get(i + 1).ok_or_else(|| CliError::Usage {
                    json: true,
                    message: "--timeout-ms requires milliseconds".into(),
                })?;
                let parsed: u64 = v.parse().map_err(|_| CliError::Usage {
                    json: true,
                    message: format!("invalid --timeout-ms {v:?}"),
                })?;
                if parsed == 0 {
                    return Err(CliError::Usage {
                        json: true,
                        message: "--timeout-ms must be positive".into(),
                    });
                }
                timeout_ms = parsed.clamp(MIN_CHECK_TIMEOUT_MS, MAX_CHECK_TIMEOUT_MS);
                i += 2;
            }
            "--max-output-bytes" => {
                let v = args.get(i + 1).ok_or_else(|| CliError::Usage {
                    json: true,
                    message: "--max-output-bytes requires a byte limit".into(),
                })?;
                let parsed: usize = v.parse().map_err(|_| CliError::Usage {
                    json: true,
                    message: format!("invalid --max-output-bytes {v:?}"),
                })?;
                max_output_bytes =
                    parsed.clamp(MIN_CHECK_MAX_OUTPUT_BYTES, MAX_CHECK_MAX_OUTPUT_BYTES);
                i += 2;
            }
            "--exclusive" => {
                exclusive = true;
                i += 1;
            }
            "--strict" => {
                mode = Some("strict".into());
                i += 1;
            }
            "--adaptive" => {
                mode = Some("adaptive".into());
                i += 1;
            }
            other => {
                return Err(CliError::Usage {
                    json: true,
                    message: format!("unknown option {other:?}; {USAGE}"),
                });
            }
        }
    }
    Ok(CheckWire {
        command: command.to_vec(),
        cwd,
        inputs,
        timeout_ms,
        max_output_bytes,
        exclusive,
        mode,
    })
}

fn spawn_supervisor(wire: &Value) -> Result<bool, CliError> {
    let failed = || CliError::Message("validation supervisor unavailable".into());
    let mut child = Command::new(std::env::current_exe().map_err(|_| failed())?)
        .arg("__validation-supervisor")
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| failed())?;
    // Take stdin before wait(): Child::wait would otherwise close it.
    let mut control = child.stdin.take().ok_or_else(failed)?;
    if serde_json::to_writer(&mut control, wire).is_err() || control.write_all(b"\n").is_err() {
        drop(control);
        let _ = child.wait();
        return Err(failed());
    }
    let status = child.wait().map_err(|_| failed())?;
    drop(control);
    Ok(status.success())
}

pub(super) fn launch(args: &[String]) -> Result<(), CliError> {
    options(args).ok_or_else(|| CliError::Usage {
        json: true,
        message: "validate requires --input FILE, compatible limits, a positive timeout and -- CMD"
            .into(),
    })?;
    if spawn_supervisor(&json!(args))? {
        Ok(())
    } else {
        Err(CliError::Message("validation did not succeed".into()))
    }
}

/// Run a verification command on top of `poimen validate`: returns JSON with `"status": "PASSED"`
/// or `"FAILED"` determined strictly by exit code, trimmed real stdout/stderr, and bounded timeout.
pub(super) fn launch_checks(args: &[String]) -> Result<(), CliError> {
    let wire = parse_checks_args(args)?;
    if spawn_supervisor(&wire.to_json())? {
        Ok(())
    } else {
        Err(CliError::JsonRuntime {
            code: "checks_failed".into(),
            message: "check command failed (see JSON report on stdout)".into(),
        })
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

/// Read a child pipe into a bounded ring buffer (retaining the tail bytes when truncated so real
/// error messages and test failure summaries at the end of output are preserved).
fn spawn_tail_reader<R: Read + Send + 'static>(
    mut reader: R,
    max_bytes: usize,
) -> thread::JoinHandle<(String, bool)> {
    thread::spawn(move || {
        let mut ring = VecDeque::<u8>::with_capacity(max_bytes.min(64 * 1024));
        let mut truncated = false;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for &b in &buf[..n] {
                        if ring.len() == max_bytes {
                            ring.pop_front();
                            truncated = true;
                        }
                        ring.push_back(b);
                    }
                }
            }
        }
        let bytes: Vec<u8> = ring.into_iter().collect();
        (String::from_utf8_lossy(&bytes).into_owned(), truncated)
    })
}

pub(super) fn supervise(governor: &dyn ResourceGovernor) -> ExitCode {
    let start = Instant::now();
    let mut request = String::new();
    if std::io::stdin().read_line(&mut request).is_err() {
        return result(
            json!({"outcome":"invalid_request","queue_ms":start.elapsed().as_millis(),"workers":0}),
            false,
        );
    }
    let Ok(wire) = serde_json::from_str::<Value>(&request) else {
        return result(
            json!({"outcome":"invalid_request","queue_ms":start.elapsed().as_millis(),"workers":0}),
            false,
        );
    };
    let opts = if let Some(arr) = wire.as_array() {
        let Some(args) = arr
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<String>>>()
        else {
            return result(
                json!({"outcome":"invalid_request","queue_ms":start.elapsed().as_millis(),"workers":0}),
                false,
            );
        };
        match options(&args) {
            Some(o) => o,
            None => {
                return result(
                    json!({"outcome":"invalid_request","queue_ms":start.elapsed().as_millis(),"workers":0}),
                    false,
                );
            }
        }
    } else if let Some(chk) = CheckWire::from_json(&wire) {
        if chk.command.is_empty() || chk.command[0].is_empty() {
            return result(
                json!({"status":"FAILED","outcome":"invalid_request","exit_code":null,"duration_ms":0,"queue_ms":0,"workers":0,"timed_out":false,"truncated":false,"stdout":"","stderr":""}),
                false,
            );
        }
        let mode = match chk.mode.as_deref() {
            Some("strict") => Some(ValidationMode::Strict),
            Some("adaptive") => Some(ValidationMode::Adaptive),
            _ => None,
        };
        Options {
            inputs: chk.inputs.into_iter().map(PathBuf::from).collect(),
            command: chk.command,
            cwd: chk.cwd.map(PathBuf::from),
            timeout: Duration::from_millis(
                chk.timeout_ms
                    .clamp(MIN_CHECK_TIMEOUT_MS, MAX_CHECK_TIMEOUT_MS),
            ),
            exclusive: chk.exclusive,
            mode,
            capture_bytes: Some(
                chk.max_output_bytes
                    .clamp(MIN_CHECK_MAX_OUTPUT_BYTES, MAX_CHECK_MAX_OUTPUT_BYTES),
            ),
            checks_format: true,
        }
    } else {
        return result(
            json!({"outcome":"invalid_request","queue_ms":start.elapsed().as_millis(),"workers":0}),
            false,
        );
    };

    let fail = |label: &str| {
        if opts.checks_format {
            result(
                json!({
                    "status": "FAILED",
                    "outcome": label,
                    "exit_code": null,
                    "duration_ms": start.elapsed().as_millis(),
                    "queue_ms": start.elapsed().as_millis(),
                    "workers": 0,
                    "timed_out": label == "timeout",
                    "truncated": false,
                    "stdout": "",
                    "stderr": "",
                }),
                false,
            )
        } else {
            result(
                json!({"outcome":label,"queue_ms":start.elapsed().as_millis(),"workers":0}),
                false,
            )
        }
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
    let has_inputs = !opts.inputs.is_empty();
    let input = if has_inputs {
        match fingerprint(&opts.inputs) {
            Ok(fp) => fp,
            Err(_) => return fail("invalid_input"),
        }
    } else {
        ValidationInput([0u8; 32])
    };
    if let Some(dir) = &opts.cwd
        && !dir.is_dir()
    {
        return fail("invalid_cwd");
    }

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

    let mut cmd = Command::new(exe);
    cmd.arg("__validation-exec")
        .args(&opts.command)
        .env("POIMEN_VALIDATION_WORKERS", workers.to_string())
        .env("CARGO_BUILD_JOBS", workers.to_string())
        .env("RUST_TEST_THREADS", workers.to_string())
        .stdin(Stdio::piped())
        .process_group(0);
    if let Some(dir) = &opts.cwd {
        cmd.current_dir(dir);
    }
    if opts.capture_bytes.is_some() {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }

    let Ok(mut child) = cmd.spawn() else {
        return fail("launch_failed");
    };
    let out_reader = opts
        .capture_bytes
        .and_then(|cap| child.stdout.take().map(|out| spawn_tail_reader(out, cap)));
    let err_reader = opts
        .capture_bytes
        .and_then(|cap| child.stderr.take().map(|err| spawn_tail_reader(err, cap)));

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
    let run_start = Instant::now();
    let mut code = None;
    let mut status = if lost() {
        "cancelled"
    } else if has_inputs && fingerprint(&opts.inputs).ok() != Some(input) {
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
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break "launch_failed",
            }
        }
    };
    let duration_ms = run_start.elapsed().as_millis();
    drop(barrier);
    if scope.finish_validation(&mut child).is_err() {
        status = "cleanup_failed";
    }
    let (stdout, out_trunc) = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let (stderr, err_trunc) = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();

    let passed = status == "passed" && code == Some(0);
    let report = if opts.checks_format {
        json!({
            "status": if passed { "PASSED" } else { "FAILED" },
            "outcome": status,
            "exit_code": code,
            "duration_ms": duration_ms,
            "queue_ms": permit.queued_for.as_millis(),
            "workers": workers,
            "max_concurrent": plan.limits.max_concurrent.get(),
            "exclusive": opts.exclusive,
            "cleanup": cleanup,
            "timed_out": status == "timeout",
            "truncated": out_trunc || err_trunc,
            "stdout": stdout,
            "stderr": stderr,
        })
    } else {
        json!({
            "outcome": status,
            "exit_code": code,
            "queue_ms": permit.queued_for.as_millis(),
            "workers": workers,
            "max_concurrent": plan.limits.max_concurrent.get(),
            "exclusive": opts.exclusive,
            "cleanup": cleanup,
            "profile": format!("{:?}", plan.profile),
            "reason": format!("{:?}", plan.reason),
            "wait_reason": permit.last_wait.map(|r| format!("{r:?}")),
        })
    };
    drop(permit);
    result(report, passed)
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
