//! Plugin packages (feature `package`): the manifest model, its validation,
//! the rules for a node's `launch_args` and how they reach the plugin
//! (`launch`), the checks on a package ZIP, and the configurator contract
//! (`configure`), and graph catalogs for editors (`graph`).
//!
//! This is the format the server installs (`POST /api/plugins`) and
//! `flwrs-trellis package` produces; both use this module, so they agree on
//! what a valid package is.

pub mod archive;
pub mod capabilities;
pub mod configure;
pub mod graph;
pub mod launch;
pub mod manifest;
pub mod merge;
pub mod requires;
pub mod targets;

pub use archive::{ExtraCheck, Limits, Package, PackageError, extract_and_validate, validate};
pub use capabilities::{ProbeReport, Probed, detect, run_probe};
pub use launch::{
    CONFIG_DIR, CodeField, ConfigContent, ConfigFile, LaunchField, LaunchPlan, LaunchSpec,
    ListenField, ResourceClaim, ResourceField, ResourceType, SchemaReport, Via,
    off_platform_values, validate_launch_args,
};
pub use manifest::{
    Configurator, FilterKey, Fit, FromLaunchArgs, LaunchArgsStyle, MANIFEST_FILE, MANIFEST_VERSION,
    Manifest, NoFit, Partitioning, PayloadSchemas, PluginType, RESERVED_ARGS, RESERVED_ENTRY,
    SchemaSource, SettingMatch, StateDecl, StateKind, Threads, ThreadsVia, Ui, check_relative_path,
    current_platform, is_semver, is_valid_id, launch_args_to_argv, parse_pointer,
};
pub use requires::{Fallback, Needed, RequiresHint, needed, unmet_any};
pub use targets::{Capabilities, Device, Libc, ProbeDecl, Requires, Target};
