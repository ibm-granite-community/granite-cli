// Third Party
use anyhow::Result;

// Local
use crate::commands::ProviderCommands;
use crate::config::validation::RefKind;
use crate::dependency::{self, Configured, DependsOn, Requirement};
use crate::models::{ContextFit, MODEL_REGISTRY, ModelMetadata, ModelType, ModelVariant};
use crate::providers::{PROVIDER_REGISTRY, Provider, ProviderMetadata, ProviderType, PullResult};
use crate::utils::hardware::HardwareProfile;
use crate::utils::prompt_from_schema;
use crate::utils::ui::{Tint, Ui};

/// Compare semantic versions in descending order (higher versions first).
/// Handles versions like "3.1", "4.0", "3.0.1".
fn compare_versions_desc(a: &str, b: &str) -> std::cmp::Ordering {
    let parse_version =
        |v: &str| -> Vec<u32> { v.split('.').filter_map(|s| s.parse::<u32>().ok()).collect() };

    let va = parse_version(a);
    let vb = parse_version(b);

    for (a_part, b_part) in va.iter().zip(vb.iter()) {
        match b_part.cmp(a_part) {
            std::cmp::Ordering::Equal => continue,
            other => return other,
        }
    }

    vb.len().cmp(&va.len())
}

/// Sort enriched rows by family (asc), version (desc), size (desc), id (asc).
fn sort_enriched_rows(rows: &mut [(Vec<String>, ModelMetadata)]) {
    rows.sort_by(|(row_a, meta_a), (row_b, meta_b)| {
        meta_a
            .family
            .cmp(&meta_b.family)
            .then_with(|| compare_versions_desc(&meta_a.version, &meta_b.version))
            .then_with(|| meta_b.size.cmp(&meta_a.size))
            .then_with(|| row_a[0].cmp(&row_b[0]))
    });
}

/// Numeric sort key for match priority: lower = more relevant.
/// tag(0) > id(1) > family(2) > description(3)
fn match_priority(matched_on: &str) -> u8 {
    if matched_on.starts_with("tag:") {
        0
    } else if matched_on == "id" {
        1
    } else if matched_on == "family" {
        2
    } else {
        3 // description
    }
}

/// Returns a short human-readable label describing *why* a model matched
/// `query`, or `None` if there is no match.
///
/// Priority: tags > id > family > description (short excerpt shown).
fn search_match_reason(id: &str, m: &ModelMetadata, q: &str) -> Option<String> {
    // Check tags first: match_priority ranks tag(0) above id(1), so the label
    // and sort order must agree — a model that matches on both tag and id is
    // reported as a tag match and sorted with the tag group.
    let matching_tags: Vec<&str> = m
        .tags
        .iter()
        .map(String::as_str)
        .filter(|t| t.to_lowercase().contains(q))
        .collect();
    if !matching_tags.is_empty() {
        return Some(format!("tag: {}", matching_tags.join(", ")));
    }
    if id.to_lowercase().contains(q) {
        return Some("id".to_string());
    }
    if m.family.to_lowercase().contains(q) {
        return Some("family".to_string());
    }
    if let Some(desc) = &m.description {
        let lower = desc.to_lowercase();
        if let Some(pos) = lower.find(q) {
            // Use char-based indexing to avoid slicing inside a multi-byte
            // UTF-8 character, which would panic on non-ASCII descriptions.
            let char_pos = lower[..pos].chars().count();
            // Collapse internal whitespace (newlines, tabs, multiple spaces)
            // so that multi-line descriptions don't split a table row.
            let snippet: String = desc
                .chars()
                .skip(char_pos.saturating_sub(20))
                .take(60)
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            return Some(format!("description: \"…{}…\"", snippet.trim()));
        }
    }
    None
}

pub(crate) struct ModelCommands;

/// For a hardware profile other than `local` with no provider linked to
/// it, the PROVIDERS column reads "none linked". For `local`, it keeps
/// reading "none" when no provider can run the variant, as it did before
/// providers were linked.
fn mark_none_linked(rows: &mut [Vec<String>], hardware_id: &str, on_hardware: &[String]) {
    if hardware_id != crate::config::hardware::LOCAL_HARDWARE_ID && on_hardware.is_empty() {
        for row in rows {
            *row.last_mut().unwrap() = "none linked".to_string();
        }
    }
}

/// Whether every provider type that runs variants of `format` is hosted.
/// Such a variant states no size because the hosted provider does not
/// publish one.
fn hosted_format(format: &str) -> bool {
    let mut runs_it = PROVIDER_REGISTRY
        .entries()
        .into_values()
        .filter(|m| {
            m.supported_formats
                .iter()
                .any(|f| f.to_string().eq_ignore_ascii_case(format))
        })
        .peekable();
    runs_it.peek().is_some() && runs_it.all(|m| m.provider_type == ProviderType::Hosted)
}

/*-- Model -> Provider dependency --------------------------------------------*/

/// What a model variant needs from a provider: support for its format and
/// precision. Concrete `Requirement`/`DependsOn` pairing for the abstract
/// dependency-resolution framework in `dependency::mod`.
#[derive(Clone)]
struct VariantRequirement {
    format: String,
    precision: String,
}

impl Requirement<dyn Provider> for VariantRequirement {
    fn admits_type(&self, metadata: &ProviderMetadata) -> bool {
        // Only gate on format - precision is checked by can_run_model
        metadata
            .supported_formats
            .iter()
            .any(|f| f.to_string().eq_ignore_ascii_case(&self.format))
    }

    fn admits_instance(&self, instance: &dyn Provider) -> bool {
        // This is where precision compatibility is actually determined
        instance.can_run_model(&self.format, &self.precision)
    }
}

impl DependsOn<dyn Provider> for VariantRequirement {
    type Requirement = Self;

    fn requirement(&self) -> Self {
        self.clone()
    }
}

/// Fallback dependency for a model with no declared variants -- the expected
/// shape for most custom models, which describe an endpoint that's already
/// running rather than an artifact `granite-cli` would pull. Admits every
/// provider type/instance unconditionally, so `select_provider` still offers
/// "use an existing provider" / "configure a new one" without filtering by
/// format/precision.
#[derive(Clone)]
struct AnyProviderRequirement;

impl Requirement<dyn Provider> for AnyProviderRequirement {
    fn admits_type(&self, _metadata: &ProviderMetadata) -> bool {
        true
    }

    fn admits_instance(&self, _instance: &dyn Provider) -> bool {
        true
    }
}

impl DependsOn<dyn Provider> for AnyProviderRequirement {
    type Requirement = Self;

    fn requirement(&self) -> Self {
        self.clone()
    }
}

impl ModelCommands {
    /// Rows for the model search table: [id, family, size, context, type].
    /// Shared by the CLI command and the TUI.
    fn search_rows(query: &str) -> Vec<Vec<String>> {
        Self::search_rows_in(
            MODEL_REGISTRY
                .entries()
                .into_iter()
                .map(|(id, m)| (id.to_string(), m)),
            query,
        )
    }

    /// `search_rows` over a caller-supplied model set.
    pub(crate) fn search_rows_in(
        models: impl IntoIterator<Item = (String, ModelMetadata)>,
        query: &str,
    ) -> Vec<Vec<String>> {
        let q = query.to_lowercase();
        let mut rows: Vec<(Vec<String>, ModelMetadata)> = models
            .into_iter()
            .filter_map(|(id, m)| {
                let matched_on = search_match_reason(&id, &m, &q)?;
                let row = vec![
                    id,
                    m.family.clone(),
                    m.format_size(),
                    m.context_length.to_string(),
                    m.model_type.to_string(),
                    matched_on,
                ];
                Some((row, m))
            })
            .collect();
        // Sort by match priority first (tag > id > family > description),
        // then by the usual family/version/size within each priority group.
        rows.sort_by(|(row_a, meta_a), (row_b, meta_b)| {
            match_priority(&row_a[5])
                .cmp(&match_priority(&row_b[5]))
                .then_with(|| meta_a.family.cmp(&meta_b.family))
                .then_with(|| compare_versions_desc(&meta_a.version, &meta_b.version))
                .then_with(|| meta_b.size.cmp(&meta_a.size))
                .then_with(|| row_a[0].cmp(&row_b[0]))
        });
        rows.into_iter().map(|(row, _)| row).collect()
    }

    pub(crate) fn search(ctx: &crate::AppContext, query: &str) -> Result<()> {
        let rows = Self::search_rows(query);
        if rows.is_empty() {
            ctx.ui.info(&format!("No models found matching '{query}'."));
            return Ok(());
        }
        ctx.ui.table(
            &format!("Search results for '{}' ({} models)", query, rows.len()),
            &["ID", "FAMILY", "SIZE", "CONTEXT", "TYPE", "MATCHED ON"],
            &rows,
        );
        Ok(())
    }

