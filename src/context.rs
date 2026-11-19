//! The application context every command runs against: the configuration,
//! the `Ui`, and the sources built from that configuration.
//!
//! It lives in a module of its own so that `config` is private to this file.
//! Every read goes through [`AppContext::config`] and every write through
//! [`AppContext::config_mut`] or [`AppContext::set_config`], which discard the
//! sources, so nothing built from an earlier snapshot is handed out after a
//! write.

use std::collections::HashMap;

use crate::config::HardwareConfig;
use crate::config::hardware::LOCAL_HARDWARE_ID;
use crate::config::host::LOCAL_HOST_ID;
use crate::utils::hardware::HardwareProfile;

/*-- public --*/

pub(crate) struct AppContext {
    config: crate::config::Config,
    pub(crate) ui: std::sync::Arc<dyn crate::utils::ui::Ui>,
    /// The sources built from `config`, built on the first ask and dropped
    /// whenever configuration is written. Behind a `Mutex` because commands
    /// ask for them through `&self` and hold what they get across await
    /// points.
    sources: std::sync::Mutex<Option<crate::sources::Sources>>,
    /// The figures of each hardware profile looked up so far, or why they
    /// could not be. Dropped with the sources whenever configuration is
    /// written, so a catalog figure is read again after the profile changes.
    hardware: std::sync::Mutex<HashMap<String, Result<HardwareProfile, String>>>,
    /// The session proxy for this run, when a launch started one. Every
    /// provider the sources hand out points at it, which is why setting it
    /// discards them.
    model_proxy: Option<crate::proxy::ProxyHandle>,
    /// The host the setup wizard gives each provider it adds of a type the
    /// user runs, once the user has named it, and the host to write first
    /// when it is not configured yet. `None` outside the wizard, where a new
    /// provider gets its type's default link.
    setup_link: Option<(
        crate::config::host::HostLink,
        Option<crate::config::HostConfig>,
    )>,
    /// Default base URLs a test has set for a provider type, in place of
    /// the registry's.
    #[cfg(test)]
    default_base_urls: HashMap<String, Vec<String>>,
}

impl AppContext {
    pub(crate) fn new(
        config: crate::config::Config,
        ui: std::sync::Arc<dyn crate::utils::ui::Ui>,
    ) -> Self {
        Self {
            config,
            ui,
            sources: std::sync::Mutex::new(None),
            hardware: std::sync::Mutex::new(HashMap::new()),
            model_proxy: None,
            setup_link: None,
            #[cfg(test)]
            default_base_urls: HashMap::new(),
        }
    }

    /// The URLs a server of `provider_type` answers on by default, which the
    /// setup wizard probes: the registry's, unless a test has set others.
    /// Empty for a type the registry does not know.
    ///
    /// The environment variable `GRANITE_CLI_TEST_DEFAULT_BASE_URL` replaces
    /// the default URLs of every type with its value, so an end-to-end test
    /// can run `setup` without reaching a server on the machine or a hosted
    /// service.
    pub(crate) fn default_base_urls(&self, provider_type: &str) -> Vec<String> {
        #[cfg(test)]
        if let Some(urls) = self.default_base_urls.get(provider_type) {
            return urls.clone();
        }
        default_base_urls_with(provider_type, std::env::var(TEST_DEFAULT_BASE_URL_VAR).ok())
    }

    /// Makes `default_base_urls` return `urls` for `provider_type`, so a
    /// test can put a type's default port on a fake server.
    #[cfg(test)]
    pub(crate) fn set_default_base_urls(&mut self, provider_type: &str, urls: Vec<String>) {
        self.default_base_urls
            .insert(provider_type.to_string(), urls);
    }

    /// The host the setup wizard gives each provider it adds of a type the
    /// user runs, when the user has named it in this run.
    pub(crate) fn setup_link(&self) -> Option<&crate::config::host::HostLink> {
        self.setup_link.as_ref().map(|(link, _)| link)
    }

    /// Records the host the setup wizard gives each provider it adds of a
    /// type the user runs, and `new_host`, the host to write before the
    /// first such provider when it is not configured.
    pub(crate) fn set_setup_link(
        &mut self,
        link: crate::config::host::HostLink,
        new_host: Option<crate::config::HostConfig>,
    ) {
        self.setup_link = Some((link, new_host));
    }

