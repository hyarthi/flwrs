//! The node's settings, from the command line: checked, every problem
//! reported at once.

use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TextSearch {
    On,
    Off,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub dir: PathBuf,
    pub partition_ms: i64,
    pub max_files: u32,
    pub max_bytes: u64,
    pub max_age_ms: Option<i64>,
    pub max_payload_bytes: u32,
    pub text_search: TextSearch,
    pub log_events: bool,
    /// Blob references' contents kept with the event (else the reference
    /// alone).
    pub keep_blobs: bool,
    /// The node's payload schema (empty: whatever arrives).
    pub in_schema: SchemaDefinition,
}

/// The environment variable `keep_blobs` comes in (`true` / `false`; unset:
/// true). A flag can't say false: an unset boolean setting means its default.
pub const KEEP_BLOBS_ENV: &str = "KEEP_BLOBS";

/// The shortest file period.
const MIN_PARTITION_MS: i64 = 60_000;

impl Settings {
    pub fn from_args(args: &crate::Args) -> Result<Self, Vec<String>> {
        let mut problems = vec![];
        let partition_ms = parse_duration(&args.partition)
            .map_err(|e| problems.push(format!("--partition: {e}")))
            .unwrap_or(3_600_000);
        if partition_ms < MIN_PARTITION_MS {
            problems.push("--partition: at least 1m".into());
        }
        let max_age_ms = args.max_age.as_deref().and_then(|age| {
            parse_duration(age)
                .map_err(|e| problems.push(format!("--max-age: {e}")))
                .ok()
        });
        let in_schema = match &args.in_schema {
            None => SchemaDefinition::default(),
            Some(path) => match flwrs_plugin::cli::read_text(path)
                .and_then(|text| rules::parse_json(&text).map_err(|e| e.to_string()))
            {
                Ok(schema) => {
                    let wrong = rules::check_well_formed(&schema);
                    if !wrong.is_empty() {
                        problems.push(format!("--in-schema: {}", wrong.join("; ")));
                    }
                    schema
                }
                Err(e) => {
                    problems.push(format!("--in-schema: {e}"));
                    SchemaDefinition::default()
                }
            },
        };
        let keep_blobs = match std::env::var(KEEP_BLOBS_ENV).ok().as_deref() {
            None | Some("" | "true") => true,
            Some("false") => false,
            Some(other) => {
                problems.push(format!("{KEEP_BLOBS_ENV}: true or false, not {other:?}"));
                true
            }
        };
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Self {
            dir: args.dir.clone(),
            partition_ms,
            max_files: args.max_files,
            max_bytes: args.max_bytes,
            max_age_ms,
            max_payload_bytes: args.max_payload_bytes,
            text_search: args.text_search,
            log_events: args.log_events,
            keep_blobs,
            in_schema,
        })
    }
}

/// `90s`, `30m`, `6h`, `1d`, `2w` → milliseconds.
pub fn parse_duration(text: &str) -> Result<i64, String> {
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| format!("{text:?}: a number and a unit (s, m, h, d, w)"))?;
    let (number, unit) = text.split_at(split);
    let n: i64 = number
        .parse()
        .map_err(|_| format!("{text:?}: a number and a unit (s, m, h, d, w)"))?;
    let unit_ms = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 604_800_000,
        _ => return Err(format!("{text:?}: the unit is one of s, m, h, d, w")),
    };
    n.checked_mul(unit_ms)
        .filter(|ms| *ms > 0)
        .ok_or_else(|| format!("{text:?}: out of range"))
}

#[cfg(test)]
mod tests {
    use super::parse_duration;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s"), Ok(90_000));
        assert_eq!(parse_duration("1h"), Ok(3_600_000));
        assert_eq!(parse_duration("2w"), Ok(1_209_600_000));
        assert!(parse_duration("0m").is_err());
        assert!(parse_duration("5").is_err());
        assert!(parse_duration("5y").is_err());
        assert!(parse_duration("m").is_err());
    }
}
