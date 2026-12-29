use anyhow::Context;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crate::manifests::{
    self, COMBINED_RUNTIME_ID, LLAMA_RUNTIME_ID, ManifestArtifact, ModelManifest,
    WHISPER_RUNTIME_ID, discovery_repos, discovery_source,
};
use crate::observability;
use crate::profiles::{Profile, RuntimeImageSource};
use crate::request_execution;
use crate::state::{
    InstallRecord, InstallSample, RuntimeUpdateCheck as CachedRuntimeUpdateCheck, SharedState,
};
use aileron_varlink::aileron_Models::{
    Call_AssignUseCase, Call_CancelInstall, Call_CheckModelUpdate,
    Call_CountInstalledRuntimeImages, Call_DeleteProfile, Call_ExportManifest,
    Call_InstallManifest, Call_InstallUrlProfile, Call_List, Call_ListCatalog, Call_ListInstalls,
    Call_ListLocalRuntimeImages, Call_ListRuntimeImages, Call_ListRuntimeManifests,
    Call_PruneUnusedRuntimeImages, Call_RemoveRuntimeImage, Call_UnassignUseCase, Call_UpdateModel,
    Call_UpdateRuntimeImage, CatalogProfileInfo, FitScoreComponents, InstallProgress,
    InstallStatus, LocalRuntimeImage, OciRuntimeImage, ProfileInfo, RuntimeDependency,
    RuntimeImage, RuntimeImageCleanupError, RuntimeManifestInfo, UseCaseConflict, UseCaseFitScore,
    VarlinkInterface,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod activation;
use activation::replace_runtime_rootfs;
pub(crate) use activation::{activation_journal, recover_runtime_activations};
mod blob_cache;
mod model_cleanup;
mod runtime_cleanup;
use runtime_cleanup::remove_runtime_tree;

static RUNTIME_REMOVAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn io_err(_msg: impl std::fmt::Display) -> varlink::Error {
    varlink::Error::from(varlink::ErrorKind::Io(std::io::ErrorKind::Other))
}

pub struct ModelsHandler {
    state: SharedState,
    rt: tokio::runtime::Handle,
}

impl ModelsHandler {
    pub fn new(state: SharedState, rt: tokio::runtime::Handle) -> Self {
        Self { state, rt }
    }
}

impl VarlinkInterface for ModelsHandler {
    fn preview_profile_removal(
        &self,
        call: &mut dyn aileron_varlink::aileron_Models::Call_PreviewProfileRemoval,
        profile_ids: Vec<String>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let _cleanup = model_cleanup::MODEL_CLEANUP.lock().await;
            let guard = self.state.0.lock().await;
            let mut eligible = Vec::new();
            let mut selected = Vec::new();
            let mut kept = Vec::new();
            for profile in guard.profiles.all() {
                let id = &profile.profile_id;
                let available = profile.source != "system"
                    && !guard.installing_profiles.contains_key(id)
                    && !guard
                        .sessions
                        .values()
                        .any(|session| session.profile_id == *id)
                    && !profile_assigned(&guard, id);
                if available {
                    eligible.push(id.clone());
                }
                if available && profile_ids.contains(id) {
                    selected.push(profile.artifact_path.clone());
                    if let Some(system) = guard.profiles.system_profile(id) {
                        kept.push(system.artifact_path.clone());
                    }
                } else {
                    kept.push(profile.artifact_path.clone());
                }
            }
            kept.extend(
                guard
                    .installing_profiles
                    .values()
                    .flat_map(|i| i.artifact_paths.iter().cloned()),
            );
            drop(guard);
            eligible.sort();
            let bytes = if selected.is_empty() {
                0
            } else {
                tokio::task::spawn_blocking(move || model_cleanup::estimate(kept, selected))
                    .await
                    .map_err(io_err)?
                    .map_err(io_err)?
            };
            call.reply(eligible, bytes)
        })
    }

    fn list(&self, call: &mut dyn Call_List) -> varlink::Result<()> {
        self.rt.block_on(async {
            let updates = model_update_catalog().ok();
            let (user_store, system_store) = {
                let pool = self.state.2.lock().await;
                (pool.oci_store.clone(), pool.system_oci_store.clone())
            };
            let guard = self.state.0.lock().await;
            let mut assignments = HashMap::<String, Vec<String>>::new();
            for &use_case in manifests::SUPPORTED_USE_CASES {
                if let Some(profile_id) =
                    super::inference::assigned_profile_id_for_use_case(&guard, use_case)
                {
                    assignments
                        .entry(profile_id)
                        .or_default()
                        .push(use_case.into());
                }
            }
            let profiles: Vec<ProfileInfo> = guard
                .profiles
                .all()
                .map(|profile| {
                    let mut assigned_use_cases =
                        assignments.remove(&profile.profile_id).unwrap_or_default();
                    assigned_use_cases.sort();
                    let runtime_images = if profile.runtime_images.is_empty() {
                        guard.runtimes.images_for(&profile.runtime_id)
                    } else {
                        profile.runtime_images.clone()
                    };
                    let candidates = guard
                        .runtimes
                        .local_candidates_for_profile(profile, guard.variant);
                    let installed: Vec<String> = candidates
                        .iter()
                        .filter(|candidate| {
                            crate::container::runtime_image_installed(
                                &user_store,
                                &system_store,
                                &candidate.image_ref,
                            )
                        })
                        .map(|candidate| candidate.variant.as_tag().to_owned())
                        .collect();
                    ProfileInfo {
                        runtime_missing: (!candidates.is_empty()).then_some(installed.is_empty()),
                        installed_candidate_variants: Some(installed),
                        can_recover_source: Some(updates.as_ref().is_some_and(|catalog| {
                            !recovery_sources(profile, &catalog.ids, &catalog.runtimes).is_empty()
                        })),
                        can_check_updates: Some(updates.as_ref().is_some_and(|catalog| {
                            catalog.compatible_pin(profile).is_some()
                                || discovery_source(profile, &catalog.ids, &catalog.runtimes)
                                    .is_ok()
                        })),
                        profile_id: profile.profile_id.clone(),
                        model_id: profile.model_id.clone(),
                        runtime_id: profile.runtime_id.clone(),
                        artifact_path: profile.artifact_path.display().to_string(),
                        runtime_images: runtime_images
                            .iter()
                            .map(|image| RuntimeImage {
                                variant: image.variant.clone(),
                                image_ref: image.image_ref.clone(),
                            })
                            .collect(),
                        use_cases: profile
                            .use_cases
                            .iter()
                            .filter(|task| profile_can_handle_use_case(profile, task))
                            .cloned()
                            .collect(),
                        specializations: Some(profile.specializations.clone()),
                        assigned_use_cases,
                        size_bytes: stored_size_bytes(&profile.artifact_path),
                        installed_at: profile.installed_at.clone(),
                        source: profile.source.clone(),
                    }
                })
                .collect();

            call.reply(profiles)
        })
    }

    fn refresh_runtime_updates(
        &self,
        call: &mut dyn aileron_varlink::aileron_Models::Call_RefreshRuntimeUpdates,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let (_, store) = runtime_image_snapshot(&self.state).await;
            let images = stored_aileron_runtime_images(&store).map_err(io_err)?;
            self.state
                .0
                .lock()
                .await
                .runtime_update_checks
                .retain(|_, check| check.claim.is_some());
            schedule_runtime_update_checks(&self.state, &images).await;
            call.reply()
        })
    }

    fn recover_model_source(
        &self,
        call: &mut dyn aileron_varlink::aileron_Models::Call_RecoverModelSource,
        profile_id: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match recover_model_source(&self.state, &profile_id).await {
                Ok(recovered) => call.reply(recovered),
                Err(error) => call.reply_install_failed(profile_id, error.to_string()),
            }
        })
    }

    fn check_model_update(
        &self,
        call: &mut dyn Call_CheckModelUpdate,
        profile_id: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            if self
                .state
                .0
                .lock()
                .await
                .installing_profiles
                .contains_key(&profile_id)
            {
                return call.reply_install_failed(
                    profile_id,
                    "An installation is already in progress.".into(),
                );
            }
            match resolve_model_update(&self.state, &profile_id).await {
                Ok(Some(update)) => call.reply(Some(update.revision), update.size_bytes),
                Ok(None) => call.reply(None, 0),
                Err(error) => call.reply_install_failed(profile_id, error.to_string()),
            }
        })
    }

    fn update_model(
        &self,
        call: &mut dyn Call_UpdateModel,
        profile_id: String,
        revision: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let result = install_resolved_profile(&self.state, &profile_id, async {
                let update = resolve_model_update(&self.state, &profile_id)
                    .await?
                    .context("The model is already up to date.")?;
                anyhow::ensure!(
                    update.revision == revision,
                    "The model changed. Check for updates again."
                );
                Ok((update.manifest, update.origin))
            })
            .await;
            match result {
                Ok(_) => call.reply(),
                Err(error) => call.reply_install_failed(profile_id, error.to_string()),
            }
        })
    }

    fn export_manifest(
        &self,
        call: &mut dyn Call_ExportManifest,
        profile_id: String,
    ) -> varlink::Result<()> {
        let result = self.rt.block_on(async {
            let UpdateCatalog {
                runtimes,
                ids: pinned,
                ..
            } = model_update_catalog().context("Cannot load model catalog")?;
            anyhow::ensure!(!pinned.contains(&profile_id), "Profile is already pinned");
            export_discovered_manifest(&profile_id, &runtimes, fetch_hf_model_info).await
        });
        match result {
            Ok(json) => call.reply(json),
            Err(error) => call.reply_install_failed(profile_id, error.to_string()),
        }
    }

    fn install_manifest(
        &self,
        call: &mut dyn Call_InstallManifest,
        profile_id: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let result = match crate::manifests::find_model_manifest(&profile_id) {
                Ok(Some(manifest)) => install_manifest_data(&self.state, manifest).await,
                Ok(None) => install_generated_llmfit_manifest(&self.state, &profile_id).await,
                Err(e) => Err(e),
            };
            let (auto_assigned, conflicts) = match result {
                Ok(result) => result,
                Err(e) => return call.reply_install_failed(profile_id, e.to_string()),
            };

            call.reply(
                InstallProgress {
                    profile_id,
                    bytes_pulled: 0,
                    total_bytes: 0,
                    done: true,
                },
                auto_assigned,
                conflicts,
            )
        })
    }

    fn list_runtime_manifests(
        &self,
        call: &mut dyn Call_ListRuntimeManifests,
    ) -> varlink::Result<()> {
        let runtimes = self.rt.block_on(async {
            let guard = self.state.0.lock().await;
            guard
                .runtimes
                .all()
                .into_iter()
                .map(|runtime| RuntimeManifestInfo {
                    runtime_id: runtime.runtime_id,
                    variants: runtime.variants,
                })
                .collect()
        });
        call.reply(runtimes)
    }

    fn list_runtime_images(&self, call: &mut dyn Call_ListRuntimeImages) -> varlink::Result<()> {
        let images = self
            .rt
            .block_on(async { list_runtime_images_for_state(&self.state).await });
        match images {
            Ok((images, cache_bytes)) => call.reply(images, Some(cache_bytes)),
            Err(e) => Err(io_err(e)),
        }
    }

    fn list_local_runtime_images(
        &self,
        call: &mut dyn Call_ListLocalRuntimeImages,
    ) -> varlink::Result<()> {
        let (user, system) = self.rt.block_on(async {
            let pool = self.state.2.lock().await;
            (pool.oci_store.clone(), pool.system_oci_store.clone())
        });
        let catalog = self
            .rt
            .block_on(async { self.state.0.lock().await.runtimes.clone() });
        call.reply(local_runtime_images(&user, &system, &catalog).map_err(io_err)?)
    }

    fn count_installed_runtime_images(
        &self,
        call: &mut dyn Call_CountInstalledRuntimeImages,
    ) -> varlink::Result<()> {
        let (user, system) = self.rt.block_on(async {
            let pool = self.state.2.lock().await;
            (pool.oci_store.clone(), pool.system_oci_store.clone())
        });
        call.reply(count_installed_runtime_images(&user, &system).map_err(io_err)?)
    }

    fn remove_runtime_image(
        &self,
        call: &mut dyn Call_RemoveRuntimeImage,
        image_id: String,
        confirm_fallback: Option<bool>,
        confirm_impact: Option<Vec<RuntimeDependency>>,
    ) -> varlink::Result<()> {
        let result = self.rt.block_on(async {
            let _removal = RUNTIME_REMOVAL.lock().await;
            let store = oci_store_for_state(&self.state).await;
            let image = stored_aileron_runtime_images(&store)?
                .into_iter()
                .find(|i| i.image_id == image_id || i.image_ref == image_id)
                .context("Aileron runtime image not found")?;
            let mode = if let Some(impact) = confirm_impact {
                RemovalMode::ConfirmedProfiles(impact)
            } else if confirm_fallback == Some(true) {
                RemovalMode::ConfirmedFallback
            } else {
                RemovalMode::UnusedOnly
            };
            remove_aileron_runtime_image(&self.state, &store, &image, mode).await?;
            blob_cache::prune(&store)
        });
        match result {
            Ok(()) => call.reply(),
            Err(e) => call.reply_runtime_image_removal_failed(image_id, e.to_string()),
        }
    }

    fn reinstall_runtime(
        &self,
        call: &mut dyn aileron_varlink::aileron_Models::Call_ReinstallRuntime,
        profile_id: String,
    ) -> varlink::Result<()> {
        let result: anyhow::Result<()> = self.rt.block_on(async {
            let refs = {
                let pool = self.state.2.lock().await;
                let guard = self.state.0.lock().await;
                let profile = guard
                    .profiles
                    .get(&profile_id)
                    .context("Profile not found")?;
                let local = guard
                    .runtimes
                    .local_candidates_for_profile(profile, guard.variant);
                if crate::container::first_installed_candidate(
                    &local,
                    &pool.oci_store,
                    &pool.system_oci_store,
                )
                .is_some()
                {
                    return Ok(());
                }
                let candidates = if profile.runtime_image_source == RuntimeImageSource::Recorded {
                    local
                } else {
                    guard
                        .runtimes
                        .candidates_for_profile(profile, guard.variant)
                };
                anyhow::ensure!(
                    !candidates.is_empty(),
                    "No compatible runtime for this profile"
                );
                candidates
                    .into_iter()
                    .map(|c| c.image_ref)
                    .collect::<Vec<_>>()
            };
            pull_runtime_image_candidates(&self.state, &refs, None).await?;
            let pool = self.state.2.lock().await;
            let guard = self.state.0.lock().await;
            let profile = guard
                .profiles
                .get(&profile_id)
                .context("Profile not found")?;
            let candidates = guard
                .runtimes
                .local_candidates_for_profile(profile, guard.variant);
            anyhow::ensure!(
                crate::container::first_installed_candidate(
                    &candidates,
                    &pool.oci_store,
                    &pool.system_oci_store,
                )
                .is_some(),
                "No installed runtime for this profile"
            );
            Ok(())
        });
        match result {
            Ok(()) => call.reply(),
            Err(error) => call.reply_install_failed(profile_id, error.to_string()),
        }
    }

    fn update_runtime_image(
        &self,
        call: &mut dyn Call_UpdateRuntimeImage,
        image_ref: String,
    ) -> varlink::Result<()> {
        let result = self
            .rt
            .block_on(async { start_runtime_image_update(&self.state, &image_ref).await });
        match result {
            Ok(()) => call.reply(),
            Err(e) => Err(io_err(e)),
        }
    }

    fn prune_unused_models(
        &self,
        call: &mut dyn aileron_varlink::aileron_Models::Call_PruneUnusedModels,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let removed = model_cleanup::prune(&self.state, None)
                .await
                .map_err(io_err)?;
            call.reply(removed)
        })
    }

    fn prune_unused_runtime_images(
        &self,
        call: &mut dyn Call_PruneUnusedRuntimeImages,
    ) -> varlink::Result<()> {
        let result = self.rt.block_on(async {
            let _removal = RUNTIME_REMOVAL.lock().await;
            let (usage, store) = runtime_image_snapshot(&self.state).await;
            let images = stored_aileron_runtime_images(&store)?;
            let mut removed = Vec::new();
            let mut errors = Vec::new();
            for image in images.into_iter().filter(|image| {
                image.source == "user" && usage.classify(image).kind == UsageKind::Unused
            }) {
                match remove_aileron_runtime_image(
                    &self.state,
                    &store,
                    &image,
                    RemovalMode::UnusedOnly,
                )
                .await
                {
                    Ok(()) => removed.push(image.image_ref),
                    Err(e) => errors.push(RuntimeImageCleanupError {
                        image_ref: image.image_ref,
                        reason: e.to_string(),
                    }),
                }
            }
            blob_cache::prune(&store)?;
            Ok::<_, anyhow::Error>((removed, errors))
        });
        match result {
            Ok((removed, errors)) => call.reply(removed, errors),
            Err(e) => Err(io_err(e)),
        }
    }

    fn list_installs(&self, call: &mut dyn Call_ListInstalls) -> varlink::Result<()> {
        let installs = self.rt.block_on(async {
            let guard = self.state.0.lock().await;
            guard
                .installing_profiles
                .iter()
                .chain(
                    guard
                        .recent_installs
                        .iter()
                        .map(|(profile_id, install)| (profile_id, install)),
                )
                .chain(guard.runtime_downloads.iter())
                .chain(
                    guard
                        .recent_runtime_downloads
                        .iter()
                        .map(|(image_ref, install)| (image_ref, install)),
                )
                .map(|(profile_id, install)| {
                    let bytes_per_second = install_bytes_per_second(install);
                    InstallStatus {
                        profile_id: profile_id.clone(),
                        bytes_pulled: install.bytes_pulled as i64,
                        total_bytes: install.total_bytes as i64,
                        bytes_per_second: bytes_per_second as i64,
                        eta_seconds: install_eta_seconds(install, bytes_per_second),
                        status: install.status.clone(),
                        cancel_requested: install.cancel_requested,
                    }
                })
                .collect()
        });
        call.reply(installs)
    }

    fn cancel_install(
        &self,
        call: &mut dyn Call_CancelInstall,
        profile_id: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let mut guard = self.state.0.lock().await;
            request_cancel_install(&mut guard, &profile_id);
            call.reply()
        })
    }

    fn list_catalog(&self, call: &mut dyn Call_ListCatalog) -> varlink::Result<()> {
        let (variant, runtimes, config, installed, installing_profiles) = self.rt.block_on(async {
            let guard = self.state.0.lock().await;
            (
                guard.variant,
                guard.runtimes.clone(),
                guard.config.clone(),
                guard
                    .profiles
                    .all()
                    .cloned()
                    .map(|p| (p.profile_id.clone(), p))
                    .collect::<HashMap<_, _>>(),
                guard
                    .installing_profiles
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        });
        let llmfit_system = crate::llmfit_metadata::detect_system(&config.container_memory);
        let dirs = manifests::manifest_dirs();
        let catalog =
            manifests::RuntimeManifestStore::load_from_dirs(dirs.clone()).map_err(io_err)?;
        let mut profiles =
            manifests::list_catalog_profiles_in_dirs(dirs, &installed, &catalog).map_err(io_err)?;
        for profile in &mut profiles {
            let Some(saved) = installed.get(&profile.profile_id) else {
                continue;
            };
            profile.model_id.clone_from(&saved.model_id);
            if !saved.llmfit_model_id.is_empty()
                || profile
                    .gguf
                    .as_ref()
                    .is_some_and(|d| !saved.matches_model_digest(d))
            {
                profile.llmfit_model_id.clone_from(&saved.llmfit_model_id);
            }
            profile.runtime_id.clone_from(&saved.runtime_id);
            profile.runtime_options.clone_from(&saved.runtime_options);
            profile.runtime_images.clone_from(&saved.runtime_images);
            profile.use_cases.clone_from(&saved.use_cases);
            profile.specializations.clone_from(&saved.specializations);
            if let Some(bytes) = saved.gguf_bytes() {
                let download = profile.gguf.get_or_insert_with(Default::default);
                download.quant = saved.installed_quant(Some(download));
                download.bytes = Some(bytes);
            }
        }
        let loaded_fits = self
            .rt
            .block_on(async { self.state.2.lock().await.loaded_fits() });
        let select_variant = |profile: &manifests::CatalogProfileInfo| {
            if let Some(loaded) = loaded_fits.get(&profile.profile_id) {
                Some(loaded.variant)
            } else if let Some(saved) = installed.get(&profile.profile_id) {
                let candidates = runtimes.local_candidates_for_profile(saved, variant);
                crate::container::installed_runtime_variant(&candidates, &config)
            } else {
                catalog
                    .candidates_for_images(&profile.runtime_id, &profile.runtime_images, variant)
                    .first()
                    .map(|candidate| candidate.variant)
            }
        };
        let resolved_downloads: Vec<_> = profiles
            .iter()
            .filter(|p| {
                catalog_profile_is_compatible(p)
                    && select_variant(p).is_some()
                    && p.gguf
                        .as_ref()
                        .is_some_and(|d| d.bytes.is_some() && d.quant.is_some())
            })
            .cloned()
            .collect();
        let profiles = profiles
            .into_iter()
            .filter(catalog_profile_is_compatible)
            .map(|profile| {
                let metadata = if profile.llmfit_model_id.is_empty() {
                    None
                } else {
                    crate::llmfit_metadata::find(&profile.llmfit_model_id)
                };
                let runtime_variant = select_variant(&profile);
                let cpu_speech = runtime_variant == Some(crate::hardware::Variant::Cpu)
                    && !profile.use_cases.is_empty()
                    && profile
                        .use_cases
                        .iter()
                        .all(|task| task.starts_with("speech."));
                let runtime = catalog_runtime_metadata(metadata, &llmfit_system, cpu_speech);
                let download = profile.gguf.as_ref().filter(|_| {
                    crate::container::runtime_supports_llama_runtime_options(&profile.runtime_id)
                });
                let loaded = download.and_then(|_| loaded_fits.get(&profile.profile_id));
                let artifact = metadata.zip(download).zip(runtime_variant).and_then(
                    |((model, download), variant)| {
                        let fit = if let Some(loaded) = loaded {
                            loaded.estimate.clone()?
                        } else {
                            crate::llmfit_metadata::ArtifactFit::estimate(
                                model,
                                download,
                                &llmfit_system,
                                variant,
                                &profile.runtime_options,
                            )?
                        };
                        Some((fit, download))
                    },
                );
                let adjust = |mut fit: llmfit_core::ModelFit| {
                    if let Some((artifact, download)) = &artifact {
                        artifact.apply(&mut fit, download);
                    }
                    fit
                };
                let missing_runtime = runtime_variant.is_none();
                let unknown_budget = download.is_some()
                    && metadata.is_some()
                    && artifact.is_none()
                    && !missing_runtime;
                let fit_metadata = metadata.filter(|_| !missing_runtime && !unknown_budget);
                let mut fit_analysis = runtime.fit.filter(|_| fit_metadata.is_some()).map(adjust);
                if let Some(fit) = &mut fit_analysis
                    && matches!(
                        fit.fit_level,
                        llmfit_core::FitLevel::TooTight | llmfit_core::FitLevel::Marginal
                    )
                    && let Some(alternative) = smaller_download(&profile, &resolved_downloads)
                {
                    fit.notes
                        .push(format!("Smaller download: {}.", alternative.profile_id));
                }
                let tier = profile.tier;
                let min_ram_gb = metadata
                    .map(|model| model.min_ram_gb)
                    .filter(|gb| *gb > 0.0)
                    .unwrap_or(profile.min_ram_gb);
                let recommended_ram_gb = metadata
                    .map(|model| model.recommended_ram_gb)
                    .filter(|gb| *gb > 0.0)
                    .unwrap_or(min_ram_gb);
                let has_fit_metadata = metadata.is_some() || min_ram_gb > 0.0;
                let memory_gb = llmfit_system.available_ram_gb;
                let has_enough_memory = memory_gb >= min_ram_gb;
                let has_recommended_memory = memory_gb >= recommended_ram_gb;
                let fit_level = if loaded.is_some()
                    && fit_analysis
                        .as_ref()
                        .is_none_or(|fit| fit.fit_level == llmfit_core::FitLevel::TooTight)
                {
                    "fits_minimum"
                } else if missing_runtime || unknown_budget {
                    "unknown"
                } else {
                    catalog_fit_level_for_profile(
                        cpu_speech,
                        fit_analysis.as_ref(),
                        has_enough_memory,
                        has_recommended_memory,
                        has_fit_metadata,
                        metadata.is_some(),
                    )
                };
                let recommended = fit_level == "recommended";
                let installing = installing_profiles.contains(&profile.profile_id);
                let use_case_fit_scores = fit_analysis
                    .as_ref()
                    .map(|fit| {
                        use_case_fit_scores(
                            fit,
                            &profile.use_cases,
                            artifact
                                .as_ref()
                                .is_some_and(|(fit, _)| fit.estimated_tps.is_none()),
                        )
                    })
                    .unwrap_or_default();
                let fit_score = use_case_fit_scores
                    .iter()
                    .map(|fit| fit.score)
                    .reduce(f64::max)
                    .unwrap_or_else(|| {
                        metadata
                            .and_then(|_| fit_analysis.as_ref().map(|fit| fit.score))
                            .unwrap_or(0.0)
                    });
                let manifest_recommendation_reason = || {
                    recommendation_reason(CatalogFit {
                        has_enough_memory,
                        has_recommended_memory,
                        has_fit_metadata,
                        has_llmfit_metadata: metadata.is_some(),
                        tier: &tier,
                        memory_gb,
                        min_ram_gb,
                        recommended_ram_gb,
                        min_vram_gb: runtime.min_vram_gb,
                        variant,
                    })
                };
                let recommendation_reason = if loaded.is_some() {
                    "This model is already loaded.".to_string()
                } else if unknown_budget {
                    "GPU memory is unknown for the selected runtime.".to_string()
                } else if missing_runtime {
                    "No compatible runtime image is available for this profile.".to_string()
                } else if cpu_speech {
                    manifest_recommendation_reason()
                } else {
                    fit_analysis
                        .as_ref()
                        .map_or_else(manifest_recommendation_reason, llmfit_recommendation_reason)
                };
                CatalogProfileInfo {
                    profile_id: profile.profile_id,
                    model_id: profile.model_id,
                    llmfit_model_id: profile.llmfit_model_id,
                    llmfit_provider: metadata.map(|model| model.provider.clone()),
                    parameter_count: metadata.map(|model| model.parameter_count.clone()),
                    quantization: match download {
                        Some(download) => download.quant.clone(),
                        None => profile.quantization_override.or(runtime.quantization),
                    },
                    context_length: metadata.map(|model| i64::from(model.context_length)),
                    release_date: metadata.and_then(|model| model.release_date.clone()),
                    capabilities: metadata.map(llmfit_capability_ids),
                    supported_languages: runtime.languages,
                    spdx_license: Some(
                        metadata
                            .and_then(|model| model.license.clone())
                            .unwrap_or_default(),
                    ),
                    runtime_id: profile.runtime_id,
                    tier: tier.clone(),
                    disk_size_gb: download
                        .and_then(|d| d.bytes)
                        .map_or(profile.disk_size_gb, |bytes| bytes as f64 / 1_073_741_824.0),
                    min_ram_gb,
                    recommended_ram_gb,
                    min_vram_gb: runtime.min_vram_gb.unwrap_or(0.0),
                    fit_score,
                    use_case_fit_scores,
                    fit_level: fit_level.to_string(),
                    run_mode: if download.is_some() {
                        fit_analysis.as_ref().map(llmfit_run_mode_id)
                    } else {
                        runtime.run_mode
                    },
                    inference_runtime: (!cpu_speech)
                        .then(|| fit_analysis.as_ref().map(llmfit_inference_runtime_id))
                        .flatten(),
                    memory_required_gb: fit_analysis
                        .as_ref()
                        .map(|fit| finite_or_zero(fit.memory_required_gb)),
                    memory_available_gb: if cpu_speech || metadata.is_none() && has_fit_metadata {
                        Some(memory_gb)
                    } else {
                        fit_analysis
                            .as_ref()
                            .map(|fit| finite_or_zero(fit.memory_available_gb))
                    },
                    utilization_pct: fit_analysis
                        .as_ref()
                        .map(|fit| finite_or_zero(fit.utilization_pct)),
                    estimated_tps: (!cpu_speech)
                        .then(|| {
                            fit_analysis
                                .as_ref()
                                .map(|fit| finite_or_zero(fit.estimated_tps))
                        })
                        .flatten()
                        .filter(|speed| *speed > 0.0),
                    best_quant: fit_analysis
                        .as_ref()
                        .filter(|_| download.is_none())
                        .map(|fit| fit.best_quant.clone()),
                    effective_context_length: if let Some(loaded) = loaded {
                        loaded.context.map(|ctx| {
                            metadata.map_or(ctx, |model| ctx.min(i64::from(model.context_length)))
                        })
                    } else {
                        fit_analysis
                            .as_ref()
                            .filter(|_| !cpu_speech)
                            .map(|fit| i64::from(fit.usable_context))
                    },
                    fit_notes: (!cpu_speech)
                        .then(|| fit_analysis.as_ref().map(|fit| fit.notes.clone()))
                        .flatten(),
                    score_components: fit_analysis.as_ref().map(llmfit_score_components),
                    recommended,
                    installing,
                    recommendation_reason,
                    use_cases: profile.use_cases,
                    specializations: Some(profile.specializations),
                }
            })
            .collect();
        call.reply(profiles)
    }

    fn install_url_profile(
        &self,
        call: &mut dyn Call_InstallUrlProfile,
        runtime_id: String,
        url: String,
        sha256: String,
        mmproj_url: String,
        mmproj_sha256: String,
        use_cases: Vec<String>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let source_filename = match filename_from_url(&url) {
                Ok(filename) => filename,
                Err(e) => return call.reply_install_failed(url, e.to_string()),
            };
            let filename = match installed_artifact_filename(&runtime_id, source_filename) {
                Ok(filename) => filename,
                Err(e) => return call.reply_install_failed(url, e.to_string()),
            };
            let mut artifacts = vec![ManifestArtifact {
                role: "model".to_string(),
                url,
                filename: filename.clone(),
                sha256: sha256.clone(),
                size_bytes: 0,
            }];
            if !mmproj_url.is_empty() || !mmproj_sha256.is_empty() {
                if mmproj_url.is_empty() || mmproj_sha256.is_empty() {
                    return call.reply_install_failed(
                        filename,
                        "mmproj URL and SHA-256 must be provided together".to_string(),
                    );
                }
                let mmproj_filename = match filename_from_url(&mmproj_url) {
                    Ok(filename) => filename,
                    Err(e) => return call.reply_install_failed(mmproj_url, e.to_string()),
                };
                artifacts.push(ManifestArtifact {
                    role: "mmproj".to_string(),
                    url: mmproj_url,
                    filename: mmproj_filename,
                    sha256: mmproj_sha256,
                    size_bytes: 0,
                });
            }
            let mut runtime_options = HashMap::new();
            if runtime_id == manifests::SYSTEMONE_RUNTIME_ID {
                runtime_options.insert("MODEL_PATH".into(), format!("/model/{filename}"));
            }
            let mut model_id = generated_model_id(&runtime_id, &filename, &sha256);
            if matches!(runtime_id.as_str(), LLAMA_RUNTIME_ID | WHISPER_RUNTIME_ID) {
                runtime_options.insert("MODEL_PATH".to_string(), format!("/model/{filename}"));
                if let Some(projector) = artifacts.get(1) {
                    if projector.filename == filename {
                        return call.reply_install_failed(
                            filename,
                            "model and projector filenames must differ".into(),
                        );
                    }
                    runtime_options.insert(
                        "MMPROJ_PATH".to_string(),
                        format!("/model/{}", projector.filename),
                    );
                }
                let legacy_id = generated_model_id(COMBINED_RUNTIME_ID, &filename, &sha256);
                let state = self.state.0.lock().await;
                if state.profiles.get(&model_id).is_none()
                    && state.profiles.get(&legacy_id).is_some_and(|profile| {
                        profile.runtime_id == COMBINED_RUNTIME_ID
                            || profile.runtime_id == runtime_id
                    })
                {
                    model_id = legacy_id;
                }
            }
            let profile_id = model_id.clone();
            let manifest = ModelManifest {
                profile_id: profile_id.clone(),
                model_id,
                llmfit_model_id: String::new(),
                runtime_id,
                runtime_options,
                tier: String::new(),
                disk_size_gb: 0.0,
                min_ram_gb: 0.0,
                runtime_images: Vec::new(),
                use_cases,
                specializations: Vec::new(),
                artifacts,
            };
            let (auto_assigned, conflicts) =
                match install_manifest_data(&self.state, manifest).await {
                    Ok(result) => result,
                    Err(e) => return call.reply_install_failed(profile_id, e.to_string()),
                };

            call.reply(
                InstallProgress {
                    profile_id,
                    bytes_pulled: 0,
                    total_bytes: 0,
                    done: true,
                },
                auto_assigned,
                conflicts,
            )
        })
    }

    fn delete_profile(
        &self,
        call: &mut dyn Call_DeleteProfile,
        profile_id: String,
        force: bool,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let (cancelled_sessions, removed, publication) = {
                let mut guard = self.state.0.lock().await;
                if guard.profiles.get(&profile_id).is_none() {
                    return call.reply_profile_not_found(profile_id);
                }

                let assigned = profile_assigned(&guard, &profile_id);
                if guard.installing_profiles.contains_key(&profile_id)
                    || guard
                        .profiles
                        .get(&profile_id)
                        .is_some_and(|p| p.source == "system")
                {
                    return call.reply_profile_removal_failed(
                        profile_id,
                        "Profile is updating or managed by the system".into(),
                    );
                }
                let active_sessions: Vec<String> = guard
                    .sessions
                    .iter()
                    .filter(|(_, session)| session.profile_id == profile_id)
                    .map(|(session_id, _)| session_id.clone())
                    .collect();

                if !force && (assigned || !active_sessions.is_empty()) {
                    return call.reply_profile_in_use(profile_id);
                }

                let crate::state::Inner {
                    assignments,
                    profiles,
                    ..
                } = &mut *guard;
                let (removed, publication) = match profiles.remove(&profile_id, assignments) {
                    Ok(result) => result,
                    Err(error) => {
                        return call.reply_profile_removal_failed(profile_id, error.to_string());
                    }
                };
                let mut cancelled_sessions = Vec::new();
                for session_id in &active_sessions {
                    if let Some(session) = guard.remove_session(session_id.as_str()) {
                        cancelled_sessions.push(session);
                    }
                }
                self.state.advance_profile_epoch(&mut guard, &profile_id);
                (cancelled_sessions, removed, publication)
            };
            for session in &cancelled_sessions {
                observability::log_session_ended(observability::SessionFields {
                    session_id: &session.session_id,
                    app_id: &session.app_id,
                    use_case: &session.use_case,
                    profile_id: &session.profile_id,
                });
            }
            for session in &cancelled_sessions {
                request_execution::terminate_active_container_handles_for_session(
                    &self.state,
                    &profile_id,
                    session.session_id.as_str(),
                )
                .await;
            }
            let mut containers = self.state.2.lock().await;
            let profile_still_missing = {
                let guard = self.state.0.lock().await;
                guard.profiles.get(&profile_id).is_none()
            };
            let killed = if profile_still_missing {
                containers.kill(&profile_id)
            } else {
                None
            };
            drop(containers);
            if let Some(handle) = killed {
                handle.wait_terminated().await;
            }
            if let Err(error) = publication.check_durability() {
                return call.reply_profile_removal_failed(profile_id, error.to_string());
            }
            let cleanup_error = if let Some(profile) = removed {
                model_cleanup::prune(&self.state, Some(profile.artifact_path))
                    .await
                    .err()
                    .map(|error| error.to_string())
            } else {
                None
            };
            call.reply(cleanup_error)
        })
    }

    fn assign_use_case(
        &self,
        call: &mut dyn Call_AssignUseCase,
        profile_id: String,
        use_case: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let mut guard = self.state.0.lock().await;
            let Some(profile) = guard.profiles.get(&profile_id) else {
                return call.reply_profile_not_found(profile_id);
            };
            if !profile_supports_use_case(profile, &use_case) {
                return call.reply_unsupported_use_case(profile_id, use_case);
            }
            if let Err(error) = guard
                .assignments
                .assign(use_case.clone(), profile_id.clone())
            {
                return call.reply_assignment_failed(profile_id, use_case, error.to_string());
            }
            call.reply()
        })
    }

    fn unassign_use_case(
        &self,
        call: &mut dyn Call_UnassignUseCase,
        use_case: String,
    ) -> varlink::Result<()> {
        if !manifests::SUPPORTED_USE_CASES.contains(&use_case.as_str()) {
            return call.reply_unassignment_failed(use_case, "Unknown task".into());
        }
        self.rt.block_on(async {
            let mut guard = self.state.0.lock().await;
            if let Err(error) = guard.assignments.unassign(&use_case) {
                return call.reply_unassignment_failed(use_case, error.to_string());
            }
            call.reply()
        })
    }
}

fn fit_level(
    has_enough_memory: bool,
    has_recommended_memory: bool,
    has_fit_metadata: bool,
    has_llmfit_metadata: bool,
) -> &'static str {
    if !has_fit_metadata {
        "unknown"
    } else if !has_enough_memory {
        "too_large"
    } else if has_recommended_memory && has_llmfit_metadata {
        "recommended"
    } else if has_enough_memory {
        "fits_minimum"
    } else {
        "unknown"
    }
}

fn smaller_download<'a>(
    profile: &manifests::CatalogProfileInfo,
    candidates: &'a [manifests::CatalogProfileInfo],
) -> Option<&'a manifests::CatalogProfileInfo> {
    let download = profile.gguf.as_ref()?;
    let bytes = download.bytes?;
    candidates
        .iter()
        .filter(|candidate| {
            candidate.llmfit_model_id == profile.llmfit_model_id
                && candidate.runtime_id == profile.runtime_id
                && profile
                    .use_cases
                    .iter()
                    .all(|task| candidate.use_cases.contains(task))
        })
        .filter_map(|candidate| {
            let other = candidate.gguf.as_ref()?;
            let size = other.bytes?;
            (size < bytes && other.quant != download.quant && other.quant.is_some())
                .then_some((size, candidate))
        })
        .max_by_key(|(size, _)| *size)
        .map(|(_, candidate)| candidate)
}

fn catalog_fit_level_from_llmfit(fit: &llmfit_core::ModelFit) -> &'static str {
    match fit.fit_level {
        llmfit_core::FitLevel::Perfect | llmfit_core::FitLevel::Good => "recommended",
        llmfit_core::FitLevel::Marginal => "fits_minimum",
        llmfit_core::FitLevel::TooTight => "too_large",
    }
}

