//! Subjects: dot-separated tokens; in subscriptions and filters `*` stands
//! for one token and `>` (last) for one or more.

/// Problems with a subject (`wildcards`: a filter, which may use them).
pub fn check(subject: &str, wildcards: bool) -> Result<(), String> {
    if subject.is_empty() {
        return Err("a subject can't be empty".into());
    }
    if subject.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{subject:?}: no spaces or control characters"));
    }
    let tokens: Vec<&str> = subject.split('.').collect();
    for (i, token) in tokens.iter().enumerate() {
        if token.is_empty() {
            return Err(format!("{subject:?}: an empty token"));
        }
        let wild = *token == "*" || *token == ">";
        if wild && !wildcards {
            return Err(format!("{subject:?}: no wildcards here"));
        }
        if *token == ">" && i + 1 != tokens.len() {
            return Err(format!("{subject:?}: `>` only as the last token"));
        }
        if !wild && (token.contains('*') || token.contains('>')) && wildcards {
            return Err(format!(
                "{subject:?}: `*` and `>` stand for whole tokens only"
            ));
        }
    }
    Ok(())
}

/// Whether `subject` (no wildcards) matches `filter`.
pub fn matches(filter: &str, subject: &str) -> bool {
    let mut f = filter.split('.');
    let mut s = subject.split('.');
    loop {
        match (f.next(), s.next()) {
            (Some(">"), Some(_)) => return true,
            (Some("*"), Some(_)) => {}
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// A guard: the subjects events may name (filters with wildcards).
#[derive(Debug, Clone, Default)]
pub struct Allowed(Vec<String>);

impl Allowed {
    /// The guard for `filters`, every problem.
    pub fn new(filters: &[String]) -> Result<Allowed, Vec<String>> {
        let problems: Vec<String> = filters
            .iter()
            .filter_map(|f| {
                check(f, true)
                    .err()
                    .map(|e| format!("allowed_subjects: {e}"))
            })
            .collect();
        if problems.is_empty() {
            Ok(Allowed(filters.to_vec()))
        } else {
            Err(problems)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// An event's subject, checked: a subject without wildcards that one
    /// of the filters matches.
    pub fn admit(&self, subject: &str) -> Result<(), String> {
        check(subject, false)?;
        if self.0.iter().any(|f| matches(f, subject)) {
            Ok(())
        } else {
            Err(format!("{subject:?} isn't among allowed_subjects"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_are_checked() {
        assert!(check("a.b.c", false).is_ok());
        assert!(check("a.*.>", true).is_ok());
        for bad in ["", "a..b", "a b", "a.>.b", ".a", "a."] {
            assert!(check(bad, true).is_err(), "{bad}");
        }
        assert!(check("a.*", false).is_err());
        assert!(check("a.b*", true).is_err());
    }

    #[test]
    fn wildcards_match() {
        assert!(matches("a.*.c", "a.b.c"));
        assert!(!matches("a.*.c", "a.b.d"));
        assert!(matches("a.>", "a.b.c"));
        assert!(!matches("a.>", "a"));
        assert!(!matches("a.*", "a.b.c"));
        assert!(matches("a.b", "a.b"));
        let allowed = Allowed::new(&["orders.*".into()]).unwrap();
        assert!(allowed.admit("orders.new").is_ok());
        assert!(allowed.admit("orders.new.x").is_err());
        assert!(allowed.admit("orders.*").is_err());
        assert!(Allowed::new(&["a.>.b".into()]).is_err());
    }
}
