use crate::state::{PromptInput, SharedState};
use crate::{observability, permissions::PermissionStore, request_execution};
use aileron_varlink::aileron_Permissions::{
    AppPermission, Call_ListAppPermissions, Call_SetAppPermission, VarlinkInterface,
};

pub struct PermissionsHandler {
    state: SharedState,
    rt: tokio::runtime::Handle,
    path: std::path::PathBuf,
}

impl PermissionsHandler {
    pub fn new(state: SharedState, rt: tokio::runtime::Handle) -> Self {
        Self {
            state,
            rt,
            path: PermissionStore::path(),
        }
    }
}

impl VarlinkInterface for PermissionsHandler {
    fn get_app_permission(
        &self,
        call: &mut dyn aileron_varlink::permissions::Call_GetAppPermission,
        app_id: String,
        capability: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            call.reply(
                self.state
                    .0
                    .lock()
                    .await
                    .permissions
                    .check(&app_id, &capability),
            )
        })
    }

    fn list_app_permissions(&self, call: &mut dyn Call_ListAppPermissions) -> varlink::Result<()> {
        self.rt.block_on(async {
            let guard = self.state.0.lock().await;
            call.reply(app_permissions(&guard.permissions))
        })
    }

    fn set_app_permission(
        &self,
        call: &mut dyn Call_SetAppPermission,
        app_id: String,
        capability: String,
        allowed: bool,
        only_if_unset: Option<bool>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            if capability != PromptInput::Audio.capability()
                && !crate::manifests::SUPPORTED_USE_CASES
                    .iter()
                    .any(|u| crate::permissions::capability(u) == capability)
            {
                return call
                    .reply_update_failed(format!("unknown capability: {capability}"), false);
            }
            match set_permission_with_sync(
                &self.state,
                &app_id,
                &capability,
                allowed,
                only_if_unset.unwrap_or(false),
                &self.path,
                std::fs::File::sync_all,
            )
            .await
            {
                Ok(()) => call.reply(),
                Err(error) => call.reply_update_failed(
                    error.to_string(),
                    error.is::<crate::permissions::UncertainCommit>(),
                ),
            }
        })
    }
}

#[cfg(test)]
async fn set_permission(
    state: &SharedState,
    app_id: &str,
    capability: &str,
    allowed: bool,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    set_permission_with_sync(
        state,
        app_id,
        capability,
        allowed,
        false,
        path,
        std::fs::File::sync_all,
    )
    .await
}

async fn set_permission_with_sync(
    state: &SharedState,
    app_id: &str,
    capability: &str,
    allowed: bool,
    only_if_unset: bool,
    path: &std::path::Path,
    sync_directory: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    let (removed, result) = {
        let mut guard = state.0.lock().await;
        if only_if_unset && let Some(previous) = guard.permissions.check(app_id, capability) {
            anyhow::ensure!(
                previous == allowed,
                "permission changed while the dialog was open"
            );
            return Ok(());
        }
        let result = guard.permissions.set_to_path_with_sync(
            app_id,
            capability,
            allowed,
            path,
            sync_directory,
        );
        if let Err(err) = &result
            && !err.is::<crate::permissions::UncertainCommit>()
        {
            return result;
        }
        let removed = if allowed {
            Vec::new()
        } else {
            guard.revoke_sessions(app_id, capability)
        };
        (removed, result)
    };
    for session in removed {
        request_execution::terminate_active_container_handles_for_session(
            state,
            &session.profile_id,
            &session.session_id,
        )
        .await;
        observability::log_session_ended(observability::SessionFields {
            session_id: &session.session_id,
            app_id: &session.app_id,
            use_case: &session.use_case,
            profile_id: &session.profile_id,
        });
    }
    result
}