    /// Rows for the recommend table: [id, size, variant, type, fit, providers]
    /// (or, when `wide`, [id, family, size, context, variant, type, fit, providers]).
    /// Shared by the CLI command and the TUI.
    ///
    /// `filter_providers`, when `Some`, restricts recommendations to variants
    /// that at least one provider in the slice can run (`None` disables the
    /// check entirely, e.g. for `--providers all`). `display_providers`
    /// always populates the PROVIDERS column with the ids of configured
    /// providers that can run the chosen variant, independent of any
    /// `--providers` narrowing applied via `filter_providers`.
    pub(crate) fn recommend_rows(
        filter_type: Option<&ModelType>,
        filter_providers: Option<&[&dyn Provider]>,
        display_providers: &[(String, std::sync::Arc<dyn Provider>)],
        wide: bool,
        ui: &dyn crate::utils::ui::base::Ui,
        profile: &HardwareProfile,
    ) -> Vec<Vec<String>> {
        let models = MODEL_REGISTRY.entries();

        let mut rows: Vec<(f64, Vec<String>)> = models
            .iter()
            .filter(|(_, m)| filter_type.is_none_or(|t| m.model_type == *t))
            .filter_map(|(id, m)| {
                let fit_rank = |fit: &ContextFit| match fit {
                    ContextFit::Full => 1,
                    ContextFit::Partial(_) => 0,
                    ContextFit::None => -1,
                };
                let best = m
                    .variants
                    .iter()
                    .map(|v| {
                        let fit = crate::models::context_fit::estimate(
                            m.context_length,
                            &m.architecture,
                            &m.native_dtype,
                            v,
                            profile,
                        );
                        (fit, v)
                    })
                    .filter(|(fit, _)| *fit != ContextFit::None)
                    .filter(|(_, v)| {
                        filter_providers.is_none_or(|ps| {
                            ps.iter().any(|p| p.can_run_model(&v.format, &v.precision))
                        })
                    })
                    .max_by(|(fit_a, a), (fit_b, b)| {
                        fit_rank(fit_a).cmp(&fit_rank(fit_b)).then_with(|| {
                            a.size_gb
                                .partial_cmp(&b.size_gb)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                    })?;
                let (fit, variant) = best;
                let variant_label = match (variant.size_gb, variant.precision.is_empty()) {
                    (Some(size), false) => format!(
                        "{} / {} ({:.1} GB)",
                        variant.format, variant.precision, size
                    ),
                    (Some(size), true) => format!("{} ({:.1} GB)", variant.format, size),
                    (None, false) => format!("{} / {}", variant.format, variant.precision),
                    (None, true) => variant.format.clone(),
                };
                let providers_str = {
                    let matching: Vec<&str> = display_providers
                        .iter()
                        .filter(|(_, p)| p.can_run_model(&variant.format, &variant.precision))
                        .map(|(pid, _)| pid.as_str())
                        .collect();
                    if matching.is_empty() {
                        "none".to_string()
                    } else {
                        matching.join(", ")
                    }
                };

                let fit_str = if matches!(fit, ContextFit::Partial(_)) {
                    ui.warn_mark(&fit.to_string())
                } else {
                    fit.to_string()
                };

                let row = if wide {
                    vec![
                        id.to_string(),
                        m.family.clone(),
                        m.format_size(),
                        m.context_length.to_string(),
                        variant_label,
                        m.model_type.to_string(),
                        fit_str,
                        providers_str,
                    ]
                } else {
                    vec![
                        id.to_string(),
                        m.format_size(),
                        variant_label,
                        m.model_type.to_string(),
                        fit_str,
                        providers_str,
                    ]
                };
                Some((variant.size_gb.unwrap_or(f64::MAX), row))
            })
            .collect();

        sort_recommend_rows(&mut rows);
        rows.into_iter().map(|(_, row)| row).collect()
    }

    /// Rows for the models that have no row in `fit_rows` because the
    /// variant they could use states no size, so fit cannot be estimated:
    /// [id, size, variant, type, fit], with the reason in the fit column.
    /// Such a model is listed and never recommended.
    fn fit_unavailable_rows(
        filter_type: Option<&ModelType>,
        filter_providers: Option<&[&dyn Provider]>,
        fit_rows: &[Vec<String>],
    ) -> Vec<Vec<String>> {
        let mut rows: Vec<Vec<String>> = MODEL_REGISTRY
            .entries()
            .iter()
            .filter(|(_, m)| filter_type.is_none_or(|t| m.model_type == *t))
            .filter(|(id, _)| !fit_rows.iter().any(|row| row[0] == **id))
            .filter_map(|(id, m)| {
                let unsized_variant = m.variants.iter().find(|v| {
                    v.size_gb.is_none()
                        && filter_providers.is_none_or(|ps| {
                            ps.iter().any(|p| p.can_run_model(&v.format, &v.precision))
                        })
                })?;
                let variant = if unsized_variant.precision.is_empty() {
                    unsized_variant.format.clone()
                } else {
                    format!("{} / {}", unsized_variant.format, unsized_variant.precision)
                };
                let reason = if hosted_format(&unsized_variant.format) {
                    "fit not available: hosted provider doesn't specify size"
                } else {
                    "fit not available: no size"
                };
                Some(vec![
                    id.to_string(),
                    m.format_size(),
                    variant,
                    m.model_type.to_string(),
                    reason.to_string(),
                ])
            })
            .collect();
        rows.sort();
        rows
    }

    /// The rows `model recommend --hardware <hardware_id>` shows without
    /// `--providers`: the recommended models, and those whose fit is not
    /// available. `model recommend` and the TUI Recommend section both build
    /// their rows here, so they show the same rows for a hardware profile.
    pub(crate) fn recommend_rows_for_hardware(
        ctx: &crate::AppContext,
        filter_type: Option<&ModelType>,
        wide: bool,
        hardware_id: &str,
        hardware: &HardwareProfile,
    ) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
        let source = ctx.sources().providers();
        let instances = source.instances();
        let on_hardware = crate::commands::HardwareCommands::providers_on(ctx, hardware_id);
        let display: Vec<(String, std::sync::Arc<dyn Provider>)> = instances
            .iter()
            .filter(|(id, _)| on_hardware.contains(id))
            .cloned()
            .collect();
        // The providers on this hardware choose the variant. A profile no
        // provider is linked to yet is judged by every provider, so it
        // still answers "would this machine do?".
        let candidates: Vec<&dyn Provider> = if display.is_empty() {
            instances.iter().map(|(_, p)| &**p).collect()
        } else {
            display.iter().map(|(_, p)| &**p).collect()
        };
        let mut rows = Self::recommend_rows(
            filter_type,
            Some(&candidates),
            &display,
            wide,
            ctx.ui.as_ref(),
            hardware,
        );
        mark_none_linked(&mut rows, hardware_id, &on_hardware);
        let unavailable = Self::fit_unavailable_rows(filter_type, Some(&candidates), &rows);
        (rows, unavailable)
    }

    /// Resolves the `--providers` flag against configured providers.
    ///
    /// - `providers_arg` empty: use all configured+enabled providers.
    /// - `providers_arg == ["all"]` (case-insensitive): skip the provider
    ///   check entirely (`None`).
    /// - otherwise: restrict to the named provider ids, erroring if any is
    ///   not a configured+enabled provider.
    pub(crate) fn recommend(
        ctx: &crate::AppContext,
        filter_type: Option<ModelType>,
        providers_arg: &[String],
        wide: bool,
        hardware_id: &str,
        hardware: &HardwareProfile,
    ) -> Result<()> {
        let source = ctx.sources().providers();
        let instances = source.instances();
        // The PROVIDERS column names the providers that run on this hardware.
        let on_hardware = crate::commands::HardwareCommands::providers_on(ctx, hardware_id);
        let display: Vec<(String, std::sync::Arc<dyn Provider>)> = instances
            .iter()
            .filter(|(id, _)| on_hardware.contains(id))
            .cloned()
            .collect();

        let skip_all = providers_arg.iter().any(|p| p.eq_ignore_ascii_case("all"));
        if skip_all && providers_arg.len() > 1 {
            anyhow::bail!("--providers all cannot be combined with specific provider ids");
        }

        let providers: Option<Vec<&dyn Provider>> = if skip_all {
            None
        } else if providers_arg.is_empty() {
            // Chosen by `recommend_rows_for_hardware` below; the list only
            // tells whether any provider is configured.
            Some(instances.iter().map(|(_, p)| &**p).collect())
        } else {
            let unknown: Vec<&str> = providers_arg
                .iter()
                .filter(|id| !instances.iter().any(|(iid, _)| iid == *id))
                .map(String::as_str)
                .collect();
            if !unknown.is_empty() {
                let configured = instances
                    .iter()
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow::bail!(
                    "Unknown or disabled provider(s): {}. Configured providers: {}",
                    unknown.join(", "),
                    if configured.is_empty() {
                        "none".to_string()
                    } else {
                        configured
                    },
                );
            }
            Some(
                instances
                    .iter()
                    .filter(|(iid, _)| providers_arg.contains(iid))
                    .map(|(_, p)| &**p)
                    .collect(),
            )
        };

        let (table_rows, unavailable) = if providers_arg.is_empty() {
            Self::recommend_rows_for_hardware(
                ctx,
                filter_type.as_ref(),
                wide,
                hardware_id,
                hardware,
            )
        } else {
            let mut rows = Self::recommend_rows(
                filter_type.as_ref(),
                providers.as_deref(),
                &display,
                wide,
                ctx.ui.as_ref(),
                hardware,
            );
            mark_none_linked(&mut rows, hardware_id, &on_hardware);
            let unavailable =
                Self::fit_unavailable_rows(filter_type.as_ref(), providers.as_deref(), &rows);
            (rows, unavailable)
        };
        let show_unavailable = || {
            if !unavailable.is_empty() {
                ctx.ui.table(
                    &format!(
                        "Fit not available ({} {})",
                        unavailable.len(),
                        if unavailable.len() == 1 {
                            "model"
                        } else {
                            "models"
                        }
                    ),
                    &["ID", "SIZE", "VARIANT", "TYPE", "FIT"],
                    &unavailable,
                );
            }
        };
        if table_rows.is_empty() {
            let msg = if matches!(&providers, Some(list) if list.is_empty()) {
                "No models fit: no providers are configured. Use --providers all to ignore \
                 this check, or run `granite-cli provider setup` to add one."
            } else {
                "No models fit this hardware profile and the configured providers."
            };
            ctx.ui.info(msg);
            show_unavailable();
            return Ok(());
        }
        let headers: &[&str] = if wide {
            &[
                "ID",
                "FAMILY",
                "SIZE",
                "CONTEXT",
                "VARIANT",
                "TYPE",
                "FIT",
                "PROVIDERS",
            ]
        } else {
            &["ID", "SIZE", "VARIANT", "TYPE", "FIT", "PROVIDERS"]
        };
        ctx.ui.table(
            &format!(
                "Recommended Models for hardware '{hardware_id}' ({} models)",
                table_rows.len()
            ),
            headers,
            &table_rows,
        );
        show_unavailable();

        Ok(())
    }

    /// `model recommend --host <id>`: for each provider on the host, the
    /// models that fit on the memory it can use there (see
    /// `AppContext::host_fit_profile`). Providers that use the host the same
    /// way share rows; the FIT column says on which devices, such as
    /// "Full on box (2 × 24 GB)". A host with no providers is estimated on
    /// its largest device for every configured provider. A host whose
    /// hardware is not known has no estimate.
    pub(crate) fn recommend_on_host(
        ctx: &crate::AppContext,
        filter_type: Option<ModelType>,
        wide: bool,
        host_id: &str,
    ) -> Result<()> {
        use crate::providers::DeviceUse;
        let config = ctx.config();
        if host_id != crate::config::host::LOCAL_HOST_ID && config.get_host(host_id).is_none() {
            let mut ids: Vec<&str> = config.hosts.keys().map(String::as_str).collect();
            ids.sort();
            anyhow::bail!(
                "host '{host_id}' is not configured; configured: {}",
                if ids.is_empty() {
                    "none".to_string()
                } else {
                    ids.join(", ")
                }
            );
        }
        let devices = match ctx.host_devices(host_id) {
            Ok(devices) => devices,
            Err(reason) => {
                ctx.ui.info(&format!(
                    "Recommendations for host '{host_id}': fit not available: {reason}."
                ));
                return Ok(());
            }
        };
        let source = ctx.sources().providers();
        let instances = source.instances();
        let on_host: Vec<NamedProvider> = instances
            .iter()
            .filter(|(id, _)| {
                config
                    .get_provider(id)
                    .is_some_and(|p| p.host_link().host_id() == Some(host_id))
            })
            .cloned()
            .collect();

        // Providers grouped by how they use the devices; on one device every
        // provider uses it the same way.
        let mut groups: Vec<(DeviceUse, Vec<NamedProvider>)> = Vec::new();
        for (id, provider) in &on_host {
            let pc = config.get_provider(id).expect("an instance is configured");
            let mut using = DeviceUse::of(&pc.provider_type, &pc.config);
            if devices.len() == 1 || !using.splits {
                using = DeviceUse {
                    splits: false,
                    overhead_gb: 0.0,
                };
            }
            match groups.iter_mut().find(|(u, _)| *u == using) {
                Some((_, members)) => members.push((id.clone(), provider.clone())),
                None => groups.push((using, vec![(id.clone(), provider.clone())])),
            }
        }
        groups.sort_by_key(|(using, _)| !using.splits);

        let fit_column = if wide { 6 } else { 4 };
        let mut table_rows: Vec<Vec<String>> = Vec::new();
        if groups.is_empty() {
            let profile = ctx.host_profile(host_id).map_err(anyhow::Error::msg)?;
            let all: Vec<&dyn Provider> = instances.iter().map(|(_, p)| &**p).collect();
            let mut rows = Self::recommend_rows(
                filter_type.as_ref(),
                Some(&all),
                &[],
                wide,
                ctx.ui.as_ref(),
                &profile,
            );
            for row in &mut rows {
                row[fit_column] = format!(
                    "{} on {host_id} ({})",
                    row[fit_column],
                    devices_label(&devices, false)
                );
                *row.last_mut().unwrap() = "none linked".to_string();
            }
            table_rows.extend(rows);
        }
        for (using, members) in &groups {
            let profile = match ctx.host_fit_profile(host_id, *using) {
                Ok(profile) => profile,
                Err(reason) => {
                    let ids: Vec<&str> = members.iter().map(|(id, _)| id.as_str()).collect();
                    ctx.ui
                        .warn(&format!("{}: fit not available: {reason}.", ids.join(", ")));
                    continue;
                }
            };
            let filter: Vec<&dyn Provider> = members.iter().map(|(_, p)| &**p).collect();
            let mut rows = Self::recommend_rows(
                filter_type.as_ref(),
                Some(&filter),
                members,
                wide,
                ctx.ui.as_ref(),
                &profile,
            );
            for row in &mut rows {
                row[fit_column] = format!(
                    "{} on {host_id} ({})",
                    row[fit_column],
                    devices_label(&devices, using.splits)
                );
            }
            table_rows.extend(rows);
        }
        if table_rows.is_empty() {
            ctx.ui.info(&format!(
                "No models fit host '{host_id}' and the providers on it."
            ));
            return Ok(());
        }
        let headers: &[&str] = if wide {
            &[
                "ID",
                "FAMILY",
                "SIZE",
                "CONTEXT",
                "VARIANT",
                "TYPE",
                "FIT",
                "PROVIDERS",
            ]
        } else {
            &["ID", "SIZE", "VARIANT", "TYPE", "FIT", "PROVIDERS"]
        };
        ctx.ui.table(
            &format!(
                "Recommended Models for host '{host_id}' ({} rows)",
                table_rows.len()
            ),
            headers,
            &table_rows,
        );
        Ok(())
    }

    /// Rows for the model catalog table: [id, family, size, context, type].
    /// Shared by the CLI command and the TUI.
    fn catalog_rows(filter_type: Option<&ModelType>) -> Vec<Vec<String>> {
        let models = MODEL_REGISTRY.entries();
        let mut rows: Vec<(Vec<String>, ModelMetadata)> = models
            .iter()
            .filter(|(_, m)| filter_type.is_none_or(|t| m.model_type == *t))
            .map(|(id, m)| {
                let row = vec![
                    id.to_string(),
                    m.family.clone(),
                    m.format_size(),
                    m.context_length.to_string(),
                    m.model_type.to_string(),
                ];
                (row, m.clone())
            })
            .collect();
        sort_enriched_rows(&mut rows);
        rows.into_iter().map(|(row, _)| row).collect()
    }

    pub(crate) fn catalog(ctx: &crate::AppContext, filter_type: Option<ModelType>) -> Result<()> {
        let rows = Self::catalog_rows(filter_type.as_ref());
        if rows.is_empty() {
            ctx.ui.info(&format!(
                "No models found{}.",
                filter_type
                    .as_ref()
                    .map(|t| format!(" matching type: {t}"))
                    .unwrap_or_default()
            ));
            return Ok(());
        }
        ctx.ui.table(
            &format!("Model Catalog ({} models)", rows.len()),
            &["ID", "FAMILY", "SIZE", "CONTEXT", "TYPE"],
            &rows,
        );
        Ok(())
    }

    pub(crate) fn list(ctx: &crate::AppContext, filter_type: Option<ModelType>) -> Result<()> {
        let notes = crate::commands::shared::remediation::dangling_notes(ctx, RefKind::Model);
        let source = ctx.sources().models();
        let mut enriched: Vec<(Vec<String>, ModelMetadata)> = Vec::new();

        for (instance_id, model) in source.instances() {
            let md = model.to_metadata();
            if let Some(ref t) = filter_type
                && md.model_type != *t
            {
                continue;
            }
            let model_config = ctx.config().get_model(&instance_id).unwrap();
            // SOURCE: `discovered` for entries provider discovery manages,
            // `custom` for other `model_type: custom` entries, `catalog` for
            // models from MODEL_REGISTRY.
            let model_source = if model_config.discovered.is_some() {
                "discovered"
            } else if model_config.model_type == "custom" {
                "custom"
            } else {
                "catalog"
            };
            // The terminal colours the non-catalog sources, matching the
            // discovered marker in the TUI (magenta), so they stand out when
            // scanning a long list.
            let source_cell = match model_source {
                "discovered" => ctx.ui.tint(model_source, Tint::Magenta),
                "custom" => ctx.ui.tint(model_source, Tint::Yellow),
                _ => model_source.to_string(),
            };
            let row = vec![
                instance_id.clone(),
                md.family.clone(),
                md.format_size(),
                md.context_length.to_string(),
                md.model_type.to_string(),
                model_config.provider_id.clone(),
                source_cell,
            ];
            enriched.push((row, md));
        }
        sort_enriched_rows(&mut enriched);

        let mut rows: Vec<Vec<String>> = enriched
            .into_iter()
            .map(|(mut row, _)| {
                row.push(notes.get(&row[0]).cloned().unwrap_or_default());
                row
            })
            .collect();

        // A model whose type is not in the registry cannot be constructed,
        // so it never reaches `instances()` and would drop out of the list
        // at exactly the moment something is wrong with it. Give it a row
        // carrying the reason instead. A filtered list leaves them out,
        // since there is no metadata to filter them on.
        if filter_type.is_none() {
            let mut unconstructed: Vec<Vec<String>> = notes
                .iter()
                .filter(|(id, _)| !rows.iter().any(|row| &&row[0] == id))
                .map(|(id, note)| {
                    // Every column up to NOTES is "-": ID plus FAMILY, SIZE,
                    // CONTEXT, TYPE, PROVIDER and SOURCE.
                    let mut row = vec![id.clone()];
                    row.resize(7, "-".to_string());
                    row.push(note.clone());
                    row
                })
                .collect();
            unconstructed.sort_by(|a, b| a[0].cmp(&b[0]));
            rows.extend(unconstructed);
        }

        ctx.ui.table(
            &format!("Configured Models ({} models)", rows.len()),
            &[
                "ID", "FAMILY", "SIZE", "CONTEXT", "TYPE", "PROVIDER", "SOURCE", "NOTES",
            ],
            &rows,
        );
        Ok(())
    }

    /// Key-value fields describing `model`'s data -- shared by the catalog
    /// path (`info_fields`, a static registry lookup) and `info`'s
    /// configured-instance path (a live constructed model's real values).
    pub(crate) fn metadata_fields(model: &ModelMetadata) -> Vec<(&'static str, String)> {
        let mut fields: Vec<(&'static str, String)> = vec![
            ("Family", model.family.clone()),
            ("Version", model.version.clone()),
            ("Size", format!("{} parameters", model.format_size())),
            ("Context Length", format!("{} tokens", model.context_length)),
            ("Type", model.model_type.to_string()),
            ("Hugging Face", model.huggingface_repo.clone()),
        ];
        if let Some(desc) = &model.description {
            fields.push(("Description", desc.clone()));
        }
        if !model.tags.is_empty() {
            fields.push(("Tags", model.tags.join(", ")));
        }
        let variants_str = model
            .variants
            .iter()
            .map(|v| match (v.size_gb, v.precision.is_empty()) {
                (Some(size), false) => format!("{} / {} ({:.1} GB)", v.format, v.precision, size),
                (Some(size), true) => format!("{} ({:.1} GB)", v.format, size),
                (None, false) => format!("{} / {}", v.format, v.precision),
                (None, true) => v.format.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        fields.push(("Variants", variants_str));
        let funcs_str = model
            .supported_functions
            .iter()
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        fields.push(("Supported Functions", funcs_str));
        fields
    }

    /// Key-value fields for a catalog model's detail. Returns `None` if the
    /// registry key is not in the registry. Shared by the CLI command and
    /// the TUI, which only ever browses the catalog, never a configured
    /// instance's live values.
    fn info_fields(model_type: &str) -> Option<Vec<(&'static str, String)>> {
        MODEL_REGISTRY
            .get(model_type)
            .map(|m| Self::metadata_fields(&m))
    }

    pub(crate) async fn info(ctx: &mut crate::AppContext, id: &str) -> Result<()> {
        // Only a configured instance can have a broken reference. An id that
        // names a catalog type is being browsed, not diagnosed.
        if ctx.config().get_model(id).is_some() {
            crate::commands::shared::remediation::remediate(
                ctx,
                RefKind::Model,
                id,
                crate::commands::shared::remediation::OnDecline::Skip,
                true,
            )
            .await?;

            // Removing it is one of the choices offered above, and leaves
            // nothing to show.
            if ctx.config().get_model(id).is_none() {
                return Ok(());
            }
        }

        // Prefer a configured instance's real, live values (e.g. a custom
        // model's user-entered fields aren't in the registry at all) --
        // fall back to pure catalog browsing by registry key.
        if let Some(model_config) = ctx.config().get_model(id) {
            let source = ctx.sources().models();
            if let Some((_, model)) = source.instances().into_iter().find(|(iid, _)| iid == id) {
                let md = model.to_metadata();
                let type_fields = Self::metadata_fields(&md);

                ctx.ui.detail("Type Metadata", &type_fields);

                let mut instance_fields: Vec<(&str, String)> = vec![
                    ("Config: Type", model_config.model_type.clone()),
                    ("Config: Provider", model_config.provider_id.clone()),
                    ("Config: Variant", variant_field(&model_config.variant)),
                ];
                if let Some(discovered) = &model_config.discovered {
                    instance_fields
                        .push(("Config: Discovered from", discovered.provider_id.clone()));
                    instance_fields
                        .push(("Config: Wire name", discovered.provider_model_id.clone()));
                }
                ctx.ui.detail(id, &instance_fields);
                return Ok(());
            }
        }

        match Self::info_fields(id) {
            Some(type_fields) => {
                ctx.ui.detail("Type Metadata", &type_fields);

                if let Some(configured) = ctx.config().get_model(id) {
                    let instance_fields: Vec<(&str, String)> = vec![
                        ("Config: Provider", configured.provider_id.clone()),
                        ("Config: Variant", variant_field(&configured.variant)),
                    ];

                    ctx.ui.detail(id, &instance_fields);
                }

                Ok(())
            }
            None => {
                ctx.ui.info(&format!("Model '{id}' not found in registry."));
                let available: Vec<_> = MODEL_REGISTRY
                    .entries()
                    .keys()
                    .map(|k| k.to_string())
                    .collect();
                ctx.ui
                    .info(&format!("Available models: {}", available.join(", ")));
                anyhow::bail!("Model not found");
            }
        }
    }

    /// Interactive model setup wizard. `model_type` is the catalog/registry
    /// key (e.g. `granite-3.1-8b-instruct`, or `custom`). `instance_id` is
    /// this instance's nickname, distinct from its type -- defaults to
    /// `model_type` when not given, but a caller may pass a different value
    /// to configure multiple named instances of one type (e.g. the same
    /// catalog model against two different providers, or several custom
    /// models).
    /// `force_overwrite` skips the "already configured, overwrite?" prompt,
    /// for callers that have already obtained confirmation (e.g. remediation).
    pub(crate) async fn setup(
        ctx: &mut crate::AppContext,
        model_type: &str,
        instance_id: Option<&str>,
        force_overwrite: bool,
    ) -> Result<()> {
        let Some(placeholder) = MODEL_REGISTRY.get(model_type) else {
            ctx.ui
                .error(&format!("Model type '{model_type}' not found in registry."));
            let available: Vec<_> = MODEL_REGISTRY
                .entries()
                .keys()
                .map(|k| k.to_string())
                .collect();
            ctx.ui
                .info(&format!("Available models: {}", available.join(", ")));
            anyhow::bail!("Model not found");
        };

        ctx.ui.info(&format!("\nSetting up model: {model_type}"));
        ctx.ui.info(
            placeholder
                .description
                .as_deref()
                .unwrap_or("No description available."),
        );
        ctx.ui.info("");
        ctx.ui.info(&format!(
            "Size: {} params, {} context",
            placeholder.format_size(),
            placeholder.context_length
        ));
        ctx.ui.info(&format!("Type: {}", placeholder.model_type));
        ctx.ui.info("");

        let instance_id = match instance_id {
            Some(id) => id.to_string(),
            None => ctx.ui.text("Instance name: ", model_type)?,
        };

        let existing_config = ctx.config().get_model(&instance_id).cloned();
        let existing_discovered = existing_config
            .as_ref()
            .and_then(|config| config.discovered.clone());
        if existing_config.is_some() && !force_overwrite {
            let overwrite = ctx.ui.confirm(
                &format!("Model '{instance_id}' is already configured. Overwrite?"),
                false,
            )?;
            if !overwrite {
                ctx.ui.info("Model setup skipped.");
                return Ok(());
            }
        }

        let schema = MODEL_REGISTRY.config_schema(model_type).ok_or_else(|| {
            anyhow::anyhow!("No config schema registered for model type '{model_type}'")
        })?;
        let defaults = existing_config
            .as_ref()
            .map(|c| c.config.clone())
            .unwrap_or_else(|| MODEL_REGISTRY.default_config(model_type));
        let model_specific_cfg = prompt_from_schema(&*ctx.ui, &schema, &defaults)?;

        // Construct a live, provider-less instance now -- this replaces the
        // placeholder as the source of truth for variants/description from
        // here on (real for catalog models, user-entered for custom).
        let live = MODEL_REGISTRY
            .construct(model_type, &instance_id, &model_specific_cfg)
            .map_err(|e| anyhow::anyhow!("Failed to construct model '{model_type}': {e}"))?;

        let selected_variant: Option<ModelVariant> = if live.variants().is_empty() {
            None
        } else {
            let variant_options: Vec<_> = live
                .variants()
                .iter()
                .map(|v| match (v.size_gb, v.precision.is_empty()) {
                    (Some(size), false) => {
                        format!("{} / {} ({:.1} GB)", v.format, v.precision, size)
                    }
                    (Some(size), true) => format!("{} ({:.1} GB)", v.format, size),
                    (None, false) => format!("{} / {}", v.format, v.precision),
                    (None, true) => v.format.clone(),
                })
                .collect();

            let variant_index = ctx
                .ui
                .select("Select model variant:", &variant_options, 0)?;

            let variant = live.variants()[variant_index].clone();
            ctx.ui.info(&format!(
                "\nSelected: {} / {}",
                variant.format, variant.precision
            ));
            Some(variant)
        };

        let provider_source = ctx.sources().providers();
        let current_provider = existing_config.as_ref().map(|c| c.provider_id.clone());
        let provider_id = if let Some(variant) = &selected_variant {
            let requirement = VariantRequirement {
                format: variant.format.clone(),
                precision: variant.precision.clone(),
            };
            let resolution = dependency::resolve(&requirement, &*provider_source);
            Self::select_provider(ctx, &resolution, current_provider.as_deref()).await?
        } else {
            let resolution = dependency::resolve(&AnyProviderRequirement, &*provider_source);
            Self::select_provider(ctx, &resolution, current_provider.as_deref()).await?
        };

        if let Some(discovered) = &existing_discovered
            && discovered.provider_id != provider_id
        {
            anyhow::bail!(
                "Model '{instance_id}' was discovered from provider '{}'. Turn that \
                 provider's discovery off before reconfiguring the model against a \
                 different provider.",
                discovered.provider_id
            );
        }

        let model_config = crate::config::ModelConfig {
            discovered: existing_discovered,
            model_id: instance_id.clone(),
            model_type: model_type.to_string(),
            provider_id: provider_id.clone(),
            variant: selected_variant
                .as_ref()
                .map(|v| format!("{}/{}", v.format, v.precision)),
            config: model_specific_cfg,
        };

        ctx.config_mut()
            .insert_model(&instance_id, model_config)
            .map_err(|e| anyhow::anyhow!("failed to save model config: {e}"))?;

        ctx.ui
            .info(&format!("\nModel '{instance_id}' configured successfully!"));

        if let (pid, Some(variant)) = (&provider_id, &selected_variant) {
            let is_local = ctx
                .config()
                .get_provider(pid)
                .and_then(|pc| PROVIDER_REGISTRY.get(&pc.provider_type))
                .map(|meta| meta.provider_type == ProviderType::Local)
                .unwrap_or(false);

            if is_local {
                let pull_now = ctx.ui.confirm(
                    &format!(
                        "'{}' is a local provider. Pull '{} ({}/{})' now?",
                        pid, instance_id, variant.format, variant.precision
                    ),
                    true,
                )?;
                if pull_now {
                    let source = ctx.sources().models();
                    match source
                        .instances()
                        .into_iter()
                        .find(|(id, _)| id == &instance_id)
                        .map(|(id, _)| source.provider_for(&id))
                    {
                        Some(Ok(provider)) => {
                            ensure_model_pulled(
                                provider.as_ref(),
                                &live.to_metadata(),
                                variant,
                                ctx.ui.as_ref(),
                            )
                            .await?;
                        }
                        Some(Err(e)) => ctx.ui.warn(&format!(
                            "Provider '{pid}' is not available; skipping pull: {e}"
                        )),
                        None => ctx.ui.warn(&format!(
                            "Provider '{pid}' is not available; skipping pull."
                        )),
                    }
                }
            }
        }

        Ok(())
    }

    pub(crate) async fn pull(ctx: &mut crate::AppContext, model_id: &str) -> Result<()> {
        let configured = ctx.config().get_model(model_id);
        if configured.is_none() && MODEL_REGISTRY.get(model_id).is_none() {
            ctx.ui
                .error(&format!("Model '{model_id}' not found in registry."));
            let available: Vec<_> = MODEL_REGISTRY
                .entries()
                .keys()
                .map(|k| k.to_string())
                .collect();
            ctx.ui
                .info(&format!("Available models: {}", available.join(", ")));
            anyhow::bail!("Model not found");
        }

        let (variant_str, provider_id) = match configured {
            Some(c) if c.variant.is_some() => (c.variant.clone().unwrap(), c.provider_id.clone()),
            _ => {
                anyhow::bail!(
                    "Model '{model_id}' is not configured yet. Run `model setup {model_id}` first."
                );
            }
        };

        let (format, precision) = variant_str.split_once('/').ok_or_else(|| {
            anyhow::anyhow!("Invalid stored variant '{variant_str}' for model '{model_id}'.")
        })?;

        let source = ctx.sources().models();
        let model = source
            .instances()
            .into_iter()
            .find(|(id, _)| id == model_id)
            .ok_or_else(|| anyhow::anyhow!("model '{model_id}' is not configured"))?
            .1;

        let variant: &ModelVariant = model
            .variants()
            .iter()
            .find(|v| v.format == format && v.precision == precision)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Variant '{format}/{precision}' is no longer available for model '{model_id}'."
                )
            })?;

        let provider = source.provider_for(model_id).map_err(|e| {
            anyhow::anyhow!(
                "Provider '{provider_id}' is not configured or enabled. Run `provider setup` first: {e}"
            )
        })?;

        let md = model.to_metadata();
        let result = ensure_model_pulled(provider.as_ref(), &md, variant, ctx.ui.as_ref()).await;
        match result {
            Ok(PullResult::Success) => {
                ctx.ui
                    .info(&format!("Model '{}' pulled successfully.", md.family));
            }
            Ok(PullResult::Unnecessary) => {
                ctx.ui.info(&format!(
                    "No pull needed for '{}' ({}).",
                    md.family,
                    provider.name()
                ));
            }
            Ok(PullResult::Unsupported { message }) => {
                ctx.ui.warn(&message);
            }
            Err(e) => {
                ctx.ui.error(&format!("Failed to pull model: {e}"));
                anyhow::bail!("Pull failed: {e}");
            }
        }

        Ok(())
    }