    /// Writes the host recorded by `set_setup_link`, if it is new and not
    /// written yet.
    pub(crate) fn write_setup_host(&mut self) -> anyhow::Result<()> {
        let Some((_, Some(host))) = self.setup_link.clone() else {
            return Ok(());
        };
        if self.config.get_host(&host.host_id).is_none() {
            self.config_mut().insert_host(&host.host_id.clone(), host)?;
        }
        Ok(())
    }

    /// The configuration as it now stands.
    pub(crate) fn config(&self) -> &crate::config::Config {
        &self.config
    }

    /// The configuration, to change. Taking it discards the sources, so
    /// nothing built from the old snapshot is handed out after a write.
    pub(crate) fn config_mut(&mut self) -> &mut crate::config::Config {
        self.invalidate();
        &mut self.config
    }

    /// Replace the configuration wholesale, which a launch does to pick up
    /// whatever was saved before it ran.
    pub(crate) fn set_config(&mut self, config: crate::config::Config) {
        self.invalidate();
        self.config = config;
    }

    /// Point every provider the sources hand out at the session proxy a
    /// launch just started.
    pub(crate) fn set_model_proxy(&mut self, model_proxy: crate::proxy::ProxyHandle) {
        self.invalidate();
        self.model_proxy = Some(model_proxy);
    }

    /// The sources for the configuration as it now stands, built on the
    /// first ask. The handles outlive the snapshot they came from, so a
    /// launch keeps the set it resolved against for as long as it runs.
    pub(crate) fn sources(&self) -> crate::sources::Sources {
        let mut held = self.sources.lock().unwrap();
        held.get_or_insert_with(|| {
            crate::sources::Sources::build(&self.config, self.model_proxy.clone())
        })
        .clone()
    }

    /// The figures of hardware profile `id`, looked up on the first ask and
    /// kept until configuration is written. Fails with the reason when `id`
    /// is not configured or its figures cannot be found.
    pub(crate) fn hardware_profile(&self, id: &str) -> Result<HardwareProfile, String> {
        let mut held = self.hardware.lock().unwrap();
        held.entry(id.to_string())
            .or_insert_with(|| match self.config.get_hardware(id) {
                Some(hardware) => hardware.profile(),
                None => Err(format!("hardware profile '{id}' is not configured")),
            })
            .clone()
    }

    /// The figures fit is estimated on for a provider on host `id`: those
    /// of its device with the most usable memory. Fails with the reason when
    /// the host is not configured, has no devices (its hardware is not
    /// known), or a device's figures cannot be looked up.
    pub(crate) fn host_profile(&self, id: &str) -> Result<HardwareProfile, String> {
        if id != LOCAL_HOST_ID && self.config.get_host(id).is_none() {
            return Err(format!("host '{id}' is not configured"));
        }
        let devices = self.config.host_hardware(id);
        if devices.is_empty() {
            return Err(format!("the hardware of host '{id}' is not known"));
        }
        let mut best: Option<HardwareProfile> = None;
        for device in devices {
            let profile = self.hardware_profile(&device)?;
            if best
                .as_ref()
                .is_none_or(|b| profile.usable_memory_gb() > b.usable_memory_gb())
            {
                best = Some(profile);
            }
        }
        Ok(best.expect("a host with devices has a largest one"))
    }

    /// Writes the `local` hardware profile from `detect` when there is none,
    /// and says so in one line, then the `local` host when there is none.
    /// Does nothing when both exist. When the detected figures cannot form a
    /// valid profile, warns and leaves both `local` entries unset, so the
    /// command still runs and the next one tries again. `detect` is a
    /// parameter so tests never read the machine they run on.
    pub(crate) fn ensure_local_host(
        &mut self,
        detect: impl FnOnce() -> HardwareProfile,
    ) -> anyhow::Result<()> {
        if self.config.get_hardware(LOCAL_HARDWARE_ID).is_none()
            && !self.write_local_hardware(detect)?
        {
            return Ok(());
        }
        if self.config.get_host(LOCAL_HOST_ID).is_none() {
            self.config_mut()
                .insert_host(LOCAL_HOST_ID, crate::config::HostConfig::local())?;
        }
        Ok(())
    }

