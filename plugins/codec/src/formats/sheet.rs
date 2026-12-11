//! Spreadsheets: a workbook's sheet as rows. Decoding reads XLSX, XLSM,
//! XLSB, XLS and ODS (calamine; the kind is told from the bytes); encoding
//! writes XLSX (rust_xlsxwriter). Cells keep their types: numbers, text,
//! booleans (whole numbers as integers: sheets store every number as a
//! float), dates (as DATETIME, taken as UTC), error cells as their text
//! (`#DIV/0!`), empty cells as null.

use super::SheetOptions;
use flwrs_plugin::schema::payload::FieldDefinition;
use flwrs_types::value::Value;

#[cfg(feature = "spreadsheet")]
mod imp {
    use super::*;
    use calamine::{Data, Reader, open_workbook_auto_from_rs};
    use flwrs_types::codec::shape::parse_datetime;
    use flwrs_types::codec::text_of;
    use pbjson_types::Timestamp;
    use rust_xlsxwriter::{ExcelDateTime, Format, Workbook};
    use std::io::Cursor;

    pub fn decode(input: &[u8], options: &SheetOptions) -> Result<Vec<Value>, String> {
        let mut workbook = open_workbook_auto_from_rs(Cursor::new(input)).map_err(|e| {
            format!("not a spreadsheet this plugin reads (XLSX, XLSM, XLSB, XLS, ODS): {e}")
        })?;
        let names = workbook.sheet_names();
        let name = match &options.sheet {
            Some(name) if names.contains(name) => name.clone(),
            Some(name) => {
                return Err(format!(
                    "no sheet named {name:?} (the workbook has {names:?})"
                ));
            }
            None => names.first().cloned().ok_or("the workbook has no sheets")?,
        };
        let range = workbook
            .worksheet_range(&name)
            .map_err(|e| format!("sheet {name:?}: {e}"))?;
        let mut rows = range.rows().skip(options.skip_rows as usize);
        let mut names: Vec<String> = options.columns.clone();
        if options.header {
            let header = rows.next().unwrap_or_default();
            if names.is_empty() {
                names = header
                    .iter()
                    .map(|c| text_of(&cell(c)).unwrap_or_default().trim().to_string())
                    .collect();
            }
        }
        let mut out = vec![];
        for row in rows {
            if row.iter().all(|c| matches!(c, Data::Empty)) {
                continue;
            }
            let mut fields: Vec<(String, Value)> = vec![];
            for (i, c) in row.iter().enumerate() {
                let value = cell(c);
                let name = match names.get(i) {
                    Some(n) if !n.is_empty() => n.clone(),
                    // A cell outside the named columns: kept only if it holds something.
                    _ if value == Value::Null => continue,
                    _ => format!("column_{}", i + 1),
                };
                if fields.iter().any(|(k, _)| *k == name) {
                    return Err(format!("two columns are named {name:?}"));
                }
                fields.push((name, value));
            }
            out.push(Value::Object(fields));
        }
        Ok(out)
    }

    fn cell(c: &Data) -> Value {
        match c {
            Data::Empty => Value::Null,
            Data::Int(i) => Value::I64(*i),
            // Sheets keep every number as a float: whole ones are integers
            // (a column with fractions still widens to F64).
            Data::Float(f) if f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0 => {
                Value::I64(*f as i64)
            }
            Data::Float(f) => Value::F64(*f),
            Data::String(s) => Value::String(s.clone()),
            Data::Bool(b) => Value::Bool(*b),
            Data::DateTime(d) if d.is_duration() => Value::F64(d.as_f64()),
            Data::DateTime(d) => match d.as_datetime() {
                Some(t) => {
                    let t = t.and_utc();
                    Value::DateTime(Timestamp {
                        seconds: t.timestamp(),
                        nanos: t.timestamp_subsec_nanos() as i32,
                    })
                }
                None => Value::F64(d.as_f64()),
            },
            Data::DateTimeIso(s) => parse_datetime(s)
                .map(Value::DateTime)
                .unwrap_or_else(|_| Value::String(s.clone())),
            Data::DurationIso(s) => Value::String(s.clone()),
            Data::Error(e) => Value::String(e.to_string()),
        }
    }