    /// Remove a configured model instance by ID.
    ///
    /// Deletes the model's config file and removes it from the in-memory
    /// config. After this call `model list` will no longer show the entry.
    ///
    /// `policy` controls what happens to dependents, as
    /// [`remove_with_dependents`](crate::commands::shared::remediation::remove_with_dependents)
    /// describes.
    pub(crate) fn remove(
        ctx: &mut crate::AppContext,
        model_id: &str,
        policy: Option<crate::commands::shared::remediation::DependentsPolicy>,
    ) -> Result<()> {
        if ctx.config().get_model(model_id).is_none() {
            anyhow::bail!("No model configured with id '{model_id}'. Nothing to remove.");
        }

        // Naming the discovered policy is the explicit escape hatch.
        if !matches!(
            policy,
            Some(crate::commands::shared::remediation::DependentsPolicy::Discovered)
        ) {
            Self::refuse_while_discovery_on(ctx, model_id)?;
        }

        crate::commands::shared::remediation::remove_with_dependents(
            ctx,
            RefKind::Model,
            model_id,
            policy,
        )
    }

    /// Fails when `model_id` was discovered by a provider whose discovery is
    /// on. Such a model belongs to its provider: removing it would only be
    /// undone by the next sync. Turning discovery off is the way out. If the
    /// provider cannot be built, no sync can re-add the model, so the removal
    /// is allowed.
    pub(crate) fn refuse_while_discovery_on(ctx: &crate::AppContext, model_id: &str) -> Result<()> {
        let Some(discovered) = ctx
            .config()
            .get_model(model_id)
            .and_then(|config| config.discovered.clone())
        else {
            return Ok(());
        };
        let discovery_on = ctx
            .sources()
            .providers()
            .upstream(&discovered.provider_id)
            .map(|provider| provider.discover_models())
            .unwrap_or(false);
        if discovery_on {
            let provider = &discovered.provider_id;
            anyhow::bail!(
                "Model '{model_id}' was discovered from provider '{provider}', which has \
                 discovery on, so the next sync would add it back.\n  \
                 To remove only this model, turn discovery off with \
                 `granite-cli provider setup {provider}`, then remove it.\n  \
                 To remove the provider and all its models: \
                 `granite-cli provider remove {provider} --dependents cascade`."
            );
        }
        Ok(())
    }