    /// Writes the `local` hardware profile from `detect`. Returns whether it
    /// was written: false, after a warning, when the figures are not valid.
    fn write_local_hardware(
        &mut self,
        detect: impl FnOnce() -> HardwareProfile,
    ) -> anyhow::Result<bool> {
        let local = HardwareConfig::local_from_detection(detect());
        let summary = match local.profile() {
            Ok(profile) => profile.memory_summary(),
            Err(e) => {
                self.ui.warn_stderr(&format!(
                    "Could not save hardware profile '{LOCAL_HARDWARE_ID}': {e}.\nRun \
                     `granite-cli hardware setup local --manual` to enter this machine's \
                     figures."
                ));
                return Ok(false);
            }
        };
        self.config_mut()
            .insert_hardware(LOCAL_HARDWARE_ID, local)?;
        self.ui.info_stderr(&format!(
            "Saved hardware profile '{LOCAL_HARDWARE_ID}' from this machine: {summary}"
        ));
        Ok(true)
    }

    fn invalidate(&mut self) {
        *self.sources.lock().unwrap() = None;
        self.hardware.lock().unwrap().clear();
    }
}

/*-- private --*/

/// The environment variable that replaces every provider type's default base
/// URLs, for end-to-end tests. See [`AppContext::default_base_urls`].
const TEST_DEFAULT_BASE_URL_VAR: &str = "GRANITE_CLI_TEST_DEFAULT_BASE_URL";

/// The default base URLs of `provider_type`: `[replacement]` when the
/// replacement is set and not empty, the registry's otherwise. Empty for a
/// type the registry does not know.
fn default_base_urls_with(provider_type: &str, replacement: Option<String>) -> Vec<String> {
    let Some(metadata) = crate::providers::PROVIDER_REGISTRY.get(provider_type) else {
        return Vec::new();
    };
    match replacement {
        Some(url) if !url.is_empty() => vec![url],
        _ => metadata.default_base_urls.clone(),
    }
}

