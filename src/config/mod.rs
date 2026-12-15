// Standard
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

// Third Party
use alog::{MessageLevel, alog_channel, use_channel};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use_channel!("CONF");

pub(crate) mod hardware;
pub(crate) mod host;
pub(crate) mod recommended_config;
pub(crate) mod validation;

pub(crate) use hardware::HardwareConfig;
pub(crate) use host::HostConfig;

/// Where the release notes say how to convert a configuration written before
/// hosts, with `scripts/convert-0027-hosts.sh`.
const RELEASE_NOTES_URL: &str = "https://github.com/ibm-granite-community/granite-cli/releases";

/// The conversion script as the release workflow attaches it to every
/// release, for users who installed a binary and have no checkout.
const CONVERT_SCRIPT_URL: &str = "https://github.com/ibm-granite-community/granite-cli/releases/latest/download/convert-0027-hosts.sh";

pub(crate) const PATH_DELIM: &str = "---";

/// Longest file name, in bytes, that `Config::id_to_filename` returns
/// together with the `.yaml` extension. APFS and ext4 reject a file name
/// longer than 255 bytes, and NTFS one longer than 255 UTF-16 units.
const MAX_FILE_NAME_BYTES: usize = 255;

/// Extension of every entry file `Config::save` writes.
const CONFIG_FILE_EXTENSION: &str = ".yaml";

pub(crate) trait ConfigId {
    fn config_id(&self) -> &str;
}

impl ConfigId for ModelConfig {
    fn config_id(&self) -> &str {
        &self.model_id
    }
}

impl ConfigId for ProviderConfig {
    fn config_id(&self) -> &str {
        &self.provider_id
    }
}

impl ConfigId for CapabilityConfig {
    fn config_id(&self) -> &str {
        &self.capability_id
    }
}

impl ConfigId for LauncherConfig {
    fn config_id(&self) -> &str {
        &self.launcher_id
    }
}

impl ConfigId for HardwareConfig {
    fn config_id(&self) -> &str {
        &self.hardware_id
    }
}

impl ConfigPathTranslator for HardwareConfig {
    fn config_mut(&mut self) -> Option<&mut serde_json::Value> {
        None
    }
}

impl ConfigId for HostConfig {
    fn config_id(&self) -> &str {
        &self.host_id
    }
}

impl ConfigPathTranslator for HostConfig {
    fn config_mut(&mut self) -> Option<&mut serde_json::Value> {
        None
    }
}

impl ConfigId for recommended_config::RecommendedConfiguration {
    fn config_id(&self) -> &str {
        &self.launcher
    }
}

impl ConfigPathTranslator for recommended_config::RecommendedConfiguration {
    fn config_mut(&mut self) -> Option<&mut serde_json::Value> {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct Config {
    pub(crate) models: HashMap<String, ModelConfig>,
    pub(crate) providers: HashMap<String, ProviderConfig>,
    pub(crate) capabilities: HashMap<String, CapabilityConfig>,
    pub(crate) launchers: HashMap<String, LauncherConfig>,
    pub(crate) recommended_configs: HashMap<String, recommended_config::RecommendedConfiguration>,
    pub(crate) hardware: HashMap<String, HardwareConfig>,
    pub(crate) hosts: HashMap<String, HostConfig>,
    /// While set, writes stay in memory: `save` writes nothing and removals
    /// are queued, until `write_deferred`. The setup wizard sets it so that
    /// nothing from a run is written before its last step.
    #[serde(skip)]
    deferred: bool,
    /// The files of entries removed while writes are deferred, as
    /// (directory, id).
    #[serde(skip)]
    deferred_removals: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ModelConfig {
    /// Instance id -- the config/file key this model is stored under.
    /// Defaults to `model_type` (see `commands::ModelCommands::setup`), but
    /// may differ to let the same catalog type be configured more than once
    /// (e.g. against different providers or precisions).
    pub(crate) model_id: String,
    /// Registry key: the catalog id this instance was constructed from (a
    /// `resources/models.yaml` id, or `"custom"`).
    pub(crate) model_type: String,
    pub(crate) provider_id: String,
    pub(crate) variant: Option<String>,
    /// Present only on entries provider discovery created. `None` for catalog
    /// models and hand-made custom models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) discovered: Option<DiscoveredModel>,
    /// Model-type-specific config (e.g. `CustomModelConfig`'s fields for a
    /// `"custom"` instance). `{}` for catalog models, which take no config
    /// beyond `provider_config`.
    pub(crate) config: serde_json::Value,
}

/// Provenance for a model entry provider discovery created. Its presence is
/// what lets sync know it may remove the entry; catalog and hand-made custom
/// models do not carry it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DiscoveredModel {
    /// Provider instance that created this entry.
    pub(crate) provider_id: String,
    /// Name requests must use upstream.
    pub(crate) provider_model_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProviderConfig {
    pub(crate) provider_id: String,
    #[serde(rename = "type")]
    pub(crate) provider_type: String,
    pub(crate) config: serde_json::Value,
    /// The host this provider runs on, whose devices fit is estimated
    /// against. `None` for a file saved before providers were linked: fit is
    /// estimated on `local`, and the file is saved without the field until
    /// the user chooses a link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host: Option<host::HostLink>,
}

impl ProviderConfig {
    /// The host fit is estimated on: the saved link, or `local` when none
    /// is saved.
    pub(crate) fn host_link(&self) -> host::HostLink {
        self.host.clone().unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CapabilityConfig {
    pub(crate) capability_id: String,
    #[serde(rename = "type")]
    pub(crate) capability_type: String,
    pub(crate) config: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LauncherConfig {
    pub(crate) launcher_id: String,
    #[serde(rename = "type")]
    pub(crate) launcher_type: String,
    /// Capability IDs enabled for this launcher instance.
    pub(crate) enabled_capabilities: Vec<String>,
    /// Launcher-type-specific config passed to `ConfigConstructable::new`.
    pub(crate) config: serde_json::Value,
}

/*-- Windows / WSL ----------------------------------------------------------*/

/// Convert a Windows path string to a WSL path.
///
/// `C:\Users\gabel\AppData\Roaming\granite-cli\launchers` →
/// `/mnt/c/Users/gabel/AppData/Roaming/granite-cli/launchers`
#[allow(dead_code)]
fn windows_to_wsl(path: &str) -> Option<String> {
    let path = path.trim();
    // Match Windows drive letters: X:\... or X:/...
    let bytes = path.as_bytes();
    if bytes.len() < 3 || bytes[1] != b':' || bytes[2] != b'\\' && bytes[2] != b'/' {
        return None;
    }
    let drive = &path[..1].to_lowercase();
    let rest = &path[2..];
    let normalized = rest.replace('\\', "/");
    Some(format!("/mnt/{drive}/{normalized}"))
}

/// Convert a WSL path to a Windows path.
///
/// `/mnt/c/Users/gabel/AppData/Roaming/granite-cli\launchers` →
/// `C:\Users\gabel\AppData\Roaming\granite-cli\launchers`
pub(crate) fn translate_wsl_to_windows(path: &str) -> Option<String> {
    let path = path.trim();
    if !path.starts_with("/mnt/") {
        return None;
    }
    let remainder = &path[5..];
    let mut parts = remainder.splitn(2, '/');
    let drive = parts.next()?.to_uppercase();
    let rest = parts.next()?;
    let normalized = rest.replace('/', "\\");
    Some(format!("{drive}:\\{normalized}"))
}

/// Recursively walk a serde_json::Value and translate path strings.
///
/// When `to_wsl` is true, converts Windows paths → WSL paths.
/// When `to_wsl` is false, converts WSL paths → Windows paths.
#[allow(dead_code)]
fn translate_paths_in_value(value: &serde_json::Value, to_wsl: bool) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => {
            let translated = if to_wsl {
                windows_to_wsl(s)
            } else {
                translate_wsl_to_windows(s)
            };
            match translated {
                Some(t) => serde_json::Value::String(t),
                None => value.clone(),
            }
        }
        serde_json::Value::Array(arr) => serde_json::Value::Array(
            arr.iter()
                .map(|v| translate_paths_in_value(v, to_wsl))
                .collect(),
        ),
        serde_json::Value::Object(map) => {
            let new_map: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), translate_paths_in_value(v, to_wsl)))
                .collect();
            serde_json::Value::Object(new_map)
        }
        other => other.clone(),
    }
}

/// Translate all path strings in a serde_json::Value config object.
///
/// When running under WSL, Windows paths stored in config files are
/// converted to WSL paths so they work at runtime. On save, the reverse
/// conversion restores Windows-native paths for disk persistence.
#[cfg(not(windows))]
fn translate_paths_in_config(config: &mut serde_json::Value, to_wsl: bool) {
    // Only keys already present are translated. Indexing `config["command_path"]`
    // for assignment would insert a `null` entry into every config it touches,
    // which a type with `deny_unknown_fields` then refuses on the next load.
    if let Some(command_path) = config.get_mut("command_path") {
        *command_path = translate_paths_in_value(command_path, to_wsl);
    }
    if let Some(overrides) = config.get_mut("provider_overrides") {
        *overrides = translate_paths_in_value(overrides, to_wsl);
    }
    if let Some(overrides) = config.get_mut("model_overrides") {
        *overrides = translate_paths_in_value(overrides, to_wsl);
    }
    if let Some(overrides) = config.get_mut("base_path") {
        *overrides = translate_paths_in_value(overrides, to_wsl);
    }
}

/// No-op stub for native Windows builds where paths never need translation.
#[cfg(windows)]
fn translate_paths_in_config(_config: &mut serde_json::Value, _to_wsl: bool) {}

/// Trait for config types that carry a serde_json::Value config field.
/// Used to apply path translation generically across all config types.
trait ConfigPathTranslator {
    fn config_mut(&mut self) -> Option<&mut serde_json::Value>;
}

impl ConfigPathTranslator for ModelConfig {
    fn config_mut(&mut self) -> Option<&mut serde_json::Value> {
        Some(&mut self.config)
    }
}

impl ConfigPathTranslator for ProviderConfig {
    fn config_mut(&mut self) -> Option<&mut serde_json::Value> {
        Some(&mut self.config)
    }
}

impl ConfigPathTranslator for CapabilityConfig {
    fn config_mut(&mut self) -> Option<&mut serde_json::Value> {
        Some(&mut self.config)
    }
}

impl ConfigPathTranslator for LauncherConfig {
    fn config_mut(&mut self) -> Option<&mut serde_json::Value> {
        Some(&mut self.config)
    }
}

/*-- Core Config ------------------------------------------------------------*/

impl Config {
    /// Detect if running under Windows Subsystem for Linux.
    ///
    /// We check multiple indicators because PE binaries running under WSL
    /// may not have reliable access to `/proc/version` (the Windows libc
    /// runtime used by PE binaries doesn't translate `/proc` the same way
    /// Linux processes do). We prefer the `/proc/sys/kernel/osrelease` file
    /// which WSL consistently exposes, then fall back to `/proc/version`.
    pub(crate) fn is_wsl() -> bool {
        // Method 1: Check /proc/sys/kernel/osrelease (works for PE binaries under WSL)
        if let Ok(s) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
            let lower = s.to_lowercase();
            if lower.contains("microsoft") || lower.contains("wsl") {
                return true;
            }
        }
        // Method 2: Check /proc/version (works for native Linux binaries)
        if let Ok(s) = std::fs::read_to_string("/proc/version") {
            let lower = s.to_lowercase();
            if lower.contains("microsoft") || lower.contains("wsl") {
                return true;
            }
        }
        // Method 3: Check for WSL_DISTRO_NAME environment variable
        std::env::var("WSL_DISTRO_NAME").is_ok()
    }

