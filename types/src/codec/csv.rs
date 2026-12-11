//! CSV (and TSV, or any single-character delimiter): a document is a list of
//! rows, each an object of text cells named by the header row (or by
//! `columns`, or `column_1` …). Cells stay text until shaped to a schema
//! ([`super::shape`] with text conversion). Encoding writes rows (objects)
//! with a header; numbers and booleans as text, datetimes as RFC 3339, bytes
//! as base64, nested values as JSON.

use super::CsvOptions;
use crate::value::Value;

/// The rows of a CSV document.
#[cfg(feature = "csv")]
pub fn decode(input: &[u8], options: &CsvOptions) -> Result<Vec<Value>, String> {
    Rows::new(std::io::BufReader::new(input), options)?.collect()
}

/// A CSV document's rows, read one at a time (a stream of any length).
#[cfg(feature = "csv")]
pub struct Rows<R: std::io::Read> {
    records: ::csv::ByteRecordsIntoIter<R>,
    names: Vec<String>,
    empty_is_null: bool,
}

#[cfg(feature = "csv")]
impl<R: std::io::BufRead> Rows<R> {
    /// Reads the header (when `options.header`) right away.
    pub fn new(mut input: R, options: &CsvOptions) -> Result<Rows<R>, String> {
        // A byte order mark isn't part of the first cell.
        if input
            .fill_buf()
            .map_err(|e| e.to_string())?
            .starts_with(b"\xEF\xBB\xBF")
        {
            input.consume(3);
        }
        let mut records = ::csv::ReaderBuilder::new()
            .delimiter(ascii(options.delimiter, "delimiter")?)
            .quote(ascii(options.quote, "quote")?)
            .comment(options.comment.map(|c| ascii(c, "comment")).transpose()?)
            .trim(if options.trim {
                ::csv::Trim::All
            } else {
                ::csv::Trim::None
            })
            .has_headers(false)
            .flexible(true)
            .from_reader(input)
            .into_byte_records();
        let mut names: Vec<String> = options.columns.clone();
        if options.header
            && let Some(first) = records.next()
        {
            let first = first.map_err(|e| e.to_string())?;
            let line = first.position().map_or(1, |p| p.line());
            let header: Vec<String> = first
                .iter()
                .map(|c| text(c, line).map(|t| t.trim().to_string()))
                .collect::<Result<_, _>>()?;
            if names.is_empty() {
                names = header;
            }
        }
        for (i, name) in names.iter().enumerate() {
            if name.is_empty() {
                return Err(format!("column {} has no name", i + 1));
            }
            if names[..i].contains(name) {
                return Err(format!("two columns are named {name:?}"));
            }
        }
        Ok(Rows {
            records,
            names,
            empty_is_null: options.empty_is_null,
        })
    }

    /// The column names (from the header or the options).
    pub fn names(&self) -> &[String] {
        &self.names
    }

    fn row(&self, record: ::csv::ByteRecord) -> Result<Option<Value>, String> {
        let line = record.position().map_or(0, |p| p.line());
        // A blank line isn't a row.
        if record.len() == 1 && record[0].is_empty() {
            return Ok(None);
        }
        let names = &self.names;
        if !names.is_empty() && record.len() > names.len() {
            return Err(format!(
                "line {line}: {} cells, but {} columns",
                record.len(),
                names.len()
            ));
        }
        let mut row = Vec::with_capacity(record.len());
        for (i, cell) in record.iter().enumerate() {
            let name = names
                .get(i)
                .cloned()
                .unwrap_or_else(|| format!("column_{}", i + 1));
            let value = if cell.is_empty() && self.empty_is_null {
                Value::Null
            } else {
                Value::String(text(cell, line)?)
            };
            row.push((name, value));
        }
        Ok(Some(Value::Object(row)))
    }
}

