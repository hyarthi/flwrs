//! Parquet: a file's rows (the record API, without Arrow). Decoding reads
//! any Parquet file: nested groups as objects, lists as arrays, maps as
//! objects (keys as text), dates and timestamps as DATETIME (UTC), times of
//! day and decimals of more than 15 digits as text, JSON columns parsed.
//! Encoding writes one optional column per declared record field: numbers,
//! text, bytes and booleans as themselves, DATETIME as timestamps
//! (microseconds, UTC), and anything nested as a JSON column.

use super::ParquetOptions;
use flwrs_plugin::schema::payload::FieldDefinition;
use flwrs_types::value::Value;

#[cfg(feature = "parquet")]
mod imp {
    use super::super::{ParquetCompression, rows};
    use super::*;
    use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
    use flwrs_types::codec::text_of;
    use parquet::basic::{
        BrotliLevel, Compression, GzipLevel, LogicalType, Repetition, TimeUnit, Type as Physical,
        ZstdLevel,
    };
    use parquet::data_type::{
        BoolType, ByteArray, ByteArrayType, DoubleType, FloatType, Int32Type, Int64Type,
    };
    use parquet::file::properties::WriterProperties;
    use parquet::file::reader::{FileReader, SerializedFileReader};
    use parquet::file::writer::SerializedFileWriter;
    use parquet::record::Field;
    use parquet::schema::types::Type;
    use pbjson_types::Timestamp;
    use std::sync::Arc;

    pub fn decode(input: &[u8]) -> Result<Vec<Value>, String> {
        let reader = SerializedFileReader::new(bytes::Bytes::copy_from_slice(input))
            .map_err(|e| format!("not a Parquet file: {e}"))?;
        open(Box::new(reader))?.collect()
    }

    /// A file's rows one at a time, row group by row group (a file on disk
    /// is read as the rows are taken, never whole).
    pub fn read_file(
        file: std::fs::File,
    ) -> Result<Box<dyn Iterator<Item = Result<Value, String>> + Send>, String> {
        let reader =
            SerializedFileReader::new(file).map_err(|e| format!("not a Parquet file: {e}"))?;
        open(Box::new(reader))
    }

    fn open(
        reader: Box<dyn FileReader>,
    ) -> Result<Box<dyn Iterator<Item = Result<Value, String>> + Send>, String> {
        // Top-level JSON columns: their text is parsed.
        let json_columns: Vec<String> = reader
            .metadata()
            .file_metadata()
            .schema()
            .get_fields()
            .iter()
            .filter(|f| f.get_basic_info().logical_type_ref() == Some(&LogicalType::Json))
            .map(|f| f.name().to_string())
            .collect();
        let rows = parquet::record::reader::RowIter::from_file_into(reader);
        Ok(Box::new(rows.map(move |row| {
            let row = row.map_err(|e| e.to_string())?;
            let mut fields = vec![];
            for (name, field) in row.get_column_iter() {
                let mut value = convert(field)?;
                if json_columns.contains(name)
                    && let Value::String(text) = &value
                {
                    let json: serde_json::Value =
                        serde_json::from_str(text).map_err(|e| format!("{name}: not JSON: {e}"))?;
                    value = flwrs_types::value::from_json_base64(&json, None)?;
                }
                fields.push((name.clone(), value));
            }
            Ok(Value::Object(fields))
        })))
    }

    fn timestamp(micros: i64) -> Value {
        Value::DateTime(Timestamp {
            seconds: micros.div_euclid(1_000_000),
            nanos: (micros.rem_euclid(1_000_000) * 1000) as i32,
        })
    }