    fn config_dir() -> Result<PathBuf> {
        let val_res = std::env::var("GRANITE_CLI_HOME");

        if let Ok(val) = val_res
            && !val.is_empty()
        {
            let path = PathBuf::from(&val);

            let has_valid_parent = path.parent().is_none_or(|p| p.exists());

            let valid_dir =
                (!path.exists() && has_valid_parent) || (path.exists() && path.is_dir());

            if !valid_dir {
                anyhow::bail!(
                    "Invalid GRANITE_CLI_HOME: '{val}' parent does not exist or is not a directory."
                );
            }

            return Ok(path);
        }

        // When running under WSL, always use the Windows AppData path so
        // config is shared between WSL and native Windows invocations,
        // regardless of how the binary was compiled. Under WSL the C: drive
        // is mounted at /mnt/c, so C:\Users\<user>\AppData\Roaming maps to
        // /mnt/c/Users/<user>/AppData/Roaming. We query the Windows username
        // via cmd.exe because it may differ from the WSL login name.
        //
        // The path format depends on the compile target: ELF binaries (Linux
        // builds) see WSL paths like `/mnt/c/...`, while PE binaries (Windows
        // builds) see native Windows paths like `C:\Users\...`.
        if Self::is_wsl() {
            let windows_username = std::process::Command::new("cmd.exe")
                .arg("/C")
                .arg("echo")
                .arg("%USERNAME%")
                .output()
                .ok()
                .and_then(|out| {
                    String::from_utf8(out.stdout)
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                });

            if let Some(username) = windows_username {
                #[cfg(windows)]
                {
                    // PE binary: use native Windows path
                    let path = PathBuf::from("C:\\Users")
                        .join(&username)
                        .join("AppData")
                        .join("Roaming")
                        .join("granite-cli");
                    return Ok(path);
                }
                #[cfg(not(windows))]
                {
                    // ELF binary: use WSL mount path
                    let path = PathBuf::from("/mnt/c")
                        .join("Users")
                        .join(&username)
                        .join("AppData")
                        .join("Roaming")
                        .join("granite-cli");
                    return Ok(path);
                }
            }

            anyhow::bail!("Running under WSL but could not determine Windows username via cmd.exe");
        }

        let default_dir = dirs::config_dir().ok_or_else(|| {
            anyhow::Error::msg("Could not determine system configuration directory")
        })?;

        Ok(default_dir.join("granite-cli"))
    }

    /// Backstop against a test writing into the user's real global config:
    /// panics unless `GRANITE_CLI_HOME` has been pointed at an isolated
    /// directory (see `TestConfigHome`). Called at the top of every
    /// disk-mutating operation, never on the read-only path-resolution path.
    #[cfg(test)]
    fn assert_test_isolated() {
        let home = std::env::var("GRANITE_CLI_HOME").unwrap_or_default();
        assert!(
            !home.is_empty(),
            "Config write attempted during tests without GRANITE_CLI_HOME set -- \
             wrap the test body in `let _home = crate::config::TestConfigHome::new();` \
             so it never touches the real global config."
        );
    }