    /// Resolve which provider instance to use for a model variant, prompting
    /// to configure a new one (with its own instance nickname, distinct from
    /// its catalog type) when no existing instance satisfies it.
    async fn select_provider(
        ctx: &mut crate::AppContext,
        resolution: &dependency::Resolution,
        current: Option<&str>,
    ) -> Result<String> {
        if resolution.is_unsatisfiable() {
            anyhow::bail!(
                "No provider type supports this model's format/precision; configure a compatible provider first, then set up this model."
            );
        }

        const CONFIGURE_NEW: &str = "Configure a new provider...";
        let mut options = resolution.existing_instances.clone();
        if !resolution.configurable_types.is_empty() {
            options.push(CONFIGURE_NEW.to_string());
        }

        let choice = if options.len() == 1 {
            0
        } else {
            let prompt = crate::commands::shared::remediation::prompt_with_current(
                ctx,
                "Select a provider for this model",
                RefKind::Provider,
                current,
            );
            ctx.ui.select(&prompt, &options, 0)?
        };

        if options[choice] != CONFIGURE_NEW {
            return Ok(options[choice].clone());
        }

        let provider_type = if resolution.configurable_types.len() == 1 {
            resolution.configurable_types[0]
        } else {
            let type_options: Vec<String> = resolution
                .configurable_types
                .iter()
                .map(|s| s.to_string())
                .collect();
            let type_index =
                ctx.ui
                    .select("Select a provider type to configure", &type_options, 0)?;
            resolution.configurable_types[type_index]
        };

        let nickname = ctx.ui.text("Name this provider instance", provider_type)?;

        ProviderCommands::setup(ctx, provider_type, Some(&nickname), false).await?;

        // Setup reports success even when it configured nothing: a name that
        // collides with an existing provider, and an overwrite the user then
        // declines, both land here. Check what is configured under that id
        // rather than trusting the id we asked for.
        match ctx.config().get_provider(&nickname) {
            Some(provider) if provider.provider_type == provider_type => Ok(nickname),
            Some(provider) => anyhow::bail!(
                "Provider '{nickname}' is already configured as '{}', which is not what \
                 this model needs. Re-run setup and give the new provider a different name.",
                provider.provider_type
            ),
            None => anyhow::bail!(
                "Provider '{nickname}' was not configured, so this model would have \
                 nothing to run on. Re-run setup once the provider is in place."
            ),
        }
    }
}

/// Trigger `provider`'s native download/pull mechanism for `variant`,
/// reporting progress through `ui`. Separated from `ModelCommands::pull` so
/// a future `launch` pre-launch step can call it directly without going
/// through config lookup or CLI-specific error messages.
async fn ensure_model_pulled(
    provider: &dyn Provider,
    model: &ModelMetadata,
    variant: &ModelVariant,
    ui: &dyn Ui,
) -> Result<PullResult, crate::providers::ProviderError> {
    provider.pull_model(model, variant, ui).await
}

/*-- private ---------------------------------------------------------------------*/

/// A configured provider and its id, as the provider source lists them.
type NamedProvider = (String, std::sync::Arc<dyn Provider>);

/// The memory of `devices` as `model recommend --host` names it: every
/// device, "2 × 24 GB" or "24 GB + 12 GB", when `together`, otherwise the
/// largest one, "24 GB".
fn devices_label(devices: &[HardwareProfile], together: bool) -> String {
    let gb = |p: &HardwareProfile| {
        let figure = p.memory.model_memory_gb();
        if figure.fract() == 0.0 {
            format!("{figure:.0} GB")
        } else {
            format!("{figure:.1} GB")
        }
    };
    if !together || devices.len() == 1 {
        let largest = devices
            .iter()
            .max_by(|a, b| a.usable_memory_gb().total_cmp(&b.usable_memory_gb()))
            .expect("a host with devices has a largest one");
        return gb(largest);
    }
    let labels: Vec<String> = devices.iter().map(gb).collect();
    if labels.iter().all(|l| *l == labels[0]) {
        format!("{} × {}", labels.len(), labels[0])
    } else {
        labels.join(" + ")
    }
}

/// Orders `recommend` rows, each paired with its variant size in GB, by
/// size, largest first. MODEL_REGISTRY.entries() comes in no fixed order, so
/// rows with the same size are ordered by model id, the first column.
fn sort_recommend_rows(rows: &mut [(f64, Vec<String>)]) {
    rows.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1[0].cmp(&b.1[0])));
}

/// The `Config: Variant` value `model info` shows for a configured model.
fn variant_field(variant: &Option<String>) -> String {
    variant.clone().unwrap_or_else(|| "(not set)".to_string())
}

