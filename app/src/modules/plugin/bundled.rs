//! `[plugins] install_dir`: packages installed at start-up (the release
//! bundles that ship the server with its plugins). A plugin that isn't
//! installed is installed; one installed in an older version is upgraded;
//! the same or a newer version is left alone. Each package goes through the
//! same checks as an upload.

use super::service::{Service, ServiceError};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// The `id` and `version` a package's manifest names, read without
/// unpacking it (`install` / `upgrade` check everything else).
fn manifest_id_version(zip: &Path) -> Result<(String, String), String> {
    let file = std::fs::File::open(zip).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("not a ZIP: {e}"))?;
    let manifest = archive
        .by_name("manifest.json")
        .map_err(|_| "no manifest.json".to_string())?;
    let value: serde_json::Value =
        serde_json::from_reader(manifest).map_err(|e| format!("manifest.json: {e}"))?;
    let text = |key: &str| {
        value[key]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("manifest.json: no {key}"))
    };
    Ok((text("id")?, text("version")?))
}

/// Compares `MAJOR.MINOR.PATCH` (pre-release and build parts ignored);
/// `None` when either isn't one.
fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    let parse = |v: &str| -> Option<[u64; 3]> {
        let core = v.split(['-', '+']).next()?;
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        let parsed = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(parsed)
    };
    Some(parse(a)?.cmp(&parse(b)?))
}

pub(super) async fn install_from_dir(service: &Service) {
    let Some(dir) = service.config().install_dir.clone() else {
        return;
    };
    let mut zips: Vec<PathBuf> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")))
            .collect(),
        Err(e) => {
            log::warn!(
                "Plugin registry: [plugins] install_dir [{}]: {e}",
                dir.display()
            );
            return;
        }
    };
    zips.sort();
    let (mut installed, mut upgraded) = (0, 0);
    for zip in zips {
        let shown = zip.display().to_string();
        let (id, version) = match manifest_id_version(&zip) {
            Ok(found) => found,
            Err(e) => {
                log::warn!("Plugin registry: skipping [{shown}]: {e}");
                continue;
            }
        };
        let current = match service.get(&id).await {
            Ok(plugin) => Some(plugin.version),
            Err(ServiceError::NotFound) => None,
            Err(e) => {
                log::warn!("Plugin registry: skipping [{shown}]: {e}");
                continue;
            }
        };
        if let Some(current) = &current {
            match compare_versions(&version, current) {
                Some(Ordering::Greater) => {}
                Some(_) => continue,
                None => {
                    log::warn!(
                        "Plugin registry: skipping [{shown}]: can't compare version {version} with the installed {current}"
                    );
                    continue;
                }
            }
        }
        // install / upgrade remove the file they're given: hand them a copy.
        let upload = service.new_upload_path();
        if let Err(e) = tokio::fs::copy(&zip, &upload).await {
            log::warn!("Plugin registry: skipping [{shown}]: {e}");
            continue;
        }
        let result = match &current {
            None => service.install(&upload).await.map(|_| installed += 1),
            Some(_) => service.upgrade(&id, &upload).await.map(|_| upgraded += 1),
        };
        if let Err(e) = result {
            log::warn!("Plugin registry: [{shown}] ({id} {version}) not installed: {e}");
        }
    }
    if installed + upgraded > 0 {
        log::info!(
            "Plugin registry: from [{}]: {installed} installed, {upgraded} upgraded",
            dir.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::plugin::service::tests::fixture;

    #[test]
    fn versions_compare_by_their_numbers() {
        assert_eq!(compare_versions("0.10.0", "0.9.9"), Some(Ordering::Greater));
        assert_eq!(
            compare_versions("1.0.0-rc.1", "1.0.0"),
            Some(Ordering::Equal)
        );
        assert_eq!(compare_versions("1.0", "1.0.0"), None);
    }

    #[tokio::test]
    async fn installs_new_plugins_and_upgrades_older_ones() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture(|c| c.install_dir = Some(dir.path().to_path_buf())).await;
        std::fs::copy(f.upload("alpha", "1.0.0"), dir.path().join("alpha.zip")).unwrap();
        std::fs::write(dir.path().join("junk.zip"), b"not a zip").unwrap();
        install_from_dir(f.service).await;
        assert_eq!(f.service.get("alpha").await.unwrap().version, "1.0.0");

        // the same version again: left alone; a newer one: upgraded
        install_from_dir(f.service).await;
        std::fs::copy(f.upload("alpha", "1.1.0"), dir.path().join("alpha.zip")).unwrap();
        install_from_dir(f.service).await;
        assert_eq!(f.service.get("alpha").await.unwrap().version, "1.1.0");
        // an older one: left alone
        std::fs::copy(f.upload("alpha", "0.9.0"), dir.path().join("alpha.zip")).unwrap();
        install_from_dir(f.service).await;
        assert_eq!(f.service.get("alpha").await.unwrap().version, "1.1.0");
    }
}