fn catalog_fit_level_for_profile(
    speech_memory_fit: bool,
    fit_analysis: Option<&llmfit_core::ModelFit>,
    has_enough_memory: bool,
    has_recommended_memory: bool,
    has_fit_metadata: bool,
    has_llmfit_metadata: bool,
) -> &'static str {
    if speech_memory_fit {
        return fit_level(
            has_enough_memory,
            has_recommended_memory,
            has_fit_metadata,
            has_llmfit_metadata,
        );
    }
    fit_analysis.map_or_else(
        || {
            fit_level(
                has_enough_memory,
                has_recommended_memory,
                has_fit_metadata,
                has_llmfit_metadata,
            )
        },
        catalog_fit_level_from_llmfit,
    )
}

fn llmfit_run_mode_id(fit: &llmfit_core::ModelFit) -> String {
    match fit.run_mode {
        llmfit_core::RunMode::Gpu => "gpu",
        llmfit_core::RunMode::MoeOffload => "moe_offload",
        llmfit_core::RunMode::CpuOffload => "cpu_offload",
        llmfit_core::RunMode::CpuOnly => "cpu_only",
        llmfit_core::RunMode::TensorParallel => "tensor_parallel",
    }
    .to_string()
}

struct CatalogRuntimeMetadata {
    quantization: Option<String>,
    languages: Option<Vec<String>>,
    min_vram_gb: Option<f64>,
    run_mode: Option<String>,
    fit: Option<llmfit_core::ModelFit>,
}

fn catalog_runtime_metadata(
    model: Option<&llmfit_core::LlmModel>,
    system: &llmfit_core::SystemSpecs,
    cpu_speech: bool,
) -> CatalogRuntimeMetadata {
    if cpu_speech {
        return CatalogRuntimeMetadata {
            quantization: model.map(|m| m.quantization.clone()),
            languages: model.map(|m| m.languages.clone()),
            min_vram_gb: Some(0.0),
            run_mode: Some("cpu_only".into()),
            fit: None,
        };
    }
    let fit = model.map(|model| llmfit_core::ModelFit::analyze(model, system));
    CatalogRuntimeMetadata {
        quantization: model.map(|model| model.quantization.clone()),
        languages: model.map(|model| model.languages.clone()),
        min_vram_gb: model.and_then(|model| model.min_vram_gb),
        run_mode: fit.as_ref().map(llmfit_run_mode_id),
        fit,
    }
}

fn llmfit_inference_runtime_id(fit: &llmfit_core::ModelFit) -> String {
    match fit.runtime {
        llmfit_core::InferenceRuntime::LlamaCpp => "llama_cpp",
        llmfit_core::InferenceRuntime::Mlx => "mlx",
        llmfit_core::InferenceRuntime::Vllm => "vllm",
        llmfit_core::InferenceRuntime::BitNet => "bitnet",
        llmfit_core::InferenceRuntime::Unsupported => "unsupported",
    }
    .to_string()
}

fn llmfit_capability_ids(model: &llmfit_core::LlmModel) -> Vec<String> {
    llmfit_core::Capability::infer(model)
        .into_iter()
        .filter_map(|capability| match capability {
            llmfit_core::Capability::Vision => Some("vision".to_string()),
            llmfit_core::Capability::ToolUse => Some("tool_use".to_string()),
            llmfit_core::Capability::Audio => Some("audio".to_string()),
            llmfit_core::Capability::Tts => None,
        })
        .collect()
}

fn llmfit_score_components(fit: &llmfit_core::ModelFit) -> FitScoreComponents {
    FitScoreComponents {
        quality: finite_or_zero(fit.score_components.quality),
        speed: finite_or_zero(fit.score_components.speed),
        fit: finite_or_zero(fit.score_components.fit),
        context: finite_or_zero(fit.score_components.context),
    }
}

fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

fn llmfit_recommendation_reason(fit: &llmfit_core::ModelFit) -> String {
    let mut reason = format!(
        "llmfit estimates {} fit via {} on {}: {:.1} GiB required of {:.1} GiB available",
        fit.fit_text(),
        fit.run_mode_text(),
        fit.runtime_text(),
        finite_or_zero(fit.memory_required_gb),
        finite_or_zero(fit.memory_available_gb)
    );
    if !fit.best_quant.trim().is_empty() {
        reason.push_str(&format!(" at {}", fit.best_quant));
    }
    let estimated_tps = finite_or_zero(fit.estimated_tps);
    if estimated_tps > 0.0 {
        reason.push_str(&format!(", about {:.1} tok/s", estimated_tps));
    }
    if fit.usable_context > 0 {
        reason.push_str(&format!(
            ", estimated at {} usable context tokens",
            fit.usable_context
        ));
    }
    reason.push('.');
    if let Some(note) = fit.notes.first().filter(|note| !note.trim().is_empty()) {
        reason.push(' ');
        reason.push_str(note);
    }
    reason
}

pub(super) fn profile_supports_use_case(profile: &Profile, use_case: &str) -> bool {
    profile.supports_use_case(use_case) && profile_can_handle_use_case(profile, use_case)
}

fn catalog_profile_is_compatible(profile: &manifests::CatalogProfileInfo) -> bool {
    profile
        .use_cases
        .iter()
        .all(|use_case| runtime_can_handle_use_case(&profile.runtime_id, use_case))
}

fn validate_profile_use_case_compatibility(profile: &Profile) -> anyhow::Result<()> {
    for use_case in &profile.use_cases {
        if !profile_can_handle_use_case(profile, use_case) {
            if profile.runtime_id == "vision-foundation" {
                anyhow::bail!(
                    "profile {} cannot provide {use_case}: vision-foundation requires a task-matched Ultralytics model.pt artifact",
                    profile.profile_id
                );
            }
            anyhow::bail!(
                "profile {} cannot provide {use_case} with runtime {}",
                profile.profile_id,
                profile.runtime_id
            );
        }
    }
    Ok(())
}

pub(super) fn runtime_can_handle_use_case(runtime_id: &str, use_case: &str) -> bool {
    if !manifests::SUPPORTED_USE_CASES.contains(&use_case)
        || !manifests::decision_mode_matches_use_case(runtime_id, use_case)
    {
        return false;
    }
    match runtime_id {
        WHISPER_RUNTIME_ID => manifests::WHISPER_USE_CASES.contains(&use_case),
        LLAMA_RUNTIME_ID => {
            use_case.starts_with("language.")
                || manifests::LLAMA_VISION_USE_CASES.contains(&use_case)
        }
        "vision-foundation" | "stub" => true,
        _ => !matches!(
            use_case,
            "vision.detect" | "vision.segment" | "vision.depth"
        ),
    }
}

fn profile_can_handle_use_case(profile: &Profile, use_case: &str) -> bool {
    runtime_can_handle_use_case(&profile.runtime_id, use_case)
        && artifacts_support_use_case(profile, use_case)
}

pub(super) fn artifacts_support_use_case(profile: &Profile, use_case: &str) -> bool {
    if profile.runtime_id != "vision-foundation"
        || !matches!(
            use_case,
            "vision.detect" | "vision.segment" | "vision.depth"
        )
    {
        return true;
    }

    profile.artifact_hashes.len() == 1
        && profile.artifact_hashes[0].role == "model"
        && profile.artifact_hashes[0].filename == "model.pt"
}

struct CatalogFit<'a> {
    has_enough_memory: bool,
    has_recommended_memory: bool,
    has_fit_metadata: bool,
    has_llmfit_metadata: bool,
    tier: &'a str,
    memory_gb: f64,
    min_ram_gb: f64,
    recommended_ram_gb: f64,
    min_vram_gb: Option<f64>,
    variant: crate::hardware::Variant,
}

fn recommendation_reason(fit: CatalogFit<'_>) -> String {
    let memory = format!("{:.1} GB RAM available", fit.memory_gb);
    let source = if fit.has_llmfit_metadata {
        "model metadata"
    } else {
        "manifest metadata"
    };
    let vram = fit
        .min_vram_gb
        .filter(|gb| *gb > 0.0)
        .map(|gb| {
            if fit.variant == crate::hardware::Variant::Cpu {
                format!("; published VRAM target is {gb:.1} GB")
            } else {
                format!("; published VRAM target is {gb:.1} GB for accelerated runs")
            }
        })
        .unwrap_or_default();
    if !fit.has_fit_metadata {
        return "No fit metadata is available for this profile.".to_string();
    }
    if !fit.has_enough_memory {
        return format!(
            "Requires at least {:.1} GB RAM from {source}; {memory}{vram}.",
            fit.min_ram_gb
        );
    }
    if fit.has_recommended_memory {
        return format!(
            "Meets recommended {:.1} GB RAM from {source}; {memory}{vram}.",
            fit.recommended_ram_gb
        );
    }
    format!(
        "Meets minimum {:.1} GB RAM but not recommended {:.1} GB from {source}; catalog tier is {}; {memory}{vram}.",
        fit.min_ram_gb, fit.recommended_ram_gb, fit.tier
    )
}

fn use_case_fit_scores(
    fit: &llmfit_core::ModelFit,
    use_cases: &[String],
    unknown_speed: bool,
) -> Vec<UseCaseFitScore> {
    use_cases
        .iter()
        .filter_map(|use_case| {
            fit_category(use_case).map(|category| {
                let score = crate::llmfit_metadata::task_score(fit, category, unknown_speed);
                UseCaseFitScore {
                    use_case: use_case.clone(),
                    score,
                }
            })
        })
        .collect()
}

fn fit_category(use_case: &str) -> Option<llmfit_core::UseCase> {
    use llmfit_core::UseCase;
    match use_case {
        "language.summarize" | "language.translate" | "language.rephrase" | "language.classify"
        | "language.extract" => Some(UseCase::General),
        "language.analyze" => Some(UseCase::Reasoning),
        "language.embed" => Some(UseCase::Embedding),
        "vision.describe" | "vision.detect" | "vision.segment" | "vision.depth" | "vision.ocr" => {
            Some(UseCase::Multimodal)
        }
        _ => None,
    }
}

#[derive(Debug, Default)]
struct RuntimeImageUsage {
    by_store_key: HashMap<String, ImageReferences>,
}

#[derive(Debug, Default)]
struct ImageReferences {
    profiles: Vec<String>,
    kind: UsageKind,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum UsageKind {
    #[default]
    Unused,
    Fallback,
    Preferred,
    Busy,
}

struct ImageUsage {
    kind: UsageKind,
    profiles: Vec<String>,
}

impl RuntimeImageUsage {
    fn record(&mut self, image_ref: &str, profile: Option<&str>, kind: UsageKind) {
        let entry = self
            .by_store_key
            .entry(crate::container::store_key(image_ref))
            .or_default();
        entry.kind = entry.kind.max(kind);
        if let Some(profile) = profile {
            entry.profiles.push(profile.to_owned());
        }
    }

    fn classify(&self, image: &StoredRuntimeImage) -> ImageUsage {
        let mut kind = UsageKind::Unused;
        let mut profiles = Vec::new();
        for key in image
            .match_refs()
            .iter()
            .map(|r| crate::container::store_key(r))
            .chain(std::iter::once(image.image_id.clone()))
        {
            if let Some(entry) = self.by_store_key.get(&key) {
                kind = kind.max(entry.kind);
                profiles.extend(entry.profiles.iter().cloned());
            }
        }
        profiles.sort();
        profiles.dedup();
        ImageUsage { kind, profiles }
    }
}

#[derive(Debug)]
struct StoredRuntimeImage {
    image_id: String,
    image_ref: String,
    names: Vec<String>,
    runtime_id: String,
    variant: String,
    digest: Option<String>,
    size_bytes: i64,
    source: String,
}

impl StoredRuntimeImage {
    fn match_refs(&self) -> Vec<String> {
        let mut refs = self.names.clone();
        refs.push(self.image_ref.clone());
        refs.retain(|value| !value.is_empty() && value != "<none>:<none>");
        refs.sort();
        refs.dedup();
        refs
    }
}

#[derive(Debug, Clone)]
struct RuntimeImageUpdateCheck {
    available: bool,
    status: String,
}

const RUNTIME_UPDATE_CHECK_TTL: Duration = Duration::from_secs(300);

fn runtime_image_usage(
    guard: &crate::state::Inner,
    pool: &crate::container::ContainerPool,
) -> RuntimeImageUsage {
    let mut usage = RuntimeImageUsage::default();
    pool.visit_reserved_images(|profile, image| {
        usage.record(image, Some(profile), UsageKind::Busy)
    });
    for profile in guard.profiles.all() {
        let candidates = guard
            .runtimes
            .local_candidates_for_profile(profile, guard.variant);
        let preferred = crate::container::first_installed_candidate(
            &candidates,
            &pool.oci_store,
            &pool.system_oci_store,
        )
        .map(|c| &c.image_ref);
        let busy = guard.installing_profiles.contains_key(&profile.profile_id)
            || guard
                .sessions
                .values()
                .any(|session| session.profile_id == profile.profile_id);
        for candidate in &candidates {
            usage.record(
                &candidate.image_ref,
                Some(&profile.profile_id),
                if busy {
                    UsageKind::Busy
                } else if preferred.is_none_or(|image_ref| image_ref == &candidate.image_ref) {
                    UsageKind::Preferred
                } else {
                    UsageKind::Fallback
                },
            );
        }
    }
    for (profile_id, install) in &guard.installing_profiles {
        for image_ref in &install.runtime_refs {
            usage.record(image_ref, Some(profile_id), UsageKind::Busy);
        }
    }
    for (key, download) in &guard.runtime_downloads {
        for image_ref in &download.runtime_refs {
            usage.record(image_ref, None, UsageKind::Busy);
        }
        if let Some(image_ref) = key.strip_prefix("runtime:") {
            usage.record(image_ref, None, UsageKind::Busy);
        }
    }
    usage
}

async fn runtime_image_snapshot(state: &SharedState) -> (RuntimeImageUsage, PathBuf) {
    let pool = state.2.lock().await;
    let guard = state.0.lock().await;
    (runtime_image_usage(&guard, &pool), pool.oci_store.clone())
}
async fn oci_store_for_state(state: &SharedState) -> PathBuf {
    let containers = state.2.lock().await;
    containers.oci_store.clone()
}

async fn list_runtime_images_for_state(
    state: &SharedState,
) -> anyhow::Result<(Vec<OciRuntimeImage>, i64)> {
    let (usage, store) = runtime_image_snapshot(state).await;
    let stored = stored_aileron_runtime_images(&store)?;
    let catalog = runtime_update_catalog();
    schedule_runtime_update_checks(state, &stored).await;
    let cache_bytes = directory_size_bytes(&store.join("cache")).unwrap_or(0);
    let guard = state.0.lock().await;
    Ok((
        build_aileron_runtime_images(stored, &usage, &guard, &catalog),
        cache_bytes.min(i64::MAX as u64) as i64,
    ))
}

fn stored_aileron_runtime_images(store: &Path) -> anyhow::Result<Vec<StoredRuntimeImage>> {
    let mut images = stored_runtime_images(store, "user")?;
    images.extend(stored_runtime_images(
        &crate::container::default_system_oci_store(),
        "system",
    )?);
    dedupe_runtime_images(&mut images);
    Ok(images)
}

fn local_runtime_images(
    user: &Path,
    system: &Path,
    catalog: &manifests::RuntimeManifestStore,
) -> std::io::Result<Vec<LocalRuntimeImage>> {
    let mut images = std::collections::BTreeMap::new();
    for (store, source) in [(user, "user"), (system, "system")] {
        for entry in runtime_rootfs_directories(store)? {
            let key = entry.file_name().to_string_lossy().into_owned();
            if images.contains_key(&key)
                || (source == "user" && !crate::container::committed_user_rootfs(user, &key))
            {
                continue;
            }
            let metadata =
                read_runtime_rootfs_metadata(store, &key, &entry.path()).unwrap_or_default();
            let image_ref = metadata.image_ref.unwrap_or_else(|| key.clone());
            images.insert(
                key,
                LocalRuntimeImage {
                    runtime_id: metadata.runtime_id.unwrap_or_default(),
                    variant: metadata
                        .variant
                        .or_else(|| image_ref_variant(&image_ref))
                        .unwrap_or_default(),
                    image_ref,
                    source: source.into(),
                },
            );
        }
    }
    for runtime in catalog.all() {
        for image in catalog.images_for(&runtime.runtime_id) {
            for reference in std::iter::once(image.image_ref.as_str())
                .chain(manifests::legacy_tag(&image.image_ref, &image.variant))
            {
                if let Some(local) = images.get_mut(&crate::container::store_key(reference)) {
                    local.runtime_id.clone_from(&runtime.runtime_id);
                    local.variant.clone_from(&image.variant);
                    local.image_ref = reference.to_owned();
                }
            }
        }
    }
    Ok(images.into_values().collect())
}

fn count_installed_runtime_images(user: &Path, system: &Path) -> std::io::Result<i64> {
    let mut keys = HashSet::new();
    for entry in runtime_rootfs_directories(system)? {
        keys.insert(entry.file_name());
    }
    for entry in runtime_rootfs_entries(user)? {
        let key = entry?.file_name();
        if key
            .to_str()
            .is_some_and(|key| crate::container::committed_user_rootfs(user, key))
        {
            keys.insert(key);
        }
    }
    Ok(keys.len() as i64)
}

fn build_aileron_runtime_images(
    images: Vec<StoredRuntimeImage>,
    usage: &RuntimeImageUsage,
    state: &crate::state::Inner,
    catalog: &manifests::RuntimeManifestStore,
) -> Vec<OciRuntimeImage> {
    let mut images = images
        .into_iter()
        .map(|image| {
            let usage = usage.classify(&image);
            let update = if let Some(target) = catalog_update_target(state, catalog, &image) {
                let active = state
                    .runtime_downloads
                    .contains_key(&runtime_download_key(&target));
                RuntimeImageUpdateCheck {
                    available: !active,
                    status: if active {
                        "updating"
                    } else {
                        "catalog update available"
                    }
                    .into(),
                }
            } else {
                runtime_image_local_status(&image, &state.runtime_update_checks)
            };
            OciRuntimeImage {
                image_id: image.image_id,
                image_ref: image.image_ref,
                runtime_id: image.runtime_id,
                variant: image.variant,
                size_bytes: image.size_bytes,
                in_use: usage.kind != UsageKind::Unused,
                removal_impact: (usage.kind == UsageKind::Preferred && image.source == "user")
                    .then(|| runtime_dependencies(state, &usage.profiles)),
                used_by_profiles: usage.profiles,
                removable_fallback: Some(
                    usage.kind == UsageKind::Fallback && image.source == "user",
                ),
                update_available: update.available,
                update_status: update.status,
                source: image.source,
            }
        })
        .collect::<Vec<_>>();
    images.sort_by(|a, b| {
        a.runtime_id
            .cmp(&b.runtime_id)
            .then(a.variant.cmp(&b.variant))
            .then(a.image_ref.cmp(&b.image_ref))
    });
    images
}

fn dedupe_runtime_images(images: &mut Vec<StoredRuntimeImage>) {
    let mut seen_ids = HashSet::new();
    let mut seen_refs = HashSet::new();
    images.retain(|image| {
        let id_key = (
            image.image_id.clone(),
            image.runtime_id.clone(),
            image.variant.clone(),
        );
        let ref_key = (
            image.image_ref.clone(),
            image.runtime_id.clone(),
            image.variant.clone(),
        );
        seen_ids.insert(id_key) && seen_refs.insert(ref_key)
    });
}

fn runtime_image_local_status(
    image: &StoredRuntimeImage,
    update_checks: &HashMap<String, CachedRuntimeUpdateCheck>,
) -> RuntimeImageUpdateCheck {
    if image.source == "system" {
        return RuntimeImageUpdateCheck {
            available: false,
            status: "system package".to_string(),
        };
    }

    if remote_tag_is_checkable(&image.image_ref) {
        return runtime_image_cached_status(image, update_checks.get(&image.image_ref));
    }

    RuntimeImageUpdateCheck {
        available: false,
        status: "not checkable".to_string(),
    }
}

fn runtime_image_cached_status(
    image: &StoredRuntimeImage,
    cached: Option<&CachedRuntimeUpdateCheck>,
) -> RuntimeImageUpdateCheck {
    let Some(local_digest) = image.digest.as_deref() else {
        return RuntimeImageUpdateCheck {
            available: false,
            status: "installed: digest unavailable".to_string(),
        };
    };

    let Some(cached) = cached.filter(|cached| cached.local_digest == local_digest) else {
        return RuntimeImageUpdateCheck {
            available: false,
            status: "checking for updates".to_string(),
        };
    };

    if cached.claim.is_none() && runtime_update_check_expired(cached) {
        return RuntimeImageUpdateCheck {
            available: false,
            status: "checking for updates".to_string(),
        };
    }

    RuntimeImageUpdateCheck {
        available: cached.available && cached.claim.is_none(),
        status: cached.status.clone(),
    }
}

fn runtime_update_check_expired(cached: &CachedRuntimeUpdateCheck) -> bool {
    let Ok(ttl) = chrono::Duration::from_std(RUNTIME_UPDATE_CHECK_TTL) else {
        return false;
    };
    chrono::Utc::now().signed_duration_since(cached.checked_at) >= ttl
}

async fn schedule_runtime_update_checks(state: &SharedState, images: &[StoredRuntimeImage]) {
    for image in images {
        if image.source == "system" || !remote_tag_is_checkable(&image.image_ref) {
            continue;
        }
        let Some(local_digest) = image.digest.as_deref() else {
            continue;
        };
        let Some(claim) = claim_runtime_update_check(state, &image.image_ref, local_digest).await
        else {
            continue;
        };
        let state = state.clone();
        let image_ref = image.image_ref.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking({
                let image_ref = image_ref.clone();
                move || remote_selected_manifest_digest(&image_ref)
            })
            .await
            .map_err(|error| anyhow::anyhow!("runtime update check task failed: {error}"))
            .and_then(|result| result);
            finish_runtime_update_check(&state, &image_ref, claim, result).await;
        });
    }
}

async fn claim_runtime_update_check(
    state: &SharedState,
    image_ref: &str,
    local_digest: &str,
) -> Option<Uuid> {
    let mut guard = state.0.lock().await;
    if let Some(check) = guard.runtime_update_checks.get(image_ref)
        && check.local_digest == local_digest
        && (check.claim.is_some() || !runtime_update_check_expired(check))
    {
        return None;
    }
    let claim = Uuid::new_v4();
    guard.runtime_update_checks.insert(
        image_ref.to_string(),
        CachedRuntimeUpdateCheck {
            local_digest: local_digest.to_string(),
            available: false,
            status: "checking for updates".to_string(),
            claim: Some(claim),
            checked_at: chrono::Utc::now(),
        },
    );
    Some(claim)
}

async fn finish_runtime_update_check(
    state: &SharedState,
    image_ref: &str,
    claim: Uuid,
    result: anyhow::Result<String>,
) {
    let mut guard = state.0.lock().await;
    let Some(check) = guard.runtime_update_checks.get_mut(image_ref) else {
        return;
    };
    if check.claim != Some(claim) {
        return;
    }
    let (available, status) = match result {
        Ok(remote_digest) if remote_digest == check.local_digest => (false, "up to date"),
        Ok(_) => (true, "update available"),
        Err(_) => (false, "update check failed"),
    };
    check.available = available;
    check.status = status.to_owned();
    check.claim = None;
    check.checked_at = chrono::Utc::now();
}

#[cfg(test)]
fn runtime_image_remote_status(
    image: &StoredRuntimeImage,
    remote_digest: impl FnOnce(&str) -> anyhow::Result<String>,
) -> RuntimeImageUpdateCheck {
    let Some(local_digest) = image.digest.as_deref() else {
        return RuntimeImageUpdateCheck {
            available: false,
            status: "installed: digest unavailable".to_string(),
        };
    };

    match remote_digest(&image.image_ref) {
        Ok(remote_digest) if remote_digest == local_digest => RuntimeImageUpdateCheck {
            available: false,
            status: "up to date".to_string(),
        },
        Ok(_) => RuntimeImageUpdateCheck {
            available: true,
            status: "update available".to_string(),
        },
        Err(_) => RuntimeImageUpdateCheck {
            available: false,
            status: "update check failed".to_string(),
        },
    }
}

fn remote_tag_is_checkable(image_ref: &str) -> bool {
    !image_ref.is_empty()
        && !image_ref.starts_with("localhost/")
        && !image_ref.contains('@')
        && image_ref
            .rsplit_once('/')
            .map_or(image_ref, |(_, after_slash)| after_slash)
            .contains(':')
}

fn oci_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "powerpc64" => "ppc64",
        "powerpc64le" => "ppc64le",
        "s390x" => "s390x",
        "x86" | "i386" | "i586" | "i686" => "386",
        other => other,
    }
}

fn runtime_rootfs_entries(
    store: &Path,
) -> std::io::Result<impl Iterator<Item = std::io::Result<std::fs::DirEntry>>> {
    let entries = match std::fs::read_dir(store.join("rootfs")) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok(entries.into_iter().flatten())
}

fn runtime_rootfs_directories(store: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    let mut images = Vec::new();
    for entry in runtime_rootfs_entries(store)? {
        let entry = entry?;
        match std::fs::metadata(entry.path()) {
            Ok(meta) if meta.is_dir() => images.push(entry),
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    Ok(images)
}

fn stored_runtime_images(store: &Path, source: &str) -> anyhow::Result<Vec<StoredRuntimeImage>> {
    let mut images = Vec::new();
    for entry in runtime_rootfs_directories(store)? {
        let image_id = entry.file_name().to_string_lossy().to_string();
        let metadata =
            read_runtime_rootfs_metadata(store, &image_id, &entry.path()).unwrap_or_default();
        let image_ref = metadata
            .image_ref
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| image_id.clone());
        let variant = metadata
            .variant
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| image_ref_variant(&image_ref).unwrap_or_default());
        let runtime_id = metadata.runtime_id.unwrap_or_default();
        let digest = metadata.digest;
        let size_bytes = entry
            .path()
            .canonicalize()
            .map_or(0, |rootfs| stored_size_bytes(&rootfs));
        images.push(StoredRuntimeImage {
            image_id,
            image_ref: image_ref.clone(),
            names: vec![image_ref],
            runtime_id,
            variant,
            digest,
            size_bytes,
            source: source.to_string(),
        });
    }
    Ok(images)
}

#[derive(Default, Deserialize, Serialize)]
struct RuntimeRootfsMetadata {
    image_ref: Option<String>,
    runtime_id: Option<String>,
    variant: Option<String>,
    digest: Option<String>,
    #[serde(default)]
    cached_blobs: Vec<String>,
}

#[derive(Deserialize)]
struct OciIndex {
    manifests: Vec<OciDescriptor>,
}

#[derive(Clone, Deserialize)]
struct OciDescriptor {
    digest: String,
    platform: Option<OciPlatform>,
    #[serde(default, rename = "mediaType")]
    media_type: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Clone, Deserialize)]
struct OciPlatform {
    os: Option<String>,
    architecture: Option<String>,
}

#[derive(Deserialize)]
struct OciManifest {
    #[serde(default, rename = "mediaType")]
    media_type: String,
    #[serde(skip)]
    digest: Option<String>,
    config: OciDescriptor,
    layers: Vec<OciDescriptor>,
}

impl OciManifest {
    fn blobs(&self) -> impl Iterator<Item = &OciDescriptor> {
        std::iter::once(&self.config).chain(&self.layers)
    }
}

#[derive(Default, Deserialize)]
struct OciImageConfig {
    config: Option<OciImageConfigFields>,
}

#[derive(Default, Deserialize)]
struct OciImageConfigFields {
    #[serde(rename = "Labels")]
    labels: Option<HashMap<String, String>>,
}

fn read_runtime_rootfs_metadata(
    store: &Path,
    image_id: &str,
    rootfs: &Path,
) -> anyhow::Result<RuntimeRootfsMetadata> {
    let metadata_path = store.join("metadata").join(format!("{image_id}.json"));
    let path = if metadata_path.is_file() {
        metadata_path
    } else {
        rootfs.join("metadata.json")
    };
    let data = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&data)?)
}

fn image_ref_variant(image_ref: &str) -> Option<String> {
    aileron_varlink::models::image_name_and_tag(image_ref)
        .1
        .map(str::to_owned)
}

fn profile_assigned(guard: &crate::state::Inner, id: &str) -> bool {
    guard
        .assignments
        .all()
        .keys()
        .any(|task| super::inference::explicit_profile_for_use_case(guard, task) == Some(id))
}

fn stored_size_bytes(path: &Path) -> i64 {
    directory_size_bytes(path).unwrap_or(0).min(i64::MAX as u64) as i64
}

fn directory_size_bytes(path: &Path) -> std::io::Result<u64> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(0);
    }
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    if !metadata.is_dir() {
        return Ok(0);
    }

    let mut total = 0u64;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        total = total.saturating_add(directory_size_bytes(&entry.path()).unwrap_or(0));
    }
    Ok(total)
}

fn runtime_dependencies(
    guard: &crate::state::Inner,
    profiles: &[String],
) -> Vec<RuntimeDependency> {
    profiles
        .iter()
        .map(|id| RuntimeDependency {
            profile_id: id.clone(),
            tasks: manifests::SUPPORTED_USE_CASES
                .iter()
                .copied()
                .filter(|task| {
                    super::inference::assigned_profile_id_for_use_case(guard, task).as_ref()
                        == Some(id)
                })
                .map(str::to_owned)
                .collect(),
        })
        .collect()
}

enum RemovalMode {
    ConfirmedProfiles(Vec<RuntimeDependency>),
    ConfirmedFallback,
    UnusedOnly,
}

async fn remove_aileron_runtime_image(
    state: &SharedState,
    store: &Path,
    image: &StoredRuntimeImage,
    mode: RemovalMode,
) -> anyhow::Result<()> {
    if image.source != "user" {
        anyhow::bail!(
            "system runtime image cannot be removed: {}",
            image.image_ref
        );
    }
    let staging = activation::retired_images_dir(store);
    std::fs::create_dir_all(&staging)?;
    let retired = staging.join(&image.image_id);
    if retired.try_exists()? {
        let store = store.to_owned();
        let previous = retired.clone();
        tokio::task::spawn_blocking(move || activation::finish_removal(&store, &previous))
            .await??;
    }
    {
        let pool = state.2.lock().await;
        let guard = state.0.lock().await;
        let check_usage = || -> anyhow::Result<()> {
            let usage = runtime_image_usage(&guard, &pool).classify(image);
            let allowed = match (&mode, usage.kind) {
                (_, UsageKind::Unused) | (RemovalMode::ConfirmedFallback, UsageKind::Fallback) => {
                    true
                }
                (RemovalMode::ConfirmedProfiles(confirmed), UsageKind::Preferred) => {
                    let current = runtime_dependencies(&guard, &usage.profiles);
                    current.len() == confirmed.len()
                        && current
                            .iter()
                            .zip(confirmed)
                            .all(|(a, b)| a.profile_id == b.profile_id && a.tasks == b.tasks)
                }
                _ => false,
            };
            if !allowed {
                anyhow::bail!("runtime image is in use: {}", image.image_ref);
            }
            Ok(())
        };
        crate::profiles::sync_profile_directories()?;
        check_usage()?;
        if activation_journal(store, &image.image_id).try_exists()? {
            {
                let _guard = blob_cache::lock();
                activation::recover(store, &image.image_id)?;
            }
            check_usage()?;
        }
        std::fs::rename(store.join("rootfs").join(&image.image_id), &retired)?;
    }
    let store = store.to_owned();
    tokio::task::spawn_blocking(move || activation::finish_removal(&store, &retired)).await??;
    Ok(())
}

fn runtime_update_catalog() -> manifests::RuntimeManifestStore {
    manifests::RuntimeManifestStore::load().unwrap_or_else(|error| {
        tracing::warn!(%error, "could not check catalog runtime updates");
        Default::default()
    })
}

fn catalog_replacement(
    profile: &Profile,
    installed_catalog: &manifests::RuntimeManifestStore,
    catalog: &manifests::RuntimeManifestStore,
    image: &StoredRuntimeImage,
) -> Option<crate::profiles::RuntimeImage> {
    if image.source != "user" || profile.source != "user" {
        return None;
    }
    catalog
        .images_for(&profile.runtime_id)
        .into_iter()
        .filter(|pin| {
            let Some(variant) = crate::hardware::Variant::from_tag(&pin.variant) else {
                return false;
            };
            pin.image_ref != image.image_ref
                && pin
                    .image_ref
                    .rsplit_once("@sha256:")
                    .is_some_and(|(_, digest)| manifests::validate_sha256(digest).is_ok())
                && installed_catalog
                    .local_candidates_for_profile(profile, variant)
                    .iter()
                    .any(|old| old.variant == variant && old.image_ref == image.image_ref)
        })
        .min_by_key(|pin| pin.variant != image.variant)
}

fn catalog_update_target(
    state: &crate::state::Inner,
    catalog: &manifests::RuntimeManifestStore,
    image: &StoredRuntimeImage,
) -> Option<String> {
    state
        .profiles
        .all()
        .filter_map(|p| catalog_replacement(p, &state.runtimes, catalog, image))
        .map(|pin| pin.image_ref)
        .min()
}

async fn start_runtime_image_update(state: &SharedState, image_ref: &str) -> anyhow::Result<()> {
    let _removal = RUNTIME_REMOVAL.lock().await;
    let store = oci_store_for_state(state).await;
    let image = stored_aileron_runtime_images(&store)?
        .into_iter()
        .find(|i| i.source == "user" && i.image_ref == image_ref)
        .context("user runtime image not found")?;
    let catalog = runtime_update_catalog();
    let target = {
        let guard = state.0.lock().await;
        catalog_update_target(&guard, &catalog, &image)
            .or_else(|| remote_tag_is_checkable(image_ref).then(|| image_ref.to_owned()))
            .context("no catalog update for this runtime image")?
    };
    begin_runtime_download(state, &target, None).await?;
    if target != image.image_ref {
        let mut guard = state.0.lock().await;
        if let Some(download) = guard
            .runtime_downloads
            .get_mut(&runtime_download_key(&target))
        {
            download.runtime_refs.push(image.image_ref.clone());
        }
    }

    let state = state.clone();
    tokio::spawn(async move {
        let result: anyhow::Result<()> = async {
            let pinned = target != image.image_ref;
            if !pinned
                || !crate::container::runtime_image_installed(
                    &store,
                    &crate::container::default_system_oci_store(),
                    &target,
                )
            {
                pull_runtime_image_unconditional(&store, &target, Some(state.clone()), None)
                    .await?;
            }
            if pinned {
                let mut guard = state.0.lock().await;
                anyhow::ensure!(
                    !guard.runtime_downloads[&runtime_download_key(&target)].cancel_requested,
                    "update cancelled"
                );
                let profiles: Vec<_> = guard
                    .profiles
                    .all()
                    .filter_map(|p| {
                        let pin = catalog_replacement(p, &guard.runtimes, &catalog, &image)?;
                        (pin.image_ref == target).then(|| (p.clone(), pin))
                    })
                    .collect();
                anyhow::ensure!(
                    !profiles
                        .iter()
                        .any(|(p, _)| guard.installing_profiles.contains_key(&p.profile_id)),
                    "profile installation in progress; retry the runtime update after it finishes"
                );
                for (mut profile, replacement) in profiles {
                    if profile.runtime_image_source == RuntimeImageSource::LegacyHints {
                        let legacy = profile.clone();
                        guard.runtimes.record_runtime_images(&mut profile);
                        for pin in &mut profile.runtime_images {
                            let Some(variant) = crate::hardware::Variant::from_tag(&pin.variant)
                            else {
                                continue;
                            };
                            let candidates = guard
                                .runtimes
                                .local_candidates_for_profile(&legacy, variant);
                            if let Some(old) = candidates.iter().find(|old| {
                                old.variant == variant
                                    && crate::container::runtime_image_installed(
                                        &store,
                                        &crate::container::default_system_oci_store(),
                                        &old.image_ref,
                                    )
                            }) {
                                pin.image_ref.clone_from(&old.image_ref);
                            }
                        }
                    }
                    profile
                        .runtime_images
                        .retain(|p| p.variant != replacement.variant);
                    profile.runtime_images.push(replacement);
                    let id = profile.profile_id.clone();
                    let crate::state::Inner {
                        assignments,
                        profiles,
                        ..
                    } = &mut *guard;
                    let publication = profiles.insert(profile, assignments, &[])?;
                    state.advance_profile_epoch(&mut guard, &id);
                    publication.check_durability()?;
                }
            }
            Ok(())
        }
        .await;
        finish_runtime_download(&state, &target, result.err().map(|e| e.to_string())).await;
    });
    Ok(())
}

fn runtime_support_error_string(guard: &crate::state::Inner, runtime_id: &str) -> String {
    format!(
        "runtime {} does not support {}",
        runtime_id,
        guard.variant.as_tag()
    )
}

fn filename_from_url(url: &str) -> anyhow::Result<String> {
    let parsed = reqwest::Url::parse(url).context("invalid model file URL")?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "model file URL must use HTTP or HTTPS"
    );
    let filename = manifests::artifact_url_filename_ref(url)
        .context("model file URL must end with a filename")?;
    if filename.contains('\\') || filename.chars().any(char::is_control) {
        anyhow::bail!("invalid artifact filename");
    }
    let decoded = percent_encoding::percent_decode_str(filename).decode_utf8_lossy();
    if aileron_runtime::gguf::ShardName::requires_siblings(&decoded) {
        anyhow::bail!("This URL points to one shard of a split GGUF. Use a standalone GGUF file.");
    }
    Ok(filename.to_string())
}

fn installed_artifact_filename(
    runtime_id: &str,
    source_filename: String,
) -> anyhow::Result<String> {
    if runtime_id == "vision-foundation" {
        if !source_filename.ends_with(".pt") {
            anyhow::bail!(
                "Vision Foundation source filename must end with .pt: {}",
                source_filename
            );
        }
        Ok("model.pt".to_string())
    } else {
        Ok(source_filename)
    }
}

fn generated_model_id(runtime_id: &str, filename: &str, sha256: &str) -> String {
    let stem = filename
        .rsplit_once('.')
        .map_or(filename, |(stem, _)| stem)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let prefix: String = sha256.chars().take(12).collect();
    format!("{runtime_id}-{stem}-{prefix}")
}

#[derive(Debug, Clone, Deserialize)]
struct HfModelInfo {
    #[serde(default)]
    sha: String,
    #[serde(default)]
    siblings: Vec<HfSibling>,
}

#[derive(Debug, Clone, Deserialize)]
struct HfSibling {
    rfilename: String,
    #[serde(default)]
    lfs: Option<HfLfs>,
}