    pub fn encode(
        value: &Value,
        options: &SheetOptions,
        record: &[FieldDefinition],
    ) -> Result<Vec<u8>, String> {
        let rows = super::super::rows(value)?;
        let mut columns = options.columns.clone();
        if columns.is_empty() {
            columns = record.iter().map(|d| d.key.clone()).collect();
        }
        if columns.is_empty() {
            for row in &rows {
                for (k, _) in row {
                    if !columns.contains(k) {
                        columns.push(k.clone());
                    }
                }
            }
        }
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet
            .set_name(options.sheet.as_deref().unwrap_or("Sheet1"))
            .map_err(|e| format!("sheet name: {e}"))?;
        let bold = Format::new().set_bold();
        let dates = Format::new().set_num_format("yyyy-mm-dd hh:mm:ss");
        let error = |e: rust_xlsxwriter::XlsxError| e.to_string();
        let mut r: u32 = 0;
        if options.header {
            for (c, name) in columns.iter().enumerate() {
                sheet
                    .write_string_with_format(0, col(c)?, name, &bold)
                    .map_err(error)?;
            }
            r = 1;
        }
        for row in rows {
            for (c, name) in columns.iter().enumerate() {
                let Some((_, v)) = row.iter().find(|(k, _)| k == name) else {
                    continue;
                };
                let c = col(c)?;
                match v {
                    Value::Null => {}
                    Value::Bool(b) => {
                        sheet.write_boolean(r, c, *b).map_err(error)?;
                    }
                    Value::I32(_) | Value::U32(_) | Value::F32(_) | Value::F64(_) => {
                        let n: f64 = text_of(v)?.parse().unwrap_or(f64::NAN);
                        sheet.write_number(r, c, n).map_err(error)?;
                    }
                    // Beyond 2^53 a spreadsheet number loses digits: text then.
                    Value::I64(n) if n.unsigned_abs() <= 1 << 53 => {
                        sheet.write_number(r, c, *n as f64).map_err(error)?;
                    }
                    Value::U64(n) if *n <= 1 << 53 => {
                        sheet.write_number(r, c, *n as f64).map_err(error)?;
                    }
                    // Whole seconds: what the cell's format shows.
                    Value::DateTime(t) => {
                        let d = ExcelDateTime::from_timestamp(t.seconds).map_err(error)?;
                        sheet
                            .write_datetime_with_format(r, c, &d, &dates)
                            .map_err(error)?;
                    }
                    other => {
                        sheet.write_string(r, c, text_of(other)?).map_err(error)?;
                    }
                }
            }
            r = r.checked_add(1).ok_or("too many rows")?;
        }
        workbook.save_to_buffer().map_err(error)
    }

    fn col(i: usize) -> Result<u16, String> {
        u16::try_from(i).map_err(|_| "too many columns for a sheet".to_string())
    }
}

#[cfg(feature = "spreadsheet")]
pub use imp::{decode, encode};

#[cfg(not(feature = "spreadsheet"))]
pub fn decode(_: &[u8], _: &SheetOptions) -> Result<Vec<Value>, String> {
    Err("this build has no spreadsheet support".into())
}

#[cfg(not(feature = "spreadsheet"))]
pub fn encode(_: &Value, _: &SheetOptions, _: &[FieldDefinition]) -> Result<Vec<u8>, String> {
    Err("this build has no spreadsheet support".into())
}

#[cfg(all(test, feature = "spreadsheet"))]
mod tests {
    use super::*;
    use pbjson_types::Timestamp;

    fn row(fields: Vec<(&str, Value)>) -> Value {
        Value::Object(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    #[test]
    fn round_trips_typed_cells() {
        let when = Timestamp {
            seconds: 1_765_000_000,
            nanos: 0,
        };
        let rows = Value::Array(vec![
            row(vec![
                ("id", Value::I64(1)),
                ("name", Value::String("Tea".into())),
                ("ok", Value::Bool(true)),
                ("when", Value::DateTime(when)),
            ]),
            row(vec![("id", Value::I64(2)), ("price", Value::F64(3.5))]),
        ]);
        let options = SheetOptions::default();
        let xlsx = encode(&rows, &options, &[]).unwrap();
        assert_eq!(&xlsx[..2], b"PK");
        let back = decode(&xlsx, &options).unwrap();
        assert_eq!(
            back,
            vec![
                row(vec![
                    ("id", Value::I64(1)),
                    ("name", Value::String("Tea".into())),
                    ("ok", Value::Bool(true)),
                    ("when", Value::DateTime(when)),
                    ("price", Value::Null),
                ]),
                row(vec![
                    ("id", Value::I64(2)),
                    ("name", Value::Null),
                    ("ok", Value::Null),
                    ("when", Value::Null),
                    ("price", Value::F64(3.5)),
                ]),
            ]
        );
    }

    #[test]
    fn sheets_by_name_skipped_rows_and_no_header() {
        let rows = Value::Array(vec![row(vec![
            ("a", Value::String("x".into())),
            ("b", Value::I64(5)),
        ])]);
        let named = SheetOptions {
            sheet: Some("Data".into()),
            ..Default::default()
        };
        let xlsx = encode(&rows, &named, &[]).unwrap();
        assert!(decode(&xlsx, &SheetOptions::default()).is_ok());
        let e = decode(
            &xlsx,
            &SheetOptions {
                sheet: Some("Nope".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(e.contains("no sheet named"), "{e}");
        let plain = SheetOptions {
            header: false,
            skip_rows: 1,
            ..Default::default()
        };
        assert_eq!(
            decode(&xlsx, &plain).unwrap(),
            vec![row(vec![
                ("column_1", Value::String("x".into())),
                ("column_2", Value::I64(5))
            ])]
        );
        assert!(decode(b"not a workbook", &SheetOptions::default()).is_err());
    }
}