    fn models_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("models"))
    }

    fn providers_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("providers"))
    }

    fn capabilities_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("capabilities"))
    }

    fn launchers_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("launchers"))
    }

    fn recommended_configs_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("recommended_configs"))
    }

    fn hardware_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("hardware"))
    }

    fn hosts_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("hosts"))
    }

    pub(crate) fn sessions_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("sessions"))
    }

    /// Directory a launcher may materialize generated state into -- config files
    /// it must put on disk for the tool it wraps. Kept under `GRANITE_CLI_HOME`
    /// so wrapping a tool never means editing that tool's own global config.
    ///
    /// The path is returned without being created; callers create it when they
    /// actually write, so a dry run leaves no trace.
    pub(crate) fn launcher_state_dir(launcher_id: &str) -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("launcher-state").join(launcher_id))
    }

    fn ensure_directories() -> Result<()> {
        #[cfg(test)]
        Self::assert_test_isolated();

        let config_dir = Self::config_dir()?;
        if !config_dir.exists() {
            fs::create_dir_all(&config_dir)?;
        }
        fs::create_dir_all(Self::models_dir()?)?;
        fs::create_dir_all(Self::providers_dir()?)?;
        fs::create_dir_all(Self::capabilities_dir()?)?;
        fs::create_dir_all(Self::launchers_dir()?)?;
        fs::create_dir_all(Self::recommended_configs_dir()?)?;
        fs::create_dir_all(Self::hardware_dir()?)?;
        fs::create_dir_all(Self::hosts_dir()?)?;
        fs::create_dir_all(Self::sessions_dir()?)?;
        Ok(())
    }

    fn load_yaml_from_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;
        let config: T = serde_yaml::from_str(&content)
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;
        Ok(config)
    }

    fn save_yaml_to_file<T: serde::Serialize>(path: &Path, data: &T) -> Result<()> {
        let content = serde_yaml::to_string(data).with_context(|| "Failed to serialize config")?;
        fs::write(path, content)
            .with_context(|| format!("Failed to write config file: {}", path.display()))?;
        Ok(())
    }

    fn load_dir<
        K: std::hash::Hash + Eq + ToString,
        V: serde::de::DeserializeOwned + ConfigId + ConfigPathTranslator,
    >(
        dir: &Path,
        into_key: impl Fn(&str) -> K + Copy,
    ) -> Result<HashMap<K, V>> {
        let mut map = HashMap::new();
        if !dir.exists() {
            return Ok(map);
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "yaml") {
                let file_name = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                let mut config = match Self::load_yaml_from_file::<V>(&path) {
                    Ok(config) => config,
                    Err(e) => {
                        alog_channel!(MessageLevel::Warning, "Skipping config file: {:#}", e);
                        continue;
                    }
                };
                if let Some(cfg) = config.config_mut() {
                    translate_paths_in_config(cfg, true);
                }
                let id = config.config_id().to_string();
                let file_id = Self::id_from_filename(&file_name);
                // A long id is saved under a shortened name that does not
                // decode back to the id, so the forward mapping is compared too.
                if id != file_id && Self::id_to_filename(&id) != file_name {
                    let type_name = std::any::type_name::<V>();
                    alog_channel!(
                        MessageLevel::Warning,
                        "Found invalid config file {} with id \"{}\" (type: {})",
                        file_id,
                        id,
                        type_name
                    );
                } else {
                    map.insert(into_key(&id), config);
                }
            }
        }
        Ok(map)
    }

    pub(crate) fn new() -> Result<Self> {
        Self::ensure_directories()?;

        let mut config = Config::default();

        // Load component files
        let models_dir = &Self::models_dir()?;
        let providers_dir = &Self::providers_dir()?;
        let capabilities_dir = &Self::capabilities_dir()?;
        let launchers_dir = &Self::launchers_dir()?;
        let recommended_configs_dir = &Self::recommended_configs_dir()?;
        alog_channel!(MessageLevel::Debug, "Models Dir: {:#?}", models_dir);
        alog_channel!(MessageLevel::Debug, "Providers Dir: {:#?}", providers_dir);
        alog_channel!(
            MessageLevel::Debug,
            "Capabilities Dir: {:#?}",
            capabilities_dir
        );
        alog_channel!(MessageLevel::Debug, "Launchers Dir: {:#?}", launchers_dir);
        alog_channel!(
            MessageLevel::Debug,
            "RecommendedConfigs Dir: {:#?}",
            recommended_configs_dir
        );
        config.models = Self::load_dir(models_dir, |s| s.to_string())?;
        Self::refuse_hardware_links(providers_dir)?;
        config.providers = Self::load_dir(providers_dir, |s| s.to_string())?;
        config.capabilities = Self::load_dir(capabilities_dir, |s| s.to_string())?;
        config.launchers = Self::load_dir(launchers_dir, |s| s.to_string())?;
        config.recommended_configs = Self::load_recommended_configs(recommended_configs_dir)?;
        config.hardware = Self::load_dir(&Self::hardware_dir()?, |s| s.to_string())?;
        config.report_hardware_problems();
        config.hosts = Self::load_dir(&Self::hosts_dir()?, |s| s.to_string())?;
        config.check_host_memory_kinds()?;

        Ok(config)
    }

    /// Fails on the first provider file in `dir` that links to a hardware
    /// profile with `hardware:`, as spec 0027 saved them, naming the file and
    /// the commands that convert the configuration directory, `dir`'s parent. Loading it would link the provider to `local`, which
    /// is not what the user chose. A file that is not valid YAML is left to
    /// `load_dir`, which skips it with a warning.
    fn refuse_hardware_links(dir: &Path) -> Result<()> {
        if !dir.exists() {
            return Ok(());
        }
        let mut paths: Vec<PathBuf> = fs::read_dir(dir)?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.extension().is_some_and(|ext| ext == "yaml"))
            .collect();
        paths.sort();
        for path in paths {
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(serde_yaml::Value::Mapping(fields)) = serde_yaml::from_str(&content) else {
                continue;
            };
            if fields.contains_key("hardware") {
                let config_dir = dir.parent().unwrap_or(dir).display();
                anyhow::bail!(
                    "{}: 'hardware' was replaced by 'host'. Convert the configuration in \
                     {config_dir} with:\n  curl -fsSLO {CONVERT_SCRIPT_URL}\n  \
                     bash convert-0027-hosts.sh '{config_dir}'\nor, from a granite-cli \
                     checkout, scripts/convert-0027-hosts.sh '{config_dir}'. The release notes \
                     describe the conversion: {RELEASE_NOTES_URL}",
                    path.display()
                );
            }
        }
        Ok(())
    }

    /// Fails on the first host, by id, whose devices have different memory
    /// kinds, naming its file. Fit adds up the memory of a host's devices,
    /// which is meaningless across kinds. A device whose profile is missing
    /// or cannot be read is not counted here; the reference checks report
    /// it.
    fn check_host_memory_kinds(&self) -> Result<()> {
        let mut ids: Vec<&String> = self.hosts.keys().collect();
        ids.sort();
        for id in ids {
            let mut kinds: Vec<crate::utils::hardware::MemoryKind> = self.hosts[id]
                .hardware
                .iter()
                .filter_map(|hw| self.hardware.get(hw)?.profile().ok())
                .map(|p| p.memory.kind())
                .collect();
            kinds.sort();
            kinds.dedup();
            if kinds.len() > 1 {
                let names: Vec<String> = kinds.iter().map(|k| k.to_string()).collect();
                anyhow::bail!(
                    "{}: host '{id}' lists devices with different memory kinds ({}); \
                     a host lists devices of one memory kind. Edit the file to keep one \
                     kind, or remove it",
                    Self::hosts_dir()?
                        .join(format!("{}.yaml", Self::id_to_filename(id)))
                        .display(),
                    names.join(", ")
                );
            }
        }
        Ok(())
    }

    /// Loads the user recommended configs in `dir`. A `<launcher>.yaml` file
    /// that `load_dir` skips, because it cannot be parsed or its `launcher`
    /// field is not `<launcher>`, still produces an entry for `<launcher>`
    /// with no capabilities. `effective_capabilities` then recommends nothing
    /// for that launcher. Without the entry it would use the built-in config
    /// that the file was written to replace.
    fn load_recommended_configs(
        dir: &Path,
    ) -> Result<HashMap<String, recommended_config::RecommendedConfiguration>> {
        let mut map: HashMap<String, recommended_config::RecommendedConfiguration> =
            Self::load_dir(dir, |s| s.to_string())?;
        if !dir.exists() {
            return Ok(map);
        }
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "yaml") {
                continue;
            }
            let file_name = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let launcher = Self::id_from_filename(&file_name);
            if map.contains_key(&launcher) {
                continue;
            }
            alog_channel!(
                MessageLevel::Warning,
                "Recommended config {} was not loaded: setup recommends no capabilities \
                 for launcher \"{}\" until the file is fixed or removed",
                path.display(),
                launcher
            );
            map.insert(
                launcher.clone(),
                recommended_config::RecommendedConfiguration {
                    launcher,
                    capabilities: Vec::new(),
                },
            );
        }
        Ok(map)
    }

    /// The file name, without extension, that an entry with this id is
    /// saved under. A name that would be longer than `MAX_FILE_NAME_BYTES`
    /// with the extension is cut short and ends in `~` and a hash of the
    /// whole id, so ids that share a long prefix get different files. The
    /// file still holds the full id, which `load_dir` reads.
    fn id_to_filename(id: &str) -> String {
        let filename = Self::escape_id(id);
        if filename.len() + CONFIG_FILE_EXTENSION.len() <= MAX_FILE_NAME_BYTES {
            return filename;
        }
        let suffix = format!("~{:016x}", fnv1a_64(id.as_bytes()));
        let mut end = MAX_FILE_NAME_BYTES - CONFIG_FILE_EXTENSION.len() - suffix.len();
        while !filename.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}{suffix}", &filename[..end])
    }

    fn escape_id(id: &str) -> String {
        // Keep `/` mapped to `PATH_DELIM` for existing configs, and escape
        // characters that Windows rejects in file names. `%` is escaped too so
        // the mapping stays reversible.
        let mut filename = String::with_capacity(id.len());
        for ch in id.chars() {
            match ch {
                '/' => filename.push_str(PATH_DELIM),
                '%' => filename.push_str("%25"),
                ':' => filename.push_str("%3A"),
                '\\' => filename.push_str("%5C"),
                '*' => filename.push_str("%2A"),
                '?' => filename.push_str("%3F"),
                '"' => filename.push_str("%22"),
                '<' => filename.push_str("%3C"),
                '>' => filename.push_str("%3E"),
                '|' => filename.push_str("%7C"),
                ch if (ch as u32) < 0x20 || ch == '\u{7f}' => {
                    filename.push_str(&format!("%{:02X}", ch as u32));
                }
                ch => filename.push(ch),
            }
        }
        filename
    }

    fn id_from_filename(id: &str) -> String {
        // Undo the escapes above, then restore `/` from the legacy delimiter.
        let bytes = id.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 2 < bytes.len()
                && let (Some(high), Some(low)) =
                    (Self::hex_value(bytes[i + 1]), Self::hex_value(bytes[i + 2]))
            {
                decoded.push(high * 16 + low);
                i += 3;
            } else {
                decoded.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8_lossy(&decoded).replace(PATH_DELIM, "/")
    }

    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    /// Deletes the YAML file backing an entry, plus the pre-encoding filename
    /// when it round-trips to the same id. The second check keeps an old name
    /// that happens to be another id's current encoded name from being removed.
    fn remove_config_file(dir: Result<PathBuf>, id: &str) {
        let Ok(dir) = dir else {
            return;
        };
        let current_name = Self::id_to_filename(id);
        let _ = fs::remove_file(dir.join(format!("{current_name}.yaml")));

        let legacy_name = id.replace('/', PATH_DELIM);
        if legacy_name != current_name && Self::id_from_filename(&legacy_name) == id {
            let _ = fs::remove_file(dir.join(format!("{legacy_name}.yaml")));
        }
    }

    fn save(&self) -> Result<()> {
        if self.deferred {
            return Ok(());
        }
        #[cfg(test)]
        Self::assert_test_isolated();

        // Save individual model files
        for (id, model) in &self.models {
            let mut model = model.clone();
            if let Some(cfg) = model.config_mut() {
                translate_paths_in_config(cfg, false);
            }
            let path = Self::models_dir()?.join(format!("{}.yaml", Self::id_to_filename(id)));
            alog_channel!(MessageLevel::Debug3, "Saving to {:#?}", path);
            Self::save_yaml_to_file(&path, &model)?;
        }

        // Save individual provider files
        for (id, provider) in &self.providers {
            let mut provider = provider.clone();
            if let Some(cfg) = provider.config_mut() {
                translate_paths_in_config(cfg, false);
            }
            let path = Self::providers_dir()?.join(format!("{}.yaml", Self::id_to_filename(id)));
            alog_channel!(MessageLevel::Debug3, "Saving to {:#?}", path);
            Self::save_yaml_to_file(&path, &provider)?;
        }

        // Save individual capability files
        for (id, capability) in &self.capabilities {
            let mut capability = capability.clone();
            if let Some(cfg) = capability.config_mut() {
                translate_paths_in_config(cfg, false);
            }
            let path = Self::capabilities_dir()?.join(format!("{}.yaml", Self::id_to_filename(id)));
            alog_channel!(MessageLevel::Debug3, "Saving to {:#?}", path);
            Self::save_yaml_to_file(&path, &capability)?;
        }

        // Save individual launcher files
        for (id, launcher) in &self.launchers {
            let mut launcher = launcher.clone();
            if let Some(cfg) = launcher.config_mut() {
                translate_paths_in_config(cfg, false);
            }
            let path = Self::launchers_dir()?.join(format!("{}.yaml", Self::id_to_filename(id)));
            alog_channel!(MessageLevel::Debug3, "Saving to {:#?}", path);
            Self::save_yaml_to_file(&path, &launcher)?;
        }

        // Save individual hardware profile files
        for (id, hardware) in &self.hardware {
            let path = Self::hardware_dir()?.join(format!("{}.yaml", Self::id_to_filename(id)));
            alog_channel!(MessageLevel::Debug3, "Saving to {:#?}", path);
            Self::save_yaml_to_file(&path, hardware)?;
        }

        // Save individual host files
        if !self.hosts.is_empty() {
            fs::create_dir_all(Self::hosts_dir()?)?;
        }
        for (id, host) in &self.hosts {
            let path = Self::hosts_dir()?.join(format!("{}.yaml", Self::id_to_filename(id)));
            alog_channel!(MessageLevel::Debug3, "Saving to {:#?}", path);
            Self::save_yaml_to_file(&path, host)?;
        }

        Ok(())
    }

    // -- Model --

    pub(crate) fn get_model(&self, id: &str) -> Option<&ModelConfig> {
        self.models.get(id)
    }

    pub(crate) fn insert_model(&mut self, id: &str, config: ModelConfig) -> Result<()> {
        self.models.insert(id.to_string(), config);
        self.save()
    }

    pub(crate) fn remove_model(&mut self, id: &str) -> Result<()> {
        self.models.remove(id);
        self.remove_model_file(id);
        self.save()
    }

    /// Applies one provider's discovery result: removes model entries the
    /// provider no longer reports, adds the ones it does, and saves once.
    ///
    /// Saving per model would rewrite the whole configuration for each one,
    /// and `save()` alone would leave the YAML files of removed entries
    /// behind, so removals delete their files here.
    pub(crate) fn apply_model_changes(
        &mut self,
        additions: Vec<(String, ModelConfig)>,
        removals: &[String],
    ) -> Result<()> {
        if additions.is_empty() && removals.is_empty() {
            return Ok(());
        }
        for id in removals {
            self.models.remove(id);
            self.remove_model_file(id);
        }
        for (id, config) in additions {
            self.models.insert(id, config);
        }
        self.save()
    }

    /// Deletes the YAML file backing a model entry, best effort; an absent
    /// file is not an error.
    fn remove_model_file(&mut self, id: &str) {
        self.remove_file_of(Self::models_dir(), id);
    }

    /// Deletes the YAML file of entry `id` in `dir`, or queues it while
    /// writes are deferred.
    fn remove_file_of(&mut self, dir: Result<PathBuf>, id: &str) {
        if self.deferred {
            if let Ok(dir) = dir {
                self.deferred_removals.push((dir, id.to_string()));
            }
        } else {
            Self::remove_config_file(dir, id);
        }
    }

    /// Keeps every later write in memory until [`Self::write_deferred`].
    pub(crate) fn defer_writes(&mut self) {
        self.deferred = true;
    }

    /// Writes what was kept in memory since [`Self::defer_writes`]: removes
    /// the files of the entries removed, then saves every entry.
    pub(crate) fn write_deferred(&mut self) -> Result<()> {
        self.deferred = false;
        for (dir, id) in std::mem::take(&mut self.deferred_removals) {
            Self::remove_config_file(Ok(dir), &id);
        }
        self.save()
    }

    pub(crate) fn update_model(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut ModelConfig),
    ) -> Result<()> {
        if let Some(model) = self.models.get_mut(id) {
            f(model);
            self.save()
        } else {
            Ok(())
        }
    }

    // -- Provider --

    pub(crate) fn get_provider(&self, id: &str) -> Option<&ProviderConfig> {
        self.providers.get(id)
    }

    pub(crate) fn insert_provider(&mut self, id: &str, config: ProviderConfig) -> Result<()> {
        self.providers.insert(id.to_string(), config);
        self.save()
    }

    pub(crate) fn remove_provider(&mut self, id: &str) -> Result<()> {
        self.providers.remove(id);
        self.remove_file_of(Self::providers_dir(), id);
        self.save()
    }

    pub(crate) fn update_provider(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut ProviderConfig),
    ) -> Result<()> {
        if let Some(provider) = self.providers.get_mut(id) {
            f(provider);
            self.save()
        } else {
            Ok(())
        }
    }

    // -- Capability --

    pub(crate) fn get_capability(&self, id: &str) -> Option<&CapabilityConfig> {
        self.capabilities.get(id)
    }

    pub(crate) fn insert_capability(&mut self, id: &str, config: CapabilityConfig) -> Result<()> {
        self.capabilities.insert(id.to_string(), config);
        self.save()
    }

    pub(crate) fn remove_capability(&mut self, id: &str) -> Result<()> {
        self.capabilities.remove(id);
        self.remove_file_of(Self::capabilities_dir(), id);
        self.save()
    }

    pub(crate) fn update_capability(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut CapabilityConfig),
    ) -> Result<()> {
        if let Some(capability) = self.capabilities.get_mut(id) {
            f(capability);
            self.save()
        } else {
            Ok(())
        }
    }

    // -- Launcher --

    pub(crate) fn get_launcher(&self, id: &str) -> Option<&LauncherConfig> {
        self.launchers.get(id)
    }

    pub(crate) fn insert_launcher(&mut self, id: &str, config: LauncherConfig) -> Result<()> {
        self.launchers.insert(id.to_string(), config);
        self.save()
    }

    pub(crate) fn remove_launcher(&mut self, id: &str) -> Result<()> {
        self.launchers.remove(id);
        self.remove_file_of(Self::launchers_dir(), id);
        self.save()
    }

    pub(crate) fn update_launcher(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut LauncherConfig),
    ) -> Result<()> {
        if let Some(launcher) = self.launchers.get_mut(id) {
            f(launcher);
            self.save()
        } else {
            Ok(())
        }
    }

    // -- Hardware --

    pub(crate) fn get_hardware(&self, id: &str) -> Option<&HardwareConfig> {
        self.hardware.get(id)
    }

    pub(crate) fn insert_hardware(&mut self, id: &str, config: HardwareConfig) -> Result<()> {
        self.hardware.insert(id.to_string(), config);
        self.save()
    }

    /// Removes a hardware profile. `local` describes the machine granite-cli
    /// runs on and cannot be removed.
    pub(crate) fn remove_hardware(&mut self, id: &str) -> Result<()> {
        if id == hardware::LOCAL_HARDWARE_ID {
            anyhow::bail!("hardware profile '{id}' describes this machine and cannot be removed");
        }
        self.hardware.remove(id);
        self.remove_file_of(Self::hardware_dir(), id);
        self.save()
    }

    // -- Host --

    pub(crate) fn get_host(&self, id: &str) -> Option<&HostConfig> {
        self.hosts.get(id)
    }

    pub(crate) fn insert_host(&mut self, id: &str, config: HostConfig) -> Result<()> {
        self.hosts.insert(id.to_string(), config);
        self.save()
    }

    /// Removes a host. `local` is the machine granite-cli runs on and cannot
    /// be removed.
    pub(crate) fn remove_host(&mut self, id: &str) -> Result<()> {
        if id == host::LOCAL_HOST_ID {
            anyhow::bail!("host '{id}' is this machine and cannot be removed");
        }
        self.hosts.remove(id);
        self.remove_file_of(Self::hosts_dir(), id);
        self.save()
    }

    /// The hardware profile ids of host `id`, one per device. The `local`
    /// host lists the `local` profile until it is saved, as it is written
    /// the first time it is needed. Empty for a host that is not configured.
    pub(crate) fn host_hardware(&self, id: &str) -> Vec<String> {
        match self.hosts.get(id) {
            Some(host) => host.hardware.clone(),
            None if id == host::LOCAL_HOST_ID => vec![hardware::LOCAL_HARDWARE_ID.to_string()],
            None => Vec::new(),
        }
    }

    /// Every hardware profile whose figures cannot be looked up, such as one
    /// that uses a size a newer catalog no longer offers, with the reason,
    /// sorted by id.
    fn hardware_problems(&self) -> Vec<(String, String)> {
        let mut problems: Vec<(String, String)> = self
            .hardware
            .iter()
            .filter_map(|(id, hardware)| hardware.profile().err().map(|e| (id.clone(), e)))
            .collect();
        problems.sort();
        problems
    }

    /// Warns about each of `hardware_problems` on load. The profiles stay
    /// loaded, so the user can still see and fix them.
    fn report_hardware_problems(&self) {
        for (id, problem) in self.hardware_problems() {
            alog_channel!(
                MessageLevel::Warning,
                "Hardware profile '{}': {}",
                id,
                problem
            );
        }
    }

    /// Calls `ensure_directories` from test code. Mirrors the real
    /// `ensure_directories` but public under `#[cfg(test)]`.
    #[cfg(test)]
    pub(crate) fn ensure_directories_for_test() {
        Self::ensure_directories().unwrap();
    }
}