impl HfSibling {
    fn gguf_filename(&self) -> Option<String> {
        let filename = self.rfilename.rsplit('/').next()?.to_ascii_lowercase();
        filename.ends_with(".gguf").then_some(filename)
    }

    fn has_checksum(&self) -> bool {
        self.lfs
            .as_ref()
            .is_some_and(|lfs| manifests::validate_sha256(&lfs.sha256).is_ok())
    }
}

#[derive(Debug, Clone, Deserialize)]
struct HfLfs {
    #[serde(alias = "oid")]
    sha256: String,
    size: u64,
}

enum InstallOrigin {
    Explicit,
    Discovered(String),
    Update { repo: Option<String>, epoch: u64 },
}

struct ModelUpdate {
    revision: String,
    size_bytes: i64,
    manifest: ModelManifest,
    origin: InstallOrigin,
}

struct UpdateCatalog {
    runtimes: manifests::RuntimeManifestStore,
    ids: HashSet<String>,
    pins: Vec<ModelManifest>,
}

impl UpdateCatalog {
    fn compatible_pin(&self, profile: &Profile) -> Option<&ModelManifest> {
        let pin = self
            .pins
            .iter()
            .find(|m| m.profile_id == profile.profile_id)?;
        let runtime_matches = pin.runtime_id == profile.runtime_id
            || (pin.runtime_id == COMBINED_RUNTIME_ID
                && matches!(
                    profile.runtime_id.as_str(),
                    LLAMA_RUNTIME_ID | WHISPER_RUNTIME_ID
                ));
        (profile.source == "user"
            && profile.discovery_repo.is_none()
            && runtime_matches
            && pin.model_id == profile.model_id
            && pin.llmfit_model_id == profile.llmfit_model_id
            && !pin.artifacts.is_empty()
            && pin.artifacts.len() == profile.artifact_hashes.len()
            && pin.artifacts.iter().all(|a| {
                profile
                    .artifact_hashes
                    .iter()
                    .any(|h| h.filename == a.filename && h.role == a.role)
            }))
        .then_some(pin)
    }
}

fn model_update_catalog() -> anyhow::Result<UpdateCatalog> {
    let dirs = manifests::manifest_dirs();
    let runtimes = manifests::RuntimeManifestStore::load_from_dirs(dirs.clone())?;
    let pins = manifests::pinned_manifests(&dirs, &runtimes)?;
    let ids = pins.iter().map(|m| m.profile_id.clone()).collect();
    Ok(UpdateCatalog {
        runtimes,
        ids,
        pins,
    })
}

fn recovery_sources(
    profile: &Profile,
    pinned: &HashSet<String>,
    runtimes: &manifests::RuntimeManifestStore,
) -> Vec<String> {
    if profile.discovery_repo.is_some()
        || profile.source != "user"
        || profile.llmfit_model_id.is_empty()
        || profile.artifact_hashes.is_empty()
        || pinned.contains(&profile.profile_id)
        || profile.model_id != profile.profile_id
    {
        return Vec::new();
    }
    let Some(model) = crate::llmfit_metadata::find(&profile.llmfit_model_id) else {
        return Vec::new();
    };
    let mut candidate = profile.clone();
    let mut sources = Vec::new();
    for repo in discovery_repos(model, runtimes) {
        candidate.discovery_repo = Some(repo.to_owned());
        if discovery_source(&candidate, pinned, runtimes).is_ok() {
            sources.push(repo.to_owned());
        }
    }
    sources.sort();
    sources.dedup();
    sources
}

async fn matching_source(
    profile: &Profile,
    sources: &[String],
    runtimes: &manifests::RuntimeManifestStore,
    mut fetch: impl AsyncFnMut(&str) -> anyhow::Result<HfModelInfo>,
) -> anyhow::Result<Option<(String, Vec<ManifestArtifact>)>> {
    let model = crate::llmfit_metadata::find(&profile.llmfit_model_id).context("Unknown model")?;
    let mut matched = None;
    for repo in sources {
        let info = fetch(repo).await?;
        let Ok(manifest) = model_update_manifest(profile, model, repo, &info, runtimes) else {
            continue;
        };
        if same_model_files(profile, &manifest.artifacts) {
            if matched.is_some() {
                return Ok(None);
            }
            matched = Some((repo.clone(), manifest.artifacts));
        }
    }
    Ok(matched)
}

async fn recover_model_source(state: &SharedState, id: &str) -> anyhow::Result<bool> {
    let (profile, epoch) = {
        let guard = state.0.lock().await;
        anyhow::ensure!(
            !guard.installing_profiles.contains_key(id),
            "Installation in progress"
        );
        (
            guard.profiles.get(id).context("Profile not found")?.clone(),
            state.current_profile_epoch(id),
        )
    };
    let UpdateCatalog {
        runtimes,
        ids: pinned,
        ..
    } = model_update_catalog()?;
    let sources = recovery_sources(&profile, &pinned, &runtimes);
    if sources.is_empty() {
        return Ok(false);
    }
    let Some((repo, artifacts)) =
        matching_source(&profile, &sources, &runtimes, fetch_hf_model_info).await?
    else {
        return Ok(false);
    };
    let path = profile.artifact_path;
    if !tokio::task::spawn_blocking(move || {
        crate::profiles::system_artifacts_match(&path, &artifacts)
    })
    .await??
    {
        return Ok(false);
    }
    let UpdateCatalog {
        runtimes,
        ids: pinned,
        ..
    } = model_update_catalog()?;
    let mut guard = state.0.lock().await;
    anyhow::ensure!(
        state.current_profile_epoch(id) == epoch && !guard.installing_profiles.contains_key(id),
        "Profile changed during the check"
    );
    let current = guard.profiles.get(id).context("Profile not found")?;
    anyhow::ensure!(
        recovery_sources(current, &pinned, &runtimes) == sources,
        "Catalog changed during the check"
    );
    guard.profiles.record_discovery_repo(id, repo)?;
    Ok(true)
}

fn same_model_files(profile: &Profile, artifacts: &[ManifestArtifact]) -> bool {
    profile.artifact_hashes.len() == artifacts.len()
        && artifacts.iter().all(|artifact| {
            profile.artifact_hashes.iter().any(|installed| {
                installed.filename == artifact.filename
                    && installed.sha256.eq_ignore_ascii_case(&artifact.sha256)
            })
        })
}

async fn resolve_model_update(
    state: &SharedState,
    id: &str,
) -> anyhow::Result<Option<ModelUpdate>> {
    let (profile, epoch) = {
        let guard = state.0.lock().await;
        let profile = guard.profiles.get(id).context("Profile not found.")?;
        (profile.clone(), state.current_profile_epoch(id))
    };
    let catalog = model_update_catalog()?;
    let (manifest, revision, repo) = if let Some(pin) = catalog.compatible_pin(&profile) {
        let mut manifest = pin.clone();
        manifest.runtime_id.clone_from(&profile.runtime_id);
        manifest
            .runtime_options
            .clone_from(&profile.runtime_options);
        manifest.use_cases.clone_from(&profile.use_cases);
        manifest
            .specializations
            .clone_from(&profile.specializations);
        let revision = artifact_revision_dir(Path::new(id), &manifest.artifacts)?;
        (manifest, revision.display().to_string(), None)
    } else {
        let (repo, model) = discovery_source(&profile, &catalog.ids, &catalog.runtimes)?;
        let info = fetch_hf_model_info(repo).await?;
        let manifest = model_update_manifest(&profile, model, repo, &info, &catalog.runtimes)?;
        (manifest, info.sha, Some(repo.to_owned()))
    };
    if same_model_files(&profile, &manifest.artifacts) {
        return Ok(None);
    }
    let size_bytes = manifests::artifact_size_bytes(&manifest.artifacts)?.try_into()?;
    Ok(Some(ModelUpdate {
        revision,
        size_bytes,
        manifest,
        origin: InstallOrigin::Update { repo, epoch },
    }))
}

async fn export_discovered_manifest(
    profile_id: &str,
    runtimes: &manifests::RuntimeManifestStore,
    mut fetch: impl AsyncFnMut(&str) -> anyhow::Result<HfModelInfo>,
) -> anyhow::Result<String> {
    let model = manifests::find_generated_llmfit_catalog_model(profile_id, runtimes)
        .context("Unknown discovery profile")?;
    let (_, artifacts) = resolve_llmfit_hf_artifacts(model, runtimes, async |repo| {
        let info = fetch(repo).await?;
        anyhow::ensure!(
            info.sha.len() == 40 && info.sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "Expected a full Hugging Face commit hash"
        );
        Ok(info)
    })
    .await?;
    anyhow::ensure!(
        artifacts.iter().all(|a| a.size_bytes > 0),
        "Missing artifact size"
    );
    let manifest = manifests::generated_llmfit_model_manifest(profile_id, artifacts, runtimes)?;
    let json = serde_json::to_string_pretty(&manifest)?;
    manifests::parse_model_manifest_json(&json)?;
    Ok(json)
}

fn model_update_manifest(
    profile: &Profile,
    model: &llmfit_core::LlmModel,
    repo: &str,
    info: &HfModelInfo,
    runtimes: &manifests::RuntimeManifestStore,
) -> anyhow::Result<ModelManifest> {
    let quant = profile.installed_quant(None);
    let artifacts = discovery_artifacts(model, repo, info, runtimes, quant.as_deref())?;
    let mut manifest =
        manifests::generated_manifest_for_model(model, &profile.profile_id, artifacts, runtimes)?;
    manifest.model_id.clone_from(&profile.model_id);
    Ok(manifest)
}

async fn install_generated_llmfit_manifest(
    state: &SharedState,
    profile_id: &str,
) -> anyhow::Result<(Vec<String>, Vec<UseCaseConflict>)> {
    let runtimes = manifests::RuntimeManifestStore::load()?;
    let model = manifests::find_generated_llmfit_catalog_model(profile_id, &runtimes)
        .ok_or_else(|| anyhow::anyhow!("manifest not found"))?;
    install_resolved_profile(state, profile_id, async {
        let (repo, artifacts) =
            resolve_llmfit_hf_artifacts(model, &runtimes, fetch_hf_model_info).await?;
        let manifest =
            manifests::generated_llmfit_model_manifest(profile_id, artifacts, &runtimes)?;
        Ok((manifest, InstallOrigin::Discovered(repo)))
    })
    .await
}

async fn resolve_llmfit_hf_artifacts(
    model: &llmfit_core::LlmModel,
    runtimes: &manifests::RuntimeManifestStore,
    mut fetch: impl AsyncFnMut(&str) -> anyhow::Result<HfModelInfo>,
) -> anyhow::Result<(String, Vec<ManifestArtifact>)> {
    let prefer_projector = runtimes.prefers_projector(model);
    let mut fallback = None;
    let mut last_error = None;
    for repo in discovery_repos(model, runtimes) {
        let result = match fetch(repo).await {
            Ok(info) => discovery_artifacts(model, repo, &info, runtimes, None),
            Err(error) => Err(error),
        };
        match result {
            Ok(artifacts) if prefer_projector && !artifacts.iter().any(|a| a.role == "mmproj") => {
                fallback.get_or_insert_with(|| (repo.to_owned(), artifacts));
            }
            Ok(artifacts) => return Ok((repo.to_owned(), artifacts)),
            Err(error) => last_error = Some(error),
        }
    }
    fallback.ok_or_else(|| {
        last_error.unwrap_or_else(|| anyhow::anyhow!("{} has no source repositories", model.name))
    })
}

fn discovery_artifacts(
    model: &llmfit_core::LlmModel,
    repo: &str,
    info: &HfModelInfo,
    runtimes: &manifests::RuntimeManifestStore,
    installed_quant: Option<&str>,
) -> anyhow::Result<Vec<ManifestArtifact>> {
    anyhow::ensure!(
        !info.sha.trim().is_empty(),
        "Hugging Face model metadata is missing a repository revision"
    );
    if let Some((rule, variant)) = runtimes.whisper_model(model) {
        let filename = rule.filename(variant);
        let lfs = info
            .siblings
            .iter()
            .find(|file| file.rfilename == filename)
            .and_then(|file| file.lfs.as_ref())
            .with_context(|| format!("missing {filename} or its LFS checksum"))?;
        return Ok(vec![ManifestArtifact {
            role: "model".into(),
            filename: "model.bin".into(),
            url: hf_resolve_url_at_revision(repo, &info.sha, &filename),
            sha256: lfs.sha256.clone(),
            size_bytes: lfs.size,
        }]);
    }
    let quant = installed_quant.unwrap_or_else(|| runtimes.model_quantization(model));
    let required = runtimes.requires_projector(model);
    let artifacts = hf_artifacts_from_model_info(
        repo,
        quant,
        info,
        required || runtimes.prefers_projector(model),
    )?;
    anyhow::ensure!(
        !required || artifacts.iter().any(|a| a.role == "mmproj"),
        "vision tasks require a GGUF projector with an LFS checksum"
    );
    Ok(artifacts)
}

async fn fetch_hf_model_info(repo: &str) -> anyhow::Result<HfModelInfo> {
    let url = format!(
        "https://huggingface.co/api/models/{}?blobs=true",
        hf_path(repo)
    );
    let body = reqwest::get(url).await?.error_for_status()?.text().await?;
    serde_json::from_str(&body).context("parse Hugging Face model metadata")
}

fn hf_artifacts_from_model_info(
    repo: &str,
    quantization: &str,
    info: &HfModelInfo,
    include_projector: bool,
) -> anyhow::Result<Vec<ManifestArtifact>> {
    let files = select_hf_model_files(quantization, &info.siblings)?;
    if info.sha.trim().is_empty() {
        anyhow::bail!("Hugging Face model metadata is missing a repository revision");
    }
    let revision = &info.sha;
    let count = files.len();
    let mut artifacts = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let part = index + 1;
        let lfs = file.lfs.as_ref().context("missing model LFS checksum")?;
        artifacts.push(ManifestArtifact {
            role: if index == 0 {
                "model".into()
            } else {
                format!("model_shard_{part:05}")
            },
            url: hf_resolve_url_at_revision(repo, revision, &file.rfilename),
            filename: if count == 1 {
                "model.gguf".into()
            } else {
                format!("model-{part:05}-of-{count:05}.gguf")
            },
            sha256: lfs.sha256.clone(),
            size_bytes: lfs.size,
        });
    }

    if include_projector
        && let Some(mmproj_file) = select_hf_mmproj_file(&files[0].rfilename, &info.siblings)?
    {
        let mmproj_lfs = mmproj_file
            .lfs
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("selected mmproj file has no LFS checksum"))?;
        artifacts.push(ManifestArtifact {
            role: "mmproj".to_string(),
            url: hf_resolve_url_at_revision(repo, revision, &mmproj_file.rfilename),
            filename: "mmproj.gguf".to_string(),
            sha256: mmproj_lfs.sha256.clone(),
            size_bytes: mmproj_lfs.size,
        });
    }

    Ok(artifacts)
}

fn select_hf_model_files<'a>(
    quantization: &str,
    siblings: &'a [HfSibling],
) -> anyhow::Result<Vec<&'a HfSibling>> {
    let quant_key = hf_match_key(quantization);
    if quant_key.is_empty() {
        anyhow::bail!("model quantization is empty");
    }
    let candidates: Vec<_> = siblings
        .iter()
        .filter(|sibling| is_model_gguf_candidate(sibling))
        .filter(
            |sibling| match manifests::gguf_quantization(&sibling.rfilename) {
                Some(actual) => hf_match_key(&actual) == quant_key,
                None => false,
            },
        )
        .collect::<Vec<_>>();
    if let Some(single) = candidates
        .iter()
        .filter(|s| !aileron_runtime::gguf::ShardName::requires_siblings(&s.rfilename))
        .min_by_key(|s| hf_file_score(&s.rfilename))
    {
        return Ok(vec![*single]);
    }
    let mut sets = HashMap::new();
    for file in candidates {
        if let Some(shard) = aileron_runtime::gguf::ShardName::parse(&file.rfilename) {
            sets.entry((shard.prefix, shard.total))
                .or_insert_with(Vec::new)
                .push((shard.part, file));
        }
    }
    if let Some((_, parts)) = sets
        .into_iter()
        .filter_map(|((prefix, total), mut parts)| {
            parts.sort_unstable_by_key(|(part, _)| *part);
            let complete = |parts: &[(usize, &HfSibling)]| {
                parts.len() == total && parts.iter().zip(1..).all(|((part, _), n)| *part == n)
            };
            if !complete(&parts) {
                let mut spellings = HashMap::new();
                for (part, file) in parts {
                    let name = aileron_runtime::gguf::ShardName::parse(&file.rfilename)?;
                    spellings
                        .entry(name.installed_filename(1))
                        .or_insert_with(Vec::new)
                        .push((part, file));
                }
                let canonical = format!("{prefix}-00001-of-{total:05}.gguf");
                parts = spellings
                    .into_iter()
                    .filter(|(_, group)| complete(group))
                    .min_by(|(a, _), (b, _)| (a != &canonical, a).cmp(&(b != &canonical, b)))?
                    .1;
            }
            Some(((hf_file_score(prefix), total, prefix), parts))
        })
        .min_by(|a, b| a.0.cmp(&b.0))
    {
        return Ok(parts.into_iter().map(|(_, file)| file).collect());
    }
    anyhow::bail!(
        "no GGUF file matches quantization {quantization} as a single file or complete shard set"
    )
}

fn gguf_model_key(path: &str) -> String {
    let filename = path.rsplit('/').next().unwrap_or(path);
    let stem = aileron_runtime::gguf::ShardName::model_stem(filename).unwrap_or_default();
    let stem = stem.to_ascii_lowercase();
    let key = stem
        .split(['-', '_', '.'])
        .filter(|part| !part.is_empty() && *part != "mmproj")
        .collect::<Vec<_>>()
        .join("-");
    let Some(quant) = manifests::gguf_quantization(filename) else {
        return key;
    };
    let quant = quant.to_ascii_lowercase().replace('_', "-");
    if key == quant {
        return String::new();
    }
    key.strip_suffix(&format!("-{quant}"))
        .or_else(|| key.strip_prefix(&format!("{quant}-")))
        .unwrap_or(&key)
        .to_owned()
}

fn select_hf_mmproj_file<'a>(
    weights: &str,
    siblings: &'a [HfSibling],
) -> anyhow::Result<Option<&'a HfSibling>> {
    let model = gguf_model_key(weights);
    let directory = Path::new(weights).parent().unwrap_or(Path::new(""));
    let mut candidates = siblings
        .iter()
        .filter(|sibling| sibling.has_checksum())
        .filter(|sibling| {
            sibling
                .gguf_filename()
                .is_some_and(|name| name.contains("mmproj"))
        })
        .filter_map(|sibling| {
            let path = Path::new(&sibling.rfilename);
            let parent = path.parent()?;
            let base = if parent.ends_with("mmproj") {
                parent.parent()?
            } else {
                parent
            };
            let key = gguf_model_key(&sibling.rfilename);
            if !directory.starts_with(base) || (!key.is_empty() && key != model) {
                return None;
            }
            let rank = (
                key.is_empty(),
                std::cmp::Reverse(base.components().count()),
                hf_file_score(&sibling.rfilename),
            );
            Some((rank, sibling))
        })
        .peekable();
    if candidates.peek().is_none() {
        return Ok(None);
    }
    candidates
        .filter(|(_, s)| !aileron_runtime::gguf::ShardName::requires_siblings(&s.rfilename))
        .min_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, sibling)| Some(sibling))
        .context("no complete single-file GGUF projector with an LFS checksum")
}

fn is_model_gguf_candidate(sibling: &HfSibling) -> bool {
    if !sibling.has_checksum() {
        return false;
    }
    !sibling.rfilename.contains("/.")
        && sibling
            .gguf_filename()
            .is_some_and(|name| !name.contains("mmproj"))
}

fn hf_file_score(filename: &str) -> (usize, usize, String) {
    let path_depth = filename.matches('/').count();
    (path_depth, filename.len(), filename.to_ascii_lowercase())
}

fn hf_match_key(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn hf_resolve_url_at_revision(repo: &str, revision: &str, filename: &str) -> String {
    format!(
        "https://huggingface.co/{}/resolve/{}/{}",
        hf_path(repo),
        percent_encode_path_segment(revision),
        hf_path(filename)
    )
}

fn hf_path(path: &str) -> String {
    path.split('/')
        .map(percent_encode_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn percent_encode_path_segment(segment: &str) -> String {
    let mut encoded = String::new();
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

async fn install_manifest_data(
    state: &SharedState,
    manifest: ModelManifest,
) -> anyhow::Result<(Vec<String>, Vec<UseCaseConflict>)> {
    let profile_id = manifest.profile_id.clone();
    install_resolved_profile(state, &profile_id, async {
        Ok((manifest, InstallOrigin::Explicit))
    })
    .await
}

async fn install_resolved_profile(
    state: &SharedState,
    profile_id: &str,
    resolve: impl Future<Output = anyhow::Result<(ModelManifest, InstallOrigin)>>,
) -> anyhow::Result<(Vec<String>, Vec<UseCaseConflict>)> {
    manifests::validate_profile_id(profile_id)?;
    begin_install(state, profile_id, 0).await?;
    let prepared = async {
        let (manifest, origin) = during_install(state, profile_id, resolve).await?;
        ensure_install_not_cancelled(state, profile_id).await?;
        let directory = prepare_model_install(state, &manifest).await?;
        Ok((manifest, origin, directory))
    }
    .await;
    let (manifest, origin, directory) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            finish_install(state, profile_id, None).await;
            return Err(error);
        }
    };
    let result = install_manifest_data_inner(state, manifest, origin, directory).await;
    finish_install(
        state,
        profile_id,
        result.as_ref().err().map(|error| error.to_string()),
    )
    .await;
    result
}

async fn prepare_model_install(
    state: &SharedState,
    manifest: &ModelManifest,
) -> anyhow::Result<PathBuf> {
    manifests::validate_model_id(&manifest.model_id)?;
    let total_bytes = manifests::artifact_size_bytes(&manifest.artifacts)?;
    let total_bytes = if manifest.artifacts.iter().any(|a| a.size_bytes == 0) {
        0
    } else {
        total_bytes
    };
    let legacy = crate::profiles::model_dir(&manifest.model_id);
    let directory = model_install_directory(&manifest.model_id)?;
    let revision = artifact_revision_dir(&directory, &manifest.artifacts)?;
    let mut paths = vec![directory.clone(), revision];
    if directory != legacy && !manifest.model_id.starts_with(".aileron-") && legacy.is_dir() {
        paths.push(legacy);
    }
    configure_model_install(
        state,
        &manifest.profile_id,
        &manifest.model_id,
        paths,
        total_bytes,
    )
    .await?;
    Ok(directory)
}

async fn install_manifest_data_inner(
    state: &SharedState,
    manifest: ModelManifest,
    origin: InstallOrigin,
    directory: PathBuf,
) -> anyhow::Result<(Vec<String>, Vec<UseCaseConflict>)> {
    manifests::validate_use_cases(&manifest.use_cases)?;
    let mut profile = manifest.clone().into_profile(directory.clone());
    let update_epoch = match origin {
        InstallOrigin::Explicit => None,
        InstallOrigin::Discovered(repo) => {
            profile.discovery_repo = Some(repo);
            None
        }
        InstallOrigin::Update { repo, epoch } => {
            profile.discovery_repo = repo;
            Some(epoch)
        }
    };
    validate_profile_use_case_compatibility(&profile)?;

    let runtime_images = {
        let _removal = RUNTIME_REMOVAL.lock().await;
        let catalog = manifests::RuntimeManifestStore::load()?;
        let mut guard = state.0.lock().await;
        let runtime_images = catalog
            .candidates_for_profile(&profile, guard.variant)
            .into_iter()
            .map(|candidate| candidate.image_ref)
            .collect::<Vec<_>>();
        if runtime_images.is_empty() {
            anyhow::bail!(runtime_support_error_string(&guard, &profile.runtime_id));
        }
        catalog.record_runtime_images(&mut profile);
        guard
            .installing_profiles
            .get_mut(&profile.profile_id)
            .context("no active profile install")?
            .runtime_refs
            .clone_from(&runtime_images);
        runtime_images
    };

    let installed = install_model_files(
        state,
        &manifest.profile_id,
        &directory,
        Some(&manifest.model_id),
        &manifest.artifacts,
        &runtime_images,
    )
    .await?;
    profile.artifact_path = installed.path.clone();
    ensure_install_not_cancelled(state, &manifest.profile_id).await?;
    register_profile(state, profile, installed, update_epoch).await
}

fn open_model_parent(root: &Path, relative_path: &Path) -> anyhow::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut parent = open(root, flags, Mode::empty())?;
    let parents = relative_path.parent().context("missing model parent")?;
    for component in parents.components() {
        let std::path::Component::Normal(component) = component else {
            anyhow::bail!("invalid model directory: {}", relative_path.display());
        };
        parent = openat(&parent, component, flags, Mode::empty())?;
        for entry in std::fs::read_dir(format!("/proc/self/fd/{}", parent.as_raw_fd()))? {
            let entry = entry?;
            if !entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".aileron-")
                && !entry.file_type()?.is_dir()
            {
                anyhow::bail!(
                    "model parent contains files: {}",
                    Path::new(component).display()
                );
            }
        }
    }
    Ok(parent)
}

async fn begin_install(
    state: &SharedState,
    profile_id: &str,
    total_bytes: u64,
) -> anyhow::Result<()> {
    let mut guard = state.0.lock().await;
    if guard.installing_profiles.contains_key(profile_id) {
        anyhow::bail!("install already running for {profile_id}");
    }
    guard
        .recent_installs
        .retain(|(recent_profile_id, _)| recent_profile_id != profile_id);
    guard.installing_profiles.insert(
        profile_id.to_string(),
        InstallRecord {
            artifact_paths: Vec::new(),
            runtime_refs: Vec::new(),
            bytes_pulled: 0,
            total_bytes,
            status: "Starting...".to_string(),
            cancel_requested: false,
            samples: std::collections::VecDeque::from([InstallSample {
                at: chrono::Utc::now(),
                bytes_pulled: 0,
            }]),
        },
    );
    Ok(())
}

async fn configure_model_install(
    state: &SharedState,
    profile_id: &str,
    model_id: &str,
    mut artifact_paths: Vec<PathBuf>,
    total_bytes: u64,
) -> anyhow::Result<()> {
    let _cleanup = model_cleanup::MODEL_CLEANUP.lock().await;
    let mut guard = state.0.lock().await;
    for profile in guard.profiles.all().filter(|p| p.model_id == model_id) {
        if profile
            .artifact_path
            .starts_with(crate::profiles::data_dir().join("models"))
            && !artifact_paths.contains(&profile.artifact_path)
        {
            artifact_paths.push(profile.artifact_path.clone());
        }
    }
    let install = guard
        .installing_profiles
        .get_mut(profile_id)
        .context("no active profile install")?;
    anyhow::ensure!(
        !install.cancel_requested,
        "install cancelled for {profile_id}"
    );
    install.artifact_paths = artifact_paths;
    install.total_bytes = total_bytes;
    Ok(())
}

async fn finish_install(state: &SharedState, profile_id: &str, error: Option<String>) {
    let mut guard = state.0.lock().await;
    let Some(mut install) = guard.installing_profiles.remove(profile_id) else {
        return;
    };
    if let Some(error) = error {
        install.status = format!("Failed: {error}");
        install.cancel_requested = true;
        guard
            .recent_installs
            .push_front((profile_id.to_string(), install));
        while guard.recent_installs.len() > 10 {
            guard.recent_installs.pop_back();
        }
    }
}

fn runtime_download_key(image_ref: &str) -> String {
    format!("runtime:{image_ref}")
}

fn request_cancel_install(guard: &mut crate::state::Inner, profile_id: &str) {
    request_cancel_records(
        &mut guard.installing_profiles,
        &mut guard.runtime_downloads,
        &guard.runtime_download_owners,
        profile_id,
    );
}

fn request_cancel_records(
    installing_profiles: &mut HashMap<String, InstallRecord>,
    runtime_downloads: &mut HashMap<String, InstallRecord>,
    runtime_download_owners: &HashMap<String, String>,
    profile_id: &str,
) {
    if let Some(install) = installing_profiles.get_mut(profile_id) {
        install.cancel_requested = true;
        install.status = "Cancelling...".to_string();
        let runtime_keys = runtime_download_owners
            .iter()
            .filter_map(|(runtime_key, owner)| (owner == profile_id).then_some(runtime_key.clone()))
            .collect::<Vec<_>>();
        for runtime_key in runtime_keys {
            if let Some(download) = runtime_downloads.get_mut(&runtime_key) {
                download.cancel_requested = true;
                download.status = "Cancelling runtime setup...".to_string();
            }
        }
        return;
    }

    if let Some(download) = runtime_downloads.get_mut(profile_id) {
        download.cancel_requested = true;
        download.status = "Cancelling runtime setup...".to_string();
    }
}

async fn begin_runtime_download(
    state: &SharedState,
    image_ref: &str,
    owner_profile_id: Option<&str>,
) -> anyhow::Result<()> {
    let mut guard = state.0.lock().await;
    let key = runtime_download_key(image_ref);
    if guard.runtime_downloads.contains_key(&key) {
        anyhow::bail!("runtime image download already running for {image_ref}");
    }
    guard
        .recent_runtime_downloads
        .retain(|(recent_image_ref, _)| recent_image_ref != &key);
    guard.runtime_downloads.insert(
        key.clone(),
        InstallRecord {
            artifact_paths: Vec::new(),
            runtime_refs: Vec::new(),
            bytes_pulled: 0,
            total_bytes: 0,
            status: "Preparing runtime image...".to_string(),
            cancel_requested: false,
            samples: std::collections::VecDeque::from([InstallSample {
                at: chrono::Utc::now(),
                bytes_pulled: 0,
            }]),
        },
    );
    if let Some(owner_profile_id) = owner_profile_id {
        guard
            .runtime_download_owners
            .insert(key, owner_profile_id.to_string());
    }
    Ok(())
}

async fn finish_runtime_download(
    state: &SharedState,
    image_ref: &str,
    error: Option<String>,
) -> bool {
    let mut guard = state.0.lock().await;
    let key = runtime_download_key(image_ref);
    let Some(mut download) = guard.runtime_downloads.remove(&key) else {
        return false;
    };
    guard.runtime_download_owners.remove(&key);
    let cancelled = download.cancel_requested;
    if let Some(error) = error {
        download.status = format!("Failed: {error}");
        guard.recent_runtime_downloads.push_front((key, download));
        while guard.recent_runtime_downloads.len() > 10 {
            guard.recent_runtime_downloads.pop_back();
        }
    }
    cancelled
}

async fn update_install_status(state: &SharedState, profile_id: &str, status: &str) {
    let mut guard = state.0.lock().await;
    if let Some(install) = guard.installing_profiles.get_mut(profile_id) {
        install.status = status.to_string();
    }
}

async fn add_install_bytes(
    state: &SharedState,
    profile_id: &str,
    bytes: u64,
) -> anyhow::Result<()> {
    let mut guard = state.0.lock().await;
    let Some(install) = guard.installing_profiles.get_mut(profile_id) else {
        anyhow::bail!("install no longer active for {profile_id}");
    };
    if install.cancel_requested {
        anyhow::bail!("install cancelled for {profile_id}");
    }
    install.bytes_pulled = install.bytes_pulled.saturating_add(bytes);
    let now = chrono::Utc::now();
    install.samples.push_back(InstallSample {
        at: now,
        bytes_pulled: install.bytes_pulled,
    });
    while install.samples.len() > 2
        && install
            .samples
            .front()
            .map(|sample| (now - sample.at).num_seconds() > 10)
            .unwrap_or(false)
    {
        install.samples.pop_front();
    }
    while install.samples.len() > 20 {
        install.samples.pop_front();
    }
    Ok(())
}

async fn set_install_bytes(
    state: &SharedState,
    profile_id: &str,
    bytes: u64,
) -> anyhow::Result<()> {
    let mut guard = state.0.lock().await;
    let Some(install) = guard.installing_profiles.get_mut(profile_id) else {
        anyhow::bail!("install no longer active for {profile_id}");
    };
    if install.cancel_requested {
        anyhow::bail!("install cancelled for {profile_id}");
    }
    if install.bytes_pulled == bytes {
        return Ok(());
    }
    install.bytes_pulled = bytes;
    install.samples.clear();
    install.samples.push_back(InstallSample {
        at: chrono::Utc::now(),
        bytes_pulled: bytes,
    });
    Ok(())
}

fn install_bytes_per_second(install: &InstallRecord) -> u64 {
    let Some(first) = install.samples.front() else {
        return 0;
    };
    let Some(last) = install.samples.back() else {
        return 0;
    };
    let elapsed_ms = (last.at - first.at).num_milliseconds();
    if elapsed_ms <= 0 || last.bytes_pulled <= first.bytes_pulled {
        return 0;
    }
    ((last.bytes_pulled - first.bytes_pulled) as f64 / (elapsed_ms as f64 / 1000.0)) as u64
}

fn install_eta_seconds(install: &InstallRecord, bytes_per_second: u64) -> i64 {
    if install.total_bytes == 0
        || install.bytes_pulled >= install.total_bytes
        || bytes_per_second == 0
    {
        return -1;
    }
    let remaining = install.total_bytes - install.bytes_pulled;
    remaining.div_ceil(bytes_per_second) as i64
}

async fn ensure_install_not_cancelled(state: &SharedState, profile_id: &str) -> anyhow::Result<()> {
    let guard = state.0.lock().await;
    if guard
        .installing_profiles
        .get(profile_id)
        .map(|install| install.cancel_requested)
        .unwrap_or(false)
    {
        anyhow::bail!("install cancelled for {profile_id}");
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("runtime image pull cancelled for {0}")]
struct RuntimePullCancelled(String);

async fn pull_runtime_image(
    state: &SharedState,
    image_ref: &str,
    owner_profile_id: Option<&str>,
) -> anyhow::Result<()> {
    let (store, system) = {
        let pool = state.2.lock().await;
        (pool.oci_store.clone(), pool.system_oci_store.clone())
    };
    if crate::container::runtime_image_installed(&store, &system, image_ref) {
        return Ok(());
    }
    let key = crate::container::store_key(image_ref);
    if activation_journal(&store, &key).try_exists()? {
        let user = store.clone();
        tokio::task::spawn_blocking(move || {
            let lock = activation::pull_lock(&user)?;
            lock.lock()?;
            let _guard = blob_cache::lock();
            activation::recover(&user, &key)
        })
        .await??;
        if crate::container::runtime_image_installed(&store, &system, image_ref) {
            return Ok(());
        }
    }

    if image_ref.starts_with("localhost/") {
        anyhow::bail!("local runtime rootfs is not installed: {image_ref}");
    }

    begin_runtime_download(state, image_ref, owner_profile_id).await?;
    let result = pull_runtime_image_unconditional(
        &store,
        image_ref,
        Some(state.clone()),
        owner_profile_id.map(str::to_string),
    )
    .await;
    let cancelled = finish_runtime_download(
        state,
        image_ref,
        result.as_ref().err().map(|e| e.to_string()),
    )
    .await;
    if cancelled {
        result.context(RuntimePullCancelled(image_ref.to_owned()))
    } else {
        result
    }
}

async fn pull_runtime_image_candidates(
    state: &SharedState,
    image_refs: &[String],
    owner_profile_id: Option<&str>,
) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    for image_ref in image_refs {
        match pull_runtime_image(state, image_ref, owner_profile_id).await {
            Ok(()) => return Ok(()),
            Err(error) if error.is::<RuntimePullCancelled>() => return Err(error),
            Err(error) => errors.push(format!("{image_ref}: {error:#}")),
        }
    }

    anyhow::bail!(
        "failed to prepare any runtime image: {}",
        errors.join(" | ")
    )
}

async fn pull_runtime_image_unconditional(
    store: &Path,
    image_ref: &str,
    state: Option<SharedState>,
    owner_profile_id: Option<String>,
) -> anyhow::Result<()> {
    let store = store.to_path_buf();
    let image_ref = image_ref.to_string();
    tokio::task::spawn_blocking(move || {
        pull_runtime_image_blocking(&store, &image_ref, state, owner_profile_id)
    })
    .await
    .context("runtime image pull task failed")?
}

fn pull_runtime_image_blocking(
    store: &Path,
    image_ref: &str,
    state: Option<SharedState>,
    owner_profile_id: Option<String>,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(store.join("rootfs"))?;
    std::fs::create_dir_all(store.join("metadata"))?;
    std::fs::create_dir_all(store.join("tmp"))?;
    let pull_lock = activation::pull_lock(store)?;
    pull_lock.lock_shared()?;

    let key = crate::container::store_key(image_ref);
    let oci_layout = store
        .join("tmp")
        .join(format!("oci-layout-{}", Uuid::new_v4()));
    let rootfs_tmp = store.join("tmp").join(format!("rootfs-{}", Uuid::new_v4()));

    let result = (|| {
        ensure_runtime_pull_not_cancelled(state.as_ref(), image_ref, owner_profile_id.as_deref())?;
        let inspected = remote_runtime_manifest(image_ref).ok();
        blob_cache::seed(
            store,
            &oci_layout,
            inspected.as_ref().map(|(_, manifest)| manifest),
        )?;
        let cancel_check =
            runtime_pull_cancel_check(state.clone(), image_ref, owner_profile_id.clone());
        copy_image_to_oci_layout(
            inspected
                .as_ref()
                .map_or(image_ref, |(reference, _)| reference),
            &oci_layout,
            |progress| {
                if let Some(state) = state.as_ref() {
                    update_runtime_download_sync(state, image_ref, progress);
                }
            },
            inspected.as_ref().map(|(_, manifest)| manifest),
            cancel_check,
        )?;
        ensure_runtime_pull_not_cancelled(state.as_ref(), image_ref, owner_profile_id.as_deref())?;
        let manifest = read_selected_manifest(&oci_layout)?;
        if let Some(state) = state.as_ref() {
            update_runtime_download_sync(
                state,
                image_ref,
                RuntimePullProgress::Status("Unpacking runtime image...".to_string()),
            );
        }
        std::fs::create_dir_all(&rootfs_tmp)?;
        ensure_runtime_pull_not_cancelled(state.as_ref(), image_ref, owner_profile_id.as_deref())?;
        render_oci_layout_dir(&oci_layout, &rootfs_tmp)?;
        ensure_runtime_pull_not_cancelled(state.as_ref(), image_ref, owner_profile_id.as_deref())?;
        let labels = read_image_config_labels(&oci_layout, &manifest).unwrap_or_default();

        let _guard = blob_cache::lock();
        blob_cache::retain(store, &oci_layout, &manifest)?;
        let installed = replace_runtime_rootfs(store, &key, &rootfs_tmp, || {
            write_runtime_metadata(image_ref, &manifest, &labels, store, &key)
        });
        if let Err(error) = blob_cache::prune_locked(store) {
            tracing::warn!(%error, "could not prune runtime blob cache");
        }
        installed
    })();

    finish_runtime_pull_cleanup(result, &[&oci_layout, &rootfs_tmp])
}

