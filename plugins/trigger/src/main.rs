use std::process::ExitCode;

/// The accumulator, with the settings the configurator wrote.
fn main() -> ExitCode {
    flwrs_accumulator::cli::main()
}

/// Keeps the package files in sync with the code.
#[cfg(test)]
mod package_tests {
    use clap::CommandFactory;
    use flwrs_accumulator::config::Args;
    use flwrs_plugin::cli::Bootstrap;
    use flwrs_plugin::package::{LaunchSpec, Manifest, Via};
    use std::collections::BTreeSet;

    fn json(path: &str) -> serde_json::Value {
        let text =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/").to_string() + path)
                .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn state_parts_match_the_script_transforms() {
        flwrs_script_transform::store::check_schema_file(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/schema/launch_args.json"
        )));
        assert_eq!(
            json("manifest.json")["state"],
            flwrs_script_transform::store::manifest_state(false)
        );
    }

    #[test]
    fn manifest_matches_the_crate() {
        let manifest = json("manifest.json");
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["type"], "TRANSFORM");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["executable"],
            format!("bin/{}-config", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["fields"],
            serde_json::json!(flwrs_accumulator::preset::FIELDS)
        );
    }

    /// The form reaches only the configurator; the generated fields are the
    /// accumulator's flags, described as in its own schema.
    #[test]
    fn launch_args_schema_matches_the_accumulator() {
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let (spec, report) = LaunchSpec::new(&manifest, Some(&schema));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let delivered: BTreeSet<String> = spec
            .fields()
            .filter(|f| f.via != Via::None)
            .map(|f| f.name.clone())
            .collect();
        // The generated fields, and the state setting passed through.
        let generated: BTreeSet<String> = flwrs_accumulator::preset::FIELDS
            .iter()
            .chain(&[
                "state",
                "state_password",
                "state_tls_ca",
                "state_tls_cert",
                "state_tls_key",
            ])
            .map(|f| f.to_string())
            .collect();
        assert_eq!(delivered, generated);
        let flags: BTreeSet<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_string))
            .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
            .collect();
        for f in spec
            .fields()
            .filter(|f| f.via != Via::None && f.via != Via::Env)
        {
            assert!(
                flags.contains(&f.target),
                "{} isn't an accumulator flag",
                f.target
            );
        }
    }

    /// Each example form is valid by the schema and configures.
    #[test]
    fn example_forms_configure() {
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/trellis");
        let mut seen = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "json") {
                let form: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                let errors: Vec<_> = validator
                    .iter_errors(&form)
                    .map(|e| e.to_string())
                    .collect();
                assert!(errors.is_empty(), "{}: {errors:?}", path.display());
                let values = flwrs_trigger::generate(&form)
                    .and_then(|g| g.values("trigger"))
                    .unwrap_or_else(|e| panic!("{}: {e:?}", path.display()));
                let mut all = form.as_object().unwrap().clone();
                all.extend(values);
                let all = serde_json::Value::Object(all);
                let errors: Vec<_> = validator.iter_errors(&all).map(|e| e.to_string()).collect();
                assert!(
                    errors.is_empty(),
                    "{} configured: {errors:?}",
                    path.display()
                );
                flwrs_accumulator::preset::engine_for(all.as_object().unwrap()).unwrap();
                seen += 1;
            }
        }
        assert!(seen > 0);
    }
}
