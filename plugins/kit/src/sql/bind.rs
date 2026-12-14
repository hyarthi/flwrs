//! A statement's parameter values from an event: payload fields by dot path
//! (a missing one is NULL), the event's metadata, the payload as JSON.

use super::params::{Meta, ParamRef};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::protocol::EventMetadata;
use flwrs_types::value::Value;
use pbjson_types::Timestamp;

/// The values of `params` for an event (`payload` as a value tree); the
/// cursor (the SQL source's) is `cursor`.
pub fn values(
    params: &[ParamRef],
    payload: &Value,
    meta: Option<&EventMetadata>,
    cursor: &Value,
) -> Result<Vec<Value>, String> {
    let text = |s: Option<&String>| s.map_or(Value::Null, |s| Value::String(s.clone()));
    params
        .iter()
        .map(|p| {
            Ok(match p {
                ParamRef::Field(path) => path.get(payload).cloned().unwrap_or(Value::Null),
                ParamRef::Meta(Meta::EventId) => text(meta.map(|m| &m.event_id)),
                ParamRef::Meta(Meta::TraceId) => text(meta.map(|m| &m.trace_id)),
                ParamRef::Meta(Meta::OriginNodeId) => text(meta.map(|m| &m.origin_node_id)),
                ParamRef::Meta(Meta::CreateTime) => meta
                    .and_then(|m| m.create_time.as_ref())
                    .map_or(Value::Null, |t| {
                        Value::DateTime(Timestamp {
                            seconds: t.seconds,
                            nanos: t.nanos,
                        })
                    }),
                ParamRef::Payload => Value::String(flwrs_types::json::encode(payload)?),
                ParamRef::Cursor => cursor.clone(),
            })
        })
        .collect()
}

/// The parameters' problems against the events' schema: dot paths that
/// don't resolve, and `:@cursor` where there's no cursor.
pub fn check(params: &[ParamRef], schema: &SchemaDefinition, cursor: bool) -> Vec<String> {
    params
        .iter()
        .filter_map(|p| match p {
            ParamRef::Field(path) => path.resolve(schema).err().map(|e| format!(":{path}: {e}")),
            ParamRef::Cursor if !cursor => {
                Some(":@cursor: only the SQL source's queries (emit: new) have a cursor".into())
            }
            _ => None,
        })
        .collect()
}
