//! `[capabilities]` config section: what this machine declares about itself,
//! and its probes.

use crate::modules::duration::parse_duration;
use flwrs_core::config::{self, main_config};
use flwrs_plugin::package::{Device, Probed, targets::is_name};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// `[capabilities]`. Every field is optional.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CapabilitiesConfig {
    /// A folder of probes: every file in it is run (`.sh` through `sh` on
    /// Unixes, `.ps1` through PowerShell on Windows, anything else as a
    /// program). None = no probes of the operator's.
    #[schema(value_type = Option<String>)]
    pub probes_dir: Option<PathBuf>,
    /// Probes may be uploaded through the API (`PUT /api/probes/…`): they
    /// run on this server (and on every server sharing its database), so
    /// it's off by default and needs `[plugins] admin_token` (or a loopback
    /// client) as plugin uploads do.
    pub allow_probe_upload: bool,
    /// How long a probe may run.
    pub probe_timeout: String,
    /// Run the probes again this often (devices come and go). None = at start,
    /// when plugins or uploaded probes change, and on request. A plugin's own
    /// probe may ask for its own interval.
    pub probe_every: Option<String>,
    /// Largest uploaded probe.
    pub max_probe_bytes: u64,
    /// Labels this machine carries (in cluster mode, `[cluster] labels` too).
    pub labels: BTreeMap<String, String>,
    /// Libraries it has: name → version (or `*`), for what probes can't see.
    pub libraries: BTreeMap<String, String>,
    /// Accelerators it has: name → version (or `*`).
    pub accelerators: BTreeMap<String, String>,
    /// Devices it has, beyond what probes find.
    pub devices: Vec<DeviceConfig>,
}

/// A device declared in the config.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceConfig {
    /// `camera`, `serial`, … (the class nodes' device claims name).
    pub class: String,
    /// Its name on this machine (`/dev/video0`).
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl Default for CapabilitiesConfig {
    fn default() -> Self {
        Self {
            probes_dir: None,
            allow_probe_upload: false,
            probe_timeout: "10s".into(),
            probe_every: None,
            max_probe_bytes: 1024 * 1024,
            labels: BTreeMap::new(),
            libraries: BTreeMap::new(),
            accelerators: BTreeMap::new(),
            devices: vec![],
        }
    }
}

/// The section, checked.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub probes_dir: Option<PathBuf>,
    pub allow_probe_upload: bool,
    pub probe_timeout: Duration,
    pub probe_every: Option<Duration>,
    pub max_probe_bytes: u64,
    /// What the config declares, as a probe would report it.
    pub declared: Probed,
}

impl CapabilitiesConfig {
    pub(crate) fn read() -> Self {
        config::read_struct(main_config(), &["capabilities".to_string()]).unwrap_or_default()
    }

    /// Every problem, or the settings.
    pub(crate) fn resolve(&self) -> Result<Settings, Vec<String>> {
        let mut errors = vec![];
        let duration = |key: &str, text: &str, errors: &mut Vec<String>| match parse_duration(text)
        {
            Ok(d) if !d.is_zero() => Some(d),
            Ok(_) => {
                errors.push(format!("[capabilities] {key} must be more than 0"));
                None
            }
            Err(e) => {
                errors.push(format!("[capabilities] {key} {text:?}: {e}"));
                None
            }
        };
        let probe_timeout = duration("probe_timeout", &self.probe_timeout, &mut errors);
        let probe_every = self
            .probe_every
            .as_deref()
            .and_then(|t| duration("probe_every", t, &mut errors));
        if probe_every.is_some_and(|d| d < Duration::from_secs(10)) {
            errors.push("[capabilities] probe_every must be at least 10s".into());
        }
        for (section, map) in [
            ("labels", &self.labels),
            ("libraries", &self.libraries),
            ("accelerators", &self.accelerators),
        ] {
            for (key, value) in map {
                if !is_name(key) || value.is_empty() || value.len() > 256 {
                    errors.push(format!(
                        "[capabilities] {section}: {key:?} = {value:?} is malformed"
                    ));
                }
            }
        }
        for d in &self.devices {
            if !is_name(&d.class) || d.name.is_empty() {
                errors.push(format!(
                    "[capabilities] devices: {:?} / {:?} is malformed",
                    d.class, d.name
                ));
            }
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(Settings {
            probes_dir: self.probes_dir.clone(),
            allow_probe_upload: self.allow_probe_upload,
            probe_timeout: probe_timeout.expect("checked"),
            probe_every,
            max_probe_bytes: self.max_probe_bytes,
            declared: Probed {
                labels: self.labels.clone(),
                libraries: self.libraries.clone(),
                accelerators: self.accelerators.clone(),
                devices: self
                    .devices
                    .iter()
                    .map(|d| Device {
                        class: d.class.clone(),
                        name: d.name.clone(),
                        label: d.label.clone(),
                    })
                    .collect(),
                other: BTreeMap::new(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_resolve_and_problems_are_all_reported() {
        let s = CapabilitiesConfig::default().resolve().unwrap();
        assert_eq!(s.probe_timeout, Duration::from_secs(10));
        assert!(s.probe_every.is_none() && !s.allow_probe_upload);

        let bad = CapabilitiesConfig {
            probe_timeout: "0s".into(),
            probe_every: Some("1s".into()),
            labels: [("a b".to_string(), "x".to_string())].into(),
            devices: vec![DeviceConfig {
                class: "camera".into(),
                name: String::new(),
                label: None,
            }],
            ..CapabilitiesConfig::default()
        };
        assert_eq!(bad.resolve().unwrap_err().len(), 4);
    }
}
