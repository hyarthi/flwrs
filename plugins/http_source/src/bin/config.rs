//! The HTTP source's configurator (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`): derives the node's `out_schema` from its
//! `openapi` setting (the body field's type by `binary_as`). Run by the server in a temporary folder:
//! `--request request.json --response response.json`.

use flwrs_http_source::{convert, spec};
use flwrs_plugin_kit::binary::BinaryAs;
use serde_json::{Value, json};
use std::process::ExitCode;

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let flag = |name: &str| {
        argv.iter()
            .position(|a| a == name)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };
    let (Some(request), Some(response)) = (flag("--request"), flag("--response")) else {
        eprintln!("usage: flwrs-http-source-config --request <file> --response <file>");
        return ExitCode::from(2);
    };
    let (answer, ok) = match configure(&request) {
        Ok((schema, warnings)) => (
            json!({"values": {"out_schema": schema}, "warnings": warnings}),
            true,
        ),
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

fn configure(request: &str) -> Result<(Value, Vec<String>), Vec<String>> {
    let text = std::fs::read_to_string(request).map_err(|e| vec![format!("{request}: {e}")])?;
    let request: Value =
        serde_json::from_str(&text).map_err(|e| vec![format!("{request}: {e}")])?;
    if request.get("contract").and_then(Value::as_u64) != Some(1) {
        return Err(vec!["this configurator speaks contract 1".into()]);
    }
    let binary_as = match request.pointer("/launch_args/binary_as") {
        None | Some(Value::Null) => BinaryAs::default(),
        Some(Value::String(s)) => BinaryAs::parse(s).map_err(|e| vec![e])?,
        Some(other) => return Err(vec![format!("binary_as is bytes or blob, not {other}")]),
    };
    let document = request
        .pointer("/launch_args/openapi")
        .filter(|v| !v.is_null());
    match document {
        None => Ok((
            convert::to_json(&convert::out_schema_as(None, binary_as)?),
            vec![],
        )),
        Some(setting) => {
            let api = spec::load(spec::parse(setting).map_err(|e| vec![e])?)?;
            let schema = convert::out_schema_as(Some(&api), binary_as)?;
            Ok((convert::to_json(&schema), api.warnings))
        }
    }
}
