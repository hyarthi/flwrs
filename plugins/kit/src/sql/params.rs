//! Named parameters in the user's SQL: `:field`, `:a.b[0]` (a dot path into
//! the event's payload), and the event's own values `:@event_id`,
//! `:@trace_id`, `:@origin_node_id`, `:@create_time`, `:@payload` (the whole
//! payload as JSON text); the SQL source's `:@cursor`. They're replaced by the back-end's placeholders;
//! the text is otherwise passed on as it is.
//!
//! The scanner knows enough SQL to leave parameters alone where they aren't
//! ones: string literals (`'…'`, `E'…'` with backslash escapes),
//! quoted identifiers (`"…"`), dollar-quoted strings (`$tag$…$tag$`),
//! comments (`-- …`, nested `/* … */`), casts (`::`) and named arguments
//! (`:=`). Positional parameters (`$1`) are refused: the plugin numbers them.
//! In MySQL's style ([`Placeholders::Positional`]) it reads MySQL's lexis
//! instead: backslash escapes in `'…'` and `"…"` strings, `` `…` `` names,
//! `#` comments, `-- ` only before a space, no dollar quotes.

use flwrs_types::path::Path as DotPath;

/// What a parameter takes its value from.
#[derive(Debug, Clone, PartialEq)]
pub enum ParamRef {
    /// A dot path into the payload.
    Field(DotPath),
    /// One of the event's metadata values.
    Meta(Meta),
    /// The whole payload, as JSON text.
    Payload,
    /// The SQL source's cursor: the last confirmed row's cursor column.
    Cursor,
}

/// The event's own values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Meta {
    EventId,
    TraceId,
    OriginNodeId,
    /// When the event was made (a timestamp).
    CreateTime,
}

impl ParamRef {
    /// As written after the `:`.
    pub fn name(&self) -> String {
        match self {
            ParamRef::Field(p) => p.to_string(),
            ParamRef::Meta(Meta::EventId) => "@event_id".into(),
            ParamRef::Meta(Meta::TraceId) => "@trace_id".into(),
            ParamRef::Meta(Meta::OriginNodeId) => "@origin_node_id".into(),
            ParamRef::Meta(Meta::CreateTime) => "@create_time".into(),
            ParamRef::Payload => "@payload".into(),
            ParamRef::Cursor => "@cursor".into(),
        }
    }
}

/// How a back-end writes its placeholders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placeholders {
    /// `$1`, `$2`, …; a name used twice is one parameter (Postgres).
    Numbered,
    /// `?` per use, in order (MySQL).
    Positional,
    /// `?1`, `?2`, …; a name used twice is one parameter (SQLite: its
    /// `$name` parameters would be numbered by first appearance, and `?`
    /// written by the user is refused).
    Indexed,
}

/// A statement with its parameters numbered.
#[derive(Debug, Clone, PartialEq)]
pub struct Statement {
    /// The SQL with placeholders.
    pub sql: String,
    /// The parameters, by placeholder (`$1` is `params[0]`; positional: in
    /// order of use).
    pub params: Vec<ParamRef>,
}

/// The longest statement taken (a guard against runaway settings).
pub const MAX_SQL_BYTES: usize = 1024 * 1024;