#[cfg(feature = "csv")]
impl<R: std::io::BufRead> Iterator for Rows<R> {
    type Item = Result<Value, String>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let record = match self.records.next()? {
                Ok(r) => r,
                Err(e) => return Some(Err(e.to_string())),
            };
            match self.row(record) {
                Ok(Some(row)) => return Some(Ok(row)),
                Ok(None) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

#[cfg(feature = "csv")]
fn text(cell: &[u8], line: u64) -> Result<String, String> {
    String::from_utf8(cell.to_vec()).map_err(|_| format!("line {line}: not UTF-8 text"))
}

/// Rows (an array of objects, or one object) as a CSV document.
#[cfg(feature = "csv")]
pub fn encode(value: &Value, options: &CsvOptions) -> Result<Vec<u8>, String> {
    let rows: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) | Value::Map(_) => vec![value],
        other => {
            return Err(format!(
                "CSV holds rows (objects), not a {}",
                other.type_name()
            ));
        }
    };
    let fields = |row: &Value| -> Result<Vec<(String, Value)>, String> {
        match row {
            Value::Object(f) => Ok(f.clone()),
            Value::Map(m) => Ok(m.clone().into_iter().collect()),
            other => Err(format!(
                "a CSV row is an object, not a {}",
                other.type_name()
            )),
        }
    };
    let mut names = options.columns.clone();
    if names.is_empty() {
        for row in &rows {
            for (key, _) in fields(row)? {
                if !names.contains(&key) {
                    names.push(key);
                }
            }
        }
    }
    let mut writer = ::csv::WriterBuilder::new()
        .delimiter(ascii(options.delimiter, "delimiter")?)
        .quote(ascii(options.quote, "quote")?)
        .from_writer(vec![]);
    if options.header {
        writer.write_record(&names).map_err(|e| e.to_string())?;
    }
    for row in rows {
        let row = fields(row)?;
        let cells: Vec<String> = names
            .iter()
            .map(|name| match row.iter().find(|(k, _)| k == name) {
                Some((_, v)) => super::text_of(v),
                None => Ok(String::new()),
            })
            .collect::<Result<_, _>>()?;
        writer.write_record(&cells).map_err(|e| e.to_string())?;
    }
    writer.into_inner().map_err(|e| e.to_string())
}

#[cfg(feature = "csv")]
fn ascii(c: char, what: &str) -> Result<u8, String> {
    u8::try_from(c)
        .ok()
        .filter(u8::is_ascii)
        .ok_or_else(|| format!("the {what} must be one ASCII character, not {c:?}"))
}

#[cfg(not(feature = "csv"))]
pub fn decode(_: &[u8], _: &CsvOptions) -> Result<Vec<Value>, String> {
    Err(super::not_built("CSV"))
}

#[cfg(not(feature = "csv"))]
pub fn encode(_: &Value, _: &CsvOptions) -> Result<Vec<u8>, String> {
    Err(super::not_built("CSV"))
}

#[cfg(all(test, feature = "csv"))]
mod tests {
    use super::*;

    fn s(t: &str) -> Value {
        Value::String(t.into())
    }

    #[test]
    fn rows_by_header_with_quotes_and_empties() {
        let input = "\u{feff}id,name,note\n1,\"Smith, J\",\n2,\"say \"\"hi\"\"\",x\n\n3,Ann\n";
        let rows = decode(input.as_bytes(), &CsvOptions::default()).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0],
            Value::Object(vec![
                ("id".into(), s("1")),
                ("name".into(), s("Smith, J")),
                ("note".into(), Value::Null),
            ])
        );
        assert_eq!(
            rows[1],
            Value::Object(vec![
                ("id".into(), s("2")),
                ("name".into(), s("say \"hi\"")),
                ("note".into(), s("x")),
            ])
        );
        // A short row has fewer fields; a long one is an error.
        assert_eq!(
            rows[2],
            Value::Object(vec![("id".into(), s("3")), ("name".into(), s("Ann"))])
        );
        let e = decode(b"a,b\n1,2,3\n", &CsvOptions::default()).unwrap_err();
        assert_eq!(e, "line 2: 3 cells, but 2 columns");
    }

    #[test]
    fn tabs_no_header_comments() {
        let options = CsvOptions {
            delimiter: '\t',
            header: false,
            comment: Some('#'),
            ..Default::default()
        };
        let rows = decode(b"# readings\n1\t2.5\n", &options).unwrap();
        assert_eq!(
            rows,
            vec![Value::Object(vec![
                ("column_1".into(), s("1")),
                ("column_2".into(), s("2.5"))
            ])]
        );
        let named = CsvOptions {
            columns: vec!["a".into(), "b".into()],
            ..options
        };
        let rows = decode(b"1\t2\n", &named).unwrap();
        assert_eq!(
            rows,
            vec![Value::Object(vec![
                ("a".into(), s("1")),
                ("b".into(), s("2"))
            ])]
        );
        assert!(
            decode(b"a,a\n", &CsvOptions::default())
                .unwrap_err()
                .contains("two columns")
        );
    }

    #[test]
    fn encodes_rows_with_a_header() {
        let rows = Value::Array(vec![
            Value::Object(vec![
                ("id".into(), Value::I64(1)),
                ("name".into(), s("a,b")),
            ]),
            Value::Object(vec![
                ("id".into(), Value::I64(2)),
                ("ok".into(), Value::Bool(true)),
            ]),
        ]);
        let text = String::from_utf8(encode(&rows, &CsvOptions::default()).unwrap()).unwrap();
        assert_eq!(text, "id,name,ok\n1,\"a,b\",\n2,,true\n");
    }
}
