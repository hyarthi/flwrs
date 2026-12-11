//! A configurator's `main` (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`), shared by flwrs' own plugins: the server runs it in
//! a temporary folder as `--request request.json --response response.json`.

use serde_json::{Map, Value, json};
use std::process::ExitCode;

/// A configurator's `main`: reads the request, gives its launch args to
/// `values` (the configured fields' values and warnings), writes the answer.
pub fn main(
    program: &str,
    values: impl FnOnce(&Value) -> Result<(Map<String, Value>, Vec<String>), Vec<String>>,
) -> ExitCode {
    run(
        program,
        values,
        None::<fn(&Value) -> (Vec<Problem>, Vec<String>)>,
    )
}

/// [`main`] for a configurator that also declares the read-only pre-flight
/// mode (`--mode preflight`, contract 2): `check` gets the node's whole
/// settings and answers its problems and warnings.
pub fn main_with_preflight(
    program: &str,
    values: impl FnOnce(&Value) -> Result<(Map<String, Value>, Vec<String>), Vec<String>>,
    check: impl FnOnce(&Value) -> (Vec<Problem>, Vec<String>),
) -> ExitCode {
    run(program, values, Some(check))
}

/// A pre-flight problem; `retryable`: it may go away by itself.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Problem {
    pub message: String,
    pub retryable: bool,
}

impl Problem {
    pub fn permanent(message: impl Into<String>) -> Problem {
        Problem {
            message: message.into(),
            retryable: false,
        }
    }

    pub fn retryable(message: impl Into<String>) -> Problem {
        Problem {
            message: message.into(),
            retryable: true,
        }
    }
}

fn run(
    program: &str,
    values: impl FnOnce(&Value) -> Result<(Map<String, Value>, Vec<String>), Vec<String>>,
    check: Option<impl FnOnce(&Value) -> (Vec<Problem>, Vec<String>)>,
) -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let flag = |name: &str| {
        argv.iter()
            .position(|a| a == name)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };
    let (Some(request), Some(response)) = (flag("--request"), flag("--response")) else {
        let mode = if check.is_some() {
            "[--mode preflight] "
        } else {
            ""
        };
        eprintln!("usage: {program} {mode}--request <file> --response <file>");
        return ExitCode::from(2);
    };
    let preflight = flag("--mode").as_deref() == Some("preflight");
    let parsed = std::fs::read_to_string(&request)
        .map_err(|e| format!("{request}: {e}"))
        .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| format!("{request}: {e}")));
    let contract = parsed
        .as_ref()
        .ok()
        .and_then(|p| p.get("contract"))
        .and_then(Value::as_u64);
    let (answer, ok) = match (preflight, check) {
        (true, Some(check)) => {
            let (problems, warnings) = match &parsed {
                Err(e) => (vec![Problem::permanent(e.clone())], vec![]),
                Ok(_) if contract != Some(2) => (
                    vec![Problem::permanent(
                        "this pre-flight check speaks contract 2",
                    )],
                    vec![],
                ),
                Ok(p) => check(&p["launch_args"]),
            };
            let ok = problems.is_empty();
            (json!({"problems": problems, "warnings": warnings}), ok)
        }
        (true, None) => (
            json!({"problems": [Problem::permanent("this configurator has no pre-flight mode")]}),
            false,
        ),
        (false, _) => {
            let answer = match &parsed {
                Err(e) => Err(vec![e.clone()]),
                Ok(_) if contract != Some(1) => {
                    Err(vec!["this configurator speaks contract 1".into()])
                }
                Ok(p) => values(&p["launch_args"]),
            };
            match answer {
                Ok((values, warnings)) => (json!({"values": values, "warnings": warnings}), true),
                Err(errors) => (json!({"errors": errors}), false),
            }
        }
    };
    if let Err(e) = std::fs::write(&response, answer.to_string()) {
        eprintln!("{response}: {e}");
        return ExitCode::FAILURE;
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// A payload schema as a configured value.
pub fn schema_value(schema: &flwrs_plugin::schema::payload::SchemaDefinition) -> Value {
    serde_json::to_value(schema).expect("a schema serializes")
}
