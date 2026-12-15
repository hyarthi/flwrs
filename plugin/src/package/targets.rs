//! Multi-platform packages (manifest version 3): a package's **targets**,
//! each a folder of programs built for machines that meet its `requires`,
//! and a machine's **capabilities**, which the requirements are matched
//! against. A server picks the first target its machine fits; a package
//! without targets is platform-neutral (or names its `platforms`, versions 1
//! and 2).
//!
//! Capabilities come from the machine itself ([`super::capabilities::detect`])
//! and from **probes**: programs that print what else they found (libraries,
//! accelerators, devices, labels) as JSON ([`super::capabilities::run_probe`]).

use serde::{Deserialize, Deserializer, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// The libc families a requirement may name.
pub const LIBC_NAMES: [&str; 2] = ["glibc", "musl"];

/// One build of the package's programs (manifest `targets[]`).
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Its name, unique in the package (`linux-x86_64-gnu`, …).
    pub key: String,
    /// Its folder in the package: `executable` and the configurator's are
    /// paths inside it.
    pub dir: String,
    /// What a machine needs to run it.
    #[serde(default)]
    pub requires: Requires,
    /// Its executable, in its folder, when it isn't the manifest's
    /// `executable` (a Windows build's `bin/plugin.exe`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    /// Its configurator's executable, in its folder, when it isn't the
    /// manifest's `configurator.executable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configurator: Option<String>,
}

/// What a target needs of the machine. Every key set must hold.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Requires {
    /// `linux`, `macos`, `windows`, … (Rust's `std::env::consts::OS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// `x86_64`, `aarch64`, … (Rust's `std::env::consts::ARCH`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub libc: Option<LibcRequirement>,
    /// CPU features that must all be present (`avx2`, `neon`, …).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_features: Vec<String>,
    /// Library name → its minimum version, or `*` for any.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub libraries: BTreeMap<String, String>,
    /// Accelerator name → its minimum version, or `*` for any.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accelerators: BTreeMap<String, String>,
    /// Labels the machine must carry, with these values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LibcRequirement {
    /// `glibc` or `musl`.
    pub name: String,
    /// The lowest version that works (glibc's `2.35`); none = any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
}

/// A program in the package that reports capabilities (manifest `probes[]`).
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProbeDecl {
    /// Its path from the package root.
    pub executable: String,
    /// Run only on this OS / architecture (a shell script is for one family).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// Run again every this many seconds (devices come and go); none = at
    /// install and start only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_s: Option<u64>,
}

impl ProbeDecl {
    /// Whether it's for a machine with these capabilities.
    pub fn applies_to(&self, caps: &Capabilities) -> bool {
        self.os.as_ref().is_none_or(|os| *os == caps.os)
            && self.arch.as_ref().is_none_or(|arch| *arch == caps.arch)
    }
}