/*-- tests -----------------------------------------------------------------------*/

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ModelConfig};
    use crate::providers::{ModelFormat, ProviderType};
    use crate::registry::ConfigConstructable;
    use crate::utils::ui::base::tests::CaptureUi;
    use std::sync::Arc;

    fn empty_ctx() -> crate::AppContext {
        crate::AppContext::new(Config::default(), Arc::new(CaptureUi::default()))
    }

    /// A canned hardware profile with generous RAM and no GPU, used so
    /// `recommend_rows` tests exercise the fit logic deterministically
    /// instead of depending on whatever hardware (and, on some CI runners,
    /// misdetected GPU) actually runs the test.
    fn generous_hardware_profile() -> HardwareProfile {
        HardwareProfile::with_memory(crate::utils::hardware::Memory::System { ram_gb: 512.0 })
    }

    macro_rules! tables {
        ($ctx:expr) => {
            (&*($ctx.ui) as &dyn std::any::Any)
                .downcast_ref::<CaptureUi>()
                .unwrap()
                .tables
                .borrow()
        };
    }

    macro_rules! details {
        ($ctx:expr) => {
            (&*($ctx.ui) as &dyn std::any::Any)
                .downcast_ref::<CaptureUi>()
                .unwrap()
                .details
                .borrow()
        };
    }

    macro_rules! errors {
        ($ctx:expr) => {
            (&*($ctx.ui) as &dyn std::any::Any)
                .downcast_ref::<CaptureUi>()
                .unwrap()
                .errors
                .borrow()
        };
    }

    macro_rules! infos {
        ($ctx:expr) => {
            (&*($ctx.ui) as &dyn std::any::Any)
                .downcast_ref::<CaptureUi>()
                .unwrap()
                .infos
                .borrow()
        };
    }

    fn ctx_with_model(id: &str, provider_id: Option<&str>) -> crate::AppContext {
        let mut ctx = empty_ctx();
        ctx.config_mut().models.insert(
            id.to_string(),
            ModelConfig {
                discovered: None,
                model_id: id.to_string(),
                model_type: id.to_string(),
                provider_id: provider_id.unwrap_or("ollama").to_string(),
                variant: None,
                config: serde_json::json!({}),
            },
        );
        ctx
    }

    fn ctx_with_model_variant_and_provider(
        model_id: &str,
        variant: &str,
        provider_id: &str,
        provider_type: &str,
        provider_config: serde_json::Value,
    ) -> crate::AppContext {
        let mut config = config_with_provider(provider_id, provider_type, provider_config);
        config.models.insert(
            model_id.to_string(),
            ModelConfig {
                discovered: None,
                model_id: model_id.to_string(),
                model_type: model_id.to_string(),
                provider_id: provider_id.to_string(),
                variant: Some(variant.to_string()),
                config: serde_json::json!({}),
            },
        );
        ctx_with_config(config)
    }

    // -- version comparison ---------------------------------------------------

    #[test]
    fn compare_versions_desc_simple() {
        assert_eq!(
            compare_versions_desc("3.1", "3.0"),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_versions_desc("3.0", "3.1"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_versions_desc("3.1", "3.1"),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn compare_versions_desc_multi_part() {
        assert_eq!(
            compare_versions_desc("3.1.1", "3.1.0"),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_versions_desc("3.1", "3.1.0"),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn compare_versions_desc_major_difference() {
        assert_eq!(
            compare_versions_desc("4.0", "3.1"),
            std::cmp::Ordering::Less
        );
    }

    #[test]
    fn sort_model_rows_by_family_version_size() {
        let rows = vec![
            vec![
                "granite-3.0-8b-instruct".to_string(),
                "Granite 3.0".to_string(),
                "8B".to_string(),
            ],
            vec![
                "granite-3.1-2b-instruct".to_string(),
                "Granite 3.1".to_string(),
                "2B".to_string(),
            ],
            vec![
                "granite-3.1-8b-instruct".to_string(),
                "Granite 3.1".to_string(),
                "8B".to_string(),
            ],
            vec![
                "granite-3.0-2b-instruct".to_string(),
                "Granite 3.0".to_string(),
                "2B".to_string(),
            ],
        ];
        let mut enriched: Vec<(Vec<String>, ModelMetadata)> = rows
            .into_iter()
            .filter_map(|row| MODEL_REGISTRY.get(&row[0]).map(|m| (row, m.clone())))
            .collect();
        sort_enriched_rows(&mut enriched);
        let sorted: Vec<String> = enriched
            .into_iter()
            .map(|(row, _)| row[0].clone())
            .collect();
        assert_eq!(
            sorted,
            vec![
                "granite-3.1-8b-instruct",
                "granite-3.1-2b-instruct",
                "granite-3.0-8b-instruct",
                "granite-3.0-2b-instruct",
            ]
        );
    }

    // -- catalog --------------------------------------------------------------

    #[test]
    fn catalog_table_has_correct_column_headers() {
        let ctx = empty_ctx();
        ModelCommands::catalog(&ctx, None).unwrap();
        let tables = tables!(ctx);
        assert_eq!(tables.len(), 1);
        let (_, headers, _) = &tables[0];
        assert!(headers.contains(&"ID".to_string()));
        assert!(headers.contains(&"FAMILY".to_string()));
        assert!(headers.contains(&"SIZE".to_string()));
        assert!(headers.contains(&"CONTEXT".to_string()));
        assert!(headers.contains(&"TYPE".to_string()));
    }

    #[test]
    fn catalog_no_filter_returns_all_models() {
        let ctx = empty_ctx();
        ModelCommands::catalog(&ctx, None).unwrap();
        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        assert!(!rows.is_empty(), "expected at least one model in catalog");
    }

    #[test]
    fn catalog_text_filter_returns_only_text_models() {
        let ctx = empty_ctx();
        ModelCommands::catalog(&ctx, Some(ModelType::Text)).unwrap();
        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        for row in rows {
            assert_eq!(row[4], "Text", "all filtered rows should be Text type");
        }
    }

    #[test]
    fn catalog_vision_filter_returns_only_vision_models() {
        let ctx = empty_ctx();
        ModelCommands::catalog(&ctx, Some(ModelType::Vision)).unwrap();
        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        for row in rows {
            assert_eq!(row[4], "Vision");
        }
    }

    #[test]
    fn catalog_speech_filter_returns_only_speech_models() {
        let ctx = empty_ctx();
        ModelCommands::catalog(&ctx, Some(ModelType::Speech)).unwrap();
        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        for row in rows {
            assert_eq!(row[4], "Speech");
        }
    }

    // -- list -----------------------------------------------------------------

    #[test]
    fn list_empty_config_renders_zero_rows() {
        let ctx = empty_ctx();
        ModelCommands::list(&ctx, None).unwrap();
        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        assert_eq!(rows.len(), 0);
    }

    #[test]
    fn list_configured_model_shows_provider_id() {
        let ctx = ctx_with_model("granite-3.1-8b-instruct", Some("my-ollama"));
        ModelCommands::list(&ctx, None).unwrap();
        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        assert_eq!(rows.len(), 1);
        assert!(rows[0].iter().any(|c| c == "my-ollama"));
    }

    #[test]
    fn list_shows_a_model_whose_type_is_unknown_with_the_reason() {
        let ctx = ctx_with_model("this-model-does-not-exist", Some("p1"));
        ModelCommands::list(&ctx, None).unwrap();
        let tables = tables!(ctx);
        let (_, headers, rows) = &tables[0];
        // The type is not in MODEL_REGISTRY, so the model cannot be
        // constructed and has no metadata to fill the other columns. It still
        // gets a row: dropping it would hide a configured model at exactly
        // the moment something is wrong with it.
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], "this-model-does-not-exist");
        let notes = headers.iter().position(|h| h == "NOTES").unwrap();
        assert!(rows[0][notes].contains("unknown model type"), "{rows:?}");
    }

    #[test]
    fn list_shows_a_model_whose_type_is_unknown_with_a_full_row() {
        let ctx = ctx_with_model("this-model-does-not-exist", Some("p1"));
        ModelCommands::list(&ctx, None).unwrap();
        let tables = tables!(ctx);
        let (_, headers, rows) = &tables[0];
        assert_eq!(rows[0].len(), headers.len());
    }

    #[test]
    fn list_in_json_keeps_provider_plain_and_reports_source() {
        let json = Arc::new(crate::utils::ui::backends::json::JsonOutput::with_capture());
        let mut ctx = crate::AppContext::new(Config::default(), json.clone());
        let discovered = crate::providers::ProviderModel {
            id: "llama3:8b".to_string(),
            display_name: Some("llama 8B".to_string()),
            context_length: Some(8192),
            parameter_count: Some(8_000_000_000),
            disk_size_bytes: None,
            model_type: Some(ModelType::Text),
            supported_functions: vec![crate::models::ModelFunction::Chat],
        };
        let plan = crate::models::discovery::plan(
            "my-ollama",
            "ollama",
            std::slice::from_ref(&discovered),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        );
        let (discovered_id, discovered_config) = plan.additions[0].clone();
        let mut custom_config = discovered_config.clone();
        custom_config.model_id = "hand-made".to_string();
        custom_config.discovered = None;
        let models = &mut ctx.config_mut().models;
        models.insert(discovered_id, discovered_config);
        models.insert("hand-made".to_string(), custom_config);
        models.insert(
            "granite-3.1-8b-instruct".to_string(),
            ModelConfig {
                discovered: None,
                model_id: "granite-3.1-8b-instruct".to_string(),
                model_type: "granite-3.1-8b-instruct".to_string(),
                provider_id: "my-ollama".to_string(),
                variant: None,
                config: serde_json::json!({}),
            },
        );

        ModelCommands::list(&ctx, None).unwrap();

        let records = json.captured();
        let table = records
            .iter()
            .find(|r| r["type"] == "table")
            .expect("a table record");
        let headers: Vec<&str> = table["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h.as_str().unwrap())
            .collect();
        let column = |name: &str| headers.iter().position(|h| *h == name).unwrap();
        let (id, provider, source) = (column("ID"), column("PROVIDER"), column("SOURCE"));
        let mut cells: Vec<(String, String, String)> = table["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row[id].as_str().unwrap().to_string(),
                    row[provider].as_str().unwrap().to_string(),
                    row[source].as_str().unwrap().to_string(),
                )
            })
            .collect();
        cells.sort();
        assert_eq!(
            cells,
            vec![
                (
                    "granite-3.1-8b-instruct".to_string(),
                    "my-ollama".to_string(),
                    "catalog".to_string()
                ),
                (
                    "hand-made".to_string(),
                    "my-ollama".to_string(),
                    "custom".to_string()
                ),
                (
                    "llama3:8b".to_string(),
                    "my-ollama".to_string(),
                    "discovered".to_string()
                ),
            ]
        );
    }

    // -- info -----------------------------------------------------------------

    #[tokio::test]
    async fn info_known_model_renders_detail_with_key_fields() {
        let mut ctx = empty_ctx();
        ModelCommands::info(&mut ctx, "granite-3.1-8b-instruct")
            .await
            .unwrap();
        let details = details!(ctx);
        assert_eq!(details.len(), 1);
        let (title, fields) = &details[0];
        assert_eq!(title, "Type Metadata");
        assert!(fields.iter().any(|(k, _)| k == "Family"));
        assert!(fields.iter().any(|(k, _)| k == "Context Length"));
        assert!(fields.iter().any(|(k, _)| k == "Supported Functions"));
    }

    #[tokio::test]
    async fn info_unknown_model_returns_err_and_emits_error() {
        let mut ctx = empty_ctx();
        let result = ModelCommands::info(&mut ctx, "does-not-exist").await;
        assert!(result.is_err());
    }

    fn metadata_supporting(formats: Vec<ModelFormat>) -> ProviderMetadata {
        ProviderMetadata {
            name: "Test Provider".to_string(),
            description: "".to_string(),
            provider_type: ProviderType::Local,
            default_base_urls: vec!["http://localhost".to_string()],
            supported_api_types: vec![],
            default_function_endpoints: std::collections::HashMap::new(),
            splits_across_devices: false,
            device_overhead_gb: crate::providers::DEFAULT_DEVICE_OVERHEAD_GB,
            supported_formats: formats,
            authentication: vec![],
            tags: vec![],
        }
    }

    #[test]
    fn admits_type_only_checks_format_not_precision() {
        let requirement = VariantRequirement {
            format: "gguf".to_string(),
            precision: "some-exotic-precision".to_string(),
        };
        let metadata = metadata_supporting(vec![ModelFormat::GGUF]);
        assert!(requirement.admits_type(&metadata));
    }

    #[test]
    fn admits_type_rejects_unsupported_format() {
        let requirement = VariantRequirement {
            format: "gguf".to_string(),
            precision: "fp16".to_string(),
        };
        let metadata = metadata_supporting(vec![ModelFormat::Safetensors]);
        assert!(!requirement.admits_type(&metadata));
    }

    #[test]
    fn admits_type_matches_format_case_insensitively() {
        let requirement = VariantRequirement {
            format: "GGUF".to_string(),
            precision: "FP16".to_string(),
        };
        let metadata = metadata_supporting(vec![ModelFormat::GGUF]);
        assert!(requirement.admits_type(&metadata));
    }

    #[test]
    fn admits_instance_defers_to_the_provider_instance() {
        let requirement = VariantRequirement {
            format: "safetensors".to_string(),
            precision: "bfloat16".to_string(),
        };
        let provider = crate::providers::OpenAIProvider::new(
            "my-openai",
            &serde_json::json!({ "base_url": "http://localhost:8080" }),
        )
        .unwrap();
        assert!(requirement.admits_instance(&provider));
    }

    // -- match_priority -------------------------------------------------------

    #[test]
    fn match_priority_family_returns_2() {
        assert_eq!(match_priority("family"), 2);
    }

    #[test]
    fn match_priority_description_returns_3() {
        assert_eq!(match_priority("description: \"…some text…\""), 3);
    }

    // -- search_match_reason --------------------------------------------------

    #[test]
    fn search_match_reason_returns_family_when_family_matches() {
        // Use inline metadata: family matches, id and tags do not.
        // This avoids depending on the live registry.
        use crate::models::{LayerKind, LayerTypeCount, ModelArchitecture, ModelType};
        let m = ModelMetadata {
            family: "AlphaFamily".to_string(),
            version: "1.0".to_string(),
            size: 1_000_000_000,
            context_length: 4096,
            model_type: ModelType::Text,
            huggingface_repo: "test/test".to_string(),
            native_dtype: "bfloat16".to_string(),
            architecture: ModelArchitecture {
                num_hidden_layers: 1,
                hidden_size: 1,
                num_attention_heads: 1,
                num_key_value_heads: 1,
                head_dim: 1,
                layer_types: vec![LayerTypeCount {
                    kind: LayerKind::FullAttention,
                    count: 1,
                }],
            },
            variants: vec![],
            description: None,
            tags: vec![],
            supported_functions: vec![],
        };
        // "alphafamily" is in family but not in id or tags.
        let result = search_match_reason("some-model-beta", &m, "alphafamily");
        assert_eq!(result, Some("family".to_string()));
    }

    #[test]
    fn search_match_reason_returns_none_when_no_field_matches() {
        let models = MODEL_REGISTRY.entries();
        let (id, m) = models.iter().next().expect("registry must not be empty");
        let result = search_match_reason(id, m, "zzznomatchquery");
        assert_eq!(result, None);
    }

    #[test]
    fn search_match_reason_family_only_match() {
        use crate::models::{LayerKind, LayerTypeCount, ModelArchitecture, ModelType};
        // Construct metadata whose family matches but id and tags do not.
        let m = ModelMetadata {
            family: "UniqueFamily".to_string(),
            version: "1.0".to_string(),
            size: 1_000_000_000,
            context_length: 4096,
            model_type: ModelType::Text,
            huggingface_repo: "test/test".to_string(),
            native_dtype: "bfloat16".to_string(),
            architecture: ModelArchitecture {
                num_hidden_layers: 1,
                hidden_size: 1,
                num_attention_heads: 1,
                num_key_value_heads: 1,
                head_dim: 1,
                layer_types: vec![LayerTypeCount {
                    kind: LayerKind::FullAttention,
                    count: 1,
                }],
            },
            variants: vec![],
            description: None,
            tags: vec![],
            supported_functions: vec![],
        };
        let result = search_match_reason("some-model-id", &m, "uniquefamily");
        assert_eq!(result, Some("family".to_string()));
    }

    #[test]
    fn search_match_reason_description_collapses_whitespace_in_snippet() {
        use crate::models::{LayerKind, LayerTypeCount, ModelArchitecture, ModelType};
        let m = ModelMetadata {
            family: "TestFamily".to_string(),
            version: "1.0".to_string(),
            size: 1_000_000_000,
            context_length: 4096,
            model_type: ModelType::Text,
            huggingface_repo: "test/test".to_string(),
            native_dtype: "bfloat16".to_string(),
            architecture: ModelArchitecture {
                num_hidden_layers: 1,
                hidden_size: 1,
                num_attention_heads: 1,
                num_key_value_heads: 1,
                head_dim: 1,
                layer_types: vec![LayerTypeCount {
                    kind: LayerKind::FullAttention,
                    count: 1,
                }],
            },
            variants: vec![],
            description: Some("First line.\nSecond line with target here.".to_string()),
            tags: vec![],
            supported_functions: vec![],
        };
        let result = search_match_reason("some-id", &m, "target");
        assert!(result.is_some());
        let label = result.unwrap();
        // Newline must be collapsed — no raw \n in the output
        assert!(
            !label.contains('\n'),
            "snippet must not contain newlines: {label:?}"
        );
    }

    // -- search ---------------------------------------------------------------

    #[test]
    fn search_returns_matching_models_by_id() {
        let ctx = empty_ctx();
        // Use a query unique enough that it only appears in matching IDs, not in descriptions
        ModelCommands::search(&ctx, "granite-3.1-8b-instruct").unwrap();
        let tables = tables!(ctx);
        assert_eq!(tables.len(), 1);
        let (_, _, rows) = &tables[0];
        assert!(!rows.is_empty());
        // Every returned row must have matched; verify at least one row has the exact model ID
        assert!(rows.iter().any(|r| r[0] == "granite-3.1-8b-instruct"));
    }

    #[test]
    fn search_is_case_insensitive() {
        let ctx = empty_ctx();
        ModelCommands::search(&ctx, "GRANITE").unwrap();
        let tables = tables!(ctx);
        assert!(!tables.is_empty());
        let (_, _, rows) = &tables[0];
        assert!(!rows.is_empty());
    }

    #[test]
    fn search_no_match_emits_info_not_table() {
        let ctx = empty_ctx();
        ModelCommands::search(&ctx, "zzznomatch").unwrap();
        assert!(tables!(ctx).is_empty());
        assert!(!infos!(ctx).is_empty());
    }

    #[test]
    fn search_family_match_returns_rows() {
        let ctx = empty_ctx();
        // "Granite 3.3" is a family name
        ModelCommands::search(&ctx, "3.3").unwrap();
        let tables = tables!(ctx);
        assert!(!tables.is_empty());
        let (_, _, rows) = &tables[0];
        assert!(!rows.is_empty());
    }

    #[test]
    fn search_tag_match_returns_rows() {
        let ctx = empty_ctx();
        // "vision" is a tag on docling and vision models in the catalog.
        ModelCommands::search(&ctx, "vision").unwrap();
        let tables = tables!(ctx);
        assert!(!tables.is_empty());
        let (_, _, rows) = &tables[0];
        assert!(!rows.is_empty());
        // r[5] is the MATCHED ON column; at least one row must be a tag match.
        assert!(
            rows.iter().any(|r| r[5].starts_with("tag:")),
            "expected at least one tag: match, got: {:?}",
            rows.iter().map(|r| &r[5]).collect::<Vec<_>>()
        );
    }

    // ── recommend ─────────────────────────────────────────────────────────────

    /// `--providers all` sentinel: skip the provider-filter check entirely,
    /// reproducing pre-provider-filtering (hardware-only) behavior.
    fn all_providers() -> Vec<String> {
        vec!["all".to_string()]
    }

    fn config_with_provider(id: &str, provider_type: &str, config: serde_json::Value) -> Config {
        let mut config_obj = Config::default();
        config_obj.providers.insert(
            id.to_string(),
            crate::config::ProviderConfig {
                host: Default::default(),
                provider_id: id.to_string(),
                provider_type: provider_type.to_string(),
                config,
            },
        );
        config_obj
    }

    fn ctx_with_config(config: Config) -> crate::AppContext {
        crate::AppContext::new(config, Arc::new(CaptureUi::default()))
    }

    #[test]
    fn recommend_returns_table_or_info() {
        let ctx = empty_ctx();
        ModelCommands::recommend(
            &ctx,
            None,
            &all_providers(),
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        let has_table = !tables!(ctx).is_empty();
        let has_info = !infos!(ctx).is_empty();
        assert!(has_table || has_info, "expected a table or an info message");
    }

    #[test]
    fn recommend_all_rows_have_six_columns() {
        let ctx = empty_ctx();
        ModelCommands::recommend(
            &ctx,
            None,
            &all_providers(),
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        for (_, _, rows) in tables!(ctx).iter() {
            for row in rows {
                assert_eq!(row.len(), 6, "each row must have 6 columns");
            }
        }
    }

    #[test]
    fn recommend_wide_rows_have_eight_columns() {
        let ctx = empty_ctx();
        ModelCommands::recommend(
            &ctx,
            None,
            &all_providers(),
            true,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        for (_, _, rows) in tables!(ctx).iter() {
            for row in rows {
                assert_eq!(row.len(), 8, "each wide row must have 8 columns");
            }
        }
    }

    #[test]
    fn recommend_fit_column_is_full_or_partial() {
        let ctx = empty_ctx();
        ModelCommands::recommend(
            &ctx,
            None,
            &all_providers(),
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        for (_, _, rows) in tables!(ctx).iter() {
            for row in rows {
                assert!(
                    row[4] == "Full" || row[4].starts_with("Partial"),
                    "fit column must be Full or Partial, got {}",
                    row[4]
                );
            }
        }
    }

    #[test]
    fn recommend_type_filter_limits_results() {
        let ctx = empty_ctx();
        ModelCommands::recommend(
            &ctx,
            Some(ModelType::Text),
            &all_providers(),
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        for (_, _, rows) in tables!(ctx).iter() {
            for row in rows {
                assert_eq!(row[3], "Text", "filtered rows must all be Text type");
            }
        }
    }

    #[test]
    fn recommend_rows_sorted_descending_by_variant_size() {
        let ctx = empty_ctx();
        ModelCommands::recommend(
            &ctx,
            None,
            &all_providers(),
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        for (_, _, rows) in tables!(ctx).iter() {
            // Extract the GB value from the VARIANT column "format / precision (N.N GB)"
            let sizes: Vec<f64> = rows
                .iter()
                .map(|r| {
                    let v = &r[2];
                    let start = v.rfind('(').unwrap() + 1;
                    let end = v.rfind(" GB)").unwrap();
                    v[start..end].parse::<f64>().expect("parseable GB value")
                })
                .collect();
            for window in sizes.windows(2) {
                assert!(
                    window[0] >= window[1],
                    "rows must be sorted descending by variant size"
                );
            }
        }
    }

    #[test]
    fn recommend_default_with_no_configured_providers_shows_no_providers_info() {
        let ctx = empty_ctx();
        ModelCommands::recommend(
            &ctx,
            None,
            &[],
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        assert!(tables!(ctx).is_empty());
        let infos = infos!(ctx);
        assert!(
            infos
                .iter()
                .any(|m| m.contains("no providers are configured"))
        );
    }

    #[test]
    fn recommend_default_with_permissive_provider_shows_results() {
        let ctx = ctx_with_config(config_with_provider(
            "openai",
            "openai-compatible",
            serde_json::json!({ "base_url": "http://localhost:8080" }),
        ));
        let source = ctx.sources().providers();
        let instances = source.instances();
        let providers: Vec<&dyn Provider> = instances.iter().map(|(_, p)| p.as_ref()).collect();
        let rows = ModelCommands::recommend_rows(
            None,
            Some(&providers),
            &instances,
            false,
            ctx.ui.as_ref(),
            &generous_hardware_profile(),
        );
        assert!(
            !rows.is_empty(),
            "a permissive configured provider should surface recommendations"
        );
    }

    #[test]
    fn recommend_rows_with_the_same_variant_size_are_ordered_by_id() {
        let row = |size: f64, id: &str| (size, vec![id.to_string()]);
        let mut rows = vec![
            row(4.9, "granite-speech-3.2-8b"),
            row(6.7, "granite-guardian-3.3-8b"),
            row(4.9, "granite-3.0-8b-instruct"),
            row(f64::MAX, "no-size"),
            row(4.9, "granite-3.2-8b-instruct"),
        ];

        sort_recommend_rows(&mut rows);

        let ids: Vec<&str> = rows.iter().map(|(_, r)| r[0].as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "no-size",
                "granite-guardian-3.3-8b",
                "granite-3.0-8b-instruct",
                "granite-3.2-8b-instruct",
                "granite-speech-3.2-8b",
            ]
        );
    }

    #[test]
    fn recommend_default_with_gguf_only_provider_excludes_non_gguf_models() {
        let with_all = ctx_with_config(Config::default());
        ModelCommands::recommend(
            &with_all,
            None,
            &all_providers(),
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        let all_count: usize = tables!(with_all)
            .iter()
            .map(|(_, _, rows)| rows.len())
            .sum();

        let gguf_only = ctx_with_config(config_with_provider(
            "llama-cpp",
            "llama-cpp",
            serde_json::json!({}),
        ));
        ModelCommands::recommend(
            &gguf_only,
            None,
            &[],
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        let gguf_rows: Vec<Vec<String>> = tables!(gguf_only)
            .iter()
            .flat_map(|(_, _, rows)| rows.clone())
            .collect();

        assert!(
            gguf_rows.len() <= all_count,
            "gguf-only provider should not recommend more models than the unfiltered set",
        );
        for row in &gguf_rows {
            assert!(
                row[2].to_lowercase().starts_with("gguf"),
                "variant column must be gguf, got {}",
                row[2]
            );
        }
    }

    #[test]
    fn recommend_providers_flag_narrows_to_named_provider() {
        let mut config = config_with_provider("llama-cpp", "llama-cpp", serde_json::json!({}));
        config.providers.insert(
            "openai".to_string(),
            crate::config::ProviderConfig {
                host: Default::default(),
                provider_id: "openai".to_string(),
                provider_type: "openai-compatible".to_string(),
                config: serde_json::json!({ "base_url": "http://localhost:8080" }),
            },
        );
        let ctx = ctx_with_config(config);

        ModelCommands::recommend(
            &ctx,
            None,
            &["llama-cpp".to_string()],
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        let narrowed_rows: Vec<Vec<String>> = tables!(ctx)
            .iter()
            .flat_map(|(_, _, rows)| rows.clone())
            .collect();
        for row in &narrowed_rows {
            assert!(
                row[2].to_lowercase().starts_with("gguf"),
                "narrowed to llama-cpp should only show gguf, got {}",
                row[2]
            );
        }
    }

    #[test]
    fn recommend_unknown_provider_id_errors() {
        let ctx = empty_ctx();
        let result = ModelCommands::recommend(
            &ctx,
            None,
            &["does-not-exist".to_string()],
            false,
            "local",
            &generous_hardware_profile(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn recommend_all_combined_with_named_provider_errors() {
        let ctx = empty_ctx();
        let result = ModelCommands::recommend(
            &ctx,
            None,
            &["all".to_string(), "llama-cpp".to_string()],
            false,
            "local",
            &generous_hardware_profile(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn recommend_providers_column_lists_matching_configured_providers() {
        let ctx = ctx_with_config(config_with_provider(
            "llama-cpp",
            "llama-cpp",
            serde_json::json!({}),
        ));
        ModelCommands::recommend(
            &ctx,
            None,
            &[],
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();
        for (_, _, rows) in tables!(ctx).iter() {
            for row in rows {
                assert_eq!(
                    row[5], "llama-cpp",
                    "providers column should name the matching configured provider, got {}",
                    row[5]
                );
            }
        }
    }

    #[test]
    fn recommend_providers_column_is_none_with_no_display_providers() {
        let ui = Box::new(CaptureUi::default());
        let rows = ModelCommands::recommend_rows(
            None,
            None,
            &[],
            false,
            &*ui,
            &generous_hardware_profile(),
        );
        for row in &rows {
            assert_eq!(
                row[5], "none",
                "with no display providers, PROVIDERS column must be none, got {}",
                row[5]
            );
        }
    }

    // -- pull -------------------------------------------------------------------

    #[tokio::test]
    async fn pull_unknown_model_errors() {
        let mut ctx = empty_ctx();
        let result = ModelCommands::pull(&mut ctx, "does-not-exist").await;
        assert!(result.is_err());
        assert!(!errors!(ctx).is_empty());
    }

    #[tokio::test]
    async fn pull_unconfigured_model_errors_with_setup_hint() {
        let mut ctx = empty_ctx();
        let result = ModelCommands::pull(&mut ctx, "granite-3.1-8b-instruct").await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("model setup"));
    }

    #[tokio::test]
    async fn pull_configured_model_missing_provider_or_variant_errors() {
        let mut ctx = ctx_with_model("granite-3.1-8b-instruct", None);
        let result = ModelCommands::pull(&mut ctx, "granite-3.1-8b-instruct").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn pull_with_unconfigured_provider_errors() {
        let mut ctx = ctx_with_model("granite-3.1-8b-instruct", Some("missing-provider"));
        ctx.config_mut()
            .models
            .get_mut("granite-3.1-8b-instruct")
            .unwrap()
            .variant = Some("safetensors/bfloat16".to_string());
        let result = ModelCommands::pull(&mut ctx, "granite-3.1-8b-instruct").await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("missing-provider"));
    }

    #[tokio::test]
    async fn pull_with_unknown_variant_errors() {
        let mut ctx = ctx_with_model_variant_and_provider(
            "granite-3.1-8b-instruct",
            "safetensors/does-not-exist",
            "openai",
            "openai-compatible",
            serde_json::json!({ "base_url": "http://localhost:8080" }),
        );
        let result = ModelCommands::pull(&mut ctx, "granite-3.1-8b-instruct").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn pull_delegates_to_provider_pull_model() {
        let mut ctx = ctx_with_model_variant_and_provider(
            "granite-3.1-8b-instruct",
            "safetensors/bfloat16",
            "openai",
            "openai-compatible",
            serde_json::json!({ "base_url": "http://localhost:8080" }),
        );
        // OpenAIProvider::pull_model is a pure warning (no network call), so
        // this exercises the full lookup path end-to-end without needing a
        // live server.
        let result = ModelCommands::pull(&mut ctx, "granite-3.1-8b-instruct").await;
        assert!(result.is_ok());
        let warns = (&*(ctx.ui) as &dyn std::any::Any)
            .downcast_ref::<CaptureUi>()
            .unwrap()
            .warns
            .borrow();
        assert!(!warns.is_empty());
    }

    // -- remove -------------------------------------------------------------

    fn ctx_with_discovered_model(discover: bool) -> crate::AppContext {
        ctx_with_discovered_model_of_type(
            "ollama",
            serde_json::json!({ "discover_models": discover }),
        )
    }

    fn ctx_with_discovered_model_of_type(
        provider_type: &str,
        provider_config: serde_json::Value,
    ) -> crate::AppContext {
        let mut config = Config::default();
        config.providers.insert(
            "my-ollama".to_string(),
            crate::config::ProviderConfig {
                provider_id: "my-ollama".to_string(),
                provider_type: provider_type.to_string(),
                config: provider_config,
                host: Default::default(),
            },
        );
        config.models.insert(
            "managed".to_string(),
            ModelConfig {
                model_id: "managed".to_string(),
                model_type: "custom".to_string(),
                provider_id: "my-ollama".to_string(),
                variant: None,
                discovered: Some(crate::config::DiscoveredModel {
                    provider_id: "my-ollama".to_string(),
                    provider_model_id: "llama3:8b".to_string(),
                }),
                config: serde_json::json!({ "family": "managed" }),
            },
        );
        crate::AppContext::new(config, Arc::new(CaptureUi::default()))
    }

    #[test]
    fn remove_refuses_a_discovery_managed_model_while_discovery_is_on() {
        let _home = crate::config::TestConfigHome::new();
        let mut ctx = ctx_with_discovered_model(true);
        let error = ModelCommands::remove(&mut ctx, "managed", None)
            .expect_err("a managed model must not be removable while discovery is on");
        assert_eq!(
            error.to_string(),
            "Model 'managed' was discovered from provider 'my-ollama', which has discovery on, \
             so the next sync would add it back.\n  \
             To remove only this model, turn discovery off with \
             `granite-cli provider setup my-ollama`, then remove it.\n  \
             To remove the provider and all its models: \
             `granite-cli provider remove my-ollama --dependents cascade`."
        );
        assert!(ctx.config().get_model("managed").is_some());
    }

    #[test]
    fn remove_allows_a_discovery_managed_model_once_discovery_is_off() {
        let _home = crate::config::TestConfigHome::new();
        let mut ctx = ctx_with_discovered_model(false);
        ModelCommands::remove(&mut ctx, "managed", None).unwrap();
        assert!(ctx.config().get_model("managed").is_none());
    }

    #[test]
    fn remove_allows_a_discovered_model_when_its_provider_cannot_be_built() {
        let _home = crate::config::TestConfigHome::new();
        let mut ctx = ctx_with_discovered_model_of_type(
            "not-a-provider-type",
            serde_json::json!({ "discover_models": true }),
        );
        ModelCommands::remove(&mut ctx, "managed", None).unwrap();
        assert!(ctx.config().get_model("managed").is_none());
    }

    #[test]
    fn remove_allows_a_discovered_model_on_a_type_without_discovery() {
        let _home = crate::config::TestConfigHome::new();
        let mut ctx = ctx_with_discovered_model_of_type(
            "openai-compatible",
            serde_json::json!({
                "base_url": "http://localhost:8000",
                "discover_models": true
            }),
        );
        ModelCommands::remove(&mut ctx, "managed", None).unwrap();
        assert!(ctx.config().get_model("managed").is_none());
    }

    #[test]
    fn remove_existing_model_succeeds_and_disappears_from_list() {
        let _home = crate::config::TestConfigHome::new();
        let mut ctx = ctx_with_model("granite-3.1-8b-instruct", Some("my-ollama"));
        assert!(ctx.config().get_model("granite-3.1-8b-instruct").is_some());

        ModelCommands::remove(&mut ctx, "granite-3.1-8b-instruct", None).unwrap();

        assert!(ctx.config().get_model("granite-3.1-8b-instruct").is_none());
        let infos = infos!(ctx);
        assert!(
            infos
                .iter()
                .any(|m| m.contains("granite-3.1-8b-instruct") && m.contains("removed"))
        );
    }

    #[test]
    fn remove_nonexistent_model_returns_err() {
        let mut ctx = empty_ctx();
        let result = ModelCommands::remove(&mut ctx, "doesnt-exist", None);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Nothing to remove")
        );
    }

    #[test]
    fn list_does_not_show_removed_model() {
        let _home = crate::config::TestConfigHome::new();
        let mut ctx = ctx_with_model("granite-3.1-8b-instruct", Some("my-ollama"));
        ModelCommands::remove(&mut ctx, "granite-3.1-8b-instruct", None).unwrap();
        ModelCommands::list(&ctx, None).unwrap();
        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        assert!(rows.is_empty());
    }

    // -- custom models --------------------------------------------------------

    /// Configures a `"custom"`-typed model instance directly (bypassing the
    /// interactive wizard) with `config_value` as its `CustomModelConfig`
    /// JSON, so `list`/`info`/`pull` tests can assert on its real values
    /// without needing to script every prompt.
    fn ctx_with_custom_model(
        instance_id: &str,
        config_value: serde_json::Value,
        provider_id: Option<&str>,
    ) -> crate::AppContext {
        let mut ctx = empty_ctx();
        ctx.config_mut().models.insert(
            instance_id.to_string(),
            ModelConfig {
                discovered: None,
                model_id: instance_id.to_string(),
                model_type: "custom".to_string(),
                provider_id: provider_id.unwrap_or("ollama").to_string(),
                variant: None,
                config: config_value,
            },
        );
        ctx
    }

    #[test]
    fn list_shows_a_custom_models_real_values_not_the_registry_placeholder() {
        let ctx = ctx_with_custom_model(
            "my-custom",
            serde_json::json!({
                "family": "My Local Model",
                "context_length": 4096,
            }),
            None,
        );
        ModelCommands::list(&ctx, None).unwrap();
        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], "my-custom");
        assert!(
            rows[0].iter().any(|c| c == "My Local Model"),
            "expected the configured family, got {:?}",
            rows[0]
        );
    }

    #[tokio::test]
    async fn info_shows_a_custom_models_real_values_and_config_type() {
        let mut ctx = ctx_with_custom_model(
            "my-custom",
            serde_json::json!({
                "family": "My Local Model",
                "context_length": 4096,
            }),
            None,
        );
        ModelCommands::info(&mut ctx, "my-custom").await.unwrap();
        let details = details!(ctx);
        assert_eq!(details.len(), 2);
        let (title1, fields1) = &details[0];
        assert_eq!(title1, "Type Metadata");
        assert!(
            fields1
                .iter()
                .any(|(k, v)| k == "Family" && v == "My Local Model")
        );

        let (title2, fields2) = &details[1];
        assert_eq!(title2, "my-custom");
        assert!(
            fields2
                .iter()
                .any(|(k, v)| k == "Config: Type" && v == "custom")
        );
        assert!(
            fields2
                .iter()
                .any(|(k, v)| k == "Config: Provider" && v == "ollama"),
            "{fields2:?}"
        );
        assert!(
            fields2
                .iter()
                .any(|(k, v)| k == "Config: Variant" && v == "(not set)"),
            "{fields2:?}"
        );
    }

    #[tokio::test]
    async fn info_shows_the_configured_variant_as_written() {
        let mut ctx = ctx_with_custom_model(
            "my-custom",
            serde_json::json!({ "family": "My Local Model" }),
            None,
        );
        ctx.config_mut()
            .models
            .get_mut("my-custom")
            .unwrap()
            .variant = Some("GGUF/Q8_0".to_string());

        ModelCommands::info(&mut ctx, "my-custom").await.unwrap();

        let details = details!(ctx);
        let (_, fields) = &details[1];
        assert!(
            fields
                .iter()
                .any(|(k, v)| k == "Config: Variant" && v == "GGUF/Q8_0"),
            "{fields:?}"
        );
    }

    #[tokio::test]
    async fn pull_uses_the_custom_models_own_variants_not_the_registry_placeholder() {
        let mut config = config_with_provider(
            "openai",
            "openai-compatible",
            serde_json::json!({ "base_url": "http://localhost:8080" }),
        );
        config.models.insert(
            "my-custom".to_string(),
            ModelConfig {
                discovered: None,
                model_id: "my-custom".to_string(),
                model_type: "custom".to_string(),
                provider_id: "openai".to_string(),
                variant: Some("safetensors/bfloat16".to_string()),
                config: serde_json::json!({
                    "family": "My Local Model",
                    "variants": [
                        { "format": "safetensors", "precision": "bfloat16", "size_gb": null, "url": "" }
                    ],
                }),
            },
        );
        let mut ctx = ctx_with_config(config);

        // OpenAIProvider::pull_model is a pure warning (no network call), so
        // this exercises the full lookup path -- proving the variant came
        // from the custom model's own config, not the (empty) registry
        // placeholder for "custom".
        let result = ModelCommands::pull(&mut ctx, "my-custom").await;
        assert!(result.is_ok(), "{result:?}");
        let warns = (&*(ctx.ui) as &dyn std::any::Any)
            .downcast_ref::<CaptureUi>()
            .unwrap()
            .warns
            .borrow();
        assert!(!warns.is_empty());
    }

    #[tokio::test]
    async fn setup_custom_model_with_no_variants_skips_variant_selection_and_picks_existing_provider()
     {
        let _home = crate::config::TestConfigHome::new();
        let mut ctx = ctx_with_config(config_with_provider(
            "my-openai",
            "openai-compatible",
            serde_json::json!({ "base_url": "http://localhost:8080" }),
        ));

        ModelCommands::setup(&mut ctx, "custom", Some("my-custom"), false)
            .await
            .unwrap();

        let configured = ctx
            .config()
            .get_model("my-custom")
            .expect("custom model should be saved under its instance id");
        assert_eq!(configured.model_type, "custom");
        assert_eq!(
            configured.provider_id, "my-openai",
            "with no variants to filter by, the sole existing provider should be selected"
        );
        assert!(
            configured.variant.is_none(),
            "a custom model with no declared variants should have no stored variant"
        );

        // Never prompted for a variant -- `live.variants()` was empty --
        // even though the provider-selection prompt (auto-resolved to the
        // sole existing provider via its default index) still ran.
        assert!(
            !capture_select_prompts(&ctx)
                .iter()
                .any(|p| p.contains("variant")),
            "should not have prompted for a variant"
        );
    }

    #[tokio::test]
    async fn setup_on_a_discovered_model_preserves_provenance() {
        let _home = crate::config::TestConfigHome::new();
        let mut config = config_with_provider(
            "my-ollama",
            "ollama",
            serde_json::json!({ "discover_models": true }),
        );
        config.models.insert(
            "managed".to_string(),
            ModelConfig {
                model_id: "managed".to_string(),
                model_type: "custom".to_string(),
                provider_id: "my-ollama".to_string(),
                variant: None,
                discovered: Some(crate::config::DiscoveredModel {
                    provider_id: "my-ollama".to_string(),
                    provider_model_id: "llama3:8b".to_string(),
                }),
                config: serde_json::json!({ "family": "Managed" }),
            },
        );
        let mut ctx = ctx_with_config(config);

        ModelCommands::setup(&mut ctx, "custom", Some("managed"), true)
            .await
            .unwrap();

        let configured = ctx.config().get_model("managed").unwrap();
        assert_eq!(configured.provider_id, "my-ollama");
        assert_eq!(
            configured.discovered,
            Some(crate::config::DiscoveredModel {
                provider_id: "my-ollama".to_string(),
                provider_model_id: "llama3:8b".to_string(),
            })
        );
    }

    #[tokio::test]
    async fn setup_refuses_to_move_a_discovered_model_to_another_provider() {
        let _home = crate::config::TestConfigHome::new();
        let mut config = config_with_provider(
            "my-openai",
            "openai-compatible",
            serde_json::json!({ "base_url": "http://localhost:8080" }),
        );
        config.models.insert(
            "managed".to_string(),
            ModelConfig {
                model_id: "managed".to_string(),
                model_type: "custom".to_string(),
                provider_id: "gone".to_string(),
                variant: None,
                discovered: Some(crate::config::DiscoveredModel {
                    provider_id: "gone".to_string(),
                    provider_model_id: "llama3:8b".to_string(),
                }),
                config: serde_json::json!({ "family": "Managed" }),
            },
        );
        let mut ctx = ctx_with_config(config);

        let error = ModelCommands::setup(&mut ctx, "custom", Some("managed"), true)
            .await
            .expect_err("a discovered model must keep its provider");
        assert!(
            error.to_string().contains("discovered from provider"),
            "{error}"
        );

        let configured = ctx.config().get_model("managed").unwrap();
        assert_eq!(configured.provider_id, "gone");
        assert!(configured.discovered.is_some());
    }

    #[tokio::test]
    async fn info_shows_discovered_provenance() {
        let mut ctx = ctx_with_discovered_model(false);
        ModelCommands::info(&mut ctx, "managed").await.unwrap();

        let details = details!(ctx);
        let (_, fields) = details
            .iter()
            .find(|(title, _)| title == "managed")
            .expect("a detail record for the model instance");
        assert!(
            fields
                .iter()
                .any(|(k, v)| k == "Config: Discovered from" && v == "my-ollama"),
            "{fields:?}"
        );
        assert!(
            fields
                .iter()
                .any(|(k, v)| k == "Config: Wire name" && v == "llama3:8b"),
            "{fields:?}"
        );
    }

    /// A model that could not be saved must fail the setup, not report
    /// success over configuration that never reached disk.
    #[cfg(unix)]
    #[tokio::test]
    async fn setup_fails_when_config_cannot_be_saved() {
        let home = crate::config::TestConfigHome::new();
        let mut ctx = ctx_with_config(config_with_provider(
            "my-openai",
            "openai-compatible",
            serde_json::json!({ "base_url": "http://localhost:8080" }),
        ));

        home.make_unwritable();
        let result = ModelCommands::setup(&mut ctx, "custom", Some("my-custom"), false).await;
        home.make_writable();

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("failed to save model config")
        );
        let infos = infos!(ctx);
        assert!(
            !infos.iter().any(|m| m.contains("configured successfully")),
            "{infos:?}"
        );
    }

    #[tokio::test]
    async fn select_provider_rejects_a_name_colliding_with_a_provider_it_did_not_overwrite() {
        let _home = crate::config::TestConfigHome::new();
        let mut ctx = empty_ctx();
        ctx.config_mut().providers.insert(
            "shared".to_string(),
            crate::config::ProviderConfig {
                host: Default::default(),
                provider_id: "shared".to_string(),
                provider_type: "openai-compatible".to_string(),
                config: serde_json::json!({}),
            },
        );
        // Configuring a new one is the only choice, and the name typed for it
        // collides. The overwrite confirmation inside provider setup defaults
        // to no, so nothing is written.
        let ui = (&*ctx.ui as &dyn std::any::Any)
            .downcast_ref::<CaptureUi>()
            .unwrap();
        ui.text_answers.borrow_mut().push_back("shared".to_string());

        let resolution = dependency::Resolution {
            existing_instances: vec![],
            configurable_types: vec!["ollama"],
        };
        let err = ModelCommands::select_provider(&mut ctx, &resolution, None)
            .await
            .unwrap_err();

        // Silently handing back the provider that was already there would
        // attach this model to something that cannot run it.
        assert!(err.to_string().contains("already configured as"), "{err}");
        assert_eq!(
            ctx.config().get_provider("shared").unwrap().provider_type,
            "openai-compatible"
        );
    }

    #[tokio::test]
    async fn select_provider_bails_when_no_provider_type_can_ever_satisfy_the_requirement() {
        let mut ctx = empty_ctx();
        let resolution = dependency::Resolution {
            existing_instances: vec![],
            configurable_types: vec![],
        };

        let err = ModelCommands::select_provider(&mut ctx, &resolution, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("No provider type supports"),
            "{err}"
        );
    }

    fn capture_select_prompts(ctx: &crate::AppContext) -> Vec<String> {
        (&*(ctx.ui) as &dyn std::any::Any)
            .downcast_ref::<CaptureUi>()
            .unwrap()
            .select_prompts
            .borrow()
            .iter()
            .map(|(prompt, _, _)| prompt.clone())
            .collect()
    }

    // -- recommend for a chosen hardware profile ------------------------------

    fn catalog_hardware(catalog_id: &str, memory_gb: f64) -> HardwareProfile {
        crate::config::HardwareConfig::catalog("test", catalog_id, memory_gb)
            .profile()
            .unwrap()
    }

    fn row_ids(rows: &[Vec<String>]) -> Vec<String> {
        rows.iter().map(|r| r[0].clone()).collect()
    }

    #[test]
    fn a_model_fits_a_large_hardware_profile_and_not_a_small_one() {
        let ui = CaptureUi::default();
        let rows = |hardware: &HardwareProfile| {
            row_ids(&ModelCommands::recommend_rows(
                None,
                None,
                &[],
                false,
                &ui,
                hardware,
            ))
        };

        let spark = rows(&catalog_hardware("dgx-spark", 128.0));
        let small_card = rows(&catalog_hardware("nvidia-rtx-4060-ti", 8.0));

        assert!(spark.contains(&"granite-4.2-30b".to_string()));
        assert!(!small_card.contains(&"granite-4.2-30b".to_string()));
    }

    #[test]
    fn the_default_gives_the_rows_recommend_gave_before() {
        let ctx = empty_ctx();
        let hardware = generous_hardware_profile();

        ModelCommands::recommend(&ctx, None, &all_providers(), false, "local", &hardware).unwrap();

        // Rows of equal size come out of the registry in no fixed order.
        let mut before = ModelCommands::recommend_rows(None, None, &[], false, &*ctx.ui, &hardware);
        before.sort();
        let tables = tables!(ctx);
        let (title, _, rows) = tables
            .iter()
            .find(|(title, _, _)| title.starts_with("Recommended Models"))
            .unwrap();
        let mut rows = rows.clone();
        rows.sort();
        assert_eq!(rows, before);
        assert_eq!(
            title,
            &format!(
                "Recommended Models for hardware 'local' ({} models)",
                before.len()
            )
        );
    }

    #[test]
    fn a_hosted_variant_is_listed_with_fit_not_available() {
        // Too small for any local variant of a model with an OpenRouter
        // variant, which states no size, so fit cannot be estimated.
        let hosted_id = hosted_model_id();
        let tiny =
            HardwareProfile::with_memory(crate::utils::hardware::Memory::System { ram_gb: 0.5 });
        let ctx = empty_ctx();

        ModelCommands::recommend(&ctx, None, &all_providers(), false, "local", &tiny).unwrap();

        let tables = tables!(ctx);
        let (title, headers, rows) = tables
            .iter()
            .find(|(title, _, _)| title.starts_with("Fit not available"))
            .expect("a fit-not-available table");
        let noun = if rows.len() == 1 { "model" } else { "models" };
        assert_eq!(title, &format!("Fit not available ({} {noun})", rows.len()));
        assert_eq!(headers, &["ID", "SIZE", "VARIANT", "TYPE", "FIT"]);
        let hosted = rows.iter().find(|r| r[0] == hosted_id).unwrap();
        assert_eq!(hosted[2], "OpenRouter");
        assert_eq!(
            hosted[4],
            "fit not available: hosted provider doesn't specify size"
        );
        // Printed after the main table.
        assert!(tables.last().unwrap().0.starts_with("Fit not available"));
    }

    #[test]
    fn hosted_format_is_true_only_when_every_provider_type_for_it_is_hosted() {
        assert!(hosted_format("OpenRouter"));
        // openai-compatible is hosted, but ollama and llama-cpp run GGUF here.
        assert!(!hosted_format("GGUF"));
        assert!(!hosted_format("Ollama"));
        assert!(!hosted_format("no-such-format"));
    }

    #[test]
    fn a_model_with_a_fitting_row_is_not_also_listed_as_unavailable() {
        let ui = CaptureUi::default();
        let hardware = generous_hardware_profile();
        let fit = ModelCommands::recommend_rows(None, None, &[], false, &ui, &hardware);

        let unavailable = ModelCommands::fit_unavailable_rows(None, None, &fit);

        assert!(!row_ids(&unavailable).contains(&hosted_model_id()));
    }

    /// A model with an OpenRouter variant as well as local ones. It is looked
    /// up, since catalog updates change which models have one.
    fn hosted_model_id() -> String {
        MODEL_REGISTRY
            .entries()
            .iter()
            .filter(|(_, m)| {
                m.variants.iter().any(|v| v.format == "OpenRouter")
                    && m.variants.iter().any(|v| v.size_gb.is_some())
            })
            .map(|(id, _)| id.to_string())
            .min()
            .expect("a model with an OpenRouter variant and a local one")
    }

    fn ctx_with_ollama() -> crate::AppContext {
        crate::AppContext::new(
            config_with_provider("ollama", "ollama", serde_json::json!({})),
            Arc::new(CaptureUi::default()),
        )
    }

    #[test]
    fn providers_column_names_the_providers_on_local() {
        let ctx = ctx_with_ollama();

        ModelCommands::recommend(
            &ctx,
            None,
            &[],
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();

        let tables = tables!(ctx);
        let (title, _, rows) = &tables[0];
        assert!(title.starts_with("Recommended Models for hardware 'local'"));
        assert!(rows.iter().any(|r| r[5] == "ollama"));
    }

    #[test]
    fn the_providers_column_names_the_providers_on_hosts_with_the_profile() {
        let mut config = config_with_provider("ollama", "ollama", serde_json::json!({}));
        config.hardware.insert(
            "spark".to_string(),
            crate::config::HardwareConfig::catalog("spark", "dgx-spark", 128.0),
        );
        config.hosts.insert(
            "pgx".to_string(),
            crate::config::HostConfig {
                host_id: "pgx".to_string(),
                address: "pgx.lan".to_string(),
                hardware: vec!["spark".to_string()],
            },
        );
        config.providers.insert(
            "llama-cpp-pgx".to_string(),
            crate::config::ProviderConfig {
                host: Some(crate::config::host::HostLink::Host("pgx".to_string())),
                provider_id: "llama-cpp-pgx".to_string(),
                provider_type: "llama-cpp".to_string(),
                config: serde_json::json!({}),
            },
        );
        let ctx = ctx_with_config(config);
        let spark = ctx.hardware_profile("spark").unwrap();

        ModelCommands::recommend(&ctx, None, &[], false, "spark", &spark).unwrap();

        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|r| r[5] == "llama-cpp-pgx"), "{rows:?}");
    }

    /// The ids and FIT cells of the first table.
    fn fits(ctx: &crate::AppContext) -> Vec<(String, String)> {
        let tables = tables!(ctx);
        tables[0]
            .2
            .iter()
            .map(|r| (r[0].clone(), r[4].clone()))
            .collect()
    }

    #[test]
    fn recommend_on_local_two_devices() {
        let _home = crate::config::TestConfigHome::new();
        let card = || {
            HardwareProfile::with_memory(crate::utils::hardware::Memory::Discrete {
                vram_gb: 24.0,
                ram_gb: Some(64.0),
            })
        };
        let config = config_with_provider("ollama", "ollama", serde_json::json!({}));
        let mut ctx = ctx_with_config(config);
        ctx.set_other_gpus(vec![card()]);
        ctx.ensure_local_host(card).unwrap();

        ModelCommands::recommend_on_host(&ctx, None, false, "local").unwrap();
        let two = fits(&ctx);
        let one_card = ctx.hardware_profile("local").unwrap();
        let ctx_one = {
            let config = config_with_provider("ollama", "ollama", serde_json::json!({}));
            ctx_with_config(config)
        };
        ModelCommands::recommend(&ctx_one, None, &[], false, "local", &one_card).unwrap();
        let one = fits(&ctx_one);

        assert!(
            two.iter()
                .all(|(_, fit)| fit.ends_with(" on local (2 × 24 GB)")),
            "{two:?}"
        );
        let fitting = |rows: &[(String, String)]| -> std::collections::HashSet<String> {
            rows.iter()
                .filter(|(_, fit)| fit.starts_with("Full"))
                .map(|(id, _)| id.clone())
                .collect()
        };
        assert!(
            fitting(&two).is_superset(&fitting(&one)) && fitting(&two).len() > fitting(&one).len(),
            "a model that needs more than one card fits on both"
        );
    }

    #[test]
    fn recommend_on_a_host_estimates_each_provider_on_the_devices_it_uses() {
        let mut config = config_with_provider("llama-cpp-box", "llama-cpp", serde_json::json!({}));
        config.hardware.insert(
            "card".to_string(),
            crate::config::HardwareConfig::catalog("card", "nvidia-rtx-4090", 24.0),
        );
        config.hosts.insert(
            "box".to_string(),
            crate::config::HostConfig {
                host_id: "box".to_string(),
                address: "box.lan".to_string(),
                hardware: vec!["card".to_string(), "card".to_string()],
            },
        );
        for (id, provider_config) in [
            ("llama-cpp-box", serde_json::json!({})),
            (
                "openai-box",
                serde_json::json!({ "base_url": "http://box.lan:8000/v1" }),
            ),
            (
                "vllm-box",
                serde_json::json!({ "base_url": "http://box.lan:8001/v1", "splits_across_devices": true }),
            ),
        ] {
            let provider_type = if id == "llama-cpp-box" {
                "llama-cpp"
            } else {
                "openai-compatible"
            };
            config.providers.insert(
                id.to_string(),
                crate::config::ProviderConfig {
                    host: Some(crate::config::host::HostLink::Host("box".to_string())),
                    provider_id: id.to_string(),
                    provider_type: provider_type.to_string(),
                    config: provider_config,
                },
            );
        }
        let ctx = ctx_with_config(config);

        ModelCommands::recommend_on_host(&ctx, None, false, "box").unwrap();

        let tables = tables!(ctx);
        let (title, _, rows) = &tables[0];
        assert!(
            title.starts_with("Recommended Models for host 'box'"),
            "{title}"
        );
        let fit_for = |provider: &str| -> Vec<String> {
            rows.iter()
                .filter(|r| r[5].split(", ").any(|p| p == provider))
                .map(|r| r[4].clone())
                .collect()
        };
        for (provider, label) in [
            ("llama-cpp-box", " on box (2 × 24 GB)"),
            ("vllm-box", " on box (2 × 24 GB)"),
            ("openai-box", " on box (24 GB)"),
        ] {
            let fits = fit_for(provider);
            assert!(!fits.is_empty(), "{provider}: {rows:?}");
            assert!(
                fits.iter().all(|f| f.ends_with(label)),
                "{provider}: {fits:?}"
            );
        }
    }

    #[test]
    fn recommend_on_a_host_with_unknown_hardware_or_none_configured() {
        let mut config = Config::default();
        config.hosts.insert(
            "lab".to_string(),
            crate::config::HostConfig {
                host_id: "lab".to_string(),
                address: "lab.lan".to_string(),
                hardware: Vec::new(),
            },
        );
        let ctx = ctx_with_config(config);

        ModelCommands::recommend_on_host(&ctx, None, false, "lab").unwrap();
        let err = ModelCommands::recommend_on_host(&ctx, None, false, "nope").unwrap_err();

        assert!(tables!(ctx).is_empty());
        assert!(
            infos!(ctx)[0].contains("fit not available: the hardware of host 'lab' is not known"),
            "{:?}",
            infos!(ctx)
        );
        assert_eq!(
            err.to_string(),
            "host 'nope' is not configured; configured: lab"
        );
    }

    #[test]
    fn variants_are_chosen_from_the_providers_on_the_hardware() {
        let mut config = config_with_provider("llama-cpp", "llama-cpp", serde_json::json!({}));
        config.providers.insert(
            "far-ollama".to_string(),
            crate::config::ProviderConfig {
                host: Some(crate::config::host::HostLink::Host("spark".to_string())),
                provider_id: "far-ollama".to_string(),
                provider_type: "ollama".to_string(),
                config: serde_json::json!({}),
            },
        );
        let ctx = ctx_with_config(config);

        ModelCommands::recommend(
            &ctx,
            None,
            &[],
            false,
            "local",
            &generous_hardware_profile(),
        )
        .unwrap();

        let tables = tables!(ctx);
        let (_, _, rows) = &tables[0];
        assert!(!rows.is_empty());
        assert!(
            rows.iter().all(|r| r[5] == "llama-cpp"),
            "every row should be one llama-cpp on this machine can run: {rows:?}"
        );
    }

    #[test]
    fn providers_column_says_none_linked_for_another_profile() {
        let ctx = ctx_with_ollama();

        ModelCommands::recommend(
            &ctx,
            None,
            &[],
            false,
            "spark",
            &generous_hardware_profile(),
        )
        .unwrap();

        let tables = tables!(ctx);
        let (title, _, rows) = &tables[0];
        assert!(title.starts_with("Recommended Models for hardware 'spark'"));
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|r| r[5] == "none linked"));
    }
}