/*-- tests --*/

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::config::{Config, TestConfigHome};
    use crate::utils::ui::base::tests::CaptureUi;

    fn detected() -> HardwareProfile {
        let mut profile = HardwareProfile::with_memory(crate::utils::hardware::Memory::Unified {
            vram_gb: 51.84,
            ram_gb: Some(64.0),
        });
        profile.gpu_vendor = Some("Apple".to_string());
        profile.machine = crate::utils::hardware::MachineInfo {
            os: "macos".to_string(),
            cpu_cores: Some(16),
            cpu_arch: "aarch64".to_string(),
        };
        profile
    }

    fn ctx(ui: Arc<CaptureUi>) -> AppContext {
        AppContext::new(Config::new().unwrap(), ui)
    }

    #[test]
    fn local_is_written_from_detection_on_first_use_with_a_notice() {
        let _home = TestConfigHome::new();
        let ui = Arc::new(CaptureUi::default());
        let mut ctx = ctx(ui.clone());

        ctx.ensure_local_host(detected).unwrap();

        assert_eq!(ctx.hardware_profile(LOCAL_HARDWARE_ID), Ok(detected()));
        assert_eq!(
            *ui.stderr_infos.borrow(),
            vec!["Saved hardware profile 'local' from this machine: unified 51.8 GB".to_string()]
        );
        // Saved, so the next run finds it.
        let reloaded = Config::new().unwrap();
        assert!(reloaded.get_hardware(LOCAL_HARDWARE_ID).is_some());
    }

    #[test]
    fn an_existing_local_is_left_alone_and_detection_does_not_run() {
        let _home = TestConfigHome::new();
        let ui = Arc::new(CaptureUi::default());
        let mut ctx = ctx(ui.clone());
        ctx.ensure_local_host(detected).unwrap();
        ui.stderr_infos.borrow_mut().clear();

        ctx.ensure_local_host(|| panic!("detection must not run"))
            .unwrap();

        assert!(ui.stderr_infos.borrow().is_empty());
        assert_eq!(ctx.hardware_profile(LOCAL_HARDWARE_ID), Ok(detected()));
    }

    #[test]
    fn an_unreadable_detection_does_not_save_a_profile_with_no_figures() {
        let _home = TestConfigHome::new();
        let ui = Arc::new(CaptureUi::default());
        let mut ctx = ctx(ui.clone());

        ctx.ensure_local_host(|| {
            HardwareProfile::with_memory(crate::utils::hardware::Memory::System { ram_gb: 0.0 })
        })
        .unwrap();

        assert!(ctx.config().get_hardware(LOCAL_HARDWARE_ID).is_none());
        assert!(ctx.config().get_host(LOCAL_HOST_ID).is_none());
        let warnings = ui.stderr_warns.borrow();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("ram_gb must be positive, got 0"),
            "{warnings:?}"
        );
        assert!(
            warnings[0].contains("granite-cli hardware setup local --manual"),
            "{warnings:?}"
        );
    }

    #[test]
    fn default_base_urls_are_the_registry_s_unless_replaced() {
        let ollama = vec!["http://localhost:11434".to_string()];
        assert_eq!(default_base_urls_with("ollama", None), ollama);
        assert_eq!(
            default_base_urls_with("ollama", Some(String::new())),
            ollama
        );
        assert_eq!(
            default_base_urls_with("ollama", Some("http://127.0.0.1:9".to_string())),
            vec!["http://127.0.0.1:9".to_string()]
        );
        assert!(default_base_urls_with("no-such-type", Some("http://x".to_string())).is_empty());
    }

    #[test]
    fn a_test_can_set_one_type_s_default_base_urls() {
        let mut ctx = AppContext::new(Config::default(), Arc::new(CaptureUi::default()));

        ctx.set_default_base_urls("ollama", vec!["http://127.0.0.1:1".to_string()]);

        assert_eq!(
            ctx.default_base_urls("ollama"),
            vec!["http://127.0.0.1:1".to_string()]
        );
    }

    #[test]
    fn first_use_writes_the_local_host_with_the_local_profile() {
        let _home = TestConfigHome::new();
        let mut ctx = ctx(Arc::new(CaptureUi::default()));

        ctx.ensure_local_host(detected).unwrap();

        let reloaded = Config::new().unwrap();
        assert_eq!(
            reloaded.get_host(LOCAL_HOST_ID),
            Some(&crate::config::HostConfig::local())
        );
    }

    fn with_host(ctx: &mut AppContext, id: &str, hardware: &[&str]) {
        ctx.config_mut()
            .insert_host(
                id,
                crate::config::HostConfig {
                    host_id: id.to_string(),
                    address: format!("{id}.lan"),
                    hardware: hardware.iter().map(|h| h.to_string()).collect(),
                },
            )
            .unwrap();
    }

    #[test]
    fn fit_on_a_host_uses_its_largest_device() {
        let _home = TestConfigHome::new();
        let mut ctx = ctx(Arc::new(CaptureUi::default()));
        for (id, catalog_id, gb) in [
            ("spark", "dgx-spark", 128.0),
            ("card", "nvidia-rtx-4090", 24.0),
        ] {
            ctx.config_mut()
                .insert_hardware(id, HardwareConfig::catalog(id, catalog_id, gb))
                .unwrap();
        }
        with_host(&mut ctx, "pgx", &["spark"]);
        with_host(&mut ctx, "box", &["card", "card"]);

        // The same figures as the profile a provider linked to before.
        assert_eq!(ctx.host_profile("pgx"), ctx.hardware_profile("spark"));
        assert_eq!(ctx.host_profile("box"), ctx.hardware_profile("card"));
    }

    #[test]
    fn fit_on_a_host_with_no_devices_or_none_configured_is_not_available() {
        let _home = TestConfigHome::new();
        let mut ctx = ctx(Arc::new(CaptureUi::default()));
        with_host(&mut ctx, "lab", &[]);

        assert_eq!(
            ctx.host_profile("lab"),
            Err("the hardware of host 'lab' is not known".to_string())
        );
        assert_eq!(
            ctx.host_profile("gone"),
            Err("host 'gone' is not configured".to_string())
        );
    }

    #[test]
    fn an_unconfigured_hardware_profile_is_reported() {
        let _home = TestConfigHome::new();
        let ctx = ctx(Arc::new(CaptureUi::default()));

        assert_eq!(
            ctx.hardware_profile("spark"),
            Err("hardware profile 'spark' is not configured".to_string())
        );
    }

    #[test]
    fn a_configuration_write_discards_the_looked_up_figures() {
        let _home = TestConfigHome::new();
        let mut ctx = ctx(Arc::new(CaptureUi::default()));
        ctx.config_mut()
            .insert_hardware(
                "studio",
                HardwareConfig::catalog("studio", "apple-m4-max", 36.0),
            )
            .unwrap();
        assert_eq!(
            ctx.hardware_profile("studio").unwrap().memory.vram_gb(),
            Some(29.16)
        );

        ctx.config_mut()
            .insert_hardware(
                "studio",
                HardwareConfig::catalog("studio", "apple-m4-max", 64.0),
            )
            .unwrap();

        assert_eq!(
            ctx.hardware_profile("studio").unwrap().memory.vram_gb(),
            Some(51.84)
        );
    }
}