/// A machine's libc.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Libc {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// A device a probe found (or the configuration declares).
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Device {
    /// Its class (`camera`, `serial`, …), as nodes' device claims name it.
    pub class: String,
    /// Its name on this machine (`/dev/video0`).
    pub name: String,
    /// What a person calls it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// What a machine offers.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub libc: Option<Libc>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub cpu_features: BTreeSet<String>,
    /// Logical cores.
    #[serde(default)]
    pub cores: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub libraries: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accelerators: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<Device>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

impl Capabilities {
    /// Only the OS and architecture known (e.g. a check that doesn't need more).
    pub fn of_platform(os: &str, arch: &str) -> Self {
        Self {
            os: os.into(),
            arch: arch.into(),
            ..Self::default()
        }
    }

    /// `<os>-<arch>`, as manifests' `platforms` name it.
    pub fn platform(&self) -> String {
        format!("{}-{}", self.os, self.arch)
    }
}

impl Requires {
    /// What the machine lacks; empty = it fits.
    pub fn unmet(&self, caps: &Capabilities) -> Vec<String> {
        let mut unmet = vec![];
        if let Some(os) = &self.os
            && *os != caps.os
        {
            unmet.push(format!("os {os} (this machine: {})", caps.os));
        }
        if let Some(arch) = &self.arch
            && *arch != caps.arch
        {
            unmet.push(format!("arch {arch} (this machine: {})", caps.arch));
        }
        if let Some(want) = &self.libc {
            let ok = caps.libc.as_ref().is_some_and(|have| {
                have.name == want.name
                    && want.min.as_deref().is_none_or(|min| {
                        have.version
                            .as_deref()
                            .is_some_and(|v| version_at_least(v, min))
                    })
            });
            if !ok {
                let wanted = match &want.min {
                    Some(min) => format!("{} {min} or later", want.name),
                    None => want.name.clone(),
                };
                let have = match &caps.libc {
                    Some(Libc {
                        name,
                        version: Some(v),
                    }) => format!("{name} {v}"),
                    Some(Libc { name, .. }) => format!("{name}, version unknown"),
                    None => "unknown".into(),
                };
                unmet.push(format!("libc {wanted} (this machine: {have})"));
            }
        }
        for feature in &self.cpu_features {
            if !caps.cpu_features.contains(feature) {
                unmet.push(format!("cpu feature {feature}"));
            }
        }
        for (what, wanted, have) in [
            ("library", &self.libraries, &caps.libraries),
            ("accelerator", &self.accelerators, &caps.accelerators),
        ] {
            for (name, min) in wanted {
                match have.get(name) {
                    None => unmet.push(format!("{what} {name}")),
                    Some(v) if !satisfies(v, min) => {
                        unmet.push(format!("{what} {name} {min} or later (this machine: {v})"))
                    }
                    Some(_) => {}
                }
            }
        }
        for (key, value) in &self.labels {
            match caps.labels.get(key) {
                Some(v) if v == value => {}
                Some(v) => unmet.push(format!("label {key}={value} (this machine: {key}={v})")),
                None => unmet.push(format!("label {key}={value}")),
            }
        }
        unmet
    }

    /// Its own problems (names, versions).
    pub fn validate(&self, at: &str) -> Vec<String> {
        let mut errors = vec![];
        for (field, value) in [("os", &self.os), ("arch", &self.arch)] {
            if let Some(v) = value
                && !is_token(v)
            {
                errors.push(format!(
                    "{at}.{field} {v:?} must be lowercase letters, digits and _"
                ));
            }
        }
        if let Some(libc) = &self.libc {
            if !LIBC_NAMES.contains(&libc.name.as_str()) {
                errors.push(format!(
                    "{at}.libc.name {:?} must be one of {}",
                    libc.name,
                    LIBC_NAMES.join(", ")
                ));
            }
            if let Some(min) = &libc.min
                && parse_version(min).is_none()
            {
                errors.push(format!("{at}.libc.min {min:?} isn't a version (e.g. 2.35)"));
            }
        }
        let mut seen = HashSet::new();
        for f in &self.cpu_features {
            if !is_feature(f) || !seen.insert(f) {
                errors.push(format!(
                    "{at}.cpu_features: {f:?} is malformed or listed twice"
                ));
            }
        }
        for (field, map) in [
            ("libraries", &self.libraries),
            ("accelerators", &self.accelerators),
        ] {
            for (name, min) in map {
                if !is_name(name) {
                    errors.push(format!("{at}.{field}: name {name:?} is malformed"));
                }
                if min != "*" && parse_version(min).is_none() {
                    errors.push(format!(
                        "{at}.{field}.{name}: {min:?} must be a version (e.g. 1.20) or \"*\""
                    ));
                }
            }
        }
        for (key, value) in &self.labels {
            if !is_name(key) || value.is_empty() || value.len() > 256 {
                errors.push(format!("{at}.labels: {key:?} = {value:?} is malformed"));
            }
        }
        errors
    }
}

/// `have` meets `min` (`*` = any version).
pub fn satisfies(have: &str, min: &str) -> bool {
    min == "*" || version_at_least(have, min)
}

/// Dotted numbers compared part by part (missing parts are 0); a suffix after
/// the numbers (`1.22.0-rc1`, `2.35+deb12`) is ignored. A version that
/// doesn't start with a number never meets a minimum.
pub fn version_at_least(have: &str, min: &str) -> bool {
    match (parse_version(have), parse_version(min)) {
        (Some(have), Some(min)) => compare(&have, &min) != Ordering::Less,
        _ => false,
    }
}

/// The leading dotted numbers of a version.
pub fn parse_version(text: &str) -> Option<Vec<u64>> {
    let text = text.trim().trim_start_matches(['v', 'V']);
    let mut parts = vec![];
    for part in text.split('.') {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        parts.push(digits.parse().ok()?);
        if digits.len() != part.len() {
            break; // a suffix: the rest isn't numbers
        }
    }
    (!parts.is_empty()).then_some(parts)
}

fn compare(a: &[u64], b: &[u64]) -> Ordering {
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        match x.cmp(&y) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    Ordering::Equal
}

/// A target key: `[a-z0-9][a-z0-9_.-]{0,63}`.
pub fn is_valid_key(key: &str) -> bool {
    let b = key.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.-".contains(c))
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn is_feature(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.-".contains(&c))
}

/// Library, accelerator and label names: `[A-Za-z0-9._+-]`, 1 to 128.
pub fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-/".contains(&c))
}

/// A probe's values may be numbers (`"nvidia-gpu": 2`): kept as text.
pub(crate) fn text_values<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    let raw = BTreeMap::<String, serde_json::Value>::deserialize(d)?;
    raw.into_iter()
        .map(|(k, v)| match v {
            serde_json::Value::String(s) => Ok((k, s)),
            serde_json::Value::Number(n) => Ok((k, n.to_string())),
            serde_json::Value::Bool(true) => Ok((k, "*".into())),
            other => Err(serde::de::Error::custom(format!(
                "{k}: {other} must be a version text or a number"
            ))),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux() -> Capabilities {
        Capabilities {
            os: "linux".into(),
            arch: "x86_64".into(),
            libc: Some(Libc {
                name: "glibc".into(),
                version: Some("2.36".into()),
            }),
            cpu_features: ["avx2".to_string(), "sse4.2".to_string()].into(),
            cores: 8,
            libraries: [("gstreamer-1.0".to_string(), "1.22.0".to_string())].into(),
            accelerators: [("cuda".to_string(), "12.4".to_string())].into(),
            devices: vec![],
            labels: [("zone".to_string(), "a".to_string())].into(),
        }
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("2.35"), Some(vec![2, 35]));
        assert_eq!(parse_version("1.22.0-rc1"), Some(vec![1, 22, 0]));
        assert_eq!(parse_version("2.35+deb12u1"), Some(vec![2, 35]));
        assert_eq!(parse_version("v12.4"), Some(vec![12, 4]));
        assert_eq!(parse_version("unknown"), None);
        assert!(version_at_least("2.36", "2.35"));
        assert!(version_at_least("2.35", "2.35.0"));
        assert!(!version_at_least("2.9", "2.35"));
        assert!(version_at_least("12", "11.8"));
        assert!(!version_at_least("abc", "1"));
        assert!(satisfies("anything", "*"));
    }

    #[test]
    fn requirements_are_matched() {
        let caps = linux();
        let fits = Requires {
            os: Some("linux".into()),
            arch: Some("x86_64".into()),
            libc: Some(LibcRequirement {
                name: "glibc".into(),
                min: Some("2.35".into()),
            }),
            cpu_features: vec!["avx2".into()],
            libraries: [("gstreamer-1.0".to_string(), "1.20".to_string())].into(),
            accelerators: [("cuda".to_string(), "*".to_string())].into(),
            labels: [("zone".to_string(), "a".to_string())].into(),
        };
        assert!(fits.unmet(&caps).is_empty(), "{:?}", fits.unmet(&caps));
        let misses = Requires {
            arch: Some("aarch64".into()),
            libc: Some(LibcRequirement {
                name: "glibc".into(),
                min: Some("2.38".into()),
            }),
            cpu_features: vec!["avx512f".into()],
            libraries: [("libcamera".to_string(), "*".to_string())].into(),
            accelerators: [("cuda".to_string(), "13".to_string())].into(),
            labels: [("zone".to_string(), "b".to_string())].into(),
            ..Requires::default()
        };
        let unmet = misses.unmet(&caps);
        assert_eq!(unmet.len(), 6, "{unmet:?}");
        assert!(unmet[0].contains("aarch64"));
        assert!(unmet[1].contains("glibc 2.38 or later (this machine: glibc 2.36)"));
        // Nothing is required of a target without requirements.
        assert!(
            Requires::default()
                .unmet(&Capabilities::default())
                .is_empty()
        );
        // musl doesn't meet glibc.
        let mut musl = caps.clone();
        musl.libc = Some(Libc {
            name: "musl".into(),
            version: None,
        });
        assert_eq!(fits.unmet(&musl).len(), 1);
    }

    #[test]
    fn requirements_are_checked() {
        let bad = Requires {
            os: Some("Linux".into()),
            libc: Some(LibcRequirement {
                name: "uclibc".into(),
                min: Some("x".into()),
            }),
            cpu_features: vec!["avx2".into(), "avx2".into()],
            libraries: [("ok".to_string(), "newest".to_string())].into(),
            labels: [("a b".to_string(), "x".to_string())].into(),
            ..Requires::default()
        };
        assert_eq!(bad.validate("targets[0].requires").len(), 6);
    }

    #[test]
    fn probe_values_may_be_numbers() {
        #[derive(Deserialize)]
        struct T {
            #[serde(deserialize_with = "text_values")]
            m: BTreeMap<String, String>,
        }
        let t: T = serde_json::from_str(r#"{"m": {"a": "1.2", "b": 2, "c": true}}"#).unwrap();
        assert_eq!(t.m["b"], "2");
        assert_eq!(t.m["c"], "*");
        assert!(serde_json::from_str::<T>(r#"{"m": {"a": [1]}}"#).is_err());
    }

    #[test]
    fn keys() {
        assert!(is_valid_key("linux-x86_64-gnu2.35"));
        assert!(!is_valid_key("Linux"));
        assert!(!is_valid_key(""));
    }
}