fn finish_runtime_pull_cleanup(
    mut result: anyhow::Result<()>,
    paths: &[&Path],
) -> anyhow::Result<()> {
    for path in paths {
        if let Err(error) = remove_runtime_tree(path) {
            let message = format!(
                "failed to clean runtime directory {}: {error}",
                path.display()
            );
            tracing::warn!("{message}");
            result = match result {
                Ok(()) => Err(anyhow::anyhow!(message)),
                Err(original) => Err(original.context(message)),
            };
        }
    }
    result
}

fn runtime_pull_cancel_check(
    state: Option<SharedState>,
    image_ref: &str,
    owner_profile_id: Option<String>,
) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
    let state = state?;
    let image_ref = image_ref.to_string();
    Some(Arc::new(move || {
        runtime_pull_is_cancelled(&state, &image_ref, owner_profile_id.as_deref())
    }))
}

fn ensure_runtime_pull_not_cancelled(
    state: Option<&SharedState>,
    image_ref: &str,
    owner_profile_id: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(state) = state
        && runtime_pull_is_cancelled(state, image_ref, owner_profile_id)
    {
        anyhow::bail!("runtime image pull cancelled for {image_ref}");
    }
    Ok(())
}

fn runtime_pull_is_cancelled(
    state: &SharedState,
    image_ref: &str,
    owner_profile_id: Option<&str>,
) -> bool {
    let mut guard = state.0.blocking_lock();
    let key = runtime_download_key(image_ref);
    let runtime_cancelled = guard
        .runtime_downloads
        .get(&key)
        .map(|download| download.cancel_requested)
        .unwrap_or(false);
    let profile_cancelled = owner_profile_id
        .and_then(|profile_id| guard.installing_profiles.get(profile_id))
        .map(|install| install.cancel_requested)
        .unwrap_or(false);
    if profile_cancelled && let Some(download) = guard.runtime_downloads.get_mut(&key) {
        download.cancel_requested = true;
        download.status = "Cancelling runtime setup...".to_string();
    }
    runtime_cancelled || profile_cancelled
}

enum RuntimePullProgress {
    Status(String),
    Bytes { pulled: u64, total: u64 },
}

fn update_runtime_download_sync(
    state: &SharedState,
    image_ref: &str,
    progress: RuntimePullProgress,
) {
    let mut guard = state.0.blocking_lock();
    let key = runtime_download_key(image_ref);
    let Some(download) = guard.runtime_downloads.get_mut(&key) else {
        return;
    };
    if download.cancel_requested {
        return;
    }
    match progress {
        RuntimePullProgress::Status(status) => {
            if status.contains("Unpacking") || status.contains("Finalizing") {
                download.bytes_pulled = 0;
                download.total_bytes = 0;
                download.samples.clear();
            }
            download.status = status;
        }
        RuntimePullProgress::Bytes { pulled, total } => {
            if download.status == "Preparing runtime image..." {
                download.samples.clear();
            }
            download.status = if total == 0 {
                "Copying runtime image blobs..."
            } else {
                "Pulling runtime image..."
            }
            .to_string();
            download.total_bytes = total;
            download.bytes_pulled = pulled;
            download.samples.push_back(InstallSample {
                at: chrono::Utc::now(),
                bytes_pulled: download.bytes_pulled,
            });
            while download.samples.len() > 20 {
                download.samples.pop_front();
            }
        }
    }
}

fn copy_image_to_oci_layout(
    image_ref: &str,
    oci_layout: &Path,
    mut on_progress: impl FnMut(RuntimePullProgress),
    manifest: Option<&OciManifest>,
    cancel_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
) -> anyhow::Result<()> {
    let source = transport_ref(image_ref);
    let destination = format!("oci:{}:image", oci_layout.display());
    let cached = sample_runtime_blob_bytes(oci_layout, manifest)?;
    std::fs::create_dir_all(oci_layout)?;
    let lease = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(oci_layout.join("copy.lock"))?;
    lease.lock_shared()?;
    let mut child = std::process::Command::new("skopeo")
        .stdin(Stdio::from(lease))
        .args([
            "copy",
            "--override-os",
            "linux",
            "--override-arch",
            oci_arch(std::env::consts::ARCH),
            &source,
            &destination,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run skopeo for {image_ref}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("failed to capture skopeo progress"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("failed to capture skopeo errors"))?;
    let stderr_reader = thread::spawn(move || read_stream_to_string(stderr));
    let stdout_reader = thread::spawn(move || read_stream_to_string(stdout));
    let mut pulled = 0;
    let mut total = manifest
        .and_then(runtime_blob_total)
        .unwrap_or(0)
        .saturating_sub(cached);
    let mut cancelled = false;
    let result = loop {
        if cancel_check.as_ref().is_some_and(|check| check()) {
            cancelled = true;
            let _ = child.kill();
            break child.wait();
        }
        match sample_runtime_blob_bytes(oci_layout, manifest) {
            Ok(bytes) => pulled = pulled.max(bytes.saturating_sub(cached)),
            Err(_) => total = 0,
        }
        if pulled > total {
            total = 0;
        }
        on_progress(RuntimePullProgress::Bytes { pulled, total });
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => thread::sleep(Duration::from_millis(250)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(error);
            }
        }
    };
    let progress_log = stdout_reader.join();
    let error_log = stderr_reader.join();
    let progress_log =
        progress_log.map_err(|_| anyhow::anyhow!("skopeo output reader panicked"))??;
    let error_log = error_log.map_err(|_| anyhow::anyhow!("skopeo error reader panicked"))??;
    if cancelled {
        anyhow::bail!("runtime image pull cancelled for {image_ref}");
    }
    if !result?.success() {
        anyhow::bail!(
            "skopeo copy failed for {image_ref}: {}",
            [progress_log.as_str(), error_log.as_str()]
                .into_iter()
                .filter(|log| !log.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    if let Ok(bytes) = sample_runtime_blob_bytes(oci_layout, manifest) {
        pulled = pulled.max(bytes.saturating_sub(cached));
        if pulled > total {
            total = 0;
        }
        on_progress(RuntimePullProgress::Bytes { pulled, total });
    }
    on_progress(RuntimePullProgress::Status(
        "Finalizing runtime image...".to_string(),
    ));
    Ok(())
}

fn read_stream_to_string(mut reader: impl Read) -> anyhow::Result<String> {
    let mut buffer = String::new();
    reader.read_to_string(&mut buffer)?;
    Ok(buffer)
}

fn remote_runtime_manifest(image_ref: &str) -> anyhow::Result<(String, OciManifest)> {
    use sha2::{Digest, Sha256};

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut raw = skopeo_raw_manifest_with_timeout(
        image_ref,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    if let Some((_, expected)) = image_ref.split_once('@') {
        anyhow::ensure!(
            format!("sha256:{}", hex_digest(&Sha256::digest(&raw))) == expected,
            "source manifest digest mismatch"
        );
    }
    let value: serde_json::Value = serde_json::from_slice(&raw)?;
    let digest = if value.get("layers").is_some() {
        selected_manifest_digest_from_raw(&raw)?
    } else {
        let index: OciIndex = serde_json::from_value(value)?;
        let mut candidates = index
            .manifests
            .iter()
            .filter(|descriptor| descriptor_matches_host(descriptor));
        let descriptor = candidates.next().context("no manifest for host platform")?;
        // Do not approximate skopeo's variant/compression ranking. Ambiguity falls
        // back to skopeo selection with measured bytes but no manifest-derived total.
        anyhow::ensure!(
            candidates.next().is_none(),
            "ambiguous host platform manifests"
        );
        let digest_ref = image_ref_with_digest(image_ref, &descriptor.digest)
            .context("unsupported image reference")?;
        raw = skopeo_raw_manifest_with_timeout(
            &digest_ref,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        anyhow::ensure!(
            format!("sha256:{}", hex_digest(&Sha256::digest(&raw))) == descriptor.digest,
            "selected manifest digest mismatch"
        );
        descriptor.digest.clone()
    };
    let manifest: OciManifest = serde_json::from_slice(&raw)?;
    Ok((
        image_ref_with_digest(image_ref, &digest).context("unsupported image reference")?,
        manifest,
    ))
}

fn runtime_blob_total(manifest: &OciManifest) -> Option<u64> {
    if !matches!(
        manifest.media_type.as_str(),
        "application/vnd.oci.image.manifest.v1+json"
            | "application/vnd.docker.distribution.manifest.v2+json"
    ) || !matches!(
        manifest.config.media_type.as_str(),
        "application/vnd.oci.image.config.v1+json"
            | "application/vnd.docker.container.image.v1+json"
    ) || manifest.layers.iter().any(|layer| {
        !matches!(
            layer.media_type.as_str(),
            "application/vnd.oci.image.layer.v1.tar+gzip"
                | "application/vnd.docker.image.rootfs.diff.tar.gzip"
        )
    }) {
        return None;
    }
    let mut sizes = HashMap::new();
    let mut total = 0u64;
    for descriptor in manifest.blobs() {
        let hash = descriptor.digest.strip_prefix("sha256:")?;
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let size = descriptor.size?;
        if let Some(previous) = sizes.insert(&descriptor.digest, size) {
            if previous != size {
                return None;
            }
        } else {
            total = total.checked_add(size)?;
        }
    }
    (total <= i64::MAX as u64).then_some(total)
}

fn sample_runtime_blob_bytes(layout: &Path, manifest: Option<&OciManifest>) -> anyhow::Result<u64> {
    // Read temporary files first: a concurrent rename may then expose the same inode
    // at its digest path. Count its largest observed length only once.
    let mut largest_size_by_inode = HashMap::new();
    let mut sample_blob = |path: PathBuf| -> std::io::Result<()> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => {
                let length = largest_size_by_inode
                    .entry((metadata.dev(), metadata.ino()))
                    .or_insert(0u64);
                *length = (*length).max(metadata.len());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    };

    match std::fs::read_dir(layout) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("oci-put-blob")
                {
                    sample_blob(entry.path())?;
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    }
    let destination = read_selected_manifest(layout).ok();
    for manifest in manifest.into_iter().chain(destination.as_ref()) {
        for descriptor in manifest.blobs() {
            sample_blob(blob_path(layout, &descriptor.digest)?)?;
        }
    }
    if manifest.and_then(runtime_blob_total).is_none() {
        #[derive(Deserialize)]
        struct MetadataBlob {
            layers: Option<serde::de::IgnoredAny>,
            manifests: Option<serde::de::IgnoredAny>,
        }
        match std::fs::read_dir(layout.join("blobs/sha256")) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry?.path();
                    if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
                        continue;
                    }
                    let file = match std::fs::File::open(&path) {
                        Ok(file) => file,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error.into()),
                    };
                    let metadata =
                        serde_json::from_reader::<_, MetadataBlob>(std::io::BufReader::new(file));
                    if metadata.is_ok_and(|metadata| {
                        metadata.layers.is_some() || metadata.manifests.is_some()
                    }) {
                        continue;
                    }
                    sample_blob(path)?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(largest_size_by_inode
        .values()
        .fold(0u64, |total, size| total.saturating_add(*size)))
}

fn remote_selected_manifest_digest(image_ref: &str) -> anyhow::Result<String> {
    selected_manifest_digest_from_raw(&skopeo_raw_manifest_with_timeout(
        image_ref,
        Duration::from_secs(10),
    )?)
}

fn skopeo_raw_manifest_with_timeout(image_ref: &str, timeout: Duration) -> anyhow::Result<Vec<u8>> {
    let mut child = std::process::Command::new("skopeo")
        .args(["inspect", "--raw", &transport_ref(image_ref)])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("failed to capture skopeo raw inspect output"))?;
    let stdout_reader = thread::spawn(move || {
        let mut stdout = stdout;
        let mut buffer = Vec::new();
        stdout.read_to_end(&mut buffer)?;
        Ok::<_, std::io::Error>(buffer)
    });
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            let stdout = stdout_reader
                .join()
                .map_err(|_| anyhow::anyhow!("skopeo raw inspect output reader panicked"))??;
            if !status.success() {
                anyhow::bail!("skopeo raw inspect failed for {image_ref}");
            }
            return Ok(stdout);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            anyhow::bail!("skopeo raw inspect timed out for {image_ref}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn selected_manifest_digest_from_raw(raw: &[u8]) -> anyhow::Result<String> {
    let value: serde_json::Value = serde_json::from_slice(raw)?;
    if value.get("layers").is_some() {
        use sha2::{Digest, Sha256};

        let digest = Sha256::digest(raw);
        return Ok(format!("sha256:{}", hex_digest(&digest)));
    }

    let index: OciIndex = serde_json::from_value(value)?;
    let descriptor = index
        .manifests
        .iter()
        .find(|descriptor| descriptor_matches_host(descriptor))
        .or_else(|| index.manifests.first())
        .ok_or_else(|| anyhow::anyhow!("OCI index has no manifests"))?;
    Ok(descriptor.digest.clone())
}

fn hex_digest(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn image_ref_with_digest(image_ref: &str, digest: &str) -> Option<String> {
    if image_ref.contains("://") && !image_ref.starts_with("docker://") {
        return None;
    }
    let image_ref = image_ref
        .split_once('@')
        .map_or(image_ref, |(name, _)| name);
    let (prefix, image) = image_ref.rsplit_once('/').unwrap_or(("", image_ref));
    let image = image.rsplit_once(':').map_or(image, |(name, _)| name);
    if prefix.is_empty() {
        Some(format!("{image}@{digest}"))
    } else {
        Some(format!("{prefix}/{image}@{digest}"))
    }
}

fn transport_ref(image_ref: &str) -> String {
    // containers/image accepts a digest or a tag, but not both.
    if let Some((_, digest)) = image_ref.split_once('@')
        && let Some(pinned) = image_ref_with_digest(image_ref, digest)
    {
        return format!("docker://{}", pinned.trim_start_matches("docker://"));
    }
    if image_ref.contains("://") {
        image_ref.to_string()
    } else {
        format!("docker://{image_ref}")
    }
}

fn read_selected_manifest(oci_layout: &Path) -> anyhow::Result<OciManifest> {
    let index_path = oci_layout.join("index.json");
    let index: OciIndex = serde_json::from_slice(&std::fs::read(&index_path)?)
        .with_context(|| format!("failed to parse {}", index_path.display()))?;
    let descriptor = index
        .manifests
        .iter()
        .find(|descriptor| descriptor_matches_host(descriptor))
        .or_else(|| index.manifests.first())
        .ok_or_else(|| anyhow::anyhow!("OCI layout has no manifests"))?;
    let manifest_path = blob_path(oci_layout, &descriptor.digest)?;
    let mut manifest: OciManifest = serde_json::from_slice(&std::fs::read(&manifest_path)?)
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
    manifest.digest = Some(descriptor.digest.clone());
    Ok(manifest)
}

fn descriptor_matches_host(descriptor: &OciDescriptor) -> bool {
    let Some(platform) = descriptor.platform.as_ref() else {
        return false;
    };
    platform.os.as_deref() == Some("linux")
        && platform.architecture.as_deref() == Some(oci_arch(std::env::consts::ARCH))
}

fn render_oci_layout_dir(oci_layout: &Path, rootfs: &Path) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(ocirender::convert_dir(oci_layout, rootfs))
        .with_context(|| format!("failed to render OCI layout {}", oci_layout.display()))
}

fn read_image_config_labels(
    oci_layout: &Path,
    manifest: &OciManifest,
) -> anyhow::Result<HashMap<String, String>> {
    let config_path = blob_path(oci_layout, &manifest.config.digest)?;
    let config: OciImageConfig = serde_json::from_slice(&std::fs::read(&config_path)?)
        .with_context(|| format!("failed to parse {}", config_path.display()))?;
    Ok(config
        .config
        .and_then(|config| config.labels)
        .unwrap_or_default())
}

fn write_runtime_metadata(
    image_ref: &str,
    manifest: &OciManifest,
    labels: &HashMap<String, String>,
    store: &Path,
    key: &str,
) -> anyhow::Result<()> {
    let metadata = RuntimeRootfsMetadata {
        image_ref: Some(image_ref.to_string()),
        runtime_id: labels.get("org.aileron.runtime_id").cloned(),
        variant: labels
            .get("org.aileron.variant")
            .cloned()
            .or_else(|| image_ref_variant(image_ref)),
        digest: manifest.digest.clone(),
        cached_blobs: manifest.blobs().map(|blob| blob.digest.clone()).collect(),
    };
    let metadata_dir = store.join("metadata");
    std::fs::create_dir_all(&metadata_dir)?;
    let path = metadata_dir.join(format!("{key}.json"));
    let mut staged = tempfile::NamedTempFile::new_in(&metadata_dir)?;
    serde_json::to_writer_pretty(&mut staged, &metadata)?;
    staged.persist(path)?;
    Ok(())
}

fn blob_path(oci_layout: &Path, digest: &str) -> anyhow::Result<PathBuf> {
    let (algorithm, value) = digest
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("invalid OCI digest {digest}"))?;
    if algorithm != "sha256"
        || !value
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() || ch == '-' || ch == '_')
    {
        anyhow::bail!("unsupported OCI digest {digest}");
    }
    Ok(oci_layout.join("blobs").join(algorithm).join(value))
}

async fn register_profile(
    state: &SharedState,
    profile: Profile,
    installed: InstalledModel,
    update_epoch: Option<u64>,
) -> anyhow::Result<(Vec<String>, Vec<UseCaseConflict>)> {
    if update_epoch.is_some() {
        let catalog = model_update_catalog()?;
        if profile.discovery_repo.is_some() {
            anyhow::ensure!(
                !catalog.ids.contains(&profile.profile_id),
                "This model is now managed by a manifest."
            );
        } else {
            anyhow::ensure!(
                catalog
                    .compatible_pin(&profile)
                    .is_some_and(|pin| same_model_files(&profile, &pin.artifacts)),
                "The catalog changed during the update."
            );
        }
    }
    let mut guard = state.0.lock().await;
    if let Some(epoch) = update_epoch {
        anyhow::ensure!(
            state.current_profile_epoch(&profile.profile_id) == epoch,
            "The installed profile changed during the update."
        );
    }
    let store = crate::profiles::data_dir().join("models");
    let relative_path = profile.artifact_path.strip_prefix(&store)?;
    let parent = open_model_parent(&store, relative_path)
        .context("model directory changed during install")?;
    let current = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()))
        .join(relative_path.file_name().context("missing model name")?);
    verify_model_directory(&current, &installed.directory)
        .context("model directory changed during install")?;
    let profile_id = profile.profile_id.clone();
    manifests::validate_use_cases(&profile.use_cases)?;
    let mut auto_assigned = Vec::new();
    let mut conflicts = Vec::new();
    if update_epoch.is_none() {
        for use_case in &profile.use_cases {
            match super::inference::explicit_profile_for_use_case(&guard, use_case) {
                None if !auto_assigned.contains(use_case) => auto_assigned.push(use_case.clone()),
                None => {}
                Some(current) if current == profile_id => {}
                Some(current) => conflicts.push(UseCaseConflict {
                    use_case: use_case.clone(),
                    current_profile: current.to_string(),
                    new_profile: profile_id.clone(),
                }),
            }
        }
    }
    let crate::state::Inner {
        assignments,
        profiles,
        ..
    } = &mut *guard;
    let publication = profiles.insert(profile, assignments, &auto_assigned)?;
    state.advance_profile_epoch(&mut guard, &profile_id);
    publication.check_durability()?;
    Ok((auto_assigned, conflicts))
}

fn artifact_install_lock(target_dir: &Path) -> anyhow::Result<Arc<tokio::sync::Mutex<()>>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let parent = target_dir
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let key = parent.canonicalize()?.join(
        target_dir
            .file_name()
            .context("model target must have a directory name")?,
    );
    let mut locks = LOCKS.lock().unwrap_or_else(|error| error.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = locks.entry(key).or_default();
    if let Some(lock) = lock.upgrade() {
        return Ok(lock);
    }
    let new_lock = Arc::new(tokio::sync::Mutex::new(()));
    *lock = Arc::downgrade(&new_lock);
    Ok(new_lock)
}

struct ArtifactStagingDir(PathBuf);

impl ArtifactStagingDir {
    fn new(target_dir: &Path) -> std::io::Result<Self> {
        loop {
            let path =
                target_dir.with_file_name(format!(".aileron-install-{}.tmp", Uuid::new_v4()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for ArtifactStagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
async fn install_artifacts(
    state: &SharedState,
    profile_id: &str,
    target_dir: &Path,
    artifacts: &[ManifestArtifact],
) -> anyhow::Result<PathBuf> {
    install_model_files(state, profile_id, target_dir, None, artifacts, &[])
        .await
        .map(|installed| installed.path)
}

async fn during_install<T>(
    state: &SharedState,
    profile_id: &str,
    operation: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::pin!(operation);
    loop {
        tokio::select! {
            result = &mut operation => return result,
            _ = tokio::time::sleep(Duration::from_millis(100)) => ensure_install_not_cancelled(state, profile_id).await?,
        }
    }
}

fn weight_urls(artifact: &ManifestArtifact) -> anyhow::Result<Vec<reqwest::Url>> {
    let config = std::env::var("AILERON_DOWNLOAD_SOURCES").unwrap_or_default();
    download_urls(&artifact.url, &artifact.sha256, &config)
}

fn download_urls(source: &str, sha256: &str, config: &str) -> anyhow::Result<Vec<reqwest::Url>> {
    let original = reqwest::Url::parse(source)?;
    let mut urls = Vec::new();
    for template in config.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (prefix, key) = template
            .rsplit_once('/')
            .context("invalid AILERON_DOWNLOAD_SOURCES entry")?;
        let mut base = reqwest::Url::parse(prefix).context("invalid download mirror URL")?;
        let local = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        anyhow::ensure!(
            (base.scheme() == "https" || (local && base.scheme() == "http"))
                && base.username().is_empty()
                && base.password().is_none()
                && base.query().is_none()
                && base.fragment().is_none(),
            "download mirrors require HTTPS or local HTTP without credentials, query or fragment"
        );
        let path = match key {
            "{sha256}" => sha256.to_ascii_lowercase(),
            "{hf_path}" => {
                if original.origin() != reqwest::Url::parse("https://huggingface.co")?.origin()
                    || !original.path().contains("/resolve/")
                {
                    continue;
                }
                original.path().trim_start_matches('/').to_owned()
            }
            _ => anyhow::bail!("download source must end in /{{sha256}} or /{{hf_path}}"),
        };
        base.set_path(&format!("{}/{path}", base.path().trim_end_matches('/')));
        if base != original && !urls.contains(&base) {
            urls.push(base);
        }
    }
    urls.push(original);
    Ok(urls)
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct InvalidWeight(String);

async fn try_weight_sources<T>(
    artifact: &ManifestArtifact,
    mut fetch: impl AsyncFnMut(reqwest::Url) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut urls = weight_urls(artifact)?.into_iter().peekable();
    while let Some(url) = urls.next() {
        match fetch(url).await {
            Err(error)
                if urls.peek().is_some()
                    && (error.is::<reqwest::Error>()
                        || error.is::<IncompleteWeight>()
                        || error.is::<InvalidWeight>()) =>
            {
                continue;
            }
            result => return result,
        }
    }
    unreachable!("download sources include the original URL")
}

async fn remaining_weight_bytes(partials: &mut [WeightPartial<'_>]) -> anyhow::Result<u64> {
    use sha2::Digest;
    let client = reqwest::Client::new();
    let mut required = 0u64;
    for partial in partials.iter_mut().rev() {
        partial.pending_companion_bytes = required;
        let artifact = partial.artifact;
        let path = &partial.path;
        let saved = match path.symlink_metadata() {
            Ok(meta) if meta.is_file() && meta.nlink() == 1 => meta.len(),
            Ok(_) => anyhow::bail!("invalid saved weight: {}", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        if let Some(source) = &partial.local_source {
            required = required.saturating_add(source.metadata()?.len().saturating_sub(saved));
            continue;
        }
        let mut size = artifact.size_bytes;
        if size == 0 && saved > 0 {
            let mut file = tokio::fs::File::open(path).await?;
            if hex_digest(&hash_file_contents(&mut file).await?.finalize())
                .eq_ignore_ascii_case(&artifact.sha256)
            {
                size = file.metadata().await?.len();
            }
        }
        if size == 0 {
            for url in weight_urls(artifact)? {
                if let Ok(response) = client
                    .head(url.clone())
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await
                    && response.status().is_success()
                {
                    size = response
                        .headers()
                        .get(reqwest::header::CONTENT_LENGTH)
                        .and_then(|h| h.to_str().ok()?.parse().ok())
                        .unwrap_or(0);
                }
                if size == 0
                    && let Ok(response) = client
                        .get(url)
                        .header(reqwest::header::RANGE, "bytes=0-0")
                        .timeout(Duration::from_secs(5))
                        .send()
                        .await
                {
                    size = match response.status() {
                        reqwest::StatusCode::PARTIAL_CONTENT => response
                            .headers()
                            .get(reqwest::header::CONTENT_RANGE)
                            .and_then(|h| {
                                h.to_str().ok()?.strip_prefix("bytes 0-0/")?.parse().ok()
                            }),
                        reqwest::StatusCode::OK => response.content_length(),
                        _ => None,
                    }
                    .unwrap_or(0);
                }
                if size > 0 {
                    break;
                }
            }
        }
        required = required.saturating_add(if size == 0 {
            1
        } else {
            size.saturating_sub(saved)
        });
    }
    Ok(required)
}

#[derive(Debug, thiserror::Error)]
#[error("Not enough disk space for model files. Free at least {0} MiB on the model filesystem.")]
struct InsufficientWeightSpace(u64);

fn available_weight_space(path: &Path) -> anyhow::Result<u64> {
    let fs = rustix::fs::statvfs(path)?;
    Ok(fs.f_bavail.saturating_mul(fs.f_frsize))
}

fn check_weight_space(required: u64, available: u64) -> anyhow::Result<()> {
    anyhow::ensure!(
        required <= available,
        InsufficientWeightSpace(required.saturating_sub(available).div_ceil(1024 * 1024)),
    );
    Ok(())
}

#[derive(Debug)]
struct InstalledModel {
    directory: std::fs::File,
    path: PathBuf,
}

fn open_model_directory(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::DIRECTORY;
    std::fs::File::options()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)
}

fn verify_model_directory(path: &Path, installed: &std::fs::File) -> anyhow::Result<()> {
    let current = open_model_directory(path)?.metadata()?;
    let expected = installed.metadata()?;
    anyhow::ensure!(
        (current.dev(), current.ino()) == (expected.dev(), expected.ino()),
        "model directory changed during install"
    );
    Ok(())
}

fn artifact_revision_dir(base: &Path, artifacts: &[ManifestArtifact]) -> anyhow::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let mut files: Vec<_> = artifacts
        .iter()
        .map(|a| (&a.filename, a.sha256.to_ascii_lowercase()))
        .collect();
    files.sort_unstable();
    let mut digest = Sha256::new();
    digest.update(
        base.file_name()
            .context("missing model directory name")?
            .as_encoded_bytes(),
    );
    digest.update([0]);
    digest.update(serde_json::to_vec(&files)?);
    Ok(base.with_file_name(format!(
        ".aileron-weights-{}",
        hex_digest(&digest.finalize())
    )))
}

fn model_install_directory(model_id: &str) -> anyhow::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let root = crate::profiles::data_dir().join("models");
    let legacy = root.join(model_id);
    crate::assignments::create_directory(&crate::profiles::data_dir())?;
    crate::assignments::create_directory(&root)?;
    let canonical_root = root.canonicalize()?;
    let mut parent = root.clone();
    for component in Path::new(model_id)
        .parent()
        .context("missing model parent")?
        .components()
    {
        parent.push(component);
        match parent.symlink_metadata() {
            Ok(_) => anyhow::ensure!(
                parent.canonicalize()?.starts_with(&canonical_root),
                "model destination is outside the user store: {}",
                parent.display()
            ),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                break;
            }
            Err(error) => return Err(error.into()),
        }
    }
    if legacy.parent() == Some(&root) && !model_id.starts_with(".aileron-") {
        return Ok(legacy);
    }
    let normalized: PathBuf = Path::new(model_id).components().collect();
    let digest = hex_digest(&Sha256::digest(normalized.as_os_str().as_encoded_bytes()));
    Ok(root.join(format!(".aileron-weights-{digest}")))
}

async fn available_revision(
    state: &SharedState,
    profile_id: &str,
    revision: &Path,
) -> anyhow::Result<PathBuf> {
    let _cleanup = model_cleanup::MODEL_CLEANUP.lock().await;
    let mut state = state.0.lock().await;
    let paths = &mut state
        .installing_profiles
        .get_mut(profile_id)
        .context("no active profile install")?
        .artifact_paths;
    let mut path = revision.to_owned();
    for index in 1u64.. {
        if !paths.contains(&path) {
            paths.push(path.clone());
        }
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Err(error) => return Err(error.into()),
            Ok(_) => path = revision.with_extension(index.to_string()),
        }
    }
    anyhow::bail!("no available model revision directory")
}

async fn install_model_files(
    state: &SharedState,
    profile_id: &str,
    target_dir: &Path,
    model_id: Option<&str>,
    artifacts: &[ManifestArtifact],
    runtime_images: &[String],
) -> anyhow::Result<InstalledModel> {
    let lock = artifact_install_lock(target_dir)?;
    let acquire = lock.lock();
    tokio::pin!(acquire);
    let planning_guard = loop {
        ensure_install_not_cancelled(state, profile_id).await?;
        // Keep our queue position while polling the CancelInstall flag.
        tokio::select! {
            guard = &mut acquire => break guard,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    };
    ensure_install_not_cancelled(state, profile_id).await?;
    let revision = artifact_revision_dir(target_dir, artifacts)?;
    update_install_status(state, profile_id, "Verifying existing artifacts...").await;
    let free_revision = available_revision(state, profile_id, &revision).await?;
    let base_was_available = model_directory_available(target_dir)?;
    let paths = state.0.lock().await.installing_profiles[profile_id]
        .artifact_paths
        .clone();
    let mut candidates = vec![target_dir, revision.as_path()];
    for path in &paths {
        if !candidates.contains(&path.as_path()) {
            candidates.push(path);
        }
    }
    let packaged_dir =
        model_id.map(|id| crate::profiles::system_data_dir().join("models").join(id));
    let store_root = target_dir.parent().context("missing model directory")?;
    let parent_directory = open_model_directory(store_root)?;
    let pinned_parent = PathBuf::from(format!("/proc/self/fd/{}", parent_directory.as_raw_fd()));
    let pinned_target = pinned_parent.join(target_dir.file_name().context("missing model name")?);
    let user_root = model_id
        .map(|_| crate::profiles::data_dir().join("models").canonicalize())
        .transpose()?;
    if let Some(root) = &user_root {
        anyhow::ensure!(
            store_root.canonicalize()?.starts_with(root),
            "model destination is outside the user store: {}",
            target_dir.display()
        );
    }
    let enclosing_artifacts: Vec<_> = {
        let state = state.0.lock().await;
        state
            .profiles
            .all()
            .map(|p| &p.artifact_path)
            .chain(
                state
                    .installing_profiles
                    .iter()
                    .filter(|(id, _)| id.as_str() != profile_id)
                    .flat_map(|(_, install)| &install.artifact_paths),
            )
            .filter_map(|path| path.canonicalize().ok())
            .collect()
    };
    let mut partials = prepare_weight_partials(&pinned_target, profile_id, artifacts)?;
    if let Some(id) = model_id {
        if let Ok(parent) = open_model_parent(store_root, Path::new(id)) {
            let legacy = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()))
                .join(Path::new(id).file_name().context("missing model name")?);
            adopt_legacy_partials(&legacy, &partials)?;
        }
    } else {
        adopt_legacy_partials(&pinned_target, &partials)?;
    }
    drop(planning_guard);
    for candidate in &candidates {
        if let Ok(directory) = open_model_directory(candidate)
            && candidate.is_dir()
            && candidate.canonicalize().is_ok_and(|path| {
                user_root.as_ref().is_none_or(|root| path.starts_with(root))
                    && !enclosing_artifacts
                        .iter()
                        .any(|other| other != &path && path.starts_with(other))
            })
            && artifacts.iter().all(|a| {
                candidate
                    .join(&a.filename)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.nlink() == 1)
            })
            && during_install(
                state,
                profile_id,
                artifacts_match(
                    &PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())),
                    artifacts,
                ),
            )
            .await?
        {
            if !runtime_images.is_empty() {
                update_install_status(state, profile_id, "Preparing runtime image...").await;
                pull_runtime_image_candidates(state, runtime_images, Some(profile_id)).await?;
            }
            let existing_bytes = manifests::artifact_size_bytes(artifacts)?;
            set_install_bytes(state, profile_id, existing_bytes).await?;
            for path in partials
                .into_iter()
                .flat_map(|saved| [saved.path.with_extension("source"), saved.path])
            {
                match std::fs::remove_file(path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                    result => result?,
                }
            }
            verify_model_directory(candidate, &directory)?;
            let path = sync_reused_weights(candidate, artifacts, store_root).await?;
            return Ok(InstalledModel { path, directory });
        }
    }
    let source_dirs = candidates.iter().copied().chain(packaged_dir.as_deref());
    for partial in &mut partials {
        for directory in source_dirs.clone() {
            let path = directory.join(&partial.artifact.filename);
            if during_install(state, profile_id, artifact_matches(&path, partial.artifact)).await? {
                partial.local_source = Some(path);
                break;
            }
        }
    }
    during_install(
        state,
        profile_id,
        select_local_shard_sources(&mut partials, source_dirs),
    )
    .await?;
    let required = during_install(state, profile_id, remaining_weight_bytes(&mut partials)).await?;
    let check_space = || -> anyhow::Result<()> {
        check_weight_space(
            required,
            available_weight_space(target_dir.parent().context("missing model directory")?)?,
        )
    };
    check_space()?;
    if !runtime_images.is_empty() {
        ensure_install_not_cancelled(state, profile_id).await?;
        update_install_status(state, profile_id, "Preparing runtime image...").await;
        pull_runtime_image_candidates(state, runtime_images, Some(profile_id)).await?;
        check_space()?;
    }

    let temp_dir = ArtifactStagingDir::new(&pinned_target)?;
    let directory = open_model_directory(&temp_dir.0)?;
    download_artifacts_to_temp(state, profile_id, &temp_dir.0, &partials).await?;
    sync_weight_files(&temp_dir.0, artifacts).await?;
    let publish_base = lock.lock().await;
    ensure_install_not_cancelled(state, profile_id).await?;
    verify_model_directory(store_root, &parent_directory)
        .context("model directory changed during install")?;
    let base_in_use = {
        let state = state.0.lock().await;
        state.profiles.all().any(|p| p.artifact_path == target_dir)
            || (target_dir.exists()
                && state.installing_profiles.iter().any(|(id, install)| {
                    id != profile_id && install.artifact_paths.iter().any(|p| p == target_dir)
                }))
    };
    let base_available = model_directory_available(target_dir)?;
    if base_available && !base_in_use {
        std::fs::rename(&temp_dir.0, &pinned_target)?;
        drop(publish_base);
        sync_weight_path(&pinned_parent).await?;
        return Ok(InstalledModel {
            path: target_dir.to_owned(),
            directory,
        });
    }
    drop(publish_base);
    let revision_lock = artifact_install_lock(&revision)?;
    let publish_revision =
        during_install(state, profile_id, async { Ok(revision_lock.lock().await) }).await?;
    ensure_install_not_cancelled(state, profile_id).await?;
    for path in base_was_available
        .then_some(target_dir)
        .into_iter()
        .chain([free_revision.as_path()])
    {
        if let Ok(existing) = open_model_directory(path)
            && path.symlink_metadata().is_ok_and(|m| m.is_dir())
            && artifacts.iter().all(|a| {
                path.join(&a.filename)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.nlink() == 1)
            })
            && during_install(
                state,
                profile_id,
                artifacts_match(
                    &PathBuf::from(format!("/proc/self/fd/{}", existing.as_raw_fd())),
                    artifacts,
                ),
            )
            .await?
        {
            drop(publish_revision);
            verify_model_directory(path, &existing)?;
            let path = sync_reused_weights(path, artifacts, store_root).await?;
            return Ok(InstalledModel {
                path,
                directory: existing,
            });
        }
    }
    let path = available_revision(state, profile_id, &revision).await?;
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        &temp_dir.0,
        &parent_directory,
        path.file_name().context("missing revision name")?,
        rustix::fs::RenameFlags::NOREPLACE,
    )?;
    drop(publish_revision);
    sync_weight_path(&pinned_parent).await?;
    Ok(InstalledModel { path, directory })
}

async fn sync_weight_path(path: &Path) -> anyhow::Result<()> {
    tokio::fs::File::open(path)
        .await?
        .sync_all()
        .await
        .with_context(|| format!("sync {}", path.display()))
}

async fn sync_weight_files(dir: &Path, artifacts: &[ManifestArtifact]) -> anyhow::Result<()> {
    for artifact in artifacts {
        sync_weight_path(&dir.join(&artifact.filename)).await?;
    }
    sync_weight_path(dir).await
}

async fn sync_reused_weights(
    dir: &Path,
    artifacts: &[ManifestArtifact],
    store_root: &Path,
) -> anyhow::Result<PathBuf> {
    // Verification alone cannot tell whether a previous publication was durable.
    sync_weight_files(dir, artifacts).await?;
    for parent in weight_parent_directories(dir, store_root)? {
        sync_weight_path(&parent).await?;
    }
    Ok(dir.to_owned())
}

fn weight_parent_directories(dir: &Path, store_root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let root = store_root.canonicalize()?;
    let mut traversed = HashSet::new();
    let target = model_cleanup::resolve_links(dir, &mut traversed)?;
    traversed.insert(target);
    // Both the symlink entries and the physical target must remain reachable.
    let mut parents = HashSet::new();
    for path in traversed {
        for parent in path.ancestors().skip(1) {
            if parent == root || !parent.starts_with(&root) || !parents.insert(parent.to_owned()) {
                break;
            }
        }
    }
    let mut parents: Vec<_> = parents.into_iter().collect();
    parents.sort_unstable_by_key(|path| std::cmp::Reverse(path.components().count()));
    parents.push(store_root.to_owned());
    Ok(parents)
}

fn model_directory_available(path: &Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(meta.is_dir() && path.read_dir()?.next().is_none()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

async fn hash_file_contents(file: &mut tokio::fs::File) -> std::io::Result<sha2::Sha256> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer).await?;
        if count == 0 {
            return Ok(hasher);
        }
        hasher.update(&buffer[..count]);
    }
}

