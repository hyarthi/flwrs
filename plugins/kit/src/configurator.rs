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
    let argv: Vec<String> = std::env::args().collect();
    let flag = |name: &str| {
        argv.iter()
            .position(|a| a == name)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };
    let (Some(request), Some(response)) = (flag("--request"), flag("--response")) else {
        eprintln!("usage: {program} --request <file> --response <file>");
        return ExitCode::from(2);
    };
    let answer = (|| {
        let text =
            std::fs::read_to_string(&request).map_err(|e| vec![format!("{request}: {e}")])?;
        let parsed: Value =
            serde_json::from_str(&text).map_err(|e| vec![format!("{request}: {e}")])?;
        if parsed.get("contract").and_then(Value::as_u64) != Some(1) {
            return Err(vec!["this configurator speaks contract 1".into()]);
        }
        values(&parsed["launch_args"])
    })();
    let (answer, ok) = match answer {
        Ok((values, warnings)) => (json!({"values": values, "warnings": warnings}), true),
        Err(errors) => (json!({"errors": errors}), false),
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
