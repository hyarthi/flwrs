//! Binary values that may come as bytes or as blob references (`BLOB_REF`,
//! protocol section 25), for the plugins that take or make files, bodies
//! and documents.
//!
//! A node's setting `binary_as` ([`BinaryAs`]) says how its binary fields
//! are declared in its payload schemas: `bytes` (the default: the bytes
//! travel inside the event) or `blob` (a reference: the bytes stay in the
//! hub's blob store until something reads them). Whatever it declares, a
//! plugin reading a binary field takes either ([`read`]): an unmapped edge
//! passes values as their producer made them.

use flwrs_plugin::plugin::blob::{BlobError, Blobs};
use flwrs_plugin::schema::payload::{
    FieldValue, field_type::Enum as FieldType, field_value::Value,
};
use serde::{Deserialize, Serialize};

/// How a node's binary fields are declared and made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryAs {
    /// `BYTES`: the bytes in the event.
    #[default]
    Bytes,
    /// `BLOB_REF`: a reference to the bytes in the hub's blob store.
    Blob,
}

impl BinaryAs {
    /// The field type it declares.
    pub fn field_type(self) -> FieldType {
        match self {
            BinaryAs::Bytes => FieldType::Bytes,
            BinaryAs::Blob => FieldType::BlobRef,
        }
    }

    /// Parses the setting's value (`bytes` / `blob`).
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "bytes" => Ok(BinaryAs::Bytes),
            "blob" => Ok(BinaryAs::Blob),
            other => Err(format!("binary_as is bytes or blob, not {other:?}")),
        }
    }

    /// The setting's launch-args schema property (`binary_as`), for
    /// plugins' `schema/launch_args.json`.
    pub fn schema_property() -> serde_json::Value {
        serde_json::json!({
            "type": "string",
            "title": "Binary values as",
            "description": "How the node's binary fields (file contents, bodies, documents) are declared and made: bytes inside the event, or a blob: a reference to the bytes in the server's blob store, read only where they're used. Large values travel better as blobs. Either is taken as input.",
            "enum": ["bytes", "blob"],
            "default": "bytes",
            "x-flwrs-group": "Advanced"
        })
    }
}

/// Why a binary field couldn't be read or made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryError {
    pub message: String,
    /// Trying again later may help (the hub's connection, not the value).
    pub retryable: bool,
}

impl std::fmt::Display for BinaryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BinaryError {}

impl From<BlobError> for BinaryError {
    fn from(e: BlobError) -> Self {
        BinaryError {
            retryable: e.retryable(),
            message: format!("blob: {e}"),
        }
    }
}

/// A binary value's bytes: `BYTES` as they are, `STRING` as its UTF-8, a
/// `BLOB_REF` read from the hub's store. `None` for a null; any other type
/// is an error.
pub async fn read(value: &FieldValue, blobs: &Blobs) -> Result<Option<Vec<u8>>, BinaryError> {
    match &value.value {
        None => Ok(None),
        Some(Value::Bytes(b)) => Ok(Some(b.clone())),
        Some(Value::String(s)) => Ok(Some(s.clone().into_bytes())),
        Some(Value::BlobRef(r)) => Ok(Some(blobs.read(r).await?)),
        Some(_) => Err(BinaryError {
            message: "not bytes, text or a blob reference".into(),
            retryable: false,
        }),
    }
}

/// Whether a value is a blob reference (to be read before use).
pub fn is_blob(value: &FieldValue) -> bool {
    matches!(value.value, Some(Value::BlobRef(_)))
}

/// A binary value made as `binary_as` says: `BYTES`, or a new blob holding
/// `data` (with its media type, if known).
pub async fn make(
    data: Vec<u8>,
    binary_as: BinaryAs,
    content_type: &str,
    blobs: &Blobs,
) -> Result<FieldValue, BinaryError> {
    Ok(FieldValue {
        value: Some(match binary_as {
            BinaryAs::Bytes => Value::Bytes(data),
            BinaryAs::Blob => Value::BlobRef(blobs.create(&data, content_type).await?),
        }),
    })
}

/// A file's bytes as a value made as `binary_as` says; a blob is written
/// from the file without holding it in memory where the hub lets the
/// plugin write it itself.
pub async fn make_from_file(
    path: &std::path::Path,
    binary_as: BinaryAs,
    content_type: &str,
    blobs: &Blobs,
) -> Result<FieldValue, BinaryError> {
    match binary_as {
        BinaryAs::Bytes => {
            let data = tokio_read(path).await?;
            Ok(FieldValue {
                value: Some(Value::Bytes(data)),
            })
        }
        BinaryAs::Blob => Ok(FieldValue {
            value: Some(Value::BlobRef(
                blobs.create_from_file(path, content_type).await?,
            )),
        }),
    }
}

async fn tokio_read(path: &std::path::Path) -> Result<Vec<u8>, BinaryError> {
    tokio::fs::read(path).await.map_err(|e| BinaryError {
        message: format!("reading the file: {e}"),
        retryable: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_reads_and_declares() {
        assert_eq!(BinaryAs::parse("blob"), Ok(BinaryAs::Blob));
        assert!(BinaryAs::parse("file").is_err());
        assert_eq!(BinaryAs::default().field_type(), FieldType::Bytes);
        assert_eq!(BinaryAs::Blob.field_type(), FieldType::BlobRef);
        let as_json: BinaryAs = serde_json::from_value(serde_json::json!("blob")).unwrap();
        assert_eq!(as_json, BinaryAs::Blob);
    }

    #[test]
    fn bytes_and_text_are_read_as_they_are() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let blobs = Blobs::default();
        let bytes = FieldValue {
            value: Some(Value::Bytes(b"ab".to_vec())),
        };
        let text = FieldValue {
            value: Some(Value::String("cd".into())),
        };
        let number = FieldValue {
            value: Some(Value::I32(1)),
        };
        rt.block_on(async {
            assert_eq!(read(&bytes, &blobs).await, Ok(Some(b"ab".to_vec())));
            assert_eq!(read(&text, &blobs).await, Ok(Some(b"cd".to_vec())));
            assert_eq!(read(&FieldValue::default(), &blobs).await, Ok(None));
            assert!(read(&number, &blobs).await.is_err());
            // Without a hub, no blob can be made.
            let err = make(b"x".to_vec(), BinaryAs::Blob, "", &blobs)
                .await
                .unwrap_err();
            assert!(err.message.starts_with("blob:"), "{err}");
            assert_eq!(
                make(b"x".to_vec(), BinaryAs::Bytes, "", &blobs).await,
                Ok(FieldValue {
                    value: Some(Value::Bytes(b"x".to_vec()))
                })
            );
        });
    }
}