async fn artifacts_match(
    target_dir: &std::path::Path,
    artifacts: &[ManifestArtifact],
) -> anyhow::Result<bool> {
    for entry in target_dir.read_dir()? {
        let name = entry?.file_name();
        if !artifacts.iter().any(|a| name == a.filename.as_str()) {
            return Ok(false);
        }
    }
    let mut shard_sources = HashMap::new();
    for artifact in artifacts {
        let path = target_dir.join(&artifact.filename);
        if !artifact_matches(&path, artifact).await? {
            return Ok(false);
        }
        if let Some(shard) = aileron_runtime::gguf::ShardName::parse(&artifact.shard_name())
            && let Some(source) = saved_shard_source(std::fs::File::open(&path)?)
        {
            let identity = shard_sources
                .entry((shard.prefix.to_owned(), shard.total))
                .or_insert_with(manifests::ShardSource::default);
            check_download_source(identity, artifact, &source)?;
        }
    }
    Ok(true)
}

async fn artifact_matches(path: &Path, artifact: &ManifestArtifact) -> anyhow::Result<bool> {
    use sha2::Digest;
    if !path.is_file() || (artifact.size_bytes > 0 && path.metadata()?.len() != artifact.size_bytes)
    {
        return Ok(false);
    }
    let mut file = tokio::fs::File::open(path).await?;
    if !hex_digest(&hash_file_contents(&mut file).await?.finalize())
        .eq_ignore_ascii_case(&artifact.sha256)
    {
        return Ok(false);
    }
    validate_weight_shard(path.to_owned(), artifact).await?;
    Ok(true)
}

struct WeightPartial<'a> {
    artifact: &'a ManifestArtifact,
    path: PathBuf,
    local_source: Option<PathBuf>,
    complete_local_shard_set: bool,
    pending_companion_bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct ShardCheckpoint {
    request_hash: String,
    source: manifests::ShardSource,
}

impl WeightPartial<'_> {
    fn request_hash(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.artifact.sha256.to_ascii_lowercase());
        hash.update(self.artifact.url.as_bytes());
        hex_digest(&hash.finalize())
    }

    fn load_source(&self) -> Option<manifests::ShardSource> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(self.path.with_extension("source"))
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let checkpoint: ShardCheckpoint =
            serde_json::from_reader(std::io::BufReader::new(file.take(65536))).ok()?;
        (checkpoint.request_hash == self.request_hash()).then_some(checkpoint.source)
    }

    fn save_source(&self, source: manifests::ShardSource) -> anyhow::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(
            self.path.parent().context("missing model directory")?,
        )?;
        serde_json::to_writer(
            &mut file,
            &ShardCheckpoint {
                request_hash: self.request_hash(),
                source,
            },
        )?;
        file.persist(self.path.with_extension("source"))?;
        Ok(())
    }
}

async fn select_local_shard_sources<'a>(
    partials: &mut [WeightPartial<'_>],
    source_dirs: impl Iterator<Item = &'a Path> + Clone,
) -> anyhow::Result<()> {
    let mut remote_sets = HashSet::new();
    for weight in partials.iter().filter(|w| w.local_source.is_none()) {
        let name = weight.artifact.shard_name();
        let Some(shard) = aileron_runtime::gguf::ShardName::parse(&name) else {
            continue;
        };
        let regular_checkpoint = weight
            .path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1);
        if !regular_checkpoint || !artifact_matches(&weight.path, weight.artifact).await? {
            remote_sets.insert((shard.prefix.to_owned(), shard.total));
        }
    }
    for weight in partials {
        let name = weight.artifact.shard_name();
        let Some(shard) = aileron_runtime::gguf::ShardName::parse(&name) else {
            continue;
        };
        weight.complete_local_shard_set =
            !remote_sets.contains(&(shard.prefix.to_owned(), shard.total));
        if !weight.complete_local_shard_set
            && let Some(path) = &weight.local_source
            && saved_shard_source(std::fs::File::open(path)?).is_none()
        {
            weight.local_source = None;
            for directory in source_dirs.clone() {
                let path = directory.join(&weight.artifact.filename);
                if path.is_file()
                    && saved_shard_source(std::fs::File::open(&path)?).is_some()
                    && artifact_matches(&path, weight.artifact).await?
                {
                    weight.local_source = Some(path);
                    break;
                }
            }
        }
    }
    Ok(())
}

const SHARD_SOURCE_ATTR: &str = "user.aileron.shard-source";

fn saved_shard_source(file: impl std::os::fd::AsFd) -> Option<manifests::ShardSource> {
    let mut buffer = vec![0u8; 65536];
    let len = rustix::fs::fgetxattr(file, SHARD_SOURCE_ATTR, &mut buffer[..]).ok()?;
    serde_json::from_slice(&buffer[..len]).ok()
}

async fn validate_weight_shard(path: PathBuf, artifact: &ManifestArtifact) -> anyhow::Result<()> {
    let name = artifact.shard_name().into_owned();
    tokio::task::spawn_blocking(move || aileron_runtime::gguf::validate_shard(&path, &name)).await?
}

fn prepare_weight_partials<'a>(
    target_dir: &Path,
    profile_id: &str,
    artifacts: &'a [ManifestArtifact],
) -> anyhow::Result<Vec<WeightPartial<'a>>> {
    use sha2::{Digest, Sha256};

    let profile_key = hex_digest(&Sha256::digest(profile_id.as_bytes()));
    let prefix = format!(".aileron-profile-{profile_key}-");
    let mut partials = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let digest = artifact.sha256.to_ascii_lowercase();
        manifests::validate_sha256(&digest)?;
        let name_key = hex_digest(&Sha256::digest(&artifact.filename));
        partials.push(WeightPartial {
            artifact,
            local_source: None,
            complete_local_shard_set: false,
            path: target_dir.with_file_name(format!("{prefix}{name_key}-{digest}.part")),
            pending_companion_bytes: 0,
        });
    }
    let parent = target_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((name_key, digest)) = name
            .to_str()
            .and_then(|s| s.strip_prefix(&prefix))
            .and_then(|s| {
                s.strip_suffix(".part")
                    .or_else(|| s.strip_suffix(".source"))
            })
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        if manifests::validate_sha256(name_key).is_ok()
            && manifests::validate_sha256(digest).is_ok()
            && !partials.iter().any(|p| {
                p.path.file_name() == Some(&name)
                    || p.path.with_extension("source").file_name() == Some(&name)
            })
            && entry.file_type()?.is_file()
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(partials)
}

