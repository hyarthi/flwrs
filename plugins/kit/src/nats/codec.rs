//! The `codec` setting: messages' data decoded into typed records, or
//! records encoded into data, by the codec plugin's library (`flwrs-codec`,
//! which the plugins use; the kit only assembles its settings). The setting
//! is the codec plugin's settings without what the plugin fills in (`mode`,
//! `input`, `output`, `keep`, `schemas`); its uploads (a sample, `.proto`
//! files, the registry's CA) and the registry's secret are launch args of
//! their own ([`CodecArgs`]), shared when a plugin has two codecs.

use clap::Args as ClapArgs;
use flwrs_plugin::schema::payload::{FieldDefinition, SchemaDefinition};
use serde_json::{Map, Value as Json, json};
use std::path::PathBuf;

/// The schema registry's password or token (as the codec plugin's).
pub const REGISTRY_SECRET_ENV: &str = "CODEC_REGISTRY_SECRET";

/// The codec's settings a plugin fills in itself.
/// (`binary_as`: an embedded codec works on the bytes the plugin hands it.)
const FILLED: [&str; 10] = [
    "binary_as",
    "mode",
    "input",
    "output",
    "keep",
    "schemas",
    "sample",
    "proto_files",
    "registry_ca",
    "registry_secret",
];

/// The launch args of the codec's uploads and secret.
pub const UPLOAD_KEYS: [&str; 4] = [
    "codec_sample",
    "codec_proto_files",
    "codec_registry_ca",
    "codec_registry_secret",
];

/// The codec's uploads, flattened into the plugins' clap `Args` (the codec
/// settings themselves are each plugin's flag: `--codec`, the transform's
/// `--request-codec`).
#[derive(ClapArgs, Debug, Clone, Default)]
pub struct CodecArgs {
    /// Uploaded sample document: the record's fields inferred from it (codec, record_schema left out)
    #[arg(long)]
    pub codec_sample: Option<PathBuf>,
    /// Uploaded .proto files and descriptor sets (codec format protobuf; once per file)
    #[arg(long)]
    pub codec_proto_files: Vec<PathBuf>,
    /// Uploaded PEM file: the schema registry's CA(s)
    #[arg(long)]
    pub codec_registry_ca: Option<PathBuf>,
}

impl CodecArgs {
    /// The fields as the launch args' JSON has them (the registry's secret
    /// from the environment).
    pub fn form_into(&self, out: &mut Map<String, Json>) {
        if let Some(p) = &self.codec_sample {
            out.insert("codec_sample".into(), json!(p.to_string_lossy()));
        }
        if !self.codec_proto_files.is_empty() {
            out.insert("codec_proto_files".into(), json!(self.codec_proto_files));
        }
        if let Some(p) = &self.codec_registry_ca {
            out.insert("codec_registry_ca".into(), json!(p.to_string_lossy()));
        }
        if let Ok(secret) = std::env::var(REGISTRY_SECRET_ENV) {
            out.insert("codec_registry_secret".into(), json!(secret));
        }
    }
}

/// The codec's uploads and secret, taken out of the launch args.
#[derive(Debug, Clone, Default)]
pub struct CodecUploads {
    sample: Option<Json>,
    proto_files: Option<Json>,
    registry_ca: Option<Json>,
    registry_secret: Option<Json>,
}

impl CodecUploads {
    /// Takes them out of `launch_args` (the registry's secret, if not
    /// there, from the environment).
    pub fn take(launch_args: &mut Map<String, Json>) -> CodecUploads {
        let secret = launch_args
            .remove("codec_registry_secret")
            .or_else(|| std::env::var(REGISTRY_SECRET_ENV).ok().map(Json::String));
        CodecUploads {
            sample: launch_args.remove("codec_sample"),
            proto_files: launch_args.remove("codec_proto_files"),
            registry_ca: launch_args.remove("codec_registry_ca"),
            registry_secret: secret,
        }
    }

    /// Uploads without a codec to use them: problems.
    pub fn unused(&self) -> Vec<String> {
        [
            ("codec_sample", &self.sample),
            ("codec_proto_files", &self.proto_files),
            ("codec_registry_ca", &self.registry_ca),
        ]
        .into_iter()
        .filter(|(_, v)| v.is_some())
        .map(|(k, _)| format!("{k}: for a codec"))
        .collect()
    }
}

/// Where the plugin puts the codec: what it reads and writes, and what it
/// copies through.
pub struct Place<'a> {
    /// `decode` or `encode`.
    pub mode: &'a str,
    /// The field holding the document (decode) or the record (encode).
    pub field: &'a str,
    /// The fields copied through (the message's metadata).
    pub keep: &'a [FieldDefinition],
    /// The node's configured payload schemas (in, out), if set.
    pub schemas: Option<(&'a SchemaDefinition, &'a SchemaDefinition)>,
}

/// The codec plugin's settings (its launch args' JSON) for the `codec`
/// setting, its uploads, and where the plugin puts it.
pub fn form(codec: &Json, uploads: &CodecUploads, place: Place) -> Result<Json, Vec<String>> {
    let Json::Object(settings) = codec else {
        return Err(vec!["codec: an object".into()]);
    };
    let filled: Vec<String> = FILLED
        .iter()
        .filter(|k| settings.contains_key(**k))
        .map(|k| format!("codec: {k} is the plugin's to set"))
        .collect();
    if !filled.is_empty() {
        return Err(filled);
    }
    let mut out = settings.clone();
    out.insert("mode".into(), json!(place.mode));
    out.insert("input".into(), json!(place.field));
    out.insert("output".into(), json!(place.field));
    out.insert(
        "keep".into(),
        crate::configurator::schema_value(&SchemaDefinition {
            fields: place.keep.to_vec(),
        }),
    );
    if let Some((input, output)) = place.schemas {
        out.insert(
            "schemas".into(),
            json!({
                "in": crate::configurator::schema_value(input),
                "out": crate::configurator::schema_value(output),
            }),
        );
    }
    for (key, value) in [
        ("sample", &uploads.sample),
        ("proto_files", &uploads.proto_files),
        ("registry_ca", &uploads.registry_ca),
        ("registry_secret", &uploads.registry_secret),
    ] {
        if let Some(v) = value {
            // The sample is for decoding only.
            if key == "sample" && place.mode == "encode" {
                continue;
            }
            out.insert(key.into(), v.clone());
        }
    }
    Ok(Json::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::payload::field_type::Enum as FieldType;

    #[test]
    fn the_codec_form_is_completed() {
        let mut args = json!({"codec_sample": "s.json", "x": 1})
            .as_object()
            .unwrap()
            .clone();
        let uploads = CodecUploads::take(&mut args);
        assert_eq!(Json::Object(args), json!({"x": 1}));
        let keep = [crate::nats::values::field("subject", FieldType::String)];
        let place = |mode| Place {
            mode,
            field: "data",
            keep: &keep,
            schemas: None,
        };
        let f = form(&json!({"format": "json"}), &uploads, place("decode")).unwrap();
        assert_eq!(f["sample"], "s.json");
        assert_eq!(f["input"], "data");
        assert_eq!(f["keep"]["fields"][0]["key"], "subject");
        let f = form(&json!({"format": "json"}), &uploads, place("encode")).unwrap();
        assert!(f.get("sample").is_none());
        assert!(
            form(
                &json!({"format": "json", "mode": "x"}),
                &uploads,
                place("decode")
            )
            .is_err()
        );
        assert!(form(&json!("json"), &uploads, place("decode")).is_err());
        assert_eq!(uploads.unused(), ["codec_sample: for a codec"]);
    }
}