    fn convert(field: &Field) -> Result<Value, String> {
        Ok(match field {
            Field::Null => Value::Null,
            Field::Bool(b) => Value::Bool(*b),
            Field::Byte(n) => Value::I32(i32::from(*n)),
            Field::Short(n) => Value::I32(i32::from(*n)),
            Field::Int(n) => Value::I32(*n),
            Field::Long(n) => Value::I64(*n),
            Field::UByte(n) => Value::U32(u32::from(*n)),
            Field::UShort(n) => Value::U32(u32::from(*n)),
            Field::UInt(n) => Value::U32(*n),
            Field::ULong(n) => Value::U64(*n),
            Field::Float16(n) => Value::F32(f32::from(*n)),
            Field::Float(n) => Value::F32(*n),
            Field::Double(n) => Value::F64(*n),
            Field::Decimal(d) => {
                let text = field.to_string();
                match text.parse::<f64>() {
                    Ok(f) if d.precision() <= 15 => Value::F64(f),
                    _ => Value::String(text),
                }
            }
            Field::Str(s) => Value::String(s.clone()),
            Field::Bytes(b) => Value::Bytes(b.data().to_vec()),
            Field::Date(days) => Value::DateTime(Timestamp {
                seconds: i64::from(*days) * 86_400,
                nanos: 0,
            }),
            Field::TimestampMillis(ms) => timestamp(ms.saturating_mul(1000)),
            Field::TimestampMicros(us) => timestamp(*us),
            Field::TimeMillis(_) | Field::TimeMicros(_) => Value::String(field.to_string()),
            Field::Group(row) => Value::Object(
                row.get_column_iter()
                    .map(|(k, v)| Ok((k.clone(), convert(v)?)))
                    .collect::<Result<_, String>>()?,
            ),
            Field::ListInternal(list) => Value::Array(
                list.elements()
                    .iter()
                    .map(convert)
                    .collect::<Result<_, _>>()?,
            ),
            Field::MapInternal(map) => {
                let mut fields = vec![];
                for (k, v) in map.entries() {
                    let key = match convert(k)? {
                        Value::String(s) => s,
                        other => text_of(&other)?,
                    };
                    fields.push((key, convert(v)?));
                }
                Value::Object(fields)
            }
        })
    }