fn adopt_legacy_partials(base: &Path, partials: &[WeightPartial<'_>]) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let target = base.file_name().context("missing model directory name")?;
    let key = hex_digest(&Sha256::digest(target.as_encoded_bytes()));
    for saved in partials {
        let name = hex_digest(&Sha256::digest(&saved.artifact.filename));
        let digest = saved.artifact.sha256.to_ascii_lowercase();
        let legacy = base.with_file_name(format!(".aileron-{key}-{name}-{digest}.part"));
        match legacy.symlink_metadata() {
            Ok(metadata) if metadata.is_file() && metadata.nlink() == 1 => {
                if saved
                    .path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    let source = saved.path.with_extension("source");
                    match std::fs::remove_file(&source) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                        result => result?,
                    }
                    std::fs::rename(&legacy, &saved.path)?;
                    match std::fs::rename(legacy.with_extension("source"), source) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                        result => result?,
                    }
                }
            }
            Ok(_) => anyhow::bail!("invalid saved weight: {}", legacy.display()),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn download_artifacts_to_temp(
    state: &SharedState,
    profile_id: &str,
    temp_dir: &Path,
    partials: &[WeightPartial<'_>],
) -> anyhow::Result<()> {
    let client = reqwest::Client::builder().build()?;
    let mut sources = HashMap::new();
    for weight in partials {
        let artifact = weight.artifact;
        let partial = &weight.path;
        let dest = temp_dir.join(&artifact.filename);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        match partial.symlink_metadata() {
            Ok(meta) if meta.is_file() && meta.nlink() == 1 => {
                std::fs::rename(partial, &dest)?;
                if let Some(source) = weight.load_source() {
                    sources.insert(&weight.path, source);
                }
            }
            Ok(_) => anyhow::bail!("invalid saved weight: {}", partial.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        match std::fs::remove_file(weight.path.with_extension("source")) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut completed_bytes = 0;
    let mut shard_sources = HashMap::new();
    for weight in partials {
        let artifact = weight.artifact;
        ensure_install_not_cancelled(state, profile_id).await?;
        let operation = if weight.local_source.is_some() {
            "Copying"
        } else {
            "Downloading"
        };
        update_install_status(
            state,
            profile_id,
            &format!("{operation} {}...", artifact.filename),
        )
        .await;
        let dest = temp_dir.join(&artifact.filename);
        let transfer = async {
            let shard_name = artifact.shard_name();
            let shard = aileron_runtime::gguf::ShardName::parse(&shard_name);
            let cached = sources.remove(&weight.path);
            let (bytes, resolved, reused) = if let Some(source) = &weight.local_source {
                use tokio::io::AsyncWriteExt;
                let mut input = tokio::fs::File::open(source).await?;
                let resolved = shard.as_ref().and_then(|_| saved_shard_source(&input));
                anyhow::ensure!(
                    shard.is_none() || weight.complete_local_shard_set || resolved.is_some(),
                    "local shard source changed: {}",
                    source.display()
                );
                if dest.exists() {
                    tokio::fs::remove_file(&dest).await?;
                }
                let mut output = tokio::fs::File::create_new(&dest).await?;
                let bytes = tokio::io::copy(&mut input, &mut output).await?;
                output.flush().await?;
                anyhow::ensure!(
                    artifact_matches(&dest, artifact).await?,
                    "local artifact changed: {}",
                    source.display()
                );
                set_install_bytes(state, profile_id, completed_bytes + bytes).await?;
                (bytes, resolved, false)
            } else {
                let result = try_weight_sources(artifact, async |url| {
                    download_weight(
                        || client.get(url.clone()),
                        state,
                        profile_id,
                        weight,
                        &dest,
                        completed_bytes,
                        cached.clone(),
                    )
                    .await
                })
                .await?;
                validate_weight_shard(dest, artifact).await?;
                result
            };
            if let Some(resolved) = resolved
                && let Some(shard) = shard
            {
                let (identity, group) = shard_sources
                    .entry((shard.prefix.to_owned(), shard.total))
                    .or_insert_with(|| (manifests::ShardSource::default(), Vec::new()));
                group.push((weight, reused));
                sources.insert(&weight.path, resolved);
                if let Err(conflict) =
                    check_download_source(identity, artifact, &sources[&weight.path])
                {
                    if !group.iter().any(|(_, cached)| *cached) {
                        return Err(conflict);
                    }
                    for (saved, cached) in group.iter_mut() {
                        if *cached {
                            let refreshed = try_weight_sources(saved.artifact, async |url| {
                                refresh_shard_source(client.get(url), saved.artifact).await
                            })
                            .await?;
                            sources.insert(&saved.path, refreshed);
                            *cached = false;
                        }
                    }
                    *identity = manifests::ShardSource::default();
                    for (saved, _) in group.iter() {
                        check_download_source(identity, saved.artifact, &sources[&saved.path])?;
                    }
                }
            }
            Ok(bytes)
        };
        let result = during_install(state, profile_id, transfer).await;
        ensure_install_not_cancelled(state, profile_id).await?;
        match result {
            Ok(bytes) => completed_bytes += bytes,
            Err(error) => {
                let resumable = error.is::<reqwest::Error>()
                    || error.is::<IncompleteWeight>()
                    || error.is::<InsufficientWeightSpace>();
                for saved in partials {
                    if saved.path == weight.path && !resumable {
                        continue;
                    }
                    let path = temp_dir.join(&saved.artifact.filename);
                    if path.metadata().is_ok_and(|meta| meta.len() > 0) {
                        std::fs::rename(path, &saved.path)?;
                        if let Some(source) = sources.remove(&saved.path) {
                            saved.save_source(source)?;
                        }
                    }
                }
                return Err(error);
            }
        }
    }
    for saved in partials {
        if let Some(source) = sources.remove(&saved.path) {
            let file = std::fs::File::open(temp_dir.join(&saved.artifact.filename))?;
            let _ = rustix::fs::fsetxattr(
                &file,
                SHARD_SOURCE_ATTR,
                &serde_json::to_vec(&source)?,
                rustix::fs::XattrFlags::empty(),
            );
        }
    }
    Ok(())
}

fn check_download_source(
    identity: &mut manifests::ShardSource,
    artifact: &ManifestArtifact,
    resolved: &manifests::ShardSource,
) -> anyhow::Result<()> {
    identity.check(manifests::ShardSource::declared_quantization(
        &reqwest::Url::parse(&artifact.url)?,
    ))?;
    identity.check(resolved.clone())
}

async fn refresh_shard_source(
    request: reqwest::RequestBuilder,
    artifact: &ManifestArtifact,
) -> anyhow::Result<manifests::ShardSource> {
    use sha2::{Digest, Sha256};
    let mut response = request
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await?
        .error_for_status()?;
    let path = percent_encoding::percent_decode_str(response.url().path())
        .decode_utf8_lossy()
        .into_owned();
    anyhow::ensure!(
        aileron_runtime::gguf::ShardName::numbering_matches(&path, &artifact.shard_name()),
        InvalidWeight("redirected GGUF shard number changed".into())
    );
    let mut hash = Sha256::new();
    while let Some(bytes) = response.chunk().await? {
        hash.update(&bytes);
    }
    anyhow::ensure!(
        hex_digest(&hash.finalize()).eq_ignore_ascii_case(&artifact.sha256),
        InvalidWeight(format!("checksum mismatch for {}", artifact.filename))
    );
    Ok(manifests::ShardSource::from_path(&path))
}

#[derive(Debug, thiserror::Error)]
#[error("incomplete weight: expected {expected} bytes, received {received}")]
struct IncompleteWeight {
    expected: u64,
    received: u64,
}

fn resumed_weight_size(response: &reqwest::Response, offset: u64, size: u64) -> Option<u64> {
    use reqwest::header::CONTENT_RANGE;
    let mut headers = response.headers().get_all(CONTENT_RANGE).iter();
    let header = headers.next()?.to_str().ok()?;
    if headers.next().is_some() {
        return None;
    }
    let (unit, value) = header.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, length) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let decimal = |s: &str| -> Option<u64> {
        if s.bytes().all(|b| b.is_ascii_digit()) {
            s.parse().ok()
        } else {
            None
        }
    };
    let total = decimal(length)?;
    if decimal(start)? != offset
        || offset >= total
        || (size != 0 && total != size)
        || decimal(end)? != total - 1
        || response
            .content_length()
            .is_some_and(|len| len != total - offset)
    {
        return None;
    }
    Some(total)
}

async fn download_weight(
    request: impl Fn() -> reqwest::RequestBuilder,
    state: &SharedState,
    profile_id: &str,
    weight: &WeightPartial<'_>,
    dest: &Path,
    completed_bytes: u64,
    cached: Option<manifests::ShardSource>,
) -> anyhow::Result<(u64, Option<manifests::ShardSource>, bool)> {
    use reqwest::{StatusCode, header};
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let artifact = weight.artifact;
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(dest)
        .await?;
    let size = artifact.size_bytes;
    let metadata = file.metadata().await?;
    anyhow::ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "invalid staged weight"
    );
    let mut offset = metadata.len();
    let mut hasher = Sha256::new();
    let split = aileron_runtime::gguf::ShardName::requires_siblings(&artifact.shard_name());
    if offset > 0 && (size == 0 || offset <= size) {
        hasher = hash_file_contents(&mut file).await?;
        if (size == 0 || size == offset)
            && hex_digest(&hasher.clone().finalize()).eq_ignore_ascii_case(&artifact.sha256)
        {
            set_install_bytes(state, profile_id, completed_bytes + offset).await?;
            if !split {
                return Ok((offset, None, false));
            }
            if cached.is_some() {
                return Ok((offset, cached, true));
            }
            if weight.complete_local_shard_set {
                return Ok((offset, None, false));
            }
            offset = 0;
        }
    }
    if size != 0 && offset >= size {
        file.set_len(0).await?;
        offset = 0;
    }

    loop {
        let mut request = request().header(header::ACCEPT_ENCODING, "identity");
        if offset > 0 {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
        }
        let mut response = request.send().await?;
        if response.status().is_success()
            && let Some(name) = response
                .url()
                .path_segments()
                .and_then(|mut segments| segments.next_back())
        {
            let name = percent_encoding::percent_decode_str(name).decode_utf8_lossy();
            anyhow::ensure!(
                aileron_runtime::gguf::ShardName::numbering_matches(&name, &artifact.shard_name()),
                InvalidWeight(
                    "download points to a different GGUF shard than the installed filename".into()
                )
            );
        }
        let expected = match response.status() {
            StatusCode::OK => {
                offset = 0;
                if size == 0 {
                    response.content_length().unwrap_or(0)
                } else {
                    size
                }
            }
            StatusCode::PARTIAL_CONTENT if offset > 0 => {
                if let Some(total) = resumed_weight_size(&response, offset, size) {
                    total
                } else {
                    offset = 0;
                    continue;
                }
            }
            StatusCode::RANGE_NOT_SATISFIABLE if offset > 0 => {
                offset = 0;
                continue;
            }
            status => {
                response.error_for_status()?;
                anyhow::bail!(InvalidWeight(format!(
                    "unexpected weight download status: {status}"
                )));
            }
        };
        if size == 0 && expected > 0 {
            check_weight_space(
                expected
                    .saturating_sub(file.metadata().await?.len())
                    .saturating_add(weight.pending_companion_bytes),
                available_weight_space(dest)?,
            )?;
        }
        if offset == 0 {
            file.set_len(0).await?;
            file.rewind().await?;
            hasher = Sha256::new();
        }
        set_install_bytes(state, profile_id, completed_bytes + offset).await?;
        let mut downloaded = offset;
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => {
                    file.flush().await?;
                    return Err(error.into());
                }
            };
            downloaded += chunk.len() as u64;
            anyhow::ensure!(
                expected == 0 || downloaded <= expected,
                InvalidWeight(format!("size mismatch for {}", artifact.filename))
            );
            file.write_all(&chunk).await?;
            hasher.update(&chunk);
            add_install_bytes(state, profile_id, chunk.len() as u64).await?;
        }
        file.flush().await?;
        if expected != 0 && downloaded < expected {
            return Err(IncompleteWeight {
                expected,
                received: downloaded,
            }
            .into());
        }
        let actual = hex_digest(&hasher.finalize_reset());
        if actual.eq_ignore_ascii_case(&artifact.sha256) {
            let source = split.then(|| {
                manifests::ShardSource::from_path(
                    &percent_encoding::percent_decode_str(response.url().path())
                        .decode_utf8_lossy(),
                )
            });
            return Ok((downloaded, source, false));
        }
        file.set_len(0).await?;
        anyhow::ensure!(
            offset > 0,
            InvalidWeight(format!(
                "checksum mismatch for {}: expected {}, got {actual}",
                artifact.filename, artifact.sha256
            ))
        );
        offset = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn packaged_image_without_metadata_matches_the_catalog_store_key() {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("system");
        std::fs::create_dir_all(system.join("rootfs/example_llama_cpu")).unwrap();
        std::fs::create_dir(root.path().join("runtimes")).unwrap();
        std::fs::write(
            root.path().join("runtimes/llama-cpp.json"),
            r#"{"runtime_id":"llama-cpp","images":{"cpu":"example/llama:cpu@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#,
        )
        .unwrap();
        let catalog =
            manifests::RuntimeManifestStore::load_from_dirs(vec![root.path().to_owned()]).unwrap();
        let images = local_runtime_images(&root.path().join("user"), &system, &catalog).unwrap();
        assert_eq!(images[0].runtime_id, "llama-cpp");
        assert_eq!(images[0].image_ref, "example/llama:cpu");
        assert_eq!(images[0].variant, "cpu");
        assert_eq!(images[0].source, "system");
    }

    #[test]
    fn local_inventory_skips_pending_activation_until_retry() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("user");
        let system = root.path().join("system");
        for dir in [
            system.join("rootfs/cpu"),
            user.join("rootfs/cpu"),
            user.join("rootfs/cuda"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let journal = activation_journal(&user, "cuda");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(&journal, b"").unwrap();
        let catalog = manifests::RuntimeManifestStore::default();
        let images = local_runtime_images(&user, &system, &catalog).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].source, "user");
        assert_eq!(images[0].image_ref, "cpu");
        std::fs::remove_file(journal).unwrap();
        assert_eq!(
            local_runtime_images(&user, &system, &catalog)
                .unwrap()
                .len(),
            2
        );
        assert!(system.join("rootfs/cpu").is_dir());
    }

    #[test]
    fn installed_image_count_includes_system_images_once_when_shadowed() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("user");
        let system = root.path().join("system");
        assert_eq!(count_installed_runtime_images(&user, &system).unwrap(), 0);
        for dir in [
            system.join("rootfs/cpu"),
            user.join("rootfs/cpu"),
            user.join("rootfs/gpu"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(user.join("rootfs/not-an-image"), b"").unwrap();
        std::os::unix::fs::symlink("absent", user.join("rootfs/dangling")).unwrap();
        std::os::unix::fs::symlink("absent", system.join("rootfs/dangling")).unwrap();
        assert_eq!(count_installed_runtime_images(&user, &system).unwrap(), 2);
        let packaged = root.path().join("packaged");
        std::fs::create_dir(&packaged).unwrap();
        std::fs::write(packaged.join("payload"), b"abc").unwrap();
        std::os::unix::fs::symlink(&packaged, user.join("rootfs/user-linked")).unwrap();
        std::os::unix::fs::symlink(&packaged, system.join("rootfs/system-linked")).unwrap();
        assert_eq!(count_installed_runtime_images(&user, &system).unwrap(), 4);
        let images = stored_runtime_images(&system, "system").unwrap();
        assert_eq!(images.len(), 2);
        assert!(images.iter().any(|image| image.image_id == "system-linked"
            && image.source == "system"
            && image.size_bytes == 3));
        let journal = activation_journal(&user, "gpu");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(journal, b"").unwrap();
        assert_eq!(count_installed_runtime_images(&user, &system).unwrap(), 3);
    }

    #[test]
    fn installed_image_count_propagates_system_metadata_errors() {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("system");
        std::fs::create_dir_all(system.join("rootfs")).unwrap();
        std::os::unix::fs::symlink("cycle", system.join("rootfs/cycle")).unwrap();

        let error = count_installed_runtime_images(&root.path().join("user"), &system).unwrap_err();
        assert_eq!(
            error.raw_os_error(),
            Some(rustix::io::Errno::LOOP.raw_os_error())
        );
    }

    #[tokio::test]
    async fn dotted_model_installs_use_independent_staging_dirs() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("llama3.1-8b");
        let second = root.path().join("llama3.2-3b");
        assert_eq!(first.with_extension("tmp"), second.with_extension("tmp"));
        let legacy = first.with_extension("tmp");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("keep"), b"unrelated").unwrap();

        let barrier = tokio::sync::Barrier::new(2);
        let install = |target: PathBuf, contents: &'static [u8]| {
            let barrier = &barrier;
            async move {
                let lock = artifact_install_lock(&target).unwrap();
                let _guard = lock.lock().await;
                let staging = ArtifactStagingDir::new(&target).unwrap();
                assert_eq!(staging.0.parent(), target.parent());
                std::fs::write(staging.0.join("model"), contents).unwrap();
                barrier.wait().await;
                assert_eq!(std::fs::read(staging.0.join("model")).unwrap(), contents);
                std::fs::rename(&staging.0, &target).unwrap();
                let path = staging.0.clone();
                drop(staging);
                assert!(!path.exists());
                assert_eq!(std::fs::read(target.join("model")).unwrap(), contents);
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(install(first, b"first"), install(second, b"second"));
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(legacy.join("keep")).unwrap(), b"unrelated");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 3);
    }

    #[tokio::test]
    async fn artifact_staging_cleanup_is_scoped_on_error_and_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model.1");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), b"installed").unwrap();
        let survivor = ArtifactStagingDir::new(&target).unwrap();
        std::fs::write(survivor.0.join("keep"), b"downloading").unwrap();

        let failed_path;
        {
            let failed = ArtifactStagingDir::new(&target).unwrap();
            failed_path = failed.0.clone();
            assert_ne!(failed.0, survivor.0);
            std::fs::write(failed.0.join("partial"), b"partial").unwrap();
            assert!(std::fs::rename(&failed.0, &target).is_err());
        }
        assert!(!failed_path.exists());

        let (ready, started) = tokio::sync::oneshot::channel();
        let cancelled_target = target.clone();
        let task = tokio::spawn(async move {
            let staging = ArtifactStagingDir::new(&cancelled_target).unwrap();
            std::fs::write(staging.0.join("partial"), b"partial").unwrap();
            ready.send(staging.0.clone()).unwrap();
            std::future::pending::<()>().await;
            drop(staging);
        });
        let cancelled_path = started.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!cancelled_path.exists());
        assert_eq!(std::fs::read(target.join("keep")).unwrap(), b"installed");
        assert_eq!(
            std::fs::read(survivor.0.join("keep")).unwrap(),
            b"downloading"
        );
        drop(survivor);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    fn install_test_state() -> SharedState {
        SharedState(
            Arc::new(tokio::sync::Mutex::new(crate::state::Inner {
                config: crate::config::Config {
                    allow_all: false,
                    auto_grant: false,
                    idle_timeout_secs: 300,
                    container_memory: "8g".to_string(),
                    oci_store: None,
                },
                permissions: Default::default(),
                assignments: Default::default(),
                profiles: Default::default(),
                profile_epochs: Default::default(),
                runtimes: Default::default(),
                sessions: Default::default(),
                installing_profiles: Default::default(),
                runtime_downloads: Default::default(),
                runtime_download_owners: Default::default(),
                runtime_update_checks: Default::default(),
                recent_installs: Default::default(),
                recent_runtime_downloads: Default::default(),
                variant: crate::hardware::Variant::Cpu,
            })),
            Default::default(),
            Arc::new(tokio::sync::Mutex::new(
                crate::container::ContainerPool::new(),
            )),
            Default::default(),
            Default::default(),
            Default::default(),
        )
    }

    #[tokio::test]
    async fn open_session_protects_runtime_before_first_request() {
        let state = install_test_state();
        let dir = tempfile::tempdir().unwrap();
        let image = "localhost/runtime:cpu";
        let key = crate::container::store_key(image);
        let mut profile = profile_with_runtime_and_use_cases("llama-cpp", &["language.summarize"]);
        profile.runtime_image_source = RuntimeImageSource::Recorded;
        profile.runtime_images.push(crate::profiles::RuntimeImage {
            variant: "cpu".into(),
            image_ref: image.into(),
        });
        std::fs::write(
            dir.path().join("profile.json"),
            serde_json::to_vec(&profile).unwrap(),
        )
        .unwrap();
        let mut pool = state.2.lock().await;
        pool.oci_store = dir.path().join("user");
        pool.system_oci_store = dir.path().join("system");
        std::fs::create_dir_all(pool.oci_store.join("rootfs").join(&key)).unwrap();
        let mut guard = state.0.lock().await;
        guard.profiles =
            crate::profiles::ProfileStore::load_from_dirs(dir.path(), &[], dir.path()).unwrap();
        guard.sessions.insert(
            "cold".into(),
            crate::state::Session {
                session_id: "cold".into(),
                app_id: "app".into(),
                use_case: "language.summarize".into(),
                profile_id: profile.profile_id,
                started_at: chrono::Utc::now(),
                instructions: String::new(),
                cancellation: Default::default(),
                prompt_grants: Default::default(),
                numbered_requests: Default::default(),
                tools: Default::default(),
            },
        );
        assert_eq!(
            runtime_image_usage(&guard, &pool).by_store_key[&key].kind,
            UsageKind::Busy
        );
        guard.remove_session("cold");
        assert_eq!(
            runtime_image_usage(&guard, &pool).by_store_key[&key].kind,
            UsageKind::Preferred
        );
    }

    #[tokio::test]
    async fn cancelling_a_runtime_pull_does_not_try_the_next_candidate() {
        let state = install_test_state();
        let store = tempfile::tempdir().unwrap();
        state.2.lock().await.oci_store = store.path().to_owned();
        let primary = "registry.invalid/runtime:cuda";
        let fallback = "localhost/runtime:cpu";
        let fallback_path = store
            .path()
            .join("rootfs")
            .join(crate::container::store_key(fallback));
        std::fs::create_dir_all(fallback_path).unwrap();
        begin_install(&state, "model", 1).await.unwrap();

        let lock = activation::pull_lock(store.path()).unwrap();
        lock.lock().unwrap();
        let task_state = state.clone();
        let pull = tokio::spawn(async move {
            pull_runtime_image_candidates(
                &task_state,
                &[primary.into(), fallback.into()],
                Some("model"),
            )
            .await
        });
        let key = runtime_download_key(primary);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut guard = state.0.lock().await;
                if guard.runtime_downloads.contains_key(&key) {
                    request_cancel_install(&mut guard, &key);
                    break;
                }
                drop(guard);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(lock);
        let error = pull.await.unwrap().unwrap_err();
        assert!(error.is::<RuntimePullCancelled>());
        ensure_install_not_cancelled(&state, "model").await.unwrap();

        pull_runtime_image_candidates(
            &state,
            &["localhost/missing:cuda".into(), fallback.into()],
            Some("model"),
        )
        .await
        .unwrap();
    }

    async fn serve_weight_response(
        listener: &tokio::net::TcpListener,
        range: Option<&str>,
        response: &str,
    ) -> tokio::net::TcpStream {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut lines = BufReader::new(&mut socket).lines();
        let mut requested_range = None;
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: ") {
                requested_range = Some(value.to_owned());
            }
        }
        assert_eq!(requested_range.as_deref(), range);
        socket.write_all(response.as_bytes()).await.unwrap();
        socket
    }

    fn test_weight(listener: &tokio::net::TcpListener) -> ManifestArtifact {
        use sha2::{Digest, Sha256};
        ManifestArtifact {
            role: "weights".into(),
            filename: "weights".into(),
            url: format!("http://{}/weights", listener.local_addr().unwrap()),
            size_bytes: 6,
            sha256: hex_digest(&Sha256::digest(b"abcdef")),
        }
    }

    #[test]
    fn reused_weight_ancestors_include_nested_directories_and_symlink_chain() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("models");
        let physical = root.join("physical/vendor/model");
        std::fs::create_dir_all(&physical).unwrap();
        assert_eq!(
            weight_parent_directories(&physical, &root).unwrap(),
            [
                root.join("physical/vendor"),
                root.join("physical"),
                root.clone()
            ]
        );

        let alias = root.join("aliases/vendor");
        std::fs::create_dir_all(&alias).unwrap();
        std::fs::create_dir(root.join("bridge")).unwrap();
        std::os::unix::fs::symlink("../physical/vendor", root.join("bridge/link")).unwrap();
        std::os::unix::fs::symlink("../../bridge/link", alias.join("link")).unwrap();
        let parents = weight_parent_directories(&alias.join("link/model"), &root).unwrap();
        assert_eq!(parents.last(), Some(&root));
        assert_eq!(
            parents.into_iter().collect::<HashSet<_>>(),
            [
                "aliases/vendor",
                "aliases",
                "bridge",
                "physical/vendor",
                "physical",
                ""
            ]
            .map(|path| root.join(path))
            .into()
        );
    }

    #[tokio::test]
    async fn visible_weights_require_durable_companion_and_parent_on_retry() {
        use std::os::fd::AsRawFd;

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("model");
        std::fs::create_dir(&directory).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = test_weight(&listener);
        let mut companion = model.clone();
        companion.filename = "projector".into();
        let artifacts = [model, companion];
        std::fs::write(directory.join("weights"), b"abcdef").unwrap();
        let projector = directory.join("projector");
        std::os::unix::fs::symlink("/dev/null", &projector).unwrap();
        let error = sync_reused_weights(&directory, &artifacts, root.path())
            .await
            .unwrap_err();
        assert!(error.to_string().contains(projector.to_str().unwrap()));
        std::fs::remove_file(&projector).unwrap();
        std::fs::write(projector, b"abcdef").unwrap();

        // The files and directory are syncable through this alias, but procfs
        // rejects the sync of its parent directory.
        let handle = std::fs::File::open(&directory).unwrap();
        let alias = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
        let state = install_test_state();
        begin_install(&state, "model", 12).await.unwrap();
        let error = sync_reused_weights(&alias, &artifacts, alias.parent().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "sync /proc/self/fd");
        assert_eq!(
            install_artifacts(&state, "model", &directory, &artifacts)
                .await
                .unwrap(),
            directory
        );
    }

    #[tokio::test]
    async fn space_preflight_counts_remaining_model_and_companion_bytes() {
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = test_weight(&listener);
        let mut projector = model.clone();
        projector.filename = "mmproj.gguf".into();
        let artifacts = [model, projector];
        let mut partials =
            prepare_weight_partials(&root.path().join("model"), "profile", &artifacts).unwrap();
        std::fs::write(&partials[0].path, b"abc").unwrap();
        let required = remaining_weight_bytes(&mut partials).await.unwrap();
        assert_eq!(required, 9);
        assert!(check_weight_space(required, 9).is_ok());
        assert!(check_weight_space(required, 8).is_err());
        let packaged = root.path().join("packaged");
        std::fs::write(&packaged, b"abcdef").unwrap();
        partials[0].local_source = Some(packaged);
        assert_eq!(remaining_weight_bytes(&mut partials).await.unwrap(), 9);
    }

    #[tokio::test]
    async fn chunked_weights_can_install_without_a_size_hint() {
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut artifact = test_weight(&listener);
        artifact.size_bytes = 0;
        let server = tokio::spawn(async move {
            drop(
                serve_weight_response(
                    &listener,
                    None,
                    "HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n",
                )
                .await,
            );
            let body = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n6\r\nabcdef\r\n0\r\n\r\n";
            drop(serve_weight_response(&listener, Some("bytes=0-0"), body).await);
            drop(serve_weight_response(&listener, None, body).await);
        });
        let state = install_test_state();
        begin_install(&state, "profile", 0).await.unwrap();
        let target = root.path().join("model");
        install_artifacts(&state, "profile", &target, std::slice::from_ref(&artifact))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(target.join(&artifact.filename)).unwrap(),
            b"abcdef"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn download_rechecks_space_when_only_the_full_response_has_a_size() {
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut artifact = test_weight(&listener);
        artifact.size_bytes = 0;
        let file_size = available_weight_space(root.path()).unwrap() / 4 * 3;
        let mut companion = artifact.clone();
        companion.filename = "projector.gguf".into();
        companion.size_bytes = file_size;
        let server = tokio::spawn(async move {
            for range in [None, Some("bytes=0-0")] {
                drop(
                    serve_weight_response(
                        &listener,
                        range,
                        "HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n",
                    )
                    .await,
                );
            }
            drop(
                serve_weight_response(
                    &listener,
                    None,
                    &format!("HTTP/1.1 200 OK\r\nContent-Length: {file_size}\r\n\r\n"),
                )
                .await,
            );
        });
        let state = install_test_state();
        begin_install(&state, "profile", 0).await.unwrap();
        let target = root.path().join("model");
        let err = install_artifacts(&state, "profile", &target, &[artifact, companion])
            .await
            .unwrap_err();
        assert!(err.is::<InsufficientWeightSpace>());
        assert!(!target.exists());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn insufficient_model_space_fails_before_pulling_a_runtime() {
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut model = test_weight(&listener);
        model.size_bytes = i64::MAX as u64;
        let state = install_test_state();
        begin_install(&state, "profile", model.size_bytes)
            .await
            .unwrap();
        let error = install_model_files(
            &state,
            "profile",
            &root.path().join("model"),
            None,
            &[model],
            &["missing-runtime".into()],
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Free at least"));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn linked_files_are_not_claimed_as_saved_weights() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model");
        let existing = root.path().join("existing");
        std::fs::write(&existing, b"abcdef").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let artifacts = [test_weight(&listener)];
        let partial = prepare_weight_partials(&target, "profile", &artifacts)
            .unwrap()
            .remove(0)
            .path;
        let state = install_test_state();
        begin_install(&state, "profile", 6).await.unwrap();
        for hard_link in [false, true] {
            if hard_link {
                std::fs::hard_link(&existing, &partial).unwrap();
            } else {
                std::os::unix::fs::symlink(&existing, &partial).unwrap();
            }
            let error = install_artifacts(&state, "profile", &target, &artifacts)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("invalid saved weight"));
            assert!(!target.exists());
            assert_eq!(std::fs::read(&existing).unwrap(), b"abcdef");
            std::fs::remove_file(&partial).unwrap();
        }
    }

    #[tokio::test]
    async fn retry_keeps_verified_weights_and_prunes_only_obsolete_target_partials() {
        use sha2::{Digest, Sha256};
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = test_weight(&listener);
        let projector = ManifestArtifact {
            filename: "projector".into(),
            ..model.clone()
        };
        let old_revision = ManifestArtifact {
            sha256: hex_digest(&Sha256::digest(b"old revision")),
            ..model.clone()
        };
        let old = prepare_weight_partials(&target, "first", std::slice::from_ref(&old_revision))
            .unwrap()
            .remove(0)
            .path;
        let other = prepare_weight_partials(&target, "other", &[old_revision])
            .unwrap()
            .remove(0)
            .path;
        std::fs::write(&other, b"old").unwrap();
        let artifacts = [model, projector];
        let paths = prepare_weight_partials(&target, "first", &artifacts).unwrap();
        std::fs::write(&paths[0].path, b"abc").unwrap();
        std::fs::write(&old, b"old").unwrap();
        let state = install_test_state();
        begin_install(&state, "first", 12).await.unwrap();
        let scenario = async {
            let interrupt = async {
                drop(serve_weight_response(&listener, Some("bytes=3-"), "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef").await);
                let _socket = serve_weight_response(
                    &listener,
                    None,
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc",
                )
                .await;
                while state.0.lock().await.installing_profiles["first"].bytes_pulled != 9 {
                    tokio::task::yield_now().await;
                }
            };
            let (result, ()) = tokio::join!(
                install_artifacts(&state, "first", &target, &artifacts),
                interrupt
            );
            assert!(result.is_err());
            assert!(!target.exists());
            assert!(!old.exists());
            assert_eq!(std::fs::read(&other).unwrap(), b"old");
            finish_install(&state, "first", None).await;
            begin_install(&state, "first", 12).await.unwrap();
            let (result, _) = tokio::join!(
                install_artifacts(&state, "first", &target, &artifacts),
                serve_weight_response(
                    &listener,
                    Some("bytes=3-"),
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef"
                )
            );
            result.unwrap();
            assert_eq!(std::fs::read(target.join("weights")).unwrap(), b"abcdef");
            assert_eq!(std::fs::read(target.join("projector")).unwrap(), b"abcdef");
            assert_eq!(
                state.0.lock().await.installing_profiles["first"].bytes_pulled,
                12
            );
        };
        tokio::time::timeout(Duration::from_secs(10), scenario)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn checksum_failure_preserves_other_saved_weights_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = test_weight(&listener);
        let files = [
            model.clone(),
            ManifestArtifact {
                filename: "second".into(),
                ..model.clone()
            },
            ManifestArtifact {
                filename: "third".into(),
                ..model
            },
        ];
        let partials = prepare_weight_partials(&target, "model", &files).unwrap();
        for index in [0, 2] {
            std::fs::write(&partials[index].path, b"abcdef").unwrap();
        }
        let state = install_test_state();
        begin_install(&state, "model", 18).await.unwrap();
        for (body, success) in [("broken", false), ("abcdef", true)] {
            let reply =
                format!("HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\n{body}");
            let result = tokio::time::timeout(Duration::from_secs(5), async {
                let (install, _) = tokio::join!(
                    install_artifacts(&state, "model", &target, &files),
                    serve_weight_response(&listener, None, &reply)
                );
                install
            })
            .await
            .unwrap();
            if success {
                result.unwrap();
                for file in &files {
                    assert_eq!(
                        std::fs::read(target.join(&file.filename)).unwrap(),
                        b"abcdef"
                    );
                }
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("checksum mismatch")
                );
                assert!(!target.exists());
                assert!(partials[0].path.is_file());
                assert!(!partials[1].path.exists());
                assert!(partials[2].path.is_file());
            }
        }
    }

    #[tokio::test]
    async fn failed_restart_does_not_save_known_corrupt_weight() {
        for saved in [b"abc".as_slice(), b"broken"] {
            let root = tempfile::tempdir().unwrap();
            let target = root.path().join("model");
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let files = [test_weight(&listener)];
            let partials = prepare_weight_partials(&target, "model", &files).unwrap();
            std::fs::write(&partials[0].path, saved).unwrap();
            let state = install_test_state();
            begin_install(&state, "model", 6).await.unwrap();
            let server = async {
                if saved.len() == 3 {
                    drop(serve_weight_response(&listener, Some("bytes=3-"),
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\nbad").await);
                }
                drop(
                    serve_weight_response(
                        &listener,
                        None,
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await,
                );
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(install_artifacts(&state, "model", &target, &files), server)
            })
            .await
            .unwrap();
            assert!(result.unwrap_err().to_string().contains("503"));
            assert!(!partials[0].path.exists());
        }
    }

    #[tokio::test]
    async fn interrupted_restart_resumes_only_the_fresh_prefix() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let files = [test_weight(&listener)];
        let partials = prepare_weight_partials(&target, "model", &files).unwrap();
        std::fs::write(&partials[0].path, b"broken").unwrap();
        let state = install_test_state();
        begin_install(&state, "model", 6).await.unwrap();
        let scenario = async {
            let interrupt = async {
                let _socket = serve_weight_response(
                    &listener,
                    None,
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nab",
                )
                .await;
                while state.0.lock().await.installing_profiles["model"].bytes_pulled != 2 {
                    tokio::task::yield_now().await;
                }
            };
            let (result, ()) = tokio::join!(
                install_artifacts(&state, "model", &target, &files),
                interrupt
            );
            assert!(result.is_err());
            assert_eq!(std::fs::read(&partials[0].path).unwrap(), b"ab");
            let (result, _) = tokio::join!(
                install_artifacts(&state, "model", &target, &files),
                serve_weight_response(
                    &listener,
                    Some("bytes=2-"),
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/6\r\nContent-Length: 4\r\n\r\ncdef"
                )
            );
            result.unwrap();
            assert_eq!(std::fs::read(target.join("weights")).unwrap(), b"abcdef");
        };
        tokio::time::timeout(Duration::from_secs(5), scenario)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn interrupted_weights_resume_or_restart_before_publish() {
        const FULL: &str = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef";
        for (reply, restart) in [
            (
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef",
                false,
            ),
            (FULL, false),
            (
                "HTTP/1.1 206 Partial Content\r\nContent-Range: Bytes 03-05/06\r\nContent-Length: 3\r\n\r\ndef",
                false,
            ),
            (
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-4/6\r\nContent-Length: 3\r\n\r\ndef",
                true,
            ),
            (
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\nbad",
                true,
            ),
            (
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n",
                true,
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let target = root.path().join("model.1");
            std::fs::create_dir(&target).unwrap();
            std::fs::write(target.join("weights"), b"previous").unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let artifacts = [test_weight(&listener)];
            let state = install_test_state();
            begin_install(&state, "first", 6).await.unwrap();
            let scenario = async {
                let interrupt = async {
                    let _socket = serve_weight_response(
                        &listener,
                        None,
                        "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc",
                    )
                    .await;
                    while state.0.lock().await.installing_profiles["first"].bytes_pulled != 3 {
                        tokio::task::yield_now().await;
                    }
                };
                let (result, ()) = tokio::join!(
                    install_artifacts(&state, "first", &target, &artifacts),
                    interrupt
                );
                assert!(result.is_err());
                assert_eq!(std::fs::read(target.join("weights")).unwrap(), b"previous");
                finish_install(&state, "first", None).await;
                begin_install(&state, "first", 6).await.unwrap();
                let retry = async {
                    drop(serve_weight_response(&listener, Some("bytes=3-"), reply).await);
                    if restart {
                        drop(serve_weight_response(&listener, None, FULL).await);
                    }
                };
                let (result, ()) = tokio::join!(
                    install_artifacts(&state, "first", &target, &artifacts),
                    retry
                );
                let published = result.unwrap();
                assert_eq!(
                    state.0.lock().await.installing_profiles["first"].bytes_pulled,
                    6
                );
                assert_eq!(std::fs::read(published.join("weights")).unwrap(), b"abcdef");
                assert_eq!(std::fs::read(target.join("weights")).unwrap(), b"previous");
                assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
            };
            tokio::time::timeout(Duration::from_secs(10), scenario)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn cancelling_metadata_resolution_releases_the_profile_for_retry() {
        let state = install_test_state();
        let id = "whisper-medium-q5-0";
        let stalled = install_resolved_profile(&state, id, async {
            let mut guard = state.0.lock().await;
            assert_eq!(guard.installing_profiles[id].total_bytes, 0);
            request_cancel_install(&mut guard, id);
            drop(guard);
            std::future::pending().await
        });
        let error = tokio::time::timeout(Duration::from_secs(2), stalled)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.to_string(), format!("install cancelled for {id}"));
        let retry =
            install_resolved_profile(&state, id, async { anyhow::bail!("metadata unavailable") })
                .await
                .unwrap_err();
        assert_eq!(retry.to_string(), "metadata unavailable");
        let guard = state.0.lock().await;
        assert!(guard.installing_profiles.is_empty());
        assert!(guard.recent_installs.is_empty());
    }

    #[tokio::test]
    async fn cancelling_stalled_size_probe_releases_install() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model");
        let state = install_test_state();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut weight = test_weight(&listener);
        weight.size_bytes = 0;
        begin_install(&state, "profile", 0).await.unwrap();
        let cancel = async {
            let socket = serve_weight_response(&listener, None, "").await;
            let mut guard = state.0.lock().await;
            request_cancel_install(&mut guard, "profile");
            socket
        };
        let artifacts = [weight];
        let (result, _stalled_socket) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                install_artifacts(&state, "profile", &target, &artifacts),
                cancel
            )
        })
        .await
        .unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            "install cancelled for profile"
        );
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn cancelling_stalled_weight_discards_partial() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model");
        let state = install_test_state();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let artifacts = [test_weight(&listener)];
        begin_install(&state, "profile", 6).await.unwrap();
        let cancel = async {
            let socket = serve_weight_response(
                &listener,
                None,
                "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc",
            )
            .await;
            loop {
                let mut guard = state.0.lock().await;
                if guard.installing_profiles["profile"].bytes_pulled == 3 {
                    request_cancel_install(&mut guard, "profile");
                    return socket;
                }
                drop(guard);
                tokio::task::yield_now().await;
            }
        };
        let (result, _stalled_socket) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                install_artifacts(&state, "profile", &target, &artifacts),
                cancel
            )
        })
        .await
        .unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            "install cancelled for profile"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn mixed_shard_copy_rechecks_provenance_after_selection() {
        let state = install_test_state();
        let root = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut shard = test_weight(&listener);
        shard.filename = "model-00001-of-00002.gguf".into();
        let files = [shard];
        let mut partials =
            prepare_weight_partials(&root.path().join("model"), "test", &files).unwrap();
        let source = root.path().join(&files[0].filename);
        std::fs::write(&source, b"abcdef").unwrap();
        partials[0].local_source = Some(source.clone());
        begin_install(&state, "test", 6).await.unwrap();
        let error = download_artifacts_to_temp(&state, "test", stage.path(), &partials)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("local shard source changed: {}", source.display())
        );
        assert!(!stage.path().join(&files[0].filename).exists());
    }

    #[tokio::test]
    async fn waiting_to_publish_one_revision_does_not_block_another() {
        let state = install_test_state();
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("existing"), b"keep").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first = [test_weight(&listener)];
        let mut second = first.clone();
        second[0].filename = "other".into();
        for (profile, files) in [("first", &first), ("second", &second)] {
            begin_install(&state, profile, 6).await.unwrap();
            let partials = prepare_weight_partials(&target, profile, files).unwrap();
            std::fs::write(&partials[0].path, b"abcdef").unwrap();
        }

        let first_dir = artifact_revision_dir(&target, &first).unwrap();
        let lock = artifact_install_lock(&first_dir).unwrap();
        let held = lock.lock().await;
        let install_first = install_artifacts(&state, "first", &target, &first);
        tokio::pin!(install_first);
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = &mut install_first => panic!("published before acquiring revision lock: {result:?}"),
                () = async {
                    while Arc::strong_count(&lock) == 1 {
                        tokio::task::yield_now().await;
                    }
                } => {}
            }
            let published = install_artifacts(&state, "second", &target, &second)
                .await
                .unwrap();
            assert_eq!(std::fs::read(published.join("other")).unwrap(), b"abcdef");
        })
        .await
        .expect("another revision must publish while the first is waiting");
        drop(held);
        assert_eq!(install_first.await.unwrap(), first_dir);
    }

    #[tokio::test]
    async fn queued_artifact_install_observes_cancel_install_flag() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let state = install_test_state();
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model.1");
        begin_install(&state, "active", 0).await.unwrap();
        begin_install(&state, "queued", 0).await.unwrap();
        let lock = artifact_install_lock(&target).unwrap();
        let _active_guard = lock.lock().await;
        let staging = ArtifactStagingDir::new(&target).unwrap();
        std::fs::write(staging.0.join("partial"), b"active download").unwrap();

        let queued = async {
            let result = install_artifacts(&state, "queued", &target, &[]).await;
            finish_install(
                &state,
                "queued",
                result.as_ref().err().map(|e| e.to_string()),
            )
            .await;
            result
        };
        tokio::pin!(queued);
        poll_fn(|cx| {
            assert!(queued.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        {
            let mut guard = state.0.lock().await;
            request_cancel_install(&mut guard, "queued");
            assert!(guard.installing_profiles["queued"].cancel_requested);
        }

        let error = tokio::time::timeout(Duration::from_secs(1), queued)
            .await
            .expect("queued cancellation must finish while the target lock is still held")
            .unwrap_err();
        assert_eq!(error.to_string(), "install cancelled for queued");
        let guard = state.0.lock().await;
        assert!(!guard.installing_profiles.contains_key("queued"));
        assert!(!guard.installing_profiles["active"].cancel_requested);
        assert_eq!(guard.recent_installs[0].0, "queued");
        assert!(lock.try_lock().is_err());
        assert_eq!(
            std::fs::read(staging.0.join("partial")).unwrap(),
            b"active download"
        );
        assert!(!target.exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn artifact_install_locks_follow_target_directory_identity() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("model.1");
        let first = artifact_install_lock(&target).unwrap();
        let same = artifact_install_lock(&root.path().join(".").join("model.1")).unwrap();
        let other = artifact_install_lock(&root.path().join("model.2")).unwrap();
        assert!(Arc::ptr_eq(&first, &same));
        assert!(!Arc::ptr_eq(&first, &other));
        let guard = first.lock().await;
        assert!(same.try_lock().is_err());
        assert!(other.try_lock().is_ok());
        drop(guard);
        assert!(same.try_lock().is_ok());

        #[cfg(unix)]
        {
            let alias = root.path().join("alias");
            symlink(root.path(), &alias).unwrap();
            let aliased = artifact_install_lock(&alias.join("model.1")).unwrap();
            assert!(Arc::ptr_eq(&first, &aliased));
        }
    }

    #[test]
    fn model_install_opens_nested_directories_without_following_aliases() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("Publisher/Series")).unwrap();
        let parent = open_model_parent(root.path(), Path::new("Publisher/Series/Model")).unwrap();
        let expected = root.path().join("Publisher/Series").metadata().unwrap();
        assert_eq!(
            std::fs::File::from(parent).metadata().unwrap().ino(),
            expected.ino()
        );
        symlink("Publisher", root.path().join("Alias")).unwrap();
        assert!(open_model_parent(root.path(), Path::new("Alias/Model")).is_err());
    }

    #[tokio::test]
    async fn unregistered_weights_remain_separate_from_publisher_directories() {
        let root = tempfile::tempdir().unwrap();
        let publisher = root.path().join("Publisher");
        std::fs::create_dir(&publisher).unwrap();
        let state = install_test_state();
        begin_install(&state, "profile", 0).await.unwrap();
        std::fs::write(publisher.join("notes"), "keep").unwrap();
        assert!(open_model_parent(root.path(), Path::new("Publisher/Child")).is_err());
        assert_ne!(
            install_artifacts(&state, "profile", &publisher, &[])
                .await
                .unwrap(),
            publisher
        );
        assert_eq!(std::fs::read(publisher.join("notes")).unwrap(), b"keep");
        std::fs::remove_file(publisher.join("notes")).unwrap();
        std::fs::create_dir(publisher.join("Child")).unwrap();
        assert_ne!(
            install_artifacts(&state, "profile", &publisher, &[])
                .await
                .unwrap(),
            publisher
        );
        assert!(publisher.join("Child").is_dir());
    }

    #[tokio::test]
    async fn registration_checks_the_installed_directory_after_a_parent_move() {
        let root = tempfile::tempdir().unwrap();
        let publisher = root.path().join("Publisher");
        let target = publisher.join("Model");
        std::fs::create_dir(&publisher).unwrap();
        let state = install_test_state();
        begin_install(&state, "profile", 0).await.unwrap();
        let installed = install_model_files(&state, "profile", &target, None, &[], &[])
            .await
            .unwrap();
        verify_model_directory(&target, &installed.directory).unwrap();
        std::fs::rename(&publisher, root.path().join("OldPublisher")).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let error = verify_model_directory(&target, &installed.directory).unwrap_err();
        assert!(error.to_string().contains("directory changed"));
    }

    #[test]
    fn url_artifacts_use_the_selected_runtime_layout() {
        assert_eq!(
            installed_artifact_filename("vision-foundation", "sam2.1_t.pt".to_string()).unwrap(),
            "model.pt"
        );
        assert_eq!(
            installed_artifact_filename("llama-cpp", "stories.gguf".to_string()).unwrap(),
            "stories.gguf"
        );
        assert_eq!(
            installed_artifact_filename("whisper-cpp", "ggml-medium.bin".to_string()).unwrap(),
            "ggml-medium.bin"
        );
        assert!(
            installed_artifact_filename("vision-foundation", "sam2.1_t.bin".to_string()).is_err()
        );
    }
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn profile_with_use_cases(use_cases: &[&str]) -> Profile {
        profile_with_runtime_and_use_cases("runtime", use_cases)
    }

    fn profile_with_runtime_and_use_cases(runtime_id: &str, use_cases: &[&str]) -> Profile {
        Profile {
            gguf_quantization: None,
            profile_id: "profile".to_string(),
            model_id: "model".to_string(),
            llmfit_model_id: String::new(),
            runtime_id: runtime_id.to_string(),
            runtime_options: HashMap::new(),
            artifact_path: PathBuf::from("/tmp/model"),
            runtime_images: Vec::new(),
            runtime_image_source: RuntimeImageSource::LegacyHints,
            discovery_repo: None,
            use_cases: use_cases.iter().map(|value| value.to_string()).collect(),
            specializations: Vec::new(),
            artifact_hashes: Vec::new(),
            installed_at: "2026-06-19T00:00:00Z".to_string(),
            source: "user".to_string(),
        }
    }

    fn llmfit_test_manifest() -> ModelManifest {
        ModelManifest {
            profile_id: "llama3.2-3b".to_string(),
            model_id: "llama3.2-3b".to_string(),
            llmfit_model_id: "meta-llama/Llama-3.2-3B-Instruct".to_string(),
            runtime_id: "llm-vision-whisper".to_string(),
            runtime_options: HashMap::new(),
            tier: "small".to_string(),
            disk_size_gb: 1.0,
            min_ram_gb: 1.0,
            runtime_images: Vec::new(),
            use_cases: vec!["language.summarize".to_string()],
            specializations: Vec::new(),
            artifacts: Vec::new(),
        }
    }

    fn cpu_only_system_specs() -> llmfit_core::SystemSpecs {
        llmfit_core::SystemSpecs {
            total_ram_gb: 16.0,
            available_ram_gb: 16.0,
            total_cpu_cores: 8,
            cpu_name: "test cpu".to_string(),
            has_gpu: false,
            gpu_vram_gb: None,
            total_gpu_vram_gb: None,
            gpu_available_gb: None,
            gpu_name: None,
            gpu_count: 0,
            unified_memory: false,
            backend: llmfit_core::GpuBackend::CpuX86,
            gpus: Vec::new(),
            cluster_mode: false,
            cluster_node_count: 1,
            cluster_node_gpu_counts: Vec::new(),
        }
    }

    #[tokio::test]
    async fn discovery_prefers_a_complete_vision_source_only_for_inferred_vision() {
        let runtimes = manifests::RuntimeManifestStore::load_from_dirs(vec![
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
        ])
        .unwrap();
        let mut model = crate::llmfit_metadata::find("Qwen/Qwen3-VL-2B-Instruct")
            .unwrap()
            .clone();
        model.quantization = "Q4_K_M".into();
        let source = model.gguf_sources[0].clone();
        model.gguf_sources = ["first", "invalid", "second", "last"]
            .map(|repo| {
                let mut source = source.clone();
                source.repo = repo.into();
                source
            })
            .into();
        let weights = hf_sibling("model-Q4_K_M.gguf", &"a".repeat(64), 100);
        let mut projector = hf_sibling("mmproj-F16.gguf", &"b".repeat(64), 20);
        let (repo, artifacts) = resolve_llmfit_hf_artifacts(&model, &runtimes, async |repo| {
            let siblings = match repo {
                "first" => vec![weights.clone()],
                "invalid" => vec![hf_sibling("model-Q4_K_M.gguf", "", 100), projector.clone()],
                "second" => vec![weights.clone(), projector.clone()],
                _ => panic!("should stop at the complete source"),
            };
            Ok(HfModelInfo {
                sha: format!("{repo}-rev"),
                siblings,
            })
        })
        .await
        .unwrap();
        assert_eq!(repo, "second");
        assert_eq!(artifacts.len(), 2);
        assert!(
            artifacts
                .iter()
                .all(|a| a.url.contains("/second/resolve/second-rev/"))
        );

        projector.lfs.as_mut().unwrap().sha256.clear();
        let mut with_translation = model.clone();
        with_translation.name = "Qwen/Qwen2.5-14B-Instruct".into();
        let mut text = model.clone();
        text.capabilities.clear();
        for (candidate, expected_requests) in [(&model, 4), (&with_translation, 4), (&text, 1)] {
            let mut requests = 0;
            let (repo, artifacts) =
                resolve_llmfit_hf_artifacts(candidate, &runtimes, async |repo| {
                    requests += 1;
                    anyhow::ensure!(repo != "last", "unavailable");
                    Ok(HfModelInfo {
                        sha: repo.into(),
                        siblings: vec![weights.clone(), projector.clone()],
                    })
                })
                .await
                .unwrap();
            assert_eq!(repo, "first");
            assert_eq!(artifacts.len(), 1);
            assert_eq!(requests, expected_requests);
        }
    }

    #[test]
    fn vision_discovery_prioritizes_projector_hints_without_excluding_sources() {
        let runtimes = manifests::RuntimeManifestStore::default();
        let mut model = crate::llmfit_metadata::find("Qwen/Qwen3-VL-2B-Instruct")
            .unwrap()
            .clone();
        let source = &model.gguf_sources[0];
        model.gguf_sources = [
            ("text", Some(false)),
            ("unknown", None),
            ("first", Some(true)),
            ("second", Some(true)),
        ]
        .map(|(repo, has_mmproj)| {
            let mut source = source.clone();
            source.repo = repo.into();
            source.has_mmproj = has_mmproj;
            source
        })
        .into();
        assert_eq!(
            discovery_repos(&model, &runtimes),
            ["first", "second", "unknown", "text"]
        );
        model.capabilities.clear();
        assert_eq!(
            discovery_repos(&model, &runtimes),
            ["text", "unknown", "first", "second"]
        );
    }

    #[test]
    fn text_discovery_skips_projectors_even_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("runtimes");
        std::fs::create_dir(&root).unwrap();
        let vision = crate::llmfit_metadata::find("Qwen/Qwen3-VL-2B-Instruct").unwrap();
        let runtime = serde_json::json!({
            "runtime_id": "llama-cpp",
            "images": {"cpu": "example/llama:cpu"},
            "discovery": {"task_overrides": [{
                "models": [vision.name], "use_cases": ["language.summarize"]
            }]}
        });
        std::fs::write(root.join("llama-cpp.json"), runtime.to_string()).unwrap();
        let runtimes =
            manifests::RuntimeManifestStore::load_from_dirs(vec![dir.path().to_owned()]).unwrap();
        let model = crate::llmfit_metadata::find("Qwen/Qwen2.5-7B-Instruct").unwrap();
        let mut info = HfModelInfo {
            sha: "revision".into(),
            siblings: vec![hf_sibling("model-Q4_K_M.gguf", &"a".repeat(64), 100)],
        };
        for name in ["mmproj-F16.gguf", "mmproj-F16-00001-of-00002.gguf"] {
            info.siblings.truncate(1);
            info.siblings.push(hf_sibling(name, &"b".repeat(64), 50));
            for candidate in [model, vision] {
                let files =
                    discovery_artifacts(candidate, "org/repo", &info, &runtimes, None).unwrap();
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].role, "model");
            }
        }
    }

    #[test]
    fn vision_discovery_matches_projectors_to_selected_shards() {
        let runtimes = manifests::RuntimeManifestStore::default();
        let model = crate::llmfit_metadata::find("Qwen/Qwen3-VL-2B-Instruct").unwrap();
        let mut info = HfModelInfo {
            sha: "revision".into(),
            siblings: vec![
                hf_sibling(
                    "v2/Example-1.2B-Q4_K_M-00001-of-00002.gguf",
                    &"a".repeat(64),
                    100,
                ),
                hf_sibling(
                    "v2/Example-1.2B-Q4_K_M-00002-of-00002.gguf",
                    &"b".repeat(64),
                    100,
                ),
                hf_sibling("v2/mmproj-Example-12B-F16.gguf", &"c".repeat(64), 60),
                hf_sibling("v1/mmproj.gguf", &"d".repeat(64), 40),
            ],
        };
        let resolve = |info: &HfModelInfo| {
            discovery_artifacts(model, "org/repo", info, &runtimes, None).unwrap()
        };
        assert_eq!(resolve(&info).len(), 2);
        for name in [
            "mmproj-F16.gguf",
            "v2/mmproj-F16.gguf",
            "v2/example-1.2b.mmproj-Q8_0.gguf",
        ] {
            info.siblings
                .insert(0, hf_sibling(name, &"e".repeat(64), 50));
            let files = resolve(&info);
            assert_eq!(files[2].role, "mmproj");
            assert!(
                files[2].url.ends_with(&format!("/revision/{name}")),
                "{}",
                files[2].url
            );
        }
    }

    #[test]
    fn gemma_fit_uses_the_download_quant_and_includes_the_projector() {
        let runtimes = manifests::RuntimeManifestStore::load_from_dirs(vec![
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
        ])
        .unwrap();
        let id = "gemma-4-e4b-it-q4-k-xl";
        let model = manifests::find_generated_llmfit_catalog_model(id, &runtimes).unwrap();
        let repo = "unsloth/gemma-4-E4B-it-qat-GGUF";
        assert_eq!(discovery_repos(model, &runtimes), [repo]);
        let mut info = HfModelInfo {
            sha: "revision".into(),
            siblings: vec![
                hf_sibling("model-Q4_K_M.gguf", &"a".repeat(64), 100),
                hf_sibling("model-UD-Q4_K_XL.gguf", &"b".repeat(64), 4_215_693_760),
            ],
        };
        assert!(discovery_artifacts(model, repo, &info, &runtimes, None).is_err());
        info.siblings
            .push(hf_sibling("mmproj-F16.gguf", &"c".repeat(64), 990_372_672));
        let artifacts = discovery_artifacts(model, repo, &info, &runtimes, None).unwrap();
        assert!(
            artifacts
                .iter()
                .all(|a| a.url.contains("/resolve/revision/"))
        );
        let manifest =
            manifests::generated_llmfit_model_manifest(id, artifacts, &runtimes).unwrap();
        assert_eq!(manifest.runtime_options["VISION_HANDLER"], "gemma4");
        assert!(manifest.use_cases.iter().any(|task| task == "vision.ocr"));
        let download = manifests::GgufDownload::from_artifacts(&manifest.artifacts).unwrap();
        assert_eq!(download.quant.as_deref(), Some("UD-Q4_K_XL"));
        assert_eq!(download.bytes, Some(4_215_693_760 + 990_372_672));
        let mut system = cpu_only_system_specs();
        system.available_ram_gb = 6.0;
        let variant = crate::hardware::Variant::Cpu;
        let fit = crate::llmfit_metadata::ArtifactFit::estimate(
            model,
            &download,
            &system,
            variant,
            &manifest.runtime_options,
        )
        .unwrap();
        assert!(fit.usable_context > 0 && fit.usable_context < model.context_length);
        let mut runtime_options = manifest.runtime_options;
        crate::llmfit_metadata::apply_llama_runtime_options(
            model,
            &mut runtime_options,
            &system,
            variant,
            &download,
        );
        assert_eq!(runtime_options["N_CTX"], fit.usable_context.to_string());
        let mut catalog = llmfit_core::ModelFit::analyze(model, &system);
        fit.apply(&mut catalog, &download);
        assert_eq!(catalog.best_quant, "UD-Q4_K_XL");
        assert_eq!(catalog.usable_context, fit.usable_context);

        system.available_ram_gb = 5.0;
        let estimate = |artifacts: &[ManifestArtifact]| {
            crate::llmfit_metadata::ArtifactFit::estimate(
                model,
                &manifests::GgufDownload::from_artifacts(artifacts).unwrap(),
                &system,
                variant,
                &HashMap::new(),
            )
            .unwrap()
        };
        assert!(estimate(&manifest.artifacts[..1]).usable_context > 0);
        assert_eq!(estimate(&manifest.artifacts).usable_context, 0);
        assert_eq!(
            estimate(&manifest.artifacts).level,
            llmfit_core::FitLevel::TooTight
        );
    }

    #[test]
    fn artifact_fit_replaces_estimated_weights_in_gib() {
        let model = crate::llmfit_metadata::find("meta-llama/Llama-3.2-3B-Instruct").unwrap();
        let quant = "Q4_K_M";
        let context = 2048;
        let system = cpu_only_system_specs();
        let options = HashMap::from([("N_CTX".into(), context.to_string())]);
        let companion_bytes = 1 << 29;
        let estimated_bytes = model.estimate_disk_gb(quant) * 1_000_000_000.0;
        let overhead_and_cache =
            0.5 + model.kv_cache_gb(context, llmfit_core::models::KvQuant::Fp16);

        for (bytes, expected_bytes) in [
            (Some(2 << 30), (2_u64 << 30) as f64),
            (None, estimated_bytes + companion_bytes as f64),
        ] {
            let download = manifests::GgufDownload {
                quant: Some(quant.into()),
                bytes,
                known_companion_bytes: companion_bytes,
                ..Default::default()
            };
            let fit = crate::llmfit_metadata::ArtifactFit::estimate(
                model,
                &download,
                &system,
                crate::hardware::Variant::Cpu,
                &options,
            )
            .unwrap();
            let expected = expected_bytes / 1_073_741_824.0 + overhead_and_cache;
            assert!(
                (fit.memory_required_gb - expected).abs() < 1e-9,
                "expected {expected} GiB, got {} GiB for {bytes:?}",
                fit.memory_required_gb
            );
        }
    }

    #[test]
    fn artifact_speed_uses_the_download_quant_only_when_llmfit_can_price_it() {
        let model = crate::llmfit_metadata::find("meta-llama/Llama-3.2-3B-Instruct").unwrap();
        let system = cpu_only_system_specs();
        let options = HashMap::from([("N_CTX".into(), "2048".into())]);
        let speed = |quant: &str| {
            let download = manifests::GgufDownload {
                quant: Some(quant.into()),
                bytes: Some(2 << 30),
                ..Default::default()
            };
            crate::llmfit_metadata::ArtifactFit::estimate(
                model,
                &download,
                &system,
                crate::hardware::Variant::Cpu,
                &options,
            )
            .unwrap()
            .estimated_tps
        };
        assert!(speed("UD-Q4_K_XL").is_some_and(|tps| tps > 0.0));
        assert_eq!(speed("Q4_UNKNOWN"), None);
    }

    #[test]
    fn fixed_fit_only_budgets_memory_visible_to_the_selected_variant() {
        use crate::hardware::Variant;
        use llmfit_core::{GpuBackend, RunMode};
        let model = crate::llmfit_metadata::find("meta-llama/Llama-3.2-3B-Instruct").unwrap();
        let download = manifests::GgufDownload {
            quant: Some("Q4_K_M".into()),
            bytes: Some(2 << 30),
            ..Default::default()
        };
        let mut system = cpu_only_system_specs();
        system.has_gpu = true;
        system.gpus.push(llmfit_core::hardware::GpuInfo {
            name: "test GPU".into(),
            vram_gb: Some(12.0),
            backend: GpuBackend::Cuda,
            count: 2,
            unified_memory: false,
            free_vram_gb: Some(20.0),
            free_vram_per_card_gb: vec![9.0, 11.0],
            pcie_links: Vec::new(),
        });
        let estimate = |variant, layers: &str| {
            crate::llmfit_metadata::ArtifactFit::estimate(
                model,
                &download,
                &system,
                variant,
                &HashMap::from([
                    ("N_GPU_LAYERS".into(), layers.into()),
                    ("N_CTX".into(), "2048".into()),
                ]),
            )
        };
        let gpu = estimate(Variant::Cuda, "-1").unwrap();
        assert_eq!(
            (gpu.run_mode, gpu.memory_available_gb, gpu.usable_context),
            (RunMode::Gpu, 9.0, 2048)
        );
        assert!(estimate(Variant::Rocm, "-1").is_none());
        for (variant, layers) in [(Variant::Cpu, "-1"), (Variant::Cuda, "0")] {
            let cpu = estimate(variant, layers).unwrap();
            assert_eq!(
                (cpu.run_mode, cpu.memory_available_gb),
                (RunMode::CpuOnly, system.available_ram_gb)
            );
        }
    }

    #[test]
    fn task_score_recovers_general_quality_when_chat_quality_reaches_100() {
        let mut model = crate::llmfit_metadata::find("meta-llama/Llama-3.3-70B-Instruct")
            .unwrap()
            .clone();
        let mut system = cpu_only_system_specs();
        system.available_ram_gb = 42.0;
        system.total_ram_gb = 42.0;
        model.use_case = "Chat".into();
        let fit = llmfit_core::ModelFit::analyze(&model, &system);
        assert_eq!(fit.score_components.quality, 100.0);
        model.use_case = "General".into();
        let general = llmfit_core::ModelFit::analyze(&model, &system);
        assert!(general.score_components.quality < 100.0);
        let score =
            |fit| crate::llmfit_metadata::task_score(fit, llmfit_core::UseCase::General, false);
        assert_eq!(score(&fit), score(&general));
    }

    #[test]
    fn code_model_task_scores_follow_the_requested_task() {
        let model = crate::llmfit_metadata::find("google/codegemma-2b").unwrap();
        let mut fit = llmfit_core::ModelFit::analyze(model, &cpu_only_system_specs());
        assert_eq!(fit.use_case, llmfit_core::UseCase::Coding);
        fit.fit_level = llmfit_core::FitLevel::Good;
        fit.estimated_tps = 20.0;
        fit.usable_context = 4096;
        let general_quality = fit.score_components.quality - 6.0;
        fit.score_components.fit = 100.0;
        let scores = use_case_fit_scores(
            &fit,
            &["language.extract".into(), "language.analyze".into()],
            false,
        );
        assert_eq!(scores[0].score, general_quality * 0.45 + 40.0);
        assert_eq!(scores[1].score, general_quality * 0.55 + 34.5);
    }

    #[test]
    fn native_profiles_cannot_assign_another_engines_use_cases() {
        let use_cases = ["speech.transcribe", "language.summarize"];
        for (runtime, supported, unsupported) in [
            (LLAMA_RUNTIME_ID, "language.summarize", "speech.transcribe"),
            (
                WHISPER_RUNTIME_ID,
                "speech.transcribe",
                "language.summarize",
            ),
        ] {
            let profile = profile_with_runtime_and_use_cases(runtime, &use_cases);
            assert!(profile_supports_use_case(&profile, supported));
            assert!(!profile_supports_use_case(&profile, unsupported));
            assert!(validate_profile_use_case_compatibility(&profile).is_err());
        }
    }

    #[test]
    fn classify_requires_a_decision_runtime_even_for_stale_profiles() {
        for runtime in [LLAMA_RUNTIME_ID, COMBINED_RUNTIME_ID, "vision-foundation"] {
            let profile = profile_with_runtime_and_use_cases(runtime, &["language.classify"]);
            assert!(!profile_supports_use_case(&profile, "language.classify"));
        }
        let profile = profile_with_runtime_and_use_cases(
            manifests::SYSTEMONE_RUNTIME_ID,
            &["language.classify", "language.analyze"],
        );
        assert!(profile_supports_use_case(&profile, "language.classify"));
        assert!(!profile_supports_use_case(&profile, "language.analyze"));
    }

    #[test]
    fn profile_supports_only_declared_use_cases() {
        let profile = profile_with_use_cases(&["language.summarize", "language.embed"]);

        assert!(profile_supports_use_case(&profile, "language.summarize"));
        assert!(profile_supports_use_case(&profile, "language.embed"));
        assert!(!profile_supports_use_case(&profile, "vision.describe"));
    }

    #[test]
    fn speech_translation_requires_an_explicit_use_case() {
        let profile =
            profile_with_runtime_and_use_cases("llm-vision-whisper", &["speech.transcribe"]);

        assert!(!profile_supports_use_case(&profile, "speech.translate"));
        assert!(!profile_supports_use_case(&profile, "speech.synthesize"));
    }

    #[test]
    fn declared_unknown_language_task_is_unavailable() {
        let profile = profile_with_runtime_and_use_cases("llama-cpp", &["language.generate"]);
        assert!(!profile_supports_use_case(&profile, "language.generate"));
    }

    #[test]
    fn retired_synthesis_profiles_cannot_be_assigned() {
        let profile = profile_with_runtime_and_use_cases("stub", &["speech.synthesize"]);

        assert!(!profile_supports_use_case(&profile, "speech.synthesize"));
        assert!(!profile_supports_use_case(&profile, "speech.transcribe"));
    }

    #[test]
    fn generative_vision_profile_cannot_use_narrow_detection_or_segmentation_grants() {
        let profile = profile_with_runtime_and_use_cases(
            "llm-vision-whisper",
            &[
                "vision.describe",
                "vision.detect",
                "vision.segment",
                "vision.ocr",
            ],
        );

        assert!(!profile_supports_use_case(&profile, "vision.detect"));
        assert!(!profile_supports_use_case(&profile, "vision.segment"));
        assert!(validate_profile_use_case_compatibility(&profile).is_err());
    }

    #[test]
    fn vision_foundation_detect_requires_model_pt() {
        let mut profile =
            profile_with_runtime_and_use_cases("vision-foundation", &["vision.detect"]);
        profile.artifact_hashes = vec![crate::profiles::ArtifactHash {
            role: "model".to_string(),
            filename: "model.onnx".to_string(),
            sha256: "hash".to_string(),
        }];
        profile.specializations = vec!["object-detection".to_string(), "ultralytics".to_string()];

        assert!(!profile_supports_use_case(&profile, "vision.detect"));
        assert!(validate_profile_use_case_compatibility(&profile).is_err());

        profile.artifact_hashes[0].filename = "model.pt".to_string();

        assert!(profile_supports_use_case(&profile, "vision.detect"));
        assert!(validate_profile_use_case_compatibility(&profile).is_ok());
    }

    #[test]
    fn vision_foundation_rejects_cross_task_assignment() {
        let mut profile =
            profile_with_runtime_and_use_cases("vision-foundation", &["vision.segment"]);
        profile.artifact_hashes = vec![crate::profiles::ArtifactHash {
            role: "model".to_string(),
            filename: "model.pt".to_string(),
            sha256: "hash".to_string(),
        }];

        assert!(!profile_supports_use_case(&profile, "vision.depth"));
        assert!(profile_supports_use_case(&profile, "vision.segment"));
    }

    #[test]
    fn ultralytics_sam_profile_can_use_segment() {
        let mut profile =
            profile_with_runtime_and_use_cases("vision-foundation", &["vision.segment"]);
        profile.specializations = vec![
            "promptable-segmentation".to_string(),
            "sam2.1".to_string(),
            "ultralytics".to_string(),
        ];
        profile.artifact_hashes = vec![crate::profiles::ArtifactHash {
            role: "model".to_string(),
            filename: "model.pt".to_string(),
            sha256: "hash".to_string(),
        }];

        assert!(profile_supports_use_case(&profile, "vision.segment"));
        assert!(validate_profile_use_case_compatibility(&profile).is_ok());
    }

    #[test]
    fn legacy_sam2_profile_cannot_use_segment_with_sam21_runtime() {
        let mut profile =
            profile_with_runtime_and_use_cases("vision-foundation", &["vision.segment"]);
        profile.specializations = vec!["promptable-segmentation".to_string(), "sam2".to_string()];
        profile.artifact_hashes = vec![
            crate::profiles::ArtifactHash {
                role: "model".to_string(),
                filename: "model.pt".to_string(),
                sha256: "hash".to_string(),
            },
            crate::profiles::ArtifactHash {
                role: "config".to_string(),
                filename: "config.yaml".to_string(),
                sha256: "hash".to_string(),
            },
        ];

        assert!(!profile_supports_use_case(&profile, "vision.segment"));
        assert!(validate_profile_use_case_compatibility(&profile).is_err());
    }

    #[test]
    fn segment_profile_with_legacy_extra_artifact_is_rejected() {
        let mut profile =
            profile_with_runtime_and_use_cases("vision-foundation", &["vision.segment"]);
        profile.model_id = "custom-segmenter".to_string();
        profile.artifact_hashes.push(crate::profiles::ArtifactHash {
            role: "config".to_string(),
            filename: "config.yaml".to_string(),
            sha256: "hash2".to_string(),
        });

        assert!(!profile_supports_use_case(&profile, "vision.segment"));
        assert!(validate_profile_use_case_compatibility(&profile).is_err());
    }

    #[test]
    fn vision_foundation_catalog_profile_is_compatible() {
        let mut manifest = sam2_catalog_manifest("sam2-hiera-tiny", "facebook/sam2-hiera-tiny");
        manifest.specializations = vec!["promptable-segmentation".to_string(), "sam2".to_string()];

        assert!(catalog_profile_is_compatible(&manifest));
    }

    #[test]
    fn sam21_catalog_profile_is_compatible() {
        let mut manifest = sam2_catalog_manifest("sam2.1-hiera-tiny", "facebook/sam2.1-hiera-tiny");
        manifest.specializations = vec![
            "promptable-segmentation".to_string(),
            "sam2.1".to_string(),
            "ultralytics".to_string(),
        ];

        assert!(catalog_profile_is_compatible(&manifest));
    }

    #[test]
    fn catalog_compatibility_does_not_depend_on_optional_specializations() {
        let mut manifest = sam2_catalog_manifest("custom-sam2", "custom-sam2");
        manifest.specializations = vec!["promptable-segmentation".to_string()];

        assert!(catalog_profile_is_compatible(&manifest));
    }

    fn sam2_catalog_manifest(profile_id: &str, model_id: &str) -> manifests::CatalogProfileInfo {
        manifests::CatalogProfileInfo {
            gguf: None,
            quantization_override: None,
            runtime_images: Vec::new(),
            profile_id: profile_id.to_string(),
            model_id: model_id.to_string(),
            llmfit_model_id: String::new(),
            runtime_id: "vision-foundation".to_string(),
            runtime_options: HashMap::new(),
            tier: "small".to_string(),
            disk_size_gb: 0.16,
            min_ram_gb: 4.0,
            use_cases: vec!["vision.segment".to_string()],
            specializations: Vec::new(),
        }
    }

    #[test]
    fn llmfit_runtime_options_set_context_and_cpu_only_layers() {
        let mut manifest = llmfit_test_manifest();
        let system = cpu_only_system_specs();

        crate::llmfit_metadata::apply_llama_runtime_options(
            crate::llmfit_metadata::find(&manifest.llmfit_model_id).unwrap(),
            &mut manifest.runtime_options,
            &system,
            crate::hardware::Variant::Cpu,
            &Default::default(),
        );
        let model = crate::llmfit_metadata::find(&manifest.llmfit_model_id).unwrap();
        let bytes_per_token = model.kv_cache_gb(1, llmfit_core::models::KvQuant::Fp16);
        let weight_gib = model.estimate_disk_gb(&model.quantization) * 1e9 / 1_073_741_824.0;
        let expected =
            ((system.available_ram_gb * 0.98 - weight_gib - 0.5) / bytes_per_token) as u32;

        assert_eq!(
            manifest.runtime_options.get("N_CTX"),
            Some(&expected.min(model.context_length).to_string())
        );
        assert_eq!(
            manifest.runtime_options.get("N_GPU_LAYERS"),
            Some(&"0".to_string())
        );
    }

    #[test]
    fn llmfit_runtime_options_preserve_manifest_overrides() {
        let mut manifest = llmfit_test_manifest();
        manifest
            .runtime_options
            .insert("N_CTX".to_string(), "2048".to_string());
        manifest
            .runtime_options
            .insert("N_GPU_LAYERS".to_string(), "12".to_string());
        let system = cpu_only_system_specs();

        crate::llmfit_metadata::apply_llama_runtime_options(
            crate::llmfit_metadata::find(&manifest.llmfit_model_id).unwrap(),
            &mut manifest.runtime_options,
            &system,
            crate::hardware::Variant::Cpu,
            &Default::default(),
        );

        assert_eq!(
            manifest.runtime_options.get("N_CTX"),
            Some(&"2048".to_string())
        );
        assert_eq!(
            manifest.runtime_options.get("N_GPU_LAYERS"),
            Some(&"12".to_string())
        );
    }

    #[hegel::test]
    fn profile_supports_exactly_generated_declared_use_cases(tc: TestCase) {
        let declared = tc.draw(
            gs::vecs(gs::sampled_from(vec![
                "language.summarize".to_string(),
                "language.extract".to_string(),
                "speech.transcribe".to_string(),
                "vision.describe".to_string(),
            ]))
            .max_size(4),
        );
        let requested = tc.draw(gs::sampled_from(vec![
            "language.summarize".to_string(),
            "language.extract".to_string(),
            "speech.transcribe".to_string(),
            "vision.describe".to_string(),
        ]));
        let declared_refs = declared.iter().map(String::as_str).collect::<Vec<_>>();
        let profile = profile_with_use_cases(&declared_refs);

        assert_eq!(
            profile_supports_use_case(&profile, &requested),
            declared.iter().any(|use_case| use_case == &requested)
        );
    }

    #[test]
    fn sums_profile_artifact_directory_size() {
        let root =
            std::env::temp_dir().join(format!("aileron-profile-size-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).expect("temp dir");
        let nested = root.join("nested");
        std::fs::create_dir(&nested).expect("nested dir");
        std::fs::write(root.join("model.gguf"), vec![0; 7]).expect("model file");
        std::fs::write(nested.join("projector.gguf"), vec![0; 5]).expect("projector file");

        assert_eq!(stored_size_bytes(&root), 12);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn usage_matches_declared_runtime_image_refs() {
        let mut usage = RuntimeImageUsage::default();
        usage.record("example/asr:vulkan", Some("whisper"), UsageKind::Fallback);
        let cpu = StoredRuntimeImage {
            image_id: "cpu".to_string(),
            image_ref: "example/asr:cpu".to_string(),
            names: vec!["example/asr:cpu".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: None,
            size_bytes: 1,
            source: "user".to_string(),
        };
        let vulkan = StoredRuntimeImage {
            image_id: "vulkan".to_string(),
            image_ref: "example/asr:vulkan".to_string(),
            names: vec!["example/asr:vulkan".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "vulkan".to_string(),
            digest: None,
            size_bytes: 1,
            source: "user".to_string(),
        };

        assert_eq!(usage.classify(&cpu).kind, UsageKind::Unused);
        assert_eq!(usage.classify(&vulkan).kind, UsageKind::Fallback);
        usage.record("example/asr_vulkan", Some("whisper"), UsageKind::Preferred);
        assert_eq!(usage.classify(&vulkan).kind, UsageKind::Preferred);
        usage.record("example/asr:vulkan", Some("whisper"), UsageKind::Busy);
        assert_eq!(usage.classify(&vulkan).kind, UsageKind::Busy);
        let without_metadata = StoredRuntimeImage {
            image_id: crate::container::store_key(&vulkan.image_ref),
            image_ref: String::new(),
            names: vec![],
            ..vulkan
        };
        let protected = usage.classify(&without_metadata);
        assert_eq!(protected.kind, UsageKind::Busy);
        assert_eq!(protected.profiles, ["whisper"]);
    }

    #[test]
    fn runtime_image_match_refs_filters_and_dedupes_names() {
        let image = StoredRuntimeImage {
            image_id: "image".to_string(),
            image_ref: "example/runtime:cpu".to_string(),
            names: vec![
                "<none>:<none>".to_string(),
                "example/runtime:cpu".to_string(),
                "localhost/runtime:cpu".to_string(),
                "localhost/runtime:cpu".to_string(),
                String::new(),
            ],
            runtime_id: "runtime".to_string(),
            variant: "cpu".to_string(),
            digest: None,
            size_bytes: 1,
            source: "user".to_string(),
        };

        assert_eq!(
            image.match_refs(),
            vec![
                "example/runtime:cpu".to_string(),
                "localhost/runtime:cpu".to_string()
            ]
        );
    }

    #[test]
    fn dedupes_duplicate_runtime_image_rows() {
        let mut images = vec![
            StoredRuntimeImage {
                image_id: "same-image".to_string(),
                image_ref: "example/vision:rocm".to_string(),
                names: vec!["example/vision:rocm".to_string()],
                runtime_id: "llm-vision-whisper".to_string(),
                variant: "rocm".to_string(),
                digest: None,
                size_bytes: 1,
                source: "user".to_string(),
            },
            StoredRuntimeImage {
                image_id: "same-image".to_string(),
                image_ref: "example/vision:rocm".to_string(),
                names: vec!["example/vision:rocm".to_string()],
                runtime_id: "llm-vision-whisper".to_string(),
                variant: "rocm".to_string(),
                digest: None,
                size_bytes: 1,
                source: "user".to_string(),
            },
        ];

        dedupe_runtime_images(&mut images);

        assert_eq!(images.len(), 1);
    }

    #[test]
    fn dedupes_same_runtime_image_with_multiple_refs() {
        let mut images = vec![
            StoredRuntimeImage {
                image_id: "same-image".to_string(),
                image_ref: "ghcr.io/example/vision:rocm".to_string(),
                names: vec!["ghcr.io/example/vision:rocm".to_string()],
                runtime_id: "llm-vision-whisper".to_string(),
                variant: "rocm".to_string(),
                digest: None,
                size_bytes: 1,
                source: "user".to_string(),
            },
            StoredRuntimeImage {
                image_id: "same-image".to_string(),
                image_ref: "localhost/vision:rocm".to_string(),
                names: vec!["localhost/vision:rocm".to_string()],
                runtime_id: "llm-vision-whisper".to_string(),
                variant: "rocm".to_string(),
                digest: None,
                size_bytes: 1,
                source: "user".to_string(),
            },
        ];

        dedupe_runtime_images(&mut images);

        assert_eq!(images.len(), 1);
    }

    #[test]
    fn dedupes_same_runtime_ref_with_multiple_image_ids() {
        let mut images = vec![
            StoredRuntimeImage {
                image_id: "old-image".to_string(),
                image_ref: "ghcr.io/example/vision:rocm".to_string(),
                names: vec!["ghcr.io/example/vision:rocm".to_string()],
                runtime_id: "llm-vision-whisper".to_string(),
                variant: "rocm".to_string(),
                digest: None,
                size_bytes: 1,
                source: "user".to_string(),
            },
            StoredRuntimeImage {
                image_id: "new-image".to_string(),
                image_ref: "ghcr.io/example/vision:rocm".to_string(),
                names: vec!["ghcr.io/example/vision:rocm".to_string()],
                runtime_id: "llm-vision-whisper".to_string(),
                variant: "rocm".to_string(),
                digest: None,
                size_bytes: 1,
                source: "user".to_string(),
            },
        ];

        dedupe_runtime_images(&mut images);

        assert_eq!(images.len(), 1);
    }

    #[test]
    fn dedupe_prefers_user_runtime_before_system_runtime() {
        let mut images = vec![
            StoredRuntimeImage {
                image_id: "same-image".to_string(),
                image_ref: "ghcr.io/example/vision:cpu".to_string(),
                names: vec!["ghcr.io/example/vision:cpu".to_string()],
                runtime_id: "llm-vision-whisper".to_string(),
                variant: "cpu".to_string(),
                digest: None,
                size_bytes: 1,
                source: "user".to_string(),
            },
            StoredRuntimeImage {
                image_id: "same-image".to_string(),
                image_ref: "ghcr.io/example/vision:cpu".to_string(),
                names: vec!["ghcr.io/example/vision:cpu".to_string()],
                runtime_id: "llm-vision-whisper".to_string(),
                variant: "cpu".to_string(),
                digest: None,
                size_bytes: 1,
                source: "system".to_string(),
            },
        ];

        dedupe_runtime_images(&mut images);

        assert_eq!(images.len(), 1);
        assert_eq!(images[0].source, "user");
    }

    #[test]
    fn remote_tag_check_rejects_local_digest_and_untagged_refs() {
        assert!(remote_tag_is_checkable("ghcr.io/example/runtime:cpu"));
        assert!(remote_tag_is_checkable("registry.example:5000/runtime:cpu"));
        assert!(!remote_tag_is_checkable("localhost/runtime:cpu"));
        assert!(!remote_tag_is_checkable(
            "ghcr.io/example/runtime@sha256:1234"
        ));
        assert!(!remote_tag_is_checkable("ghcr.io/example/runtime"));
    }

    #[hegel::test]
    fn remote_tag_check_accepts_generated_remote_tagged_refs(tc: TestCase) {
        let registry = tc.draw(gs::sampled_from(vec![
            "ghcr.io".to_string(),
            "registry.example:5000".to_string(),
        ]));
        let runtime = tc.draw(gs::sampled_from(vec![
            "llm".to_string(),
            "asr".to_string(),
            "vision".to_string(),
        ]));
        let tag = tc.draw(gs::sampled_from(vec![
            "cpu".to_string(),
            "cuda".to_string(),
            "rocm".to_string(),
            "vulkan".to_string(),
        ]));

        assert!(remote_tag_is_checkable(&format!(
            "{registry}/example/{runtime}:{tag}"
        )));
    }

    #[hegel::test]
    fn remote_tag_check_rejects_generated_local_digest_and_untagged_refs(tc: TestCase) {
        let runtime = tc.draw(gs::sampled_from(vec![
            "llm".to_string(),
            "asr".to_string(),
            "vision".to_string(),
        ]));
        let tag = tc.draw(gs::sampled_from(vec![
            "cpu".to_string(),
            "cuda".to_string(),
            "rocm".to_string(),
            "vulkan".to_string(),
        ]));

        assert!(!remote_tag_is_checkable(&format!(
            "localhost/{runtime}:{tag}"
        )));
        assert!(!remote_tag_is_checkable(&format!(
            "ghcr.io/example/{runtime}@sha256:abc"
        )));
        assert!(!remote_tag_is_checkable(&format!(
            "ghcr.io/example/{runtime}"
        )));
    }

    #[test]
    fn remote_tag_runtime_status_reports_up_to_date_when_digests_match() {
        let image = StoredRuntimeImage {
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            names: vec!["ghcr.io/example/runtime:cpu".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: Some("sha256:abc".to_string()),
            size_bytes: 1,
            source: "user".to_string(),
        };

        let status = runtime_image_remote_status(&image, |_| Ok("sha256:abc".to_string()));

        assert!(!status.available);
        assert_eq!(status.status, "up to date");
    }

    #[test]
    fn remote_tag_runtime_status_reports_update_when_digests_differ() {
        let image = StoredRuntimeImage {
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            names: vec!["ghcr.io/example/runtime:cpu".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: Some("sha256:abc".to_string()),
            size_bytes: 1,
            source: "user".to_string(),
        };

        let status = runtime_image_remote_status(&image, |_| Ok("sha256:def".to_string()));

        assert!(status.available);
        assert_eq!(status.status, "update available");
    }

    #[test]
    fn remote_tag_runtime_status_does_not_report_update_when_check_fails() {
        let image = StoredRuntimeImage {
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            names: vec!["ghcr.io/example/runtime:cpu".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: Some("sha256:abc".to_string()),
            size_bytes: 1,
            source: "user".to_string(),
        };

        let status = runtime_image_remote_status(&image, |_| anyhow::bail!("offline"));

        assert!(!status.available);
        assert_eq!(status.status, "update check failed");
    }

    #[test]
    fn remote_tag_runtime_status_does_not_report_update_without_local_digest() {
        let image = StoredRuntimeImage {
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            names: vec!["ghcr.io/example/runtime:cpu".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: None,
            size_bytes: 1,
            source: "user".to_string(),
        };

        let status = runtime_image_remote_status(&image, |_| Ok("sha256:def".to_string()));

        assert!(!status.available);
        assert_eq!(status.status, "installed: digest unavailable");
    }

    #[tokio::test]
    async fn only_the_current_runtime_update_claim_can_finish() {
        let state = install_test_state();
        let image = "ghcr.io/example/runtime:cpu";
        let (first, duplicate) = tokio::join!(
            claim_runtime_update_check(&state, image, "a"),
            claim_runtime_update_check(&state, image, "a"),
        );
        let first = first.xor(duplicate).expect("exactly one check claimed");
        let second = claim_runtime_update_check(&state, image, "b")
            .await
            .unwrap();
        let current = claim_runtime_update_check(&state, image, "a")
            .await
            .unwrap();
        finish_runtime_update_check(&state, image, first, Ok("old".into())).await;
        assert_eq!(
            state.0.lock().await.runtime_update_checks[image].claim,
            Some(current)
        );
        finish_runtime_update_check(&state, image, current, Ok("a".into())).await;
        finish_runtime_update_check(&state, image, second, Ok("old".into())).await;
        assert!(
            claim_runtime_update_check(&state, image, "a")
                .await
                .is_none()
        );
        assert_eq!(
            state.0.lock().await.runtime_update_checks[image].status,
            "up to date"
        );
    }

    #[test]
    fn remote_tag_cached_status_checks_when_no_cache_exists() {
        let image = StoredRuntimeImage {
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            names: vec!["ghcr.io/example/runtime:cpu".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: Some("sha256:abc".to_string()),
            size_bytes: 1,
            source: "user".to_string(),
        };

        let status = runtime_image_cached_status(&image, None);

        assert!(!status.available);
        assert_eq!(status.status, "checking for updates");
    }

    #[test]
    fn remote_tag_cached_status_uses_matching_cached_update() {
        let image = StoredRuntimeImage {
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            names: vec!["ghcr.io/example/runtime:cpu".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: Some("sha256:abc".to_string()),
            size_bytes: 1,
            source: "user".to_string(),
        };
        let cached = CachedRuntimeUpdateCheck {
            local_digest: "sha256:abc".to_string(),
            available: true,
            status: "update available".to_string(),
            claim: None,
            checked_at: chrono::Utc::now(),
        };

        let status = runtime_image_cached_status(&image, Some(&cached));

        assert!(status.available);
        assert_eq!(status.status, "update available");
    }

    #[test]
    fn remote_tag_cached_status_ignores_stale_cached_update() {
        let image = StoredRuntimeImage {
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            names: vec!["ghcr.io/example/runtime:cpu".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: Some("sha256:new".to_string()),
            size_bytes: 1,
            source: "user".to_string(),
        };
        let cached = CachedRuntimeUpdateCheck {
            local_digest: "sha256:old".to_string(),
            available: true,
            status: "update available".to_string(),
            claim: None,
            checked_at: chrono::Utc::now(),
        };

        let status = runtime_image_cached_status(&image, Some(&cached));

        assert!(!status.available);
        assert_eq!(status.status, "checking for updates");
    }

    #[test]
    fn remote_tag_cached_status_rechecks_expired_cached_result() {
        let image = StoredRuntimeImage {
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            names: vec!["ghcr.io/example/runtime:cpu".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: Some("sha256:abc".to_string()),
            size_bytes: 1,
            source: "user".to_string(),
        };
        let cached = CachedRuntimeUpdateCheck {
            local_digest: "sha256:abc".to_string(),
            available: false,
            status: "up to date".to_string(),
            claim: None,
            checked_at: chrono::Utc::now()
                - chrono::Duration::from_std(RUNTIME_UPDATE_CHECK_TTL).unwrap()
                - chrono::Duration::seconds(1),
        };

        let status = runtime_image_cached_status(&image, Some(&cached));

        assert!(!status.available);
        assert_eq!(status.status, "checking for updates");
    }

    #[test]
    fn selected_manifest_digest_hashes_single_manifest_raw_bytes() {
        let raw = br#"{"schemaVersion":2,"layers":[],"config":{"digest":"sha256:config"}}"#;
        let expected = {
            use sha2::{Digest, Sha256};

            format!("sha256:{}", hex_digest(&Sha256::digest(raw)))
        };

        let digest = selected_manifest_digest_from_raw(raw).unwrap();

        assert_eq!(digest, expected);
    }

    #[test]
    fn selected_manifest_digest_uses_host_manifest_from_index() {
        let raw = format!(
            r#"{{"manifests":[{{"digest":"sha256:other","platform":{{"os":"linux","architecture":"other"}}}},{{"digest":"sha256:host","platform":{{"os":"linux","architecture":"{}"}}}}]}}"#,
            oci_arch(std::env::consts::ARCH)
        );

        let digest = selected_manifest_digest_from_raw(raw.as_bytes()).unwrap();

        assert_eq!(digest, "sha256:host");
    }

    #[test]
    fn digest_pinned_runtime_status_is_not_updateable() {
        let image = StoredRuntimeImage {
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime@sha256:abc".to_string(),
            names: vec!["ghcr.io/example/runtime@sha256:abc".to_string()],
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            digest: Some("sha256:abc".to_string()),
            size_bytes: 1,
            source: "user".to_string(),
        };

        let status = runtime_image_local_status(&image, &HashMap::new());

        assert!(!status.available);
        assert_eq!(status.status, "not checkable");
    }

    #[test]
    fn runtime_blob_samples_count_growth_and_rename_without_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let layout = temp.path();
        std::fs::create_dir_all(layout.join("blobs/sha256")).unwrap();
        let partial = layout.join("oci-put-blob123");
        let file = std::fs::File::create(&partial).unwrap();
        file.set_len(1024).unwrap();
        assert_eq!(sample_runtime_blob_bytes(layout, None).unwrap(), 1024);
        file.set_len(4096).unwrap();
        assert_eq!(sample_runtime_blob_bytes(layout, None).unwrap(), 4096);
        let complete = layout.join("blobs/sha256/layer");
        std::fs::hard_link(&partial, &complete).unwrap();
        assert_eq!(sample_runtime_blob_bytes(layout, None).unwrap(), 4096);
        std::fs::remove_file(&complete).unwrap();
        std::fs::rename(&partial, &complete).unwrap();
        std::fs::write(
            layout.join("blobs/sha256/manifest"),
            br#"{"layers":[],"config":{"digest":"sha256:config"}}"#,
        )
        .unwrap();
        std::fs::write(layout.join("blobs/sha256/index"), br#"{"manifests":[]}"#).unwrap();
        std::fs::write(layout.join("index.json"), b"ignored").unwrap();
        std::os::unix::fs::symlink(&complete, layout.join("oci-put-blob-link")).unwrap();
        assert_eq!(sample_runtime_blob_bytes(layout, None).unwrap(), 4096);
        assert_eq!(
            sample_runtime_blob_bytes(&layout.join("missing"), None).unwrap(),
            0
        );
    }

    fn progress_manifest() -> OciManifest {
        serde_json::from_value(serde_json::json!({
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"digest": format!("sha256:{}", "a".repeat(64)), "size": 1024,
                "mediaType": "application/vnd.oci.image.config.v1+json"},
            "layers": [{"digest": format!("sha256:{}", "b".repeat(64)), "size": 4096,
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip"}]
        }))
        .unwrap()
    }

    #[test]
    fn runtime_blob_totals_require_preserved_sizes_and_unique_descriptors() {
        let mut manifest = progress_manifest();
        manifest.layers.push(manifest.layers[0].clone());
        assert_eq!(runtime_blob_total(&manifest), Some(5120));
        manifest.layers[1].size = Some(1);
        assert_eq!(runtime_blob_total(&manifest), None);
        manifest.layers.pop();
        manifest.layers[0].media_type = "application/vnd.oci.image.layer.v1.tar".into();
        assert_eq!(runtime_blob_total(&manifest), None);
        manifest.layers[0].media_type = "application/vnd.oci.image.layer.v1.tar+zstd".into();
        assert_eq!(runtime_blob_total(&manifest), None);
        manifest = progress_manifest();
        manifest.config.size = None;
        assert_eq!(runtime_blob_total(&manifest), None);
        manifest = progress_manifest();
        manifest.media_type.clear();
        assert_eq!(runtime_blob_total(&manifest), None);
        manifest = progress_manifest();
        manifest.media_type = "application/vnd.docker.distribution.manifest.v2+json".into();
        manifest.config.media_type = "application/vnd.docker.container.image.v1+json".into();
        manifest.layers[0].media_type = "application/vnd.docker.image.rootfs.diff.tar.gzip".into();
        assert_eq!(runtime_blob_total(&manifest), Some(5120));
    }

    #[test]
    fn runtime_known_blob_samples_exclude_unexpected_files_and_duplicate_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        let mut manifest = progress_manifest();
        manifest.layers.push(manifest.layers[0].clone());
        std::fs::create_dir_all(temp.path().join("blobs/sha256")).unwrap();
        for descriptor in manifest.blobs() {
            std::fs::File::create(blob_path(temp.path(), &descriptor.digest).unwrap())
                .unwrap()
                .set_len(descriptor.size.unwrap())
                .unwrap();
        }
        std::fs::write(temp.path().join("blobs/sha256/manifest"), b"not payload").unwrap();
        assert_eq!(
            sample_runtime_blob_bytes(temp.path(), Some(&manifest)).unwrap(),
            5120
        );
    }

    #[test]
    fn image_ref_with_digest_replaces_parent_digest() {
        assert_eq!(
            image_ref_with_digest(
                "docker://registry.example:5000/ns/image:tag@sha256:parent",
                "sha256:child"
            ),
            Some("docker://registry.example:5000/ns/image@sha256:child".into())
        );
        assert_eq!(
            image_ref_with_digest("registry.example/ns/image@sha256:parent", "sha256:child"),
            Some("registry.example/ns/image@sha256:child".into())
        );
        assert_eq!(image_ref_with_digest("other://image", "sha256:child"), None);
    }

    #[test]
    fn runtime_byte_samples_produce_real_speed_and_eta() {
        let mut record = install_record();
        let now = chrono::Utc::now();
        record.bytes_pulled = 4096;
        record.total_bytes = 8192;
        record.samples = std::collections::VecDeque::from([
            InstallSample {
                at: now - chrono::Duration::seconds(2),
                bytes_pulled: 1024,
            },
            InstallSample {
                at: now,
                bytes_pulled: 4096,
            },
        ]);
        assert_eq!(install_bytes_per_second(&record), 1536);
        assert_eq!(install_eta_seconds(&record, 1536), 3);
        record.total_bytes = 0;
        assert_eq!(install_eta_seconds(&record, 1536), -1);
    }

    #[test]
    #[ignore = "requires skopeo and public registry access; writes only to a temporary directory"]
    fn runtime_real_copy_progress_and_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        let (reference, manifest) =
            remote_runtime_manifest("docker.io/library/alpine:latest").unwrap();
        let total = runtime_blob_total(&manifest).unwrap();
        let mut previous = 0;
        copy_image_to_oci_layout(
            &reference,
            &temp.path().join("copy"),
            |event| {
                if let RuntimePullProgress::Bytes {
                    pulled,
                    total: reported,
                } = event
                {
                    assert!(pulled >= previous);
                    assert_eq!(reported, total);
                    previous = pulled;
                }
            },
            Some(&manifest),
            None,
        )
        .unwrap();
        assert_eq!(previous, total);
        eprintln!("Alpine copy measured {previous} / {total} blob bytes");
        let cancel_layout = temp.path().join("cancelled");
        let watched_layout = cancel_layout.clone();
        let cancel =
            Arc::new(move || sample_runtime_blob_bytes(&watched_layout, None).unwrap_or(0) > 0);
        let result = copy_image_to_oci_layout(
            &reference,
            &cancel_layout,
            |event| assert!(!matches!(event, RuntimePullProgress::Status(_))),
            Some(&manifest),
            Some(cancel),
        );
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(sample_runtime_blob_bytes(&cancel_layout, None).unwrap() > 0);
        for (reference, cancel) in [
            (
                reference.as_str(),
                Some(Arc::new(|| true) as Arc<dyn Fn() -> bool + Send + Sync>),
            ),
            ("unknown-transport://invalid", None),
        ] {
            let mut finalized = false;
            let result = copy_image_to_oci_layout(
                reference,
                &temp.path().join("failed"),
                |event| {
                    if let RuntimePullProgress::Status(_) = event {
                        finalized = true;
                    }
                },
                Some(&manifest),
                cancel,
            );
            assert!(result.is_err());
            assert!(!finalized);
        }
    }

    #[test]
    fn cancelling_profile_install_marks_owned_runtime_download_only() {
        let mut installing_profiles = HashMap::from([("profile-a".to_string(), install_record())]);
        let mut runtime_downloads = HashMap::from([
            (
                "runtime:ghcr.io/example/runtime-a:cpu".to_string(),
                install_record(),
            ),
            (
                "runtime:ghcr.io/example/runtime-b:cpu".to_string(),
                install_record(),
            ),
        ]);
        let runtime_download_owners = HashMap::from([(
            "runtime:ghcr.io/example/runtime-a:cpu".to_string(),
            "profile-a".to_string(),
        )]);

        request_cancel_records(
            &mut installing_profiles,
            &mut runtime_downloads,
            &runtime_download_owners,
            "profile-a",
        );

        assert!(installing_profiles["profile-a"].cancel_requested);
        assert_eq!(installing_profiles["profile-a"].status, "Cancelling...");
        assert!(runtime_downloads["runtime:ghcr.io/example/runtime-a:cpu"].cancel_requested);
        assert_eq!(
            runtime_downloads["runtime:ghcr.io/example/runtime-a:cpu"].status,
            "Cancelling runtime setup..."
        );
        assert!(!runtime_downloads["runtime:ghcr.io/example/runtime-b:cpu"].cancel_requested);
    }

    #[test]
    fn cancelling_runtime_download_id_marks_runtime_download() {
        let mut installing_profiles = HashMap::new();
        let mut runtime_downloads = HashMap::from([(
            "runtime:ghcr.io/example/runtime-a:cpu".to_string(),
            install_record(),
        )]);
        let runtime_download_owners = HashMap::new();

        request_cancel_records(
            &mut installing_profiles,
            &mut runtime_downloads,
            &runtime_download_owners,
            "runtime:ghcr.io/example/runtime-a:cpu",
        );

        assert!(runtime_downloads["runtime:ghcr.io/example/runtime-a:cpu"].cancel_requested);
        assert_eq!(
            runtime_downloads["runtime:ghcr.io/example/runtime-a:cpu"].status,
            "Cancelling runtime setup..."
        );
    }

    #[test]
    fn image_ref_with_digest_replaces_tag_after_last_slash() {
        assert_eq!(
            image_ref_with_digest("registry.example:5000/ns/runtime:cuda", "sha256:abc"),
            Some("registry.example:5000/ns/runtime@sha256:abc".to_string())
        );
        assert_eq!(
            image_ref_with_digest("runtime:cpu", "sha256:def"),
            Some("runtime@sha256:def".to_string())
        );
    }

    #[test]
    fn transport_ref_preserves_explicit_transport_and_wraps_plain_refs() {
        assert_eq!(
            transport_ref("docker://ghcr.io/example/runtime:cpu"),
            "docker://ghcr.io/example/runtime:cpu"
        );
        assert_eq!(
            transport_ref("ghcr.io/example/runtime:cpu"),
            "docker://ghcr.io/example/runtime:cpu"
        );
    }

    #[test]
    fn runtime_download_key_prefixes_image_ref() {
        assert_eq!(
            runtime_download_key("ghcr.io/example/runtime:cpu"),
            "runtime:ghcr.io/example/runtime:cpu"
        );
    }

    #[hegel::test]
    fn image_ref_with_digest_replaces_generated_tag_after_last_slash(tc: TestCase) {
        let registry = tc.draw(gs::sampled_from(vec![
            "ghcr.io".to_string(),
            "registry.example:5000".to_string(),
        ]));
        let name = tc.draw(gs::sampled_from(vec![
            "runtime".to_string(),
            "aileron-runtime-llm".to_string(),
        ]));
        let tag = tc.draw(gs::sampled_from(vec![
            "cpu".to_string(),
            "cuda".to_string(),
        ]));
        let digest = tc.draw(gs::sampled_from(vec![
            "sha256:abc".to_string(),
            "sha256:def".to_string(),
        ]));

        assert_eq!(
            image_ref_with_digest(&format!("{registry}/ns/{name}:{tag}"), &digest),
            Some(format!("{registry}/ns/{name}@{digest}"))
        );
    }

    #[test]
    fn render_oci_layout_applies_whiteout_files() {
        let oci_layout = std::env::temp_dir().join(format!("aileron-oci-test-{}", Uuid::new_v4()));
        let rootfs = std::env::temp_dir().join(format!("aileron-rootfs-test-{}", Uuid::new_v4()));
        write_test_oci_layout(
            &oci_layout,
            vec![
                tar_with_file("etc/keep", b"old"),
                tar_with_file("etc/.wh.keep", b""),
            ],
        );

        render_oci_layout_dir(&oci_layout, &rootfs).expect("render OCI layout");
        assert!(!rootfs.join("etc/keep").exists());

        let _ = std::fs::remove_dir_all(oci_layout);
        let _ = std::fs::remove_dir_all(rootfs);
    }

    #[test]
    fn render_oci_layout_applies_opaque_whiteout() {
        let oci_layout = std::env::temp_dir().join(format!("aileron-oci-test-{}", Uuid::new_v4()));
        let rootfs = std::env::temp_dir().join(format!("aileron-rootfs-test-{}", Uuid::new_v4()));
        write_test_oci_layout(
            &oci_layout,
            vec![
                tar_with_file("var/cache/old", b"old"),
                tar_with_file("var/cache/.wh..wh..opq", b""),
            ],
        );

        render_oci_layout_dir(&oci_layout, &rootfs).expect("render OCI layout");
        assert!(!rootfs.join("var/cache/old").exists());

        let _ = std::fs::remove_dir_all(oci_layout);
        let _ = std::fs::remove_dir_all(rootfs);
    }

    #[cfg(unix)]
    #[test]
    fn render_oci_layout_preserves_absolute_symlinks() {
        let oci_layout = std::env::temp_dir().join(format!("aileron-oci-test-{}", Uuid::new_v4()));
        let rootfs = std::env::temp_dir().join(format!("aileron-rootfs-test-{}", Uuid::new_v4()));
        write_test_oci_layout(
            &oci_layout,
            vec![tar_with_symlink("etc/alternatives/awk", "/usr/bin/mawk")],
        );

        render_oci_layout_dir(&oci_layout, &rootfs).expect("render OCI layout");
        assert_eq!(
            std::fs::read_link(rootfs.join("etc/alternatives/awk")).unwrap(),
            PathBuf::from("/usr/bin/mawk")
        );

        let _ = std::fs::remove_dir_all(oci_layout);
        let _ = std::fs::remove_dir_all(rootfs);
    }

    #[test]
    fn render_oci_layout_resolves_hardlinks_from_archive_root() {
        let oci_layout = std::env::temp_dir().join(format!("aileron-oci-test-{}", Uuid::new_v4()));
        let rootfs = std::env::temp_dir().join(format!("aileron-rootfs-test-{}", Uuid::new_v4()));
        write_test_oci_layout(
            &oci_layout,
            vec![
                tar_with_file("usr/bin/perl", b"perl"),
                tar_with_hardlink("usr/bin/perl5.40.1", "usr/bin/perl"),
            ],
        );

        render_oci_layout_dir(&oci_layout, &rootfs).expect("render OCI layout");
        assert_eq!(
            std::fs::read_to_string(rootfs.join("usr/bin/perl5.40.1")).unwrap(),
            "perl"
        );

        let _ = std::fs::remove_dir_all(oci_layout);
        let _ = std::fs::remove_dir_all(rootfs);
    }

    #[cfg(unix)]
    #[test]
    fn directory_size_does_not_follow_rootfs_symlinks() {
        let rootfs = std::env::temp_dir().join(format!("aileron-rootfs-test-{}", Uuid::new_v4()));
        let target = std::env::temp_dir().join(format!("aileron-rootfs-target-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&rootfs).expect("create rootfs");
        std::fs::create_dir_all(&target).expect("create target");
        std::fs::write(target.join("outside"), vec![0u8; 4096]).expect("write outside file");
        symlink(&target, rootfs.join("var-run")).expect("create symlink");

        assert_eq!(directory_size_bytes(&rootfs).unwrap(), 0);

        let _ = std::fs::remove_dir_all(rootfs);
        let _ = std::fs::remove_dir_all(target);
    }

    #[test]
    #[ignore = "requires AILERON_TEST_OCI_LAYOUT pointing at a real OCI layout"]
    fn render_real_oci_layout() {
        let oci_layout = std::env::var("AILERON_TEST_OCI_LAYOUT").expect("AILERON_TEST_OCI_LAYOUT");
        let rootfs = std::env::temp_dir().join(format!("aileron-rootfs-test-{}", Uuid::new_v4()));

        render_oci_layout_dir(Path::new(&oci_layout), &rootfs).expect("render real OCI layout");

        let _ = std::fs::remove_dir_all(rootfs);
    }

    #[test]
    fn runtime_staging_cleanup_reports_errors_and_attempts_remaining_paths() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let invalid = fixture.path().join("not-a-directory");
        let staging = fixture.path().join("staging");
        std::fs::write(&invalid, "unexpected file").unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("partial"), "partial download").unwrap();
        std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o555)).unwrap();

        let error = finish_runtime_pull_cleanup(
            Err(anyhow::anyhow!("pull cancelled")),
            &[&invalid, &staging],
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("pull cancelled"));
        assert!(message.contains("not-a-directory"));
        assert!(!staging.exists());
        assert!(finish_runtime_pull_cleanup(Ok(()), &[&invalid]).is_err());
    }

    #[test]
    fn replace_runtime_rootfs_reports_cleanup_failure_after_commit() {
        use std::os::unix::fs::PermissionsExt;

        let store = tempfile::tempdir().unwrap();
        let old = store.path().join("rootfs/runtime");
        let tmp = store.path().join("tmp");
        let new = tmp.join("new-rootfs");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("entrypoint"), "old").unwrap();
        std::fs::write(new.join("entrypoint"), "new").unwrap();
        let result = replace_runtime_rootfs(store.path(), "runtime", &new, || {
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o555))?;
            Ok(())
        });
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = result.unwrap_err();
        assert!(error.to_string().contains("runtime installed"));
        assert!(error.to_string().contains("old-rootfs-"));
        assert_eq!(
            std::fs::read_to_string(old.join("entrypoint")).unwrap(),
            "new"
        );
    }

    #[test]
    fn replace_runtime_rootfs_reports_failed_rollback_and_preserves_backup() {
        use std::os::unix::fs::PermissionsExt;

        let store = tempfile::tempdir().unwrap();
        let rootfs = store.path().join("rootfs");
        let old = rootfs.join("runtime");
        let tmp = store.path().join("tmp");
        let new = tmp.join("new-rootfs");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("entrypoint"), "old").unwrap();
        std::fs::write(new.join("entrypoint"), "new").unwrap();
        let result = replace_runtime_rootfs(store.path(), "runtime", &new, || {
            std::fs::set_permissions(&rootfs, std::fs::Permissions::from_mode(0o555))?;
            anyhow::bail!("metadata failed")
        });
        std::fs::set_permissions(&rootfs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let message = format!("{:#}", result.unwrap_err());
        assert!(message.contains("metadata failed"));
        assert!(message.contains("rollback failed"));
        let backup = std::fs::read_dir(&tmp)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(
            std::fs::read_to_string(backup.join("entrypoint")).unwrap(),
            "old"
        );
    }

    #[test]
    fn replace_runtime_rootfs_removes_read_only_old_image() {
        use std::os::unix::fs::PermissionsExt;

        let store = tempfile::tempdir().unwrap();
        let old = store.path().join("rootfs/runtime/usr/bin");
        let new = store.path().join("tmp/new-rootfs");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("tool"), "old executable").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o555)).unwrap();

        replace_runtime_rootfs(store.path(), "runtime", &new, || Ok(())).unwrap();

        let leftovers: Vec<_> = std::fs::read_dir(store.path().join("tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        for path in &leftovers {
            std::fs::set_permissions(path.join("usr/bin"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        assert!(
            leftovers.is_empty(),
            "obsolete runtime was not removed: {leftovers:?}"
        );
    }

    #[test]
    fn replace_runtime_rootfs_rolls_back_read_only_new_image() {
        use std::os::unix::fs::PermissionsExt;

        let store = tempfile::tempdir().unwrap();
        let old = store.path().join("rootfs/runtime");
        let new = store.path().join("tmp/new-rootfs");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(new.join("usr/bin")).unwrap();
        std::fs::write(old.join("entrypoint"), "old").unwrap();
        std::fs::write(new.join("usr/bin/tool"), "new").unwrap();
        std::fs::set_permissions(new.join("usr/bin"), std::fs::Permissions::from_mode(0o555))
            .unwrap();

        let error = replace_runtime_rootfs(store.path(), "runtime", &new, || {
            anyhow::bail!("metadata failed")
        })
        .unwrap_err();
        if old.join("usr/bin").exists() {
            std::fs::set_permissions(old.join("usr/bin"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        assert!(format!("{error:#}").contains("metadata failed"));
        assert_eq!(
            std::fs::read_to_string(old.join("entrypoint")).unwrap(),
            "old"
        );
        assert_eq!(
            std::fs::read_dir(store.path().join("tmp")).unwrap().count(),
            0
        );
    }

    #[test]
    fn replace_runtime_rootfs_rolls_back_when_metadata_write_fails() {
        let store = std::env::temp_dir().join(format!("aileron-store-test-{}", Uuid::new_v4()));
        let rootfs_dir = store.join("rootfs");
        let tmp_dir = store.join("tmp");
        let rootfs_final = rootfs_dir.join("runtime");
        let rootfs_tmp = tmp_dir.join("new-rootfs");
        std::fs::create_dir_all(&rootfs_final).expect("create old rootfs");
        std::fs::create_dir_all(&rootfs_tmp).expect("create new rootfs");
        std::fs::write(rootfs_final.join("entrypoint"), "old").expect("write old file");
        std::fs::write(rootfs_tmp.join("entrypoint"), "new").expect("write new file");

        let error = replace_runtime_rootfs(&store, "runtime", &rootfs_tmp, || {
            anyhow::bail!("metadata failed")
        })
        .expect_err("metadata failure should fail replacement");

        assert!(error.to_string().contains("metadata failed"));
        assert_eq!(
            std::fs::read_to_string(rootfs_final.join("entrypoint")).unwrap(),
            "old"
        );
        assert!(!rootfs_tmp.exists());

        let _ = std::fs::remove_dir_all(store);
    }

    fn write_test_oci_layout(root: &Path, layers: Vec<Vec<u8>>) {
        use sha2::{Digest, Sha256};

        let blobs = root.join("blobs").join("sha256");
        std::fs::create_dir_all(&blobs).expect("create OCI blob dir");
        std::fs::write(root.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#)
            .expect("write oci-layout");

        let config = b"{\"architecture\":\"amd64\",\"os\":\"linux\",\"config\":{}}";
        let config_digest = write_blob(&blobs, config);
        let layer_descriptors = layers
            .into_iter()
            .map(|layer| {
                let digest = write_blob(&blobs, &layer);
                serde_json::json!({
                    "mediaType": "application/vnd.oci.image.layer.v1.tar",
                    "digest": digest,
                    "size": layer.len(),
                })
            })
            .collect::<Vec<_>>();
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len(),
            },
            "layers": layer_descriptors,
        });
        let manifest_data = serde_json::to_vec(&manifest).expect("encode manifest");
        let manifest_digest = write_blob(&blobs, &manifest_data);
        let index = serde_json::json!({
            "schemaVersion": 2,
            "manifests": [{
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": manifest_digest,
                "size": manifest_data.len(),
                "platform": {"architecture": "amd64", "os": "linux"},
            }],
        });
        std::fs::write(root.join("index.json"), serde_json::to_vec(&index).unwrap())
            .expect("write index");

        fn write_blob(blobs: &Path, data: &[u8]) -> String {
            let digest = Sha256::digest(data)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            std::fs::write(blobs.join(&digest), data).expect("write blob");
            format!("sha256:{digest}")
        }
    }

    fn install_record() -> InstallRecord {
        InstallRecord {
            artifact_paths: Vec::new(),
            runtime_refs: Vec::new(),
            bytes_pulled: 0,
            total_bytes: 0,
            status: "Pulling runtime image...".to_string(),
            cancel_requested: false,
            samples: std::collections::VecDeque::new(),
        }
    }

    #[tokio::test]
    async fn export_discovered_whisper_overrides_discovery_and_loads_packaged_weights() {
        use sha2::{Digest, Sha256};

        let id = "whisper-medium-q5-0";
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("catalog");
        let dirs = vec![
            catalog.clone(),
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
        ];
        let runtimes = manifests::RuntimeManifestStore::load_from_dirs(dirs.clone()).unwrap();
        let weights = b"test weights";
        let hash = hex_digest(&Sha256::digest(weights));
        let json = export_discovered_manifest(id, &runtimes, async |repo| {
            assert_eq!(repo, "ggerganov/whisper.cpp");
            Ok(HfModelInfo {
                sha: "a".repeat(40),
                siblings: vec![hf_sibling(
                    "ggml-medium-q5_0.bin",
                    &hash,
                    weights.len() as u64,
                )],
            })
        })
        .await
        .unwrap();
        let manifest = manifests::parse_model_manifest_json(&json).unwrap();
        assert_eq!(manifest.profile_id, id);
        assert_eq!(manifest.model_id, id);
        assert_eq!(manifest.llmfit_model_id, "openai/whisper-medium");
        assert_eq!(manifest.use_cases, manifests::WHISPER_USE_CASES);
        let artifact = &manifest.artifacts[0];
        assert_eq!(
            artifact.url,
            format!(
                "https://huggingface.co/ggerganov/whisper.cpp/resolve/{}/ggml-medium-q5_0.bin",
                "a".repeat(40)
            )
        );
        assert_eq!(artifact.size_bytes, weights.len() as u64);
        assert_eq!(artifact.sha256, hash);
        std::fs::create_dir_all(catalog.join("models")).unwrap();
        std::fs::write(catalog.join(format!("models/{id}.json")), json).unwrap();
        let profiles =
            manifests::list_catalog_profiles_in_dirs(dirs.clone(), &HashMap::new(), &runtimes)
                .unwrap();
        let matches: Vec<_> = profiles
            .iter()
            .filter(|p| p.llmfit_model_id == manifest.llmfit_model_id)
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].profile_id, id);
        assert_eq!(matches[0].quantization_override, None);

        let store = dir.path().join("weights");
        std::fs::create_dir_all(store.join(id)).unwrap();
        std::fs::write(store.join(id).join("model.bin"), weights).unwrap();
        let loaded =
            crate::profiles::ProfileStore::load_from_dirs(&dir.path().join("user"), &dirs, &store)
                .unwrap();
        let profile = loaded.get(id).unwrap();
        assert_eq!(profile.source, "system");
        assert_eq!(profile.use_cases, manifest.use_cases);
    }

    #[tokio::test]
    async fn export_discovered_rejects_unpinned_metadata() {
        let runtimes = manifests::RuntimeManifestStore::load_from_dirs(vec![
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
        ])
        .unwrap();
        for (sha, size) in [("main".to_owned(), 42), ("a".repeat(40), 0)] {
            let result = export_discovered_manifest("whisper-medium-q5-0", &runtimes, async |_| {
                Ok(HfModelInfo {
                    sha: sha.clone(),
                    siblings: vec![hf_sibling("ggml-medium-q5_0.bin", &"b".repeat(64), size)],
                })
            })
            .await;
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn export_discovered_vision_preserves_shards_and_projector() {
        let runtimes = manifests::RuntimeManifestStore::default();
        let model = crate::llmfit_metadata::find("Qwen/Qwen3-VL-2B-Instruct").unwrap();
        let quant = runtimes.model_quantization(model);
        let id = format!("qwen_qwen3-vl-2b-instruct-{}", quant.to_ascii_lowercase());
        let json = export_discovered_manifest(&id, &runtimes, async |_| {
            Ok(HfModelInfo {
                sha: "b".repeat(40),
                siblings: vec![
                    hf_sibling(
                        &format!("M-{quant}-00002-of-00002.gguf"),
                        &"b".repeat(64),
                        5,
                    ),
                    hf_sibling(
                        &format!("M-{quant}-00001-of-00002.gguf"),
                        &"a".repeat(64),
                        3,
                    ),
                    hf_sibling("mmproj-F16.gguf", &"c".repeat(64), 7),
                ],
            })
        })
        .await
        .unwrap();
        let manifest = manifests::parse_model_manifest_json(&json).unwrap();
        assert_eq!(manifest.profile_id, id);
        assert_eq!(
            manifest.runtime_options["MODEL_PATH"],
            "/model/model-00001-of-00002.gguf"
        );
        assert_eq!(manifest.runtime_options["VISION_HANDLER"], "qwen3_vl");
        assert!(manifest.use_cases.iter().any(|task| task == "vision.ocr"));
        let files = manifest.artifacts;
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].role, "model");
        assert_eq!(files[1].role, "model_shard_00002");
        assert_eq!(files[2].role, "mmproj");
        assert_eq!(files[2].filename, "mmproj.gguf");
        assert!(
            files
                .iter()
                .all(|file| file.url.contains(&format!("/resolve/{}/", "b".repeat(40))))
        );
    }

    fn discovered_test_manifest() -> ModelManifest {
        manifests::generated_llmfit_model_manifest(
            "codegemma-2b-q4-k-m",
            vec![ManifestArtifact {
                role: "model".into(),
                filename: "model.gguf".into(),
                url: "https://example.org/codegemma-2b-Q4_K_M.gguf".into(),
                sha256: "a".repeat(64),
                size_bytes: 32,
            }],
            &manifests::RuntimeManifestStore::default(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn legacy_source_requires_one_matching_catalog_repository() {
        let runtimes = manifests::RuntimeManifestStore::default();
        let mut profile = discovered_test_manifest().into_profile("/model".into());
        let pins = HashSet::new();
        let sources = recovery_sources(&profile, &pins, &runtimes);
        assert!(!sources.is_empty());
        let fetch = async |_: &str| {
            Ok(HfModelInfo {
                sha: "a".repeat(40),
                siblings: vec![hf_sibling("model-Q4_K_M.gguf", &"a".repeat(64), 32)],
            })
        };
        let found = matching_source(&profile, &sources[..1], &runtimes, fetch)
            .await
            .unwrap();
        assert_eq!(found.unwrap().0, sources[0]);
        let ambiguous = [sources[0].clone(), "another/source".into()];
        assert!(
            matching_source(&profile, &ambiguous, &runtimes, fetch)
                .await
                .unwrap()
                .is_none()
        );
        profile.artifact_hashes[0].sha256 = "b".repeat(64);
        assert!(
            matching_source(&profile, &sources[..1], &runtimes, fetch)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            recovery_sources(
                &profile,
                &HashSet::from([profile.profile_id.clone()]),
                &runtimes
            )
            .is_empty()
        );
        profile.source = "system".into();
        assert!(recovery_sources(&profile, &pins, &runtimes).is_empty());
        profile.source = "user".into();
        profile.discovery_repo = Some("unapproved/source".into());
        assert!(recovery_sources(&profile, &pins, &runtimes).is_empty());
    }

    #[test]
    fn installed_gguf_survives_a_changed_default_quantization() {
        let runtimes = manifests::RuntimeManifestStore::default();
        let current = "qwen_qwen2.5-7b-instruct-q4_k_m";
        let model = manifests::find_generated_llmfit_catalog_model(current, &runtimes).unwrap();
        let repo = discovery_repos(model, &runtimes)[0];
        let info = HfModelInfo {
            sha: "revision".into(),
            siblings: vec![
                hf_sibling("model-Q4_K_M.gguf", &"a".repeat(64), 100),
                hf_sibling("model-Q8_0.gguf", &"b".repeat(64), 200),
            ],
        };
        let artifacts = discovery_artifacts(model, repo, &info, &runtimes, Some("Q8_0")).unwrap();
        let mut manifest =
            manifests::generated_llmfit_model_manifest(current, artifacts, &runtimes).unwrap();
        let id = "qwen_qwen2.5-7b-instruct-q8_0";
        manifest.profile_id = id.into();
        manifest.model_id = "saved-weights".into();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model.gguf"), b"model").unwrap();
        let mut saved = manifest.clone().into_profile(dir.path().into());
        saved.discovery_repo = Some(repo.into());
        saved.use_cases.clear();
        let installed = HashMap::from([(id.to_owned(), saved.clone())]);
        let catalog =
            manifests::list_catalog_profiles_in_dirs(vec![], &installed, &runtimes).unwrap();
        let mut entries = catalog.iter().filter(|p| p.llmfit_model_id == model.name);
        let entry = entries.next().unwrap();
        assert_eq!(entry.profile_id, id);
        assert_eq!(entry.model_id, manifest.model_id);
        assert_eq!(entry.gguf.as_ref().unwrap().quant.as_deref(), Some("Q8_0"));
        assert!(entries.next().is_none());
        std::fs::write(
            dir.path().join(format!("{id}.json")),
            serde_json::to_vec(&saved).unwrap(),
        )
        .unwrap();
        let state = install_test_state();
        let mut guard = state.0.blocking_lock();
        guard
            .assignments
            .assign_in_memory("language.summarize".into(), id.into());
        guard.profiles =
            crate::profiles::ProfileStore::load_from_dirs(dir.path(), &[], dir.path()).unwrap();
        assert_eq!(
            super::super::inference::explicit_profile_for_use_case(&guard, "language.summarize"),
            Some(id)
        );
        let saved = guard.profiles.get(id).unwrap();
        assert_eq!(saved.use_cases, manifest.use_cases);
        assert_eq!(saved.profile_id, id);
        let (source, resolved) = discovery_source(saved, &HashSet::new(), &runtimes).unwrap();
        assert_eq!(source, repo);
        let update = model_update_manifest(saved, resolved, source, &info, &runtimes).unwrap();
        assert_eq!(update.profile_id, id);
        assert_eq!(update.model_id, manifest.model_id);
        assert!(update.artifacts[0].url.ends_with("/model-Q8_0.gguf"));
        assert!(same_model_files(saved, &update.artifacts));
        assert!(manifests::find_generated_llmfit_catalog_model(id, &runtimes).is_none());
        let fresh = discovery_artifacts(model, repo, &info, &runtimes, None).unwrap();
        assert!(fresh[0].url.ends_with("/model-Q4_K_M.gguf"));
    }

    #[test]
    fn catalog_does_not_guess_between_installed_quantizations() {
        let runtimes = manifests::RuntimeManifestStore::default();
        let mut installed = HashMap::new();
        for (id, quant) in [
            ("google_codegemma-2b-q8_0", "Q8_0"),
            ("google_codegemma-2b-q5_k_m", "Q5_K_M"),
        ] {
            let mut profile = discovered_test_manifest().into_profile("/model".into());
            profile.profile_id = id.into();
            profile.model_id = id.into();
            profile.discovery_repo = Some("bartowski/codegemma-2b-GGUF".into());
            profile.gguf_quantization = Some(quant.into());
            assert!(discovery_source(&profile, &HashSet::new(), &runtimes).is_ok());
            installed.insert(id.to_owned(), profile);
        }
        let catalog =
            manifests::list_catalog_profiles_in_dirs(vec![], &installed, &runtimes).unwrap();
        let mut entries = catalog
            .iter()
            .filter(|p| p.llmfit_model_id == "google/codegemma-2b");
        assert_eq!(
            entries.next().unwrap().profile_id,
            "google_codegemma-2b-q4_k_m"
        );
        assert!(entries.next().is_none());
    }

    #[test]
    fn historical_gguf_id_requires_an_approved_discovery_install() {
        let runtimes = manifests::RuntimeManifestStore::default();
        let mut saved = discovered_test_manifest().into_profile("/model".into());
        saved.profile_id = "codegemma-2b-q8-0".into();
        saved.gguf_quantization = Some("Q8_0".into());
        saved.discovery_repo = Some("bartowski/codegemma-2b-GGUF".into());
        let pins = HashSet::from([saved.profile_id.clone()]);
        assert!(discovery_source(&saved, &pins, &runtimes).is_err());
        let eligible =
            |saved: &Profile| discovery_source(saved, &HashSet::new(), &runtimes).is_ok();
        assert!(eligible(&saved));
        saved.source = "system".into();
        assert!(!eligible(&saved));
        saved.source = "user".into();
        saved.discovery_repo = Some("other/repo".into());
        assert!(!eligible(&saved));
        let catalog = manifests::list_catalog_profiles_in_dirs(
            vec![],
            &HashMap::from([(saved.profile_id.clone(), saved)]),
            &runtimes,
        )
        .unwrap();
        assert!(
            catalog
                .iter()
                .any(|entry| entry.profile_id == "google_codegemma-2b-q4_k_m")
        );
    }

    #[test]
    fn gguf_override_keeps_previous_discovery_installs_updatable() {
        let runtimes = manifests::RuntimeManifestStore::load_from_dirs(vec![
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
        ])
        .unwrap();
        let repo = "unsloth/gemma-4-E4B-it-GGUF";
        for id in ["google_gemma-4-e4b-it-q4_k_m", "gemma-4-e4b-it-q4-k-m"] {
            let mut profile = manifests::generated_llmfit_model_manifest(
                id,
                manifests::test_gguf_manifest().artifacts,
                &manifests::RuntimeManifestStore::default(),
            )
            .unwrap()
            .into_profile("/model".into());
            profile.discovery_repo = Some(repo.into());
            assert_eq!(
                discovery_source(&profile, &HashSet::new(), &runtimes)
                    .unwrap()
                    .0,
                repo
            );
            let model = manifests::find_generated_llmfit_catalog_model(id, &runtimes).unwrap();
            let info = HfModelInfo {
                sha: "revision".into(),
                siblings: vec![
                    hf_sibling("model-Q4_K_M.gguf", &"a".repeat(64), 100),
                    hf_sibling("model-UD-Q4_K_XL.gguf", &"b".repeat(64), 200),
                    hf_sibling("mmproj-F16.gguf", &"c".repeat(64), 30),
                ],
            };
            let artifacts = discovery_artifacts(
                model,
                repo,
                &info,
                &runtimes,
                profile.installed_quant(None).as_deref(),
            )
            .unwrap();
            assert!(artifacts[0].url.ends_with("/model-Q4_K_M.gguf"));
            let installed = HashMap::from([(id.to_owned(), profile)]);
            let catalog =
                manifests::list_catalog_profiles_in_dirs(vec![], &installed, &runtimes).unwrap();
            let entry = catalog
                .iter()
                .find(|p| p.llmfit_model_id == model.name)
                .unwrap();
            assert_eq!(entry.profile_id, id);
            assert_eq!(
                entry.gguf.as_ref().unwrap().quant.as_deref(),
                Some("Q4_K_M")
            );
        }
    }

    #[test]
    fn model_updates_require_a_recorded_discovery_source_without_a_pin() {
        let runtimes = manifests::RuntimeManifestStore::default();
        let mut profile = discovered_test_manifest().into_profile("/model".into());
        let pins = HashSet::new();
        assert!(discovery_source(&profile, &pins, &runtimes).is_err());
        let repo = "bartowski/codegemma-2b-GGUF";
        profile.discovery_repo = Some(repo.into());
        assert_eq!(
            discovery_source(&profile, &pins, &runtimes).unwrap().0,
            repo
        );
        let pinned = HashSet::from([profile.profile_id.clone()]);
        assert!(discovery_source(&profile, &pinned, &runtimes).is_err());
        profile.discovery_repo = Some("other/repo".into());
        assert!(discovery_source(&profile, &pins, &runtimes).is_err());
        profile.discovery_repo = Some(repo.into());
        profile.source = "system".into();
        assert!(discovery_source(&profile, &pins, &runtimes).is_err());
    }

    #[test]
    fn installed_alias_gains_translation_without_a_weight_update() {
        let runtimes = manifests::RuntimeManifestStore::load_from_dirs(vec![
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
        ])
        .unwrap();
        let id = "qwen2.5-14b-instruct-q4-k-m";
        let model = manifests::find_generated_llmfit_catalog_model(id, &runtimes).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut artifacts = manifests::test_gguf_manifest().artifacts;
        artifacts[0].filename = "model.gguf".into();
        artifacts[0].sha256 =
            "9372c470eeadd5ecd9c3c74c2b3cb633f8e2f2fad799250a0f70d652b6b825e4".into();
        std::fs::write(dir.path().join("model.gguf"), b"model").unwrap();
        let manifest =
            manifests::generated_llmfit_model_manifest(id, artifacts, &runtimes).unwrap();
        let mut profile = manifest.clone().into_profile(dir.path().into());
        profile.discovery_repo = Some(discovery_repos(model, &runtimes)[0].into());
        profile.use_cases = vec!["language.summarize".into(), "language.embed".into()];
        assert!(same_model_files(&profile, &manifest.artifacts));
        manifests::refresh_discovered_tasks(&mut profile, &HashSet::new(), &runtimes);
        assert!(profile.supports_use_case("language.translate"));
        assert!(!profile.supports_use_case("language.embed"));
        assert_eq!(profile.profile_id, id);
        assert!(same_model_files(&profile, &manifest.artifacts));
    }

    #[test]
    fn model_updates_compare_all_files_independently_of_order_and_revision() {
        let mut manifest = discovered_test_manifest();
        let mut companion = manifest.artifacts[0].clone();
        companion.role = "mmproj".into();
        companion.filename = "mmproj.gguf".into();
        manifest.artifacts.push(companion);
        let profile = manifest.clone().into_profile("/model".into());
        manifest.artifacts.reverse();
        manifest.artifacts[0].url = "https://example.org/new-revision/projector.gguf".into();
        assert!(same_model_files(&profile, &manifest.artifacts));
        manifest.artifacts[0].sha256 = "b".repeat(64);
        assert!(!same_model_files(&profile, &manifest.artifacts));
        manifest.artifacts.remove(0);
        assert!(!same_model_files(&profile, &manifest.artifacts));
    }

    #[test]
    fn whisper_discovery_selects_the_exact_snapshot_for_install_and_update() {
        let runtimes = manifests::RuntimeManifestStore::load_from_dirs(vec![
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
        ])
        .unwrap();
        let model =
            manifests::find_generated_llmfit_catalog_model("whisper-medium-q5-0", &runtimes)
                .unwrap();
        let repo = "ggerganov/whisper.cpp";
        assert_eq!(discovery_repos(model, &runtimes), [repo]);
        let mut info = HfModelInfo {
            sha: "revision".into(),
            siblings: vec![
                hf_sibling("ggml-medium.bin", &"a".repeat(64), 100),
                hf_sibling("ggml-medium-q5_0.bin", &"b".repeat(64), 32),
            ],
        };
        let artifacts = discovery_artifacts(model, repo, &info, &runtimes, None).unwrap();
        let manifest =
            manifests::generated_llmfit_model_manifest("whisper-medium-q5-0", artifacts, &runtimes)
                .unwrap();
        assert_eq!(manifest.artifacts.len(), 1);
        let file = &manifest.artifacts[0];
        assert_eq!(file.filename, "model.bin");
        assert_eq!(file.sha256, "b".repeat(64));
        assert_eq!(file.size_bytes, 32);
        assert_eq!(
            file.url,
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/revision/ggml-medium-q5_0.bin"
        );
        let mut profile = manifest.into_profile("/model".into());
        profile.discovery_repo = Some(repo.into());
        assert_eq!(
            discovery_source(&profile, &HashSet::new(), &runtimes)
                .unwrap()
                .0,
            repo
        );
        info.sha.clear();
        assert!(discovery_artifacts(model, repo, &info, &runtimes, None).is_err());
        info.sha = "revision".into();
        info.siblings[1].lfs = None;
        assert!(discovery_artifacts(model, repo, &info, &runtimes, None).is_err());
        info.siblings.pop();
        assert!(discovery_artifacts(model, repo, &info, &runtimes, None).is_err());
    }

    #[test]
    fn hf_artifact_selection_prefers_matching_unsplit_quantized_file() {
        let info = HfModelInfo {
            sha: "0123456789abcdef".to_string(),
            siblings: vec![
                hf_sibling(
                    "UD-Q4_K_M.gguf",
                    "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
                    10,
                ),
                hf_sibling(
                    "Qwen2.5-7B-Instruct-Q8_0.gguf",
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    8,
                ),
                hf_sibling(
                    "Qwen2.5-7B-Instruct-Q4_K_M-00001-of-00002.gguf",
                    "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                    4,
                ),
                hf_sibling(
                    "nested/Qwen2.5-7B-Instruct-Q4_K_M.gguf",
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    7,
                ),
                hf_sibling(
                    "mmproj-F16.gguf",
                    "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
                    1,
                ),
            ],
        };

        let artifacts = hf_artifacts_from_model_info("owner/repo name", "Q4_K_M", &info, true)
            .expect("artifacts should resolve");

        assert_eq!(artifacts.len(), 2);
        assert_eq!(artifacts[0].role, "model");
        assert_eq!(artifacts[0].filename, "model.gguf");
        assert_eq!(
            artifacts[0].url,
            "https://huggingface.co/owner/repo%20name/resolve/0123456789abcdef/nested/Qwen2.5-7B-Instruct-Q4_K_M.gguf"
        );
        assert_eq!(artifacts[0].sha256, "a".repeat(64));
        assert_eq!(artifacts[0].size_bytes, 7);
        assert_eq!(artifacts[1].role, "mmproj");
        assert_eq!(artifacts[1].filename, "mmproj.gguf");
        assert!(
            artifacts[1]
                .url
                .ends_with("/0123456789abcdef/mmproj-F16.gguf")
        );
    }

    #[test]
    fn gguf_projector_detection_ignores_directory_names() {
        let weights = "mmproj-assets/model-Q4_K_M.gguf";
        let mut files = vec![hf_sibling(weights, &"a".repeat(64), 100)];
        assert!(select_hf_mmproj_file(weights, &files).unwrap().is_none());

        let projector = "MMProj-Q4_K_M.gguf";
        files.push(hf_sibling(projector, &"b".repeat(64), 10));
        assert_eq!(
            select_hf_model_files("Q4_K_M", &files).unwrap()[0].rfilename,
            weights
        );
        assert_eq!(
            select_hf_mmproj_file(weights, &files)
                .unwrap()
                .unwrap()
                .rfilename,
            projector
        );
    }

    #[test]
    fn hf_artifact_selection_requires_lfs_checksum() {
        let info = HfModelInfo {
            sha: String::new(),
            siblings: vec![HfSibling {
                rfilename: "model-Q4_K_M.gguf".to_string(),
                lfs: None,
            }],
        };

        let error = hf_artifacts_from_model_info("owner/repo", "Q4_K_M", &info, false)
            .expect_err("non-LFS files cannot be installed safely");

        assert!(error.to_string().contains("no GGUF file matches"));
    }

    #[test]
    fn catalog_accepts_standalone_model_with_of_in_its_name() {
        let numbered = vec![hf_sibling("Model-Q4_K_M-1-of-1.gguf", &"b".repeat(64), 5)];
        assert_eq!(select_hf_model_files("Q4_K_M", &numbered).unwrap().len(), 1);
        let files = vec![hf_sibling(
            "Mixture-of-Experts.Q4_K_M.gguf",
            &"a".repeat(64),
            5,
        )];
        assert_eq!(
            select_hf_model_files("Q4_K_M", &files).unwrap()[0].rfilename,
            files[0].rfilename
        );
    }

    #[test]
    fn download_sources_preserve_order_and_encoded_paths() {
        let url = hf_resolve_url_at_revision("owner/repo", "abc", "nested/model file.gguf");
        let url = format!("{url}?download=true");
        let digest = "AB".repeat(32);
        assert_eq!(download_urls(&url, &digest, "").unwrap()[0].as_str(), url);
        let urls = download_urls(
            &url,
            &digest,
            "https://mirror.example/objects/{sha256}, http://127.0.0.1:8081/hub/{hf_path}",
        )
        .unwrap();
        assert_eq!(urls.len(), 3);
        assert_eq!(
            urls[0].as_str(),
            format!("https://mirror.example/objects/{}", digest.to_lowercase())
        );
        assert_eq!(
            urls[1].as_str(),
            "http://127.0.0.1:8081/hub/owner/repo/resolve/abc/nested/model%20file.gguf"
        );
        assert_eq!(urls[2].as_str(), url);
    }

    #[test]
    fn only_hash_mirrors_apply_to_other_hosts() {
        for source in [
            "https://huggingface.co/api/models/owner/repo?blobs=true",
            "https://huggingface.co.example/owner/repo/resolve/main/model.gguf",
            "https://github.com/owner/repo/releases/download/v1/model.pt",
        ] {
            let urls = download_urls(
                source,
                &"a".repeat(64),
                "https://hub.example/{hf_path},https://mirror.example/{sha256}",
            )
            .unwrap();
            assert_eq!(urls.len(), 2);
            assert_eq!(urls[0].host_str(), Some("mirror.example"));
            assert_eq!(urls[1].as_str(), source);
        }
        for endpoint in [
            "http://mirror.example/{sha256}",
            "file:///tmp/{sha256}",
            "https://user:pass@mirror.example/{sha256}",
            "https://mirror.example/?url=/{sha256}",
            "https://mirror.example/{unknown}",
        ] {
            assert!(
                download_urls(
                    "https://huggingface.co/owner/repo/resolve/main/model.gguf",
                    &"a".repeat(64),
                    endpoint
                )
                .is_err()
            );
        }
    }

    #[test]
    fn url_installs_require_a_downloadable_file_path() {
        for url in [
            "https://weights.example",
            "https://weights.example?download=model.gguf",
            "https://weights.example/models/",
            "relative/model.gguf",
            "ftp://weights.example/model.gguf",
        ] {
            assert!(filename_from_url(url).is_err(), "{url}");
        }
        assert_eq!(
            filename_from_url("https://weights.example/Modèle%20Q4.gguf?download=true").unwrap(),
            "Modèle%20Q4.gguf"
        );
    }

    #[test]
    fn shard_urls_require_a_multi_file_install() {
        assert!(filename_from_url("https://example.org/mmproj-1-of-1.gguf").is_ok());
        assert!(filename_from_url("https://example.org/model-1-of-2.gguf").is_err());
        assert!(filename_from_url("https://example.org/model-00001-OF-00002.GGUF").is_err());
        assert!(filename_from_url("https://example.org/model-00001%2Dof%2D00002.gguf").is_err());
        assert!(filename_from_url("https://example.org/mmproj-00001-of-00001.gguf").is_ok());
        assert!(
            filename_from_url("https://example.org/model-Q4_K_M-00001-of-00002.gguf?download=true")
                .is_err()
        );
        assert!(filename_from_url("https://example.org/mmproj-F16-00002-of-00002.gguf").is_err());
        assert!(filename_from_url("https://example.org/model.gguf").is_ok());
    }

    #[test]
    fn split_projector_is_not_installed_as_a_single_file() {
        let placeholder = HfSibling {
            rfilename: "examples/mmproj.gguf".into(),
            lfs: None,
        };
        let weights = "model-Q4_K_M.gguf";
        assert!(
            select_hf_mmproj_file(weights, &[placeholder])
                .unwrap()
                .is_none()
        );
        let mut files = vec![hf_sibling(
            "mmproj-F16-00001-of-00002.gguf",
            &"a".repeat(64),
            5,
        )];
        assert!(select_hf_mmproj_file(weights, &files).is_err());
        let single = hf_sibling("mmproj-F16-00001-of-00001.gguf", &"c".repeat(64), 8);
        assert!(select_hf_mmproj_file(weights, &[single]).unwrap().is_some());
        files.push(hf_sibling("mmproj-F16.gguf", &"b".repeat(64), 10));
        assert_eq!(
            select_hf_mmproj_file(weights, &files)
                .unwrap()
                .unwrap()
                .rfilename,
            "mmproj-F16.gguf"
        );
    }

    #[test]
    fn split_gguf_requires_a_complete_set_and_starts_from_the_first_shard() {
        let mut info = HfModelInfo {
            sha: "revision".into(),
            siblings: vec![
                hf_sibling("Q4_K_M/MyModel-00002-of-00002.gguf", &"b".repeat(64), 5),
                hf_sibling(
                    "other/Q4_K_M/MyModel-00001-of-00002.gguf",
                    &"c".repeat(64),
                    7,
                ),
            ],
        };
        assert!(hf_artifacts_from_model_info("owner/repo", "Q4_K_M", &info, false).is_err());
        info.siblings.push(hf_sibling(
            "Q4_K_M/MyModel-00001-OF-00002.GGUF",
            &"a".repeat(64),
            3,
        ));
        let artifacts = hf_artifacts_from_model_info("owner/repo", "Q4_K_M", &info, false).unwrap();
        assert_eq!(artifacts.len(), 2);
        assert_eq!(artifacts[0].role, "model");
        assert_eq!(artifacts[1].role, "model_shard_00002");
        assert!(
            artifacts[0]
                .url
                .ends_with("/revision/Q4_K_M/MyModel-00001-OF-00002.GGUF")
        );
        let manifest = manifests::generated_llmfit_model_manifest(
            "qwen_qwen2.5-7b-instruct-q4_k_m",
            artifacts,
            &manifests::RuntimeManifestStore::default(),
        )
        .unwrap();
        let mut alternates = info.siblings.clone();
        alternates.push(hf_sibling(
            "Q4_K_M/MyModel-00001-of-00002.gguf",
            &"f".repeat(64),
            3,
        ));
        let selected = select_hf_model_files("Q4_K_M", &alternates).unwrap();
        assert_eq!(selected[0].rfilename, "Q4_K_M/MyModel-00001-of-00002.gguf");
        let mut incomplete = manifest.artifacts.clone();
        incomplete[1].size_bytes = 0;
        let download = manifests::GgufDownload::from_artifacts(&incomplete).unwrap();
        let mut system = cpu_only_system_specs();
        system.available_ram_gb = 2.0;
        let fit = crate::llmfit_metadata::ArtifactFit::estimate(
            crate::llmfit_metadata::find(&manifest.llmfit_model_id).unwrap(),
            &download,
            &system,
            crate::hardware::Variant::Cpu,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(fit.level, llmfit_core::FitLevel::TooTight);
        let dir = tempfile::tempdir().unwrap();
        for artifact in &manifest.artifacts {
            std::fs::write(
                dir.path().join(&artifact.filename),
                vec![0; artifact.size_bytes as usize],
            )
            .unwrap();
        }
        let profile = manifest.into_profile(dir.path().to_owned());
        assert_eq!(
            profile.runtime_options["MODEL_PATH"],
            "/model/model-00001-of-00002.gguf"
        );
        assert_eq!(profile.gguf_quantization.as_deref(), Some("Q4_K_M"));
        assert_eq!(profile.gguf_bytes(), Some(8));
    }

    #[test]
    fn hf_lfs_metadata_accepts_sha256_field_from_api() {
        let data = r#"
        {
          "sha": "0123456789abcdef",
          "siblings": [{
            "rfilename": "mxbai-embed-xsmall-v1.Q4_K_M.gguf",
            "lfs": {
              "sha256": "801f60df3aba7622aff029773bf8ad19df4f33ccf0ccdfebd1972637e62f77a6",
              "size": 26776320,
              "pointerSize": 133
            }
          }]
        }
        "#;
        let info = serde_json::from_str::<HfModelInfo>(data).expect("HF API shape should decode");

        let artifacts = hf_artifacts_from_model_info(
            "mradermacher/mxbai-embed-xsmall-v1-GGUF",
            "Q4_K_M",
            &info,
            false,
        )
        .expect("Q4_K_M artifact should resolve");

        assert_eq!(artifacts[0].filename, "model.gguf");
        assert_eq!(
            artifacts[0].sha256,
            "801f60df3aba7622aff029773bf8ad19df4f33ccf0ccdfebd1972637e62f77a6"
        );
        assert_eq!(artifacts[0].size_bytes, 26776320);
    }

    fn hf_sibling(filename: &str, oid: &str, size: u64) -> HfSibling {
        HfSibling {
            rfilename: filename.to_string(),
            lfs: Some(HfLfs {
                sha256: oid.to_string(),
                size,
            }),
        }
    }

    fn tar_with_file(path: &str, contents: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut data);
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, contents)
                .expect("append tar entry");
            builder.finish().expect("finish tar");
        }
        data
    }

    fn tar_with_symlink(path: &str, target: &str) -> Vec<u8> {
        let mut data = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut data);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            header.set_link_name(target).expect("set link target");
            header.set_cksum();
            builder
                .append_data(&mut header, path, std::io::empty())
                .expect("append symlink entry");
            builder.finish().expect("finish tar");
        }
        data
    }

    fn tar_with_hardlink(path: &str, target: &str) -> Vec<u8> {
        let mut data = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut data);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Link);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_link_name(target).expect("set link target");
            header.set_cksum();
            builder
                .append_data(&mut header, path, std::io::empty())
                .expect("append hardlink entry");
            builder.finish().expect("finish tar");
        }
        data
    }
}
