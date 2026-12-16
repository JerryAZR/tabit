//! `python-ext`: one SDK tool, with Monty execution and all workspace
//! mutations staged until the core authorizes the effective change set.

use serde_json::json;
use tabit_ext_sdk::{Extension, tool};

#[global_allocator]
static ALLOCATOR: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

fn main() {
    tabit_ext_sdk::serve(Extension::new().tool(tool(
        "python",
        "Run short Python-subset code with Monty in a fresh staged view of the workspace. Filesystem changes are applied only after core authorization. The extension environment, clocks, entropy, and bounded sleeps are available. No network, subprocesses, agent tools, symlink creation, or CPython fallback.",
        json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Python-subset source to execute. The workspace is rooted at '/'."
                }
            },
            "required": ["code"],
            "additionalProperties": false
        }),
        |args, ctx| async move { tabit_ext_python::run_python(args, ctx).await },
    )));
}