/// 64-bit FNV-1a hash. `id_to_filename` uses it for the suffix of a shortened
/// file name, which has to be the same in every build and Rust version so
/// the file saved by one release is found by the next.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    })
}

/*-- Tests -- */

#[cfg(test)]
impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            provider_id: String::new(),
            provider_type: String::new(),
            config: serde_json::Value::Object(serde_json::Map::new()),
            host: Some(host::HostLink::Local),
        }
    }
}

#[cfg(test)]
impl Default for CapabilityConfig {
    fn default() -> Self {
        Self {
            capability_id: String::new(),
            capability_type: String::new(),
            config: serde_json::Value::Object(serde_json::Map::new()),
        }
    }
}

#[cfg(test)]
impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            launcher_id: String::new(),
            launcher_type: String::new(),
            enabled_capabilities: vec![],
            config: serde_json::Value::Object(serde_json::Map::new()),
        }
    }
}

/// Serializes access to `GRANITE_CLI_HOME`, which every `TestConfigHome`
/// mutates -- it's process-global env state shared across concurrently
/// running tests.
#[cfg(test)]
static CONFIG_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Points `GRANITE_CLI_HOME` at a fresh temp directory for the guard's
/// lifetime and restores it on drop -- including on panic or early return --
/// so `Config` mutations in tests can never land in the user's real global
/// config. Holds `CONFIG_HOME_LOCK` the whole time so concurrent tests using
/// this guard never race each other over the shared env var.
#[cfg(test)]
pub(crate) struct TestConfigHome {
    _tmp: tempfile::TempDir,
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl TestConfigHome {
    pub(crate) fn new() -> Self {
        let guard = CONFIG_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        // SAFETY: serialized by CONFIG_HOME_LOCK, held for the guard's lifetime.
        unsafe { std::env::set_var("GRANITE_CLI_HOME", tmp.path()) };
        // Lay the home out the way `Config::new()` does, so a test that
        // builds a `Config::default()` and saves into it writes to the
        // directories a real run has.
        Config::ensure_directories().unwrap();
        Self {
            _tmp: tmp,
            _guard: guard,
        }
    }
}

/// Makes every directory under the home unwritable, so a save into it fails
/// the way an unwritable config directory does. Writes to existing files
/// still succeed, so tests must use it before anything is saved. Restore with
/// [`TestConfigHome::make_writable`] before the guard drops, or the temp
/// directory cannot be cleaned up.
#[cfg(all(test, unix))]
impl TestConfigHome {
    pub(crate) fn make_unwritable(&self) {
        Self::set_directory_permissions(self._tmp.path(), 0o555);
    }