fn app_permissions(store: &crate::permissions::PermissionStore) -> Vec<AppPermission> {
    store
        .list()
        .into_iter()
        .map(|(app_id, capability, entry)| AppPermission {
            app_id,
            capability,
            allowed: entry.allowed,
            last_used: entry.last_used.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{PermissionEntry, PermissionStore};
    use hegel::TestCase;
    use hegel::generators as gs;
    use std::collections::HashMap;

    #[test]
    fn failed_permission_write_returns_a_typed_wire_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"not a directory").unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let state = test_state();
        let handler = PermissionsHandler {
            state: state.clone(),
            rt: rt.handle().clone(),
            path: blocked.join("permissions.json"),
        };
        let request = varlink::Request::create(
            "aileron.Permissions.SetAppPermission",
            Some(serde_json::json!({
                "app_id": "app", "capability": "language.generate", "allowed": false
            })),
        );
        let mut response = Vec::new();
        let mut call = varlink::Call::new(&mut response, &request);
        varlink::Interface::call(
            &aileron_varlink::aileron_Permissions::new(Box::new(handler)),
            &mut call,
        )
        .unwrap();
        assert_eq!(response.pop(), Some(0));
        let reply: serde_json::Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(reply["error"], "aileron.Permissions.UpdateFailed");
        assert_eq!(reply["parameters"]["applied"], false);
        assert!(!reply["parameters"]["reason"].as_str().unwrap().is_empty());
        assert_eq!(
            rt.block_on(async {
                state
                    .0
                    .lock()
                    .await
                    .permissions
                    .check("app", "language.generate")
            }),
            None
        );
    }

    fn test_state() -> SharedState {
        use std::sync::Arc;
        let inner = crate::state::Inner {
            config: crate::config::Config {
                allow_all: false,
                auto_grant: false,
                idle_timeout_secs: 300,
                container_memory: "8g".into(),
                oci_store: None,
            },
            permissions: PermissionStore::default(),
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
        };
        SharedState(
            Arc::new(tokio::sync::Mutex::new(inner)),
            Default::default(),
            Arc::new(tokio::sync::Mutex::new(
                crate::container::ContainerPool::new(),
            )),
            Default::default(),
            Default::default(),
            Default::default(),
        )
    }

    async fn populate_sessions(state: &SharedState) {
        let mut guard = state.0.lock().await;
        for (id, app, case, profile) in [
            ("active", "app", "language.summarize", "shared"),
            ("queued", "app", "language.translate", "shared"),
            ("cold", "app", "language.extract", "cold-profile"),
            ("other-app", "other", "language.summarize", "shared"),
            ("other-case", "app", "language.embed", "shared"),
        ] {
            guard.sessions.insert(
                id.into(),
                crate::state::Session {
                    spoken_parent: None,
                    prompt_grants: Default::default(),
                    numbered_requests: Default::default(),
                    cancellation: Default::default(),
                    session_id: id.into(),
                    app_id: app.into(),
                    use_case: case.into(),
                    profile_id: profile.into(),
                    instructions: String::new(),
                    started_at: chrono::Utc::now(),
                    tools: Default::default(),
                },
            );
        }
    }

    fn link_speech_session(state: &mut crate::state::Inner) -> &mut crate::state::Session {
        let speech = state.sessions.get_mut("queued").unwrap();
        speech.use_case = "speech.synthesize".into();
        speech.spoken_parent = Some(crate::state::ParentRequest {
            session_id: "active".into(),
            request_number: 1,
        });
        speech
    }

    #[tokio::test]
    async fn stale_speech_revocation_does_not_cancel_newer_language_generation() {
        use request_execution::RequestCancellation;

        let dir = tempfile::tempdir().unwrap();
        let state = test_state();
        populate_sessions(&state).await;
        let mut guard = state.0.lock().await;
        let language = guard.sessions.get_mut("active").unwrap();
        let first = language.numbered_requests.admit(1).ok().unwrap();
        let second = language.numbered_requests.admit(2).ok().unwrap();
        let first = RequestCancellation::new(&language.cancellation, Some(first));
        let second = RequestCancellation::new(&language.cancellation, Some(second));
        link_speech_session(&mut guard);
        drop(guard);

        set_permission(
            &state,
            "app",
            "speech.synthesize",
            false,
            &dir.path().join("permissions.json"),
        )
        .await
        .unwrap();
        let guard = state.0.lock().await;
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        assert!(guard.sessions.contains_key("active"));
        assert!(!guard.sessions.contains_key("queued"));
    }

    #[tokio::test]
    async fn revoked_spoken_replies_stay_closed_after_regrant() {
        use request_execution::RequestCancellation;

        for (capability, generation_started) in [
            ("speech.synthesize", false),
            ("speech.synthesize", true),
            ("language.generate", true),
            ("language.audio_input", true),
            ("vision.image_to_text", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("permissions.json");
            let state = test_state();
            populate_sessions(&state).await;
            let mut guard = state.0.lock().await;
            let language = guard.sessions.get_mut("active").unwrap();
            language
                .prompt_grants
                .extend([PromptInput::Audio, PromptInput::Image]);
            let scoped =
                generation_started.then(|| language.numbered_requests.admit(1).ok().unwrap());
            let generation = RequestCancellation::new(&language.cancellation, scoped);
            let speech = link_speech_session(&mut guard);
            let synthesis = RequestCancellation::new(&speech.cancellation, None);
            drop(guard);

            set_permission(&state, "app", capability, false, &path)
                .await
                .unwrap();
            set_permission(&state, "app", capability, true, &path)
                .await
                .unwrap();
            let guard = state.0.lock().await;
            assert!(generation.is_cancelled() && synthesis.is_cancelled());
            assert!(!guard.sessions.contains_key("active"));
            assert!(!guard.sessions.contains_key("queued"));
            assert!(!guard.sessions["other-app"].cancellation.is_closed());
            assert!(!guard.sessions["other-case"].cancellation.is_closed());
            assert_eq!(guard.permissions.check("app", capability), Some(true));
        }
    }

    #[tokio::test]
    async fn cancelling_spoken_reply_preserves_next_request_and_other_session() {
        let state = test_state();
        populate_sessions(&state).await;
        let mut guard = state.0.lock().await;
        let speech = link_speech_session(&mut guard);
        let synthesis = speech.cancellation.clone();
        assert!(guard.cancel_request("active", 1));
        assert!(synthesis.is_closed());
        assert!(!guard.sessions.contains_key("queued"));
        let language = guard.sessions.get_mut("active").unwrap();
        assert!(matches!(
            language.numbered_requests.admit(1),
            Err(crate::state::AdmissionError::Cancelled)
        ));
        assert!(language.numbered_requests.admit(2).is_ok());
        assert!(!language.cancellation.is_closed());
        assert!(!guard.sessions["cold"].cancellation.is_closed());
    }

    #[tokio::test]
    async fn denial_invalidates_matching_sessions_and_existing_cancellation_tokens() {
        use request_execution::RequestCancellation;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("permissions.json");
        let state = test_state();
        populate_sessions(&state).await;
        let guard = state.0.lock().await;
        let tokens = ["active", "queued", "cold"]
            .map(|id| RequestCancellation::new(&guard.sessions[id].cancellation, None));
        drop(guard);
        for token in &tokens {
            assert!(token.ensure_not_cancelled().is_ok());
        }

        set_permission(&state, "app", "language.generate", false, &path)
            .await
            .unwrap();

        for token in &tokens {
            assert_eq!(
                token.ensure_not_cancelled(),
                Err(request_execution::request_cancelled_reason())
            );
        }
        let guard = state.0.lock().await;
        assert_eq!(guard.sessions.len(), 2);
        for id in ["other-app", "other-case"] {
            assert!(guard.sessions.contains_key(id));
            assert!(!guard.sessions[id].cancellation.is_closed());
        }
        assert_eq!(
            guard.permissions.check("app", "language.generate"),
            Some(false)
        );
        drop(guard);
        let saved: PermissionStore =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.check("app", "language.generate"), Some(false));

        set_permission(&state, "app", "language.generate", false, &path)
            .await
            .unwrap();
        set_permission(&state, "app", "language.generate", true, &path)
            .await
            .unwrap();
        assert_eq!(state.0.lock().await.sessions.len(), 2);
        for token in &tokens {
            assert!(token.is_cancelled());
        }
    }

    #[tokio::test]
    async fn revoking_image_access_retires_only_sessions_that_use_it() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state();
        populate_sessions(&state).await;
        {
            let mut guard = state.0.lock().await;
            guard.sessions.get_mut("cold").unwrap().use_case = "vision.ocr".into();
            guard
                .sessions
                .get_mut("active")
                .unwrap()
                .prompt_grants
                .insert(PromptInput::Image);
            guard
                .sessions
                .get_mut("other-app")
                .unwrap()
                .prompt_grants
                .insert(PromptInput::Image);
        }
        let path = dir.path().join("permissions.json");
        set_permission(&state, "app", "vision.image_to_text", false, &path)
            .await
            .unwrap();
        assert!(
            set_permission_with_sync(
                &state,
                "app",
                "vision.image_to_text",
                true,
                true,
                &path,
                std::fs::File::sync_all
            )
            .await
            .is_err()
        );
        let guard = state.0.lock().await;
        assert!(!guard.sessions.contains_key("cold"));
        assert!(!guard.sessions.contains_key("active"));
        assert!(guard.sessions.contains_key("other-app"));
        assert!(guard.sessions.contains_key("queued"));
        assert_eq!(
            guard.permissions.check("app", "vision.image_to_text"),
            Some(false)
        );
    }

    #[tokio::test]
    async fn uncertain_denial_invalidates_sessions_and_returns_error() {
        use request_execution::RequestCancellation;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("permissions.json");
        let state = test_state();
        populate_sessions(&state).await;
        set_permission(&state, "app", "language.generate", true, &path)
            .await
            .unwrap();
        let guard = state.0.lock().await;
        let tokens = ["active", "queued", "cold"]
            .map(|id| RequestCancellation::new(&guard.sessions[id].cancellation, None));
        drop(guard);

        let error = set_permission_with_sync(
            &state,
            "app",
            "language.generate",
            false,
            false,
            &path,
            |directory| {
                assert!(directory.metadata()?.is_dir());
                let saved: PermissionStore =
                    serde_json::from_slice(&std::fs::read(&path)?).unwrap();
                assert_eq!(saved.check("app", "language.generate"), Some(false));
                Err(std::io::Error::other("injected directory sync failure"))
            },
        )
        .await
        .unwrap_err();

        assert!(error.is::<crate::permissions::UncertainCommit>());
        for token in &tokens {
            assert!(token.is_cancelled());
        }
        let guard = state.0.lock().await;
        assert_eq!(
            guard.permissions.check("app", "language.generate"),
            Some(false)
        );
        assert_eq!(guard.sessions.len(), 2);
        for id in ["other-app", "other-case"] {
            assert!(guard.sessions.contains_key(id));
            assert!(!guard.sessions[id].cancellation.is_closed());
        }
        let saved: PermissionStore =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.check("app", "language.generate"), Some(false));
    }

    #[tokio::test]
    async fn denial_cancels_queued_work_before_it_can_cold_start() {
        assert_denial_blocks_queued_runtime("language.generate", false).await;
        assert_denial_blocks_queued_runtime("language.generate", true).await;
        assert_denial_blocks_queued_runtime("speech.synthesize", true).await;
    }

    async fn assert_denial_blocks_queued_runtime(capability: &str, linked: bool) {
        use crate::profiles::RuntimeCandidate;
        use request_execution::RequestCancellation;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("permissions.json");
        let state = test_state();
        populate_sessions(&state).await;
        if linked {
            let mut guard = state.0.lock().await;
            link_speech_session(&mut guard);
        }
        let mut pool = state.2.lock().await;
        pool.oci_store = dir.path().join("oci");
        pool.system_oci_store = dir.path().join("system-oci");
        let queued_state = state.clone();
        let artifact = dir.path().join("model");
        let (waiting, ready) = tokio::sync::oneshot::channel();
        let queued = tokio::spawn(async move {
            let cancellation = RequestCancellation::new(
                &queued_state.0.lock().await.sessions["queued"].cancellation,
                None,
            );
            assert!(cancellation.ensure_not_cancelled().is_ok());
            waiting.send(()).unwrap();
            queued_state
                .2
                .lock()
                .await
                .get_or_spawn_any_checked(
                    "shared",
                    0,
                    "fixture",
                    &[RuntimeCandidate {
                        variant: crate::hardware::Variant::Cpu,
                        image_ref: "fixture:latest".into(),
                    }],
                    &artifact,
                    &HashMap::new(),
                    |_| panic!("cancelled request must not start a runtime"),
                    || cancellation.ensure_not_cancelled(),
                )
                .err()
                .expect("queued request must be cancelled")
                .to_string()
        });
        ready.await.unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            set_permission(&state, "app", capability, false, &path),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!state.0.lock().await.sessions.contains_key("queued"));
        drop(pool);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), queued)
                .await
                .unwrap()
                .unwrap(),
            request_execution::request_cancelled_reason(),
        );
    }

    #[tokio::test]
    async fn grant_preserves_sessions_and_failed_denial_does_not_cancel_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("permissions.json");
        let state = test_state();
        populate_sessions(&state).await;

        set_permission(&state, "app", "language.generate", true, &path)
            .await
            .unwrap();
        assert!(
            set_permission(
                &state,
                "app",
                "language.generate",
                false,
                &path.join("blocked")
            )
            .await
            .is_err()
        );

        let guard = state.0.lock().await;
        assert_eq!(
            guard.permissions.check("app", "language.generate"),
            Some(true)
        );
        assert_eq!(guard.sessions.len(), 5);
        for id in guard.sessions.keys() {
            assert!(!guard.sessions[id].cancellation.is_closed());
        }
        let saved: PermissionStore =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.check("app", "language.generate"), Some(true));
    }

    #[hegel::test]
    fn app_permissions_preserve_generated_store_entries(tc: TestCase) {
        let allowed = tc.draw(gs::booleans());
        let last_used = tc.draw(gs::optional(gs::sampled_from(vec![
            "2026-06-20T00:00:00Z".to_string(),
            "2026-06-20T01:02:03Z".to_string(),
        ])));
        let store = PermissionStore(HashMap::from([(
            "org.aileron.Demo/language.generate".to_string(),
            PermissionEntry {
                allowed,
                last_used: last_used.clone(),
            },
        )]));

        let permissions = app_permissions(&store);

        assert_eq!(permissions.len(), 1);
        assert_eq!(permissions[0].app_id, "org.aileron.Demo");
        assert_eq!(permissions[0].capability, "language.generate");
        assert_eq!(permissions[0].allowed, allowed);
        assert_eq!(permissions[0].last_used, last_used);
    }
}
