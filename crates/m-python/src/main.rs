//! `m-python` CLI: run a Python-subset script in the current workdir, staging
//! changes into `--state <dir>` and publishing `plan.json`. stdout/stderr are
//! the script's normal streams; no control data is written to stdout.
//!
//! Exit codes: 0 = script completed; 1 = uncaught Python exception (the plan
//! is still published); 2 = setup or interpreter-resource failure (no usable
//! plan). The host bounds wall-clock time by killing the worker.

use std::{fs, path::PathBuf, process::ExitCode};

use m_python::{
    EXECUTION_MEMORY_BYTES, StagedWorkspace, build_plan, execute_named, namespace::Namespace,
};

#[global_allocator]
static ALLOCATOR: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

struct Args {
    state: PathBuf,
    code: String,
    script_name: String,
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("m-python: {message}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let args = parse_args()?;
    prepare_state(&args.state)?;

    let workdir = std::env::current_dir().map_err(|error| format!("cannot read cwd: {error}"))?;
    let ns = Namespace::new(&workdir).map_err(|error| error.to_string())?;
    let mut staged =
        StagedWorkspace::new(workdir.clone(), &args.state).map_err(|error| error.to_string())?;

    monty_alloc::set_hard_limit(monty_types::memory_limit_with_headroom(
        Some(EXECUTION_MEMORY_BYTES),
        false,
    ))
    .map_err(|error| error.to_string())?;

    let execution = execute_named(args.code, &args.script_name, &ns, &mut staged);

    if !execution.success {
        eprintln!("{}", execution.outcome);
    }

    if !execution.discard_changes {
        let plan = build_plan(
            staged.workdir(),
            staged.upper_root(),
            staged.whiteouts_root(),
        )
        .map_err(|error| format!("cannot plan changes: {error}"))?;
        plan.publish(&args.state)
            .map_err(|error| format!("cannot publish plan: {error}"))?;
    }

    Ok(if execution.success {
        ExitCode::SUCCESS
    } else if execution.discard_changes {
        ExitCode::from(2)
    } else {
        ExitCode::from(1)
    })
}

fn parse_args() -> Result<Args, String> {
    let mut state: Option<PathBuf> = None;
    let mut code: Option<String> = None;
    let mut script: Option<PathBuf> = None;
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--state" => {
                let value = iter.next().ok_or("--state requires a directory")?;
                state = Some(PathBuf::from(value));
            }
            "-c" => {
                let value = iter.next().ok_or("-c requires source")?;
                code = Some(value);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option: {other}"));
            }
            other => {
                if script.is_some() {
                    return Err("only one script file is allowed".to_string());
                }
                script = Some(PathBuf::from(other));
            }
        }
    }
    let state = state.ok_or("--state <dir> is required")?;
    let (code, script_name) = match (code, script) {
        (Some(code), None) => (code, "main.py".to_string()),
        (None, Some(path)) => {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "main.py".to_string());
            let code = fs::read_to_string(&path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            (code, name)
        }
        (Some(_), Some(_)) => return Err("-c and a script file are mutually exclusive".to_string()),
        (None, None) => return Err("provide -c <source> or a script file".to_string()),
    };
    Ok(Args {
        state,
        code,
        script_name,
    })
}

/// The state directory must be fresh: create it if missing, refuse a
/// non-empty one so a stale plan or upper tree is never reused.
fn prepare_state(state: &PathBuf) -> Result<(), String> {
    if state.exists() {
        let mut entries =
            fs::read_dir(state).map_err(|error| format!("cannot read state dir: {error}"))?;
        if entries.next().is_some() {
            return Err(format!("state directory is not empty: {}", state.display()));
        }
    } else {
        fs::create_dir_all(state).map_err(|error| format!("cannot create state dir: {error}"))?;
    }
    Ok(())
}