    pub(crate) fn make_writable(&self) {
        Self::set_directory_permissions(self._tmp.path(), 0o755);
    }

    fn set_directory_permissions(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;

        for entry in fs::read_dir(path).unwrap() {
            let entry_path = entry.unwrap().path();
            if entry_path.is_dir() {
                Self::set_directory_permissions(&entry_path, mode);
            }
        }
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[cfg(test)]
impl Drop for TestConfigHome {
    fn drop(&mut self) {
        // SAFETY: still holding CONFIG_HOME_LOCK.
        unsafe { std::env::remove_var("GRANITE_CLI_HOME") };
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn path_translation_does_not_add_command_path_to_configs_without_one() {
        // A capability with `deny_unknown_fields` rejects a stray
        // `command_path: null` on the next load.
        let mut config = serde_json::json!({"type": "http", "url": "http://x"});
        translate_paths_in_config(&mut config, true);
        translate_paths_in_config(&mut config, false);
        assert!(config.get("command_path").is_none(), "{config}");
    }

    #[test]
    fn path_translation_still_translates_an_existing_command_path() {
        let mut config = serde_json::json!({"command_path": "claude"});
        translate_paths_in_config(&mut config, true);
        assert_eq!(config["command_path"], "claude");
    }

    #[test]
    fn ids_with_windows_invalid_characters_round_trip_through_filenames() {
        let ids = [
            "granite:8b",
            "org/model:Q4_K_M",
            "a%b\\c*d?e\"f<g>h|i",
            "control\u{1f}",
            "naive-model",
        ];
        for id in ids {
            let filename = Config::id_to_filename(id);
            assert!(
                !filename.contains(['/', ':', '\\', '*', '?', '"', '<', '>', '|', '\u{1f}']),
                "{id} produced an unsafe filename: {filename}"
            );
            assert_eq!(Config::id_from_filename(&filename), id);
        }
        assert_eq!(Config::id_to_filename("granite:8b"), "granite%3A8b");
        assert_eq!(Config::id_to_filename("org/model"), "org---model");
    }

    #[test]
    fn a_long_id_gets_a_shortened_file_name_with_a_hash_suffix() {
        let long_id = "x".repeat(300);
        let other_long_id = format!("{}y", "x".repeat(299));
        let filename = Config::id_to_filename(&long_id);
        assert_eq!(filename.len() + ".yaml".len(), MAX_FILE_NAME_BYTES);
        assert!(filename.starts_with("xxxx"), "{filename}");
        assert_ne!(filename, Config::id_to_filename(&other_long_id));
        // The same id always maps to the same name.
        assert_eq!(filename, Config::id_to_filename(&long_id));
    }

    #[test]
    fn a_shortened_file_name_never_splits_a_character() {
        let long_id = "é".repeat(200);
        let filename = Config::id_to_filename(&long_id);
        assert!(filename.len() + ".yaml".len() <= MAX_FILE_NAME_BYTES);
        assert!(filename.starts_with("éé"), "{filename}");
    }

    #[test]
    fn fnv1a_64_matches_the_reference_values() {
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn a_model_with_a_long_id_saves_and_loads() {
        let _home = TestConfigHome::new();
        let long_id = format!("org/{}:Q4_K_M", "m".repeat(300));
        let mut config = Config::default();
        config
            .insert_model(
                &long_id,
                ModelConfig {
                    model_id: long_id.clone(),
                    model_type: "custom".to_string(),
                    provider_id: "p".to_string(),
                    variant: None,
                    discovered: None,
                    config: serde_json::json!({}),
                },
            )
            .unwrap();
        config
            .insert_model(
                "granite:8b",
                ModelConfig {
                    model_id: "granite:8b".to_string(),
                    model_type: "custom".to_string(),
                    provider_id: "p".to_string(),
                    variant: None,
                    discovered: None,
                    config: serde_json::json!({}),
                },
            )
            .unwrap();

        let reloaded = Config::new().unwrap();
        assert!(reloaded.get_model(&long_id).is_some());
        assert!(reloaded.get_model("granite:8b").is_some());

        let mut reloaded = reloaded;
        reloaded.remove_model(&long_id).unwrap();
        assert!(Config::new().unwrap().get_model(&long_id).is_none());
    }

    #[test]
    fn removing_an_id_cleans_up_its_legacy_filename_only_when_unambiguous() {
        let _home = TestConfigHome::new();
        let dir = Config::models_dir().unwrap();
        let legacy = dir.join("granite:8b.yaml");
        let other_ids_current = dir.join("a%3Ab.yaml");
        fs::write(&legacy, "legacy").unwrap();
        fs::write(&other_ids_current, "other").unwrap();

        Config::remove_config_file(Ok(dir.clone()), "granite:8b");
        assert!(!legacy.exists());

        // `a%3Ab` is the legacy name for this id, but it is also the current
        // encoded name for `a:b`, so the guard leaves it alone.
        Config::remove_config_file(Ok(dir), "a%3Ab");
        assert!(other_ids_current.exists());
    }
    use super::*;

    #[test]
    fn launcher_config_default_round_trips() {
        let original = LauncherConfig::default();
        let serialized = serde_yaml::to_string(&original).unwrap();
        let deserialized: LauncherConfig = serde_yaml::from_str(&serialized).unwrap();
        assert_eq!(deserialized.launcher_id, original.launcher_id);
        assert_eq!(deserialized.launcher_type, original.launcher_type);
        assert!(deserialized.enabled_capabilities.is_empty());
    }

    #[test]
    fn an_insert_that_cannot_be_saved_still_lands_in_memory() {
        let _home = TestConfigHome::new();
        // Point the home at a file, so writing any config file under it
        // fails.
        let home = std::env::var("GRANITE_CLI_HOME").unwrap();
        let blocked = Path::new(&home).join("blocked");
        fs::write(&blocked, "not a directory").unwrap();
        // SAFETY: serialized by CONFIG_HOME_LOCK, held by `_home`.
        unsafe { std::env::set_var("GRANITE_CLI_HOME", &blocked) };

        let mut config = Config::default();
        let result = config.insert_provider(
            "p1",
            ProviderConfig {
                host: Default::default(),
                provider_id: "p1".to_string(),
                provider_type: "ollama".to_string(),
                config: serde_json::json!({}),
            },
        );

        // The caller is told, and the entry is in memory regardless. Callers
        // treat that error as a warning, which is how a setup step can report
        // success over configuration that was never written, and why the
        // helpers that configure something new check what is actually there
        // afterwards.
        assert!(result.is_err());
        assert!(config.get_provider("p1").is_some());
    }

    #[test]
    fn insert_and_remove_launcher() {
        let _home = TestConfigHome::new();

        let mut config = Config::new().unwrap();
        let lc = LauncherConfig {
            launcher_id: "claude".to_string(),
            launcher_type: "claude".to_string(),
            enabled_capabilities: vec![],
            config: serde_json::json!({}),
        };
        config.insert_launcher("claude", lc).unwrap();
        assert!(config.get_launcher("claude").is_some());

        config.remove_launcher("claude").unwrap();
        assert!(config.get_launcher("claude").is_none());
    }

    #[test]
    fn recommended_config_loads_from_directory() {
        let _home = TestConfigHome::new();

        // Drop a YAML file into the recommended_configs directory
        let rc_dir =
            Path::new(&std::env::var("GRANITE_CLI_HOME").unwrap()).join("recommended_configs");
        fs::create_dir_all(&rc_dir).unwrap();
        fs::write(
            rc_dir.join("claude.yaml"),
            "launcher: claude\ncapabilities:\n  - capability: agent-model\n    models:\n      model_id:\n        min_context_length: ~\n        models:\n          - model: \"claude-sonnet-4-20250514\"\n            variant_precisions: []\n",
        )
        .unwrap();

        let config = Config::new().unwrap();
        assert!(config.recommended_configs.contains_key("claude"));
        let rc = config.recommended_configs.get("claude").unwrap();
        assert_eq!(rc.launcher, "claude");
        assert_eq!(rc.capabilities.len(), 1);
        assert_eq!(rc.capabilities[0].capability, "agent-model");
    }

    #[test]
    fn recommended_config_mismatched_id_recommends_nothing_for_its_file_name() {
        let _home = TestConfigHome::new();

        // Write a file whose launcher id does not match its filename
        let rc_dir =
            Path::new(&std::env::var("GRANITE_CLI_HOME").unwrap()).join("recommended_configs");
        fs::create_dir_all(&rc_dir).unwrap();
        // Filename is "other.yaml" but the launcher field says "claude"
        fs::write(
            rc_dir.join("other.yaml"),
            "launcher: claude\ncapabilities:\n  - capability: agent-model\n    models: {}\n",
        )
        .unwrap();

        let config = Config::new().unwrap();
        // "claude" key should NOT be present because the filename was "other"
        assert!(!config.recommended_configs.contains_key("claude"));
        // "other" gets an entry with no capabilities, so the built-in or
        // wildcard config is not used for it
        let other = config
            .recommended_configs
            .get("other")
            .expect("a file that is not loaded still produces an entry");
        assert_eq!(other.launcher, "other");
        assert!(other.capabilities.is_empty());
    }

    #[test]
    fn recommended_config_with_an_unknown_field_recommends_nothing() {
        let _home = TestConfigHome::new();

        // `variant_precision` is a misspelling of `variant_precisions`.
        // Accepting it would admit every precision of the model.
        let rc_dir =
            Path::new(&std::env::var("GRANITE_CLI_HOME").unwrap()).join("recommended_configs");
        fs::create_dir_all(&rc_dir).unwrap();
        fs::write(
            rc_dir.join("claude.yaml"),
            "launcher: claude\ncapabilities:\n  - capability: sub-agent-explore\n    models:\n      model_id:\n        min_context_length: ~\n        models:\n          - model: granite-4.2-3b\n            variant_precision: [Q8_0]\n",
        )
        .unwrap();

        let config = Config::new().unwrap();
        let claude = config
            .recommended_configs
            .get("claude")
            .expect("a file that is not loaded still produces an entry");
        assert!(claude.capabilities.is_empty());
        // The built-in claude.yaml is not used in its place.
        assert!(
            recommended_config::effective_capabilities(
                "claude",
                &recommended_config::BUILTIN_RECOMMENDED_CONFIGS,
                &config.recommended_configs,
            )
            .is_empty()
        );
    }

    // -- hardware profiles ------------------------------------------------------

    fn hardware_dir() -> PathBuf {
        Path::new(&std::env::var("GRANITE_CLI_HOME").unwrap()).join("hardware")
    }

    #[test]
    fn hardware_profiles_are_saved_and_loaded() {
        let _home = TestConfigHome::new();

        let mut config = Config::new().unwrap();
        let spark = HardwareConfig::catalog("spark", "dgx-spark", 128.0);
        config.insert_hardware("spark", spark.clone()).unwrap();

        assert!(hardware_dir().join("spark.yaml").exists());
        let reloaded = Config::new().unwrap();
        assert_eq!(reloaded.get_hardware("spark"), Some(&spark));
    }

    #[test]
    fn a_size_the_catalog_no_longer_offers_is_reported_on_load() {
        let _home = TestConfigHome::new();
        fs::write(
            hardware_dir().join("card.yaml"),
            "hardware_id: card\ntype: nvidia-rtx-4090\nmemory: 48.0\n",
        )
        .unwrap();

        let config = Config::new().unwrap();

        // Still loaded, so the user can see and fix it.
        assert!(config.get_hardware("card").is_some());
        assert_eq!(
            config.hardware_problems(),
            vec![(
                "card".to_string(),
                "'nvidia-rtx-4090' is not offered with 48 GB; the catalog lists 24 GB".to_string()
            )]
        );
    }

    #[test]
    fn a_headroom_factor_below_one_is_reported_on_load() {
        let _home = TestConfigHome::new();
        fs::write(
            hardware_dir().join("card.yaml"),
            "hardware_id: card\ntype: nvidia-rtx-4090\nmemory: 24.0\nheadroom: 0.9\n",
        )
        .unwrap();

        let config = Config::new().unwrap();

        assert!(config.get_hardware("card").is_some());
        assert_eq!(
            config.hardware_problems(),
            vec![(
                "card".to_string(),
                "headroom must be at least 1.0, got 0.9".to_string()
            )]
        );
    }

    #[test]
    fn local_hardware_profile_cannot_be_removed() {
        let _home = TestConfigHome::new();
        let mut config = Config::new().unwrap();
        let local = HardwareConfig::local_from_detection(
            crate::utils::hardware::HardwareProfile::with_memory(
                crate::utils::hardware::Memory::System { ram_gb: 64.0 },
            ),
        );
        config
            .insert_hardware(hardware::LOCAL_HARDWARE_ID, local)
            .unwrap();

        let err = config
            .remove_hardware(hardware::LOCAL_HARDWARE_ID)
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "hardware profile 'local' describes this machine and cannot be removed"
        );
        assert!(config.get_hardware(hardware::LOCAL_HARDWARE_ID).is_some());
        assert!(hardware_dir().join("local.yaml").exists());
    }

    #[test]
    fn other_hardware_profiles_can_be_removed() {
        let _home = TestConfigHome::new();
        let mut config = Config::new().unwrap();
        config
            .insert_hardware(
                "spark",
                HardwareConfig::catalog("spark", "dgx-spark", 128.0),
            )
            .unwrap();

        config.remove_hardware("spark").unwrap();

        assert!(config.get_hardware("spark").is_none());
        assert!(!hardware_dir().join("spark.yaml").exists());
    }

    fn hosts_dir() -> PathBuf {
        Config::hosts_dir().unwrap()
    }

    fn write(dir: &Path, name: &str, content: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(name), content).unwrap();
    }

    #[test]
    fn deferred_writes_reach_the_disk_only_when_written() {
        let _home = TestConfigHome::new();
        let mut config = Config::new().unwrap();
        config
            .insert_host(
                "gone",
                HostConfig {
                    host_id: "gone".to_string(),
                    address: "gone.lan".to_string(),
                    hardware: Vec::new(),
                },
            )
            .unwrap();
        config.defer_writes();
        config
            .insert_host(
                "box",
                HostConfig {
                    host_id: "box".to_string(),
                    address: "box.lan".to_string(),
                    hardware: Vec::new(),
                },
            )
            .unwrap();
        config.remove_host("gone").unwrap();

        assert!(!hosts_dir().join("box.yaml").exists());
        assert!(hosts_dir().join("gone.yaml").exists());

        config.write_deferred().unwrap();

        assert!(hosts_dir().join("box.yaml").exists());
        assert!(!hosts_dir().join("gone.yaml").exists());
    }

    #[test]
    fn hosts_are_saved_and_loaded() {
        let _home = TestConfigHome::new();
        let mut config = Config::new().unwrap();
        let box_host = HostConfig {
            host_id: "box".to_string(),
            address: "box.lan".to_string(),
            hardware: vec!["rtx-4090".to_string(), "rtx-4090".to_string()],
        };
        config.insert_host("box", box_host.clone()).unwrap();

        let reloaded = Config::new().unwrap();

        assert_eq!(reloaded.get_host("box"), Some(&box_host));
        assert!(hosts_dir().join("box.yaml").exists());
    }

    #[test]
    fn local_host_cannot_be_removed_and_others_can() {
        let _home = TestConfigHome::new();
        let mut config = Config::new().unwrap();
        config
            .insert_host(host::LOCAL_HOST_ID, HostConfig::local())
            .unwrap();
        config
            .insert_host(
                "lab",
                HostConfig {
                    host_id: "lab".to_string(),
                    address: "lab.lan".to_string(),
                    hardware: Vec::new(),
                },
            )
            .unwrap();

        let err = config.remove_host(host::LOCAL_HOST_ID).unwrap_err();
        config.remove_host("lab").unwrap();

        assert_eq!(
            err.to_string(),
            "host 'local' is this machine and cannot be removed"
        );
        assert!(hosts_dir().join("local.yaml").exists());
        assert!(!hosts_dir().join("lab.yaml").exists());
    }

    #[test]
    fn the_local_host_lists_the_local_profile_until_it_is_saved() {
        let config = Config::default();
        assert_eq!(config.host_hardware(host::LOCAL_HOST_ID), vec!["local"]);
        assert!(config.host_hardware("lab").is_empty());
    }

    #[test]
    fn a_host_mixing_memory_kinds_does_not_load_and_names_its_file() {
        let _home = TestConfigHome::new();
        Config::ensure_directories_for_test();
        write(
            &hardware_dir(),
            "card.yaml",
            "hardware_id: card\ntype: nvidia-rtx-4090\nmemory: 24.0\n",
        );
        write(
            &hardware_dir(),
            "spark.yaml",
            "hardware_id: spark\ntype: dgx-spark\nmemory: 128.0\n",
        );
        write(
            &hosts_dir(),
            "mixed.yaml",
            "host_id: mixed\naddress: mixed.lan\nhardware:\n- card\n- spark\n",
        );

        let err = Config::new().unwrap_err().to_string();

        assert!(err.contains("hosts/mixed.yaml: host 'mixed' lists devices with different memory kinds (discrete, unified)"), "{err}");
    }

    #[test]
    fn a_provider_file_with_hardware_does_not_load_and_names_the_file_and_the_release_notes() {
        let _home = TestConfigHome::new();
        Config::ensure_directories_for_test();
        write(
            &Config::providers_dir().unwrap(),
            "llama-cpp-pgx.yaml",
            "provider_id: llama-cpp-pgx\ntype: llama-cpp\nconfig: {}\nhardware: pgx\n",
        );

        let err = Config::new().unwrap_err().to_string();

        assert!(
            err.contains("providers/llama-cpp-pgx.yaml: 'hardware' was replaced by 'host'"),
            "{err}"
        );
        let config_dir = Config::providers_dir().unwrap();
        let config_dir = config_dir.parent().unwrap().display();
        assert!(
            err.contains(&format!("curl -fsSLO {CONVERT_SCRIPT_URL}")),
            "{err}"
        );
        assert!(
            err.contains(&format!("bash convert-0027-hosts.sh '{config_dir}'")),
            "{err}"
        );
        assert!(
            err.contains(&format!("scripts/convert-0027-hosts.sh '{config_dir}'")),
            "{err}"
        );
        assert!(err.contains(RELEASE_NOTES_URL), "{err}");
    }

    #[test]
    fn a_provider_with_no_link_reads_as_local_and_is_saved_without_one() {
        let yaml = "provider_id: ollama\ntype: ollama\nconfig: {}\n";
        let p: ProviderConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(p.host, None);
        assert_eq!(p.host_link(), host::HostLink::Local);
        assert!(!serde_yaml::to_string(&p).unwrap().contains("host"));
    }

    #[test]
    fn not_specified_survives_a_save_and_load() {
        let _home = TestConfigHome::new();
        let mut config = Config::new().unwrap();
        config
            .insert_provider(
                "vllm-lab",
                ProviderConfig {
                    provider_id: "vllm-lab".to_string(),
                    provider_type: "openai-compatible".to_string(),
                    config: serde_json::json!({}),
                    host: Some(host::HostLink::Unspecified),
                },
            )
            .unwrap();

        let reloaded = Config::new().unwrap();

        assert_eq!(
            reloaded.get_provider("vllm-lab").unwrap().host,
            Some(host::HostLink::Unspecified)
        );
    }
}