    /// A column's physical type and logical annotation for a declared field.
    fn column(def: &FieldDefinition) -> (Physical, Option<LogicalType>) {
        match def.r#type() {
            FieldType::Bool => (Physical::BOOLEAN, None),
            FieldType::I32 => (Physical::INT32, None),
            FieldType::I64 | FieldType::U32 => (Physical::INT64, None),
            FieldType::U64 => (Physical::INT64, Some(LogicalType::integer(64, false))),
            FieldType::F32 => (Physical::FLOAT, None),
            FieldType::F64 => (Physical::DOUBLE, None),
            FieldType::String => (Physical::BYTE_ARRAY, Some(LogicalType::String)),
            FieldType::Bytes => (Physical::BYTE_ARRAY, None),
            FieldType::Datetime => (
                Physical::INT64,
                Some(LogicalType::timestamp(true, TimeUnit::MICROS)),
            ),
            _ => (Physical::BYTE_ARRAY, Some(LogicalType::Json)),
        }
    }

    pub fn encode(
        value: &Value,
        options: &ParquetOptions,
        record: &[FieldDefinition],
    ) -> Result<Vec<u8>, String> {
        if record.is_empty() {
            return Err("Parquet needs the record's declared fields".into());
        }
        let rows = rows(value)?;
        let error = |e: parquet::errors::ParquetError| e.to_string();
        let fields = record
            .iter()
            .map(|def| {
                let (physical, logical) = column(def);
                Type::primitive_type_builder(&def.key, physical)
                    .with_repetition(Repetition::OPTIONAL)
                    .with_logical_type(logical)
                    .build()
                    .map(Arc::new)
                    .map_err(error)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let schema = Type::group_type_builder("schema")
            .with_fields(fields)
            .build()
            .map_err(error)?;
        let compression = match options.compression {
            ParquetCompression::None => Compression::UNCOMPRESSED,
            ParquetCompression::Snappy => Compression::SNAPPY,
            ParquetCompression::Gzip => Compression::GZIP(GzipLevel::default()),
            ParquetCompression::Zstd => Compression::ZSTD(ZstdLevel::default()),
            ParquetCompression::Lz4 => Compression::LZ4_RAW,
            ParquetCompression::Brotli => Compression::BROTLI(BrotliLevel::default()),
        };
        let properties = WriterProperties::builder()
            .set_compression(compression)
            .build();
        let mut writer =
            SerializedFileWriter::new(Vec::new(), Arc::new(schema), Arc::new(properties))
                .map_err(error)?;
        for group in rows.chunks(options.row_group_rows.max(1)) {
            let mut row_group = writer.next_row_group().map_err(error)?;
            for def in record {
                let mut column_writer = row_group
                    .next_column()
                    .map_err(error)?
                    .ok_or("the writer has fewer columns than declared")?;
                let cells: Vec<&Value> = group
                    .iter()
                    .map(|row| {
                        row.iter()
                            .find(|(k, _)| *k == def.key)
                            .map_or(&Value::Null, |(_, v)| v)
                    })
                    .collect();
                let levels: Vec<i16> = cells
                    .iter()
                    .map(|v| i16::from(**v != Value::Null))
                    .collect();
                let present = cells.iter().filter(|v| ***v != Value::Null);
                let wrong = |v: &Value| {
                    format!(
                        "{}: a {} value in a {} column",
                        def.key,
                        v.type_name(),
                        def.r#type().as_str_name()
                    )
                };
                let (physical, logical) = column(def);
                match (physical, logical) {
                    (Physical::BOOLEAN, _) => {
                        let values = present
                            .map(|v| match v {
                                Value::Bool(b) => Ok(*b),
                                other => Err(wrong(other)),
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        column_writer
                            .typed::<BoolType>()
                            .write_batch(&values, Some(&levels), None)
                            .map_err(error)?;
                    }
                    (Physical::INT32, _) => {
                        let values = present
                            .map(|v| match v {
                                Value::I32(n) => Ok(*n),
                                other => Err(wrong(other)),
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        column_writer
                            .typed::<Int32Type>()
                            .write_batch(&values, Some(&levels), None)
                            .map_err(error)?;
                    }
                    (Physical::INT64, _) => {
                        let values =
                            present
                                .map(|v| match v {
                                    Value::I64(n) => Ok(*n),
                                    Value::U32(n) => Ok(i64::from(*n)),
                                    // Unsigned 64-bit: the same bits, read back as unsigned.
                                    Value::U64(n) => Ok(*n as i64),
                                    Value::DateTime(t) => Ok(t.seconds.saturating_mul(1_000_000)
                                        + i64::from(t.nanos / 1000)),
                                    other => Err(wrong(other)),
                                })
                                .collect::<Result<Vec<_>, _>>()?;
                        column_writer
                            .typed::<Int64Type>()
                            .write_batch(&values, Some(&levels), None)
                            .map_err(error)?;
                    }
                    (Physical::FLOAT, _) => {
                        let values = present
                            .map(|v| match v {
                                Value::F32(n) => Ok(*n),
                                other => Err(wrong(other)),
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        column_writer
                            .typed::<FloatType>()
                            .write_batch(&values, Some(&levels), None)
                            .map_err(error)?;
                    }
                    (Physical::DOUBLE, _) => {
                        let values = present
                            .map(|v| match v {
                                Value::F64(n) => Ok(*n),
                                other => Err(wrong(other)),
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        column_writer
                            .typed::<DoubleType>()
                            .write_batch(&values, Some(&levels), None)
                            .map_err(error)?;
                    }
                    (_, logical) => {
                        let values = present
                            .map(|v| match (v, &logical) {
                                (Value::Bytes(b), None) => Ok(ByteArray::from(b.clone())),
                                (Value::String(s), Some(LogicalType::String)) => {
                                    Ok(ByteArray::from(s.as_str()))
                                }
                                (other, Some(LogicalType::Json)) => {
                                    flwrs_types::json::encode(other)
                                        .map(|t| ByteArray::from(t.as_str()))
                                }
                                (other, _) => Err(wrong(other)),
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        column_writer
                            .typed::<ByteArrayType>()
                            .write_batch(&values, Some(&levels), None)
                            .map_err(error)?;
                    }
                }
                column_writer.close().map_err(error)?;
            }
            row_group.close().map_err(error)?;
        }
        writer.into_inner().map_err(error)
    }
}

#[cfg(feature = "parquet")]
pub use imp::{decode, encode, read_file};

#[cfg(not(feature = "parquet"))]
pub fn read_file(
    _: std::fs::File,
) -> Result<Box<dyn Iterator<Item = Result<Value, String>> + Send>, String> {
    Err("this build has no Parquet support".into())
}

#[cfg(not(feature = "parquet"))]
pub fn decode(_: &[u8]) -> Result<Vec<Value>, String> {
    Err("this build has no Parquet support".into())
}

#[cfg(not(feature = "parquet"))]
pub fn encode(_: &Value, _: &ParquetOptions, _: &[FieldDefinition]) -> Result<Vec<u8>, String> {
    Err("this build has no Parquet support".into())
}

#[cfg(all(test, feature = "parquet"))]
mod tests {
    use super::super::ParquetCompression;
    use super::*;
    use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
    use pbjson_types::Timestamp;

    fn def(key: &str, t: FieldType) -> FieldDefinition {
        FieldDefinition {
            key: key.into(),
            r#type: t as i32,
            ..Default::default()
        }
    }

    #[test]
    fn round_trips_every_column_type() {
        let record = vec![
            def("b", FieldType::Bool),
            def("i", FieldType::I32),
            def("l", FieldType::I64),
            def("u", FieldType::U64),
            def("f", FieldType::F64),
            def("s", FieldType::String),
            def("raw", FieldType::Bytes),
            def("t", FieldType::Datetime),
            FieldDefinition {
                nested_type_definition: Some(Box::new(def("", FieldType::I64))),
                ..def("list", FieldType::Array)
            },
        ];
        let when = Timestamp {
            seconds: 1_765_000_000,
            nanos: 123_000,
        };
        let full = Value::Object(vec![
            ("b".into(), Value::Bool(true)),
            ("i".into(), Value::I32(-3)),
            ("l".into(), Value::I64(1 << 40)),
            ("u".into(), Value::U64(u64::MAX)),
            ("f".into(), Value::F64(0.5)),
            ("s".into(), Value::String("hé".into())),
            ("raw".into(), Value::Bytes(vec![0, 255])),
            ("t".into(), Value::DateTime(when)),
            (
                "list".into(),
                Value::Array(vec![Value::I64(1), Value::I64(2)]),
            ),
        ]);
        let sparse = Value::Object(vec![("i".into(), Value::I32(9))]);
        for compression in [
            ParquetCompression::Snappy,
            ParquetCompression::Zstd,
            ParquetCompression::None,
        ] {
            let options = ParquetOptions {
                compression,
                row_group_rows: 1,
            };
            let file = encode(
                &Value::Array(vec![full.clone(), sparse.clone()]),
                &options,
                &record,
            )
            .unwrap();
            assert_eq!(&file[..4], b"PAR1");
            let back = decode(&file).unwrap();
            assert_eq!(back.len(), 2);
            assert_eq!(back[0], full);
            let Value::Object(fields) = &back[1] else {
                panic!()
            };
            assert_eq!(fields.len(), record.len());
            assert!(
                fields
                    .iter()
                    .all(|(k, v)| (k == "i") == (*v != Value::Null))
            );
        }
    }

    #[test]
    fn refuses_values_of_another_type_and_bad_files() {
        let record = vec![def("n", FieldType::I32)];
        let e = encode(
            &Value::Object(vec![("n".into(), Value::String("1".into()))]),
            &ParquetOptions::default(),
            &record,
        )
        .unwrap_err();
        assert_eq!(e, "n: a STRING value in a I32 column");
        assert!(decode(b"PAR1 nope").is_err());
    }
}