fn ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The SQL's named parameters replaced by placeholders.
pub fn parse(sql: &str, style: Placeholders) -> Result<Statement, String> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(format!("longer than {MAX_SQL_BYTES} bytes"));
    }
    if sql.trim().is_empty() {
        return Err("empty".into());
    }
    let mysql = style == Placeholders::Positional;
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut params: Vec<ParamRef> = vec![];
    let mut i = 0;
    // Line of position i, for messages.
    let line = |i: usize| chars[..i].iter().filter(|c| **c == '\n').count() + 1;
    while i < chars.len() {
        let c = chars[i];
        let prev = (i > 0).then(|| chars[i - 1]);
        let next = chars.get(i + 1).copied();
        match c {
            '\'' => {
                // E'…' takes backslash escapes.
                let escapes = mysql
                    || matches!(prev, Some('E' | 'e')) && !(i >= 2 && ident_char(chars[i - 2]));
                let start = i;
                out.push(c);
                i += 1;
                loop {
                    let Some(&c) = chars.get(i) else {
                        return Err(format!("line {}: a string isn't closed", line(start)));
                    };
                    out.push(c);
                    i += 1;
                    if escapes && c == '\\' {
                        if let Some(&n) = chars.get(i) {
                            out.push(n);
                            i += 1;
                        }
                    } else if c == '\'' {
                        if chars.get(i) == Some(&'\'') {
                            out.push('\'');
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            '"' | '`' if c == '"' || mysql => {
                // A quoted name (MySQL: `name`, and "…" a string unless
                // ANSI_QUOTES; either way nothing to replace inside).
                let quote = c;
                let start = i;
                out.push(c);
                i += 1;
                loop {
                    let Some(&c) = chars.get(i) else {
                        return Err(format!("line {}: a quoted name isn't closed", line(start)));
                    };
                    out.push(c);
                    i += 1;
                    if mysql && quote == '"' && c == '\\' {
                        if let Some(&n) = chars.get(i) {
                            out.push(n);
                            i += 1;
                        }
                    } else if c == quote {
                        if chars.get(i) == Some(&quote) {
                            out.push(quote);
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            '-' if next == Some('-')
                && (!mysql || chars.get(i + 2).is_none_or(|c| c.is_whitespace())) =>
            {
                while i < chars.len() && chars[i] != '\n' {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            '#' if mysql => {
                while i < chars.len() && chars[i] != '\n' {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            '/' if next == Some('*') => {
                let start = i;
                let mut depth = 0;
                loop {
                    match (chars.get(i), chars.get(i + 1)) {
                        (Some('/'), Some('*')) => {
                            depth += 1;
                            out.push_str("/*");
                            i += 2;
                        }
                        (Some('*'), Some('/')) => {
                            depth -= 1;
                            out.push_str("*/");
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        (Some(&c), _) => {
                            out.push(c);
                            i += 1;
                        }
                        (None, _) => {
                            return Err(format!("line {}: a comment isn't closed", line(start)));
                        }
                    }
                }
            }
            '$' if mysql || prev.is_some_and(ident_char) => {
                // Part of a name (`a$b`).
                out.push(c);
                i += 1;
            }
            '$' if next.is_some_and(|n| n.is_ascii_digit()) => {
                return Err(format!(
                    "line {}: positional parameters ($1) aren't taken: name the field (:name)",
                    line(i)
                ));
            }
            '$' => {
                // A dollar quote: $tag$ … $tag$ (tag may be empty).
                let mut j = i + 1;
                while j < chars.len() && ident_char(chars[j]) {
                    j += 1;
                }
                if chars.get(j) != Some(&'$') {
                    out.push(c);
                    i += 1;
                    continue;
                }
                let tag: String = chars[i..=j].iter().collect();
                let tag_chars: Vec<char> = tag.chars().collect();
                let start = i;
                out.push_str(&tag);
                i = j + 1;
                loop {
                    if i >= chars.len() {
                        return Err(format!(
                            "line {}: a dollar-quoted string isn't closed",
                            line(start)
                        ));
                    }
                    if chars[i..].starts_with(&tag_chars) {
                        out.push_str(&tag);
                        i += tag_chars.len();
                        break;
                    }
                    out.push(chars[i]);
                    i += 1;
                }
            }
            '?' if style != Placeholders::Numbered => {
                return Err(format!(
                    "line {}: positional parameters (?) aren't taken: name the field (:name)",
                    line(i)
                ));
            }
            ':' if next == Some(':') => {
                out.push_str("::");
                i += 2;
            }
            ':' if next == Some('=') => {
                out.push_str(":=");
                i += 2;
            }
            ':' if next.is_some_and(|n| ident_start(n) || n == '@') => {
                let start = i;
                let mut j = i + 1;
                let reference = if next == Some('@') {
                    j += 1;
                    while j < chars.len() && ident_char(chars[j]) {
                        j += 1;
                    }
                    let name: String = chars[i + 2..j].iter().collect();
                    match name.as_str() {
                        "event_id" => ParamRef::Meta(Meta::EventId),
                        "trace_id" => ParamRef::Meta(Meta::TraceId),
                        "origin_node_id" => ParamRef::Meta(Meta::OriginNodeId),
                        "create_time" => ParamRef::Meta(Meta::CreateTime),
                        "payload" => ParamRef::Payload,
                        "cursor" => ParamRef::Cursor,
                        other => {
                            return Err(format!(
                                "line {}: :@{other}: one of :@event_id, :@trace_id, :@origin_node_id, :@create_time, :@payload, :@cursor",
                                line(start)
                            ));
                        }
                    }
                } else {
                    // A dot path: names, `.name`, `[n]`.
                    loop {
                        while j < chars.len() && ident_char(chars[j]) {
                            j += 1;
                        }
                        match chars.get(j) {
                            Some('.') if chars.get(j + 1).copied().is_some_and(ident_start) => {
                                j += 1;
                            }
                            Some('[') if chars.get(j + 1).is_some_and(|c| c.is_ascii_digit()) => {
                                let mut k = j + 1;
                                while k < chars.len() && chars[k].is_ascii_digit() {
                                    k += 1;
                                }
                                if chars.get(k) != Some(&']') {
                                    break;
                                }
                                j = k + 1;
                                if chars.get(j) == Some(&'.')
                                    && chars.get(j + 1).copied().is_some_and(ident_start)
                                {
                                    j += 1;
                                } else {
                                    break;
                                }
                            }
                            _ => break,
                        }
                    }
                    let text: String = chars[i + 1..j].iter().collect();
                    let path = DotPath::parse(&text)
                        .map_err(|e| format!("line {}: :{text}: {e}", line(start)))?;
                    ParamRef::Field(path)
                };
                let n = match style {
                    Placeholders::Numbered | Placeholders::Indexed => {
                        match params.iter().position(|p| *p == reference) {
                            Some(k) => k + 1,
                            None => {
                                params.push(reference);
                                params.len()
                            }
                        }
                    }
                    Placeholders::Positional => {
                        params.push(reference);
                        params.len()
                    }
                };
                match style {
                    Placeholders::Numbered => out.push_str(&format!("${n}")),
                    Placeholders::Positional => out.push('?'),
                    Placeholders::Indexed => out.push_str(&format!("?{n}")),
                }
                i = j;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(Statement { sql: out, params })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered(sql: &str) -> (String, Vec<String>) {
        let s = parse(sql, Placeholders::Numbered).unwrap();
        (s.sql, s.params.iter().map(ParamRef::name).collect())
    }

    #[test]
    fn names_become_placeholders() {
        assert_eq!(
            numbered("INSERT INTO t (a, b, c) VALUES (:a, :reading.value, :a)"),
            (
                "INSERT INTO t (a, b, c) VALUES ($1, $2, $1)".into(),
                vec!["a".into(), "reading.value".into()]
            )
        );
        assert_eq!(
            numbered("SELECT :items[2].name, :@event_id, :@payload::jsonb"),
            (
                "SELECT $1, $2, $3::jsonb".into(),
                vec![
                    "items[2].name".into(),
                    "@event_id".into(),
                    "@payload".into()
                ]
            )
        );
        let s = parse("SELECT :a, :b, :a", Placeholders::Positional).unwrap();
        assert_eq!(s.sql, "SELECT ?, ?, ?");
        assert_eq!(s.params.len(), 3);
        let s = parse("SELECT :a, :b, :a", Placeholders::Indexed).unwrap();
        assert_eq!(s.sql, "SELECT ?1, ?2, ?1");
        assert_eq!(s.params.len(), 2);
        // `?` is Postgres' jsonb operator, SQLite's placeholder.
        assert_eq!(numbered("SELECT j ? 'k'").0, "SELECT j ? 'k'");
        let err = parse("SELECT ?1", Placeholders::Indexed).unwrap_err();
        assert!(err.contains("positional parameters (?)"), "{err}");
        assert_eq!(
            parse("SELECT '?', \"?\" -- ?", Placeholders::Indexed)
                .unwrap()
                .sql,
            "SELECT '?', \"?\" -- ?"
        );
    }

    #[test]
    fn leaves_other_text_alone() {
        let sql = "SELECT ':a', E'\\':b', \"x:y\", $$ :c $$, $t$ :d $t$, a::int, \
                   f(x := 1), a$b -- :e\n/* :f /* :g */ */ FROM t";
        assert_eq!(numbered(sql), (sql.to_string(), vec![]));
        assert_eq!(numbered("SELECT 'it''s :x', :y").0, "SELECT 'it''s :x', $1");
        // A sentence ending with a colon isn't a parameter.
        assert_eq!(numbered("SELECT 1 -- note:\n").1, Vec::<String>::new());
    }

    #[test]
    fn mysql_lexis() {
        let mysql = |sql: &str| parse(sql, Placeholders::Positional);
        let sql = "SELECT 'it\\'s :a', \"say \\\":b\", `odd:c``name`, a$b, x -- :d\n\
                   # :e\n/* :f */ FROM t WHERE v = :v";
        let s = mysql(sql).unwrap();
        assert_eq!(
            s.params.iter().map(ParamRef::name).collect::<Vec<_>>(),
            ["v"]
        );
        assert!(s.sql.ends_with("v = ?"), "{}", s.sql);
        // `--` without a space is two minuses.
        let s = mysql("SELECT 1--:a").unwrap();
        assert_eq!(s.sql, "SELECT 1--?");
        assert!(
            mysql("SELECT ?")
                .unwrap_err()
                .contains("positional parameters (?)")
        );
        assert!(mysql("SELECT `a").unwrap_err().contains("quoted name"));
    }

    #[test]
    fn refusals() {
        for (sql, needle) in [
            ("SELECT $1", "positional"),
            ("SELECT 'a", "string isn't closed"),
            ("SELECT \"a", "quoted name"),
            ("SELECT $x$ a", "dollar-quoted"),
            ("SELECT /* a", "comment"),
            ("SELECT :@nope", ":@event_id"),
            ("  ", "empty"),
        ] {
            let err = parse(sql, Placeholders::Numbered).unwrap_err();
            assert!(err.contains(needle), "{sql}: {err}");
        }
        assert!(
            parse("SELECT 1,\n\n $2", Placeholders::Numbered)
                .unwrap_err()
                .starts_with("line 3")
        );
    }
}
