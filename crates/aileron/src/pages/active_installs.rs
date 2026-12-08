use super::install_is_terminal_status;
use aileron_varlink::aileron_Models::InstallStatus;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct ActiveInstalls(Vec<InstallStatus>);

pub(super) enum Download<'a> {
    Profile(&'a InstallStatus),
    Runtime {
        install: &'a InstallStatus,
        profile: Option<&'a str>,
    },
}

impl ActiveInstalls {
    pub fn new(mut records: Vec<InstallStatus>) -> Self {
        records.retain(|i| !install_is_terminal(i));
        records.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
        Self(records)
    }

    pub fn records(&self) -> &[InstallStatus] {
        &self.0
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|i| i.profile_id == id)
    }

    pub fn runtime_downloads(&self) -> HashMap<&str, &InstallStatus> {
        self.0
            .iter()
            .filter_map(|i| Some((runtime_image_ref(&i.profile_id)?, i)))
            .collect()
    }

    pub fn needs_runtime_ids(&self) -> bool {
        self.0.iter().any(|i| is_runtime_download(&i.profile_id))
            && self
                .0
                .iter()
                .any(|i| !is_runtime_download(&i.profile_id) && is_runtime_setup_status(&i.status))
    }

    pub fn downloads(&self, runtime_ids: &HashMap<String, String>) -> Vec<Download<'_>> {
        let (runtimes, profiles): (Vec<_>, Vec<_>) = self
            .0
            .iter()
            .partition(|i| is_runtime_download(&i.profile_id));
        let mut grouped = HashSet::new();
        let mut downloads = Vec::new();
        for profile in profiles {
            downloads.push(Download::Profile(profile));
            for install in matching_runtime_installs(profile, &runtimes, runtime_ids) {
                grouped.insert(&install.profile_id);
                downloads.push(Download::Runtime {
                    install,
                    profile: Some(&profile.profile_id),
                });
            }
        }
        for install in runtimes {
            if !grouped.contains(&install.profile_id) {
                downloads.push(Download::Runtime {
                    install,
                    profile: None,
                });
            }
        }
        downloads
    }
}

pub(super) fn load_active_installs() -> Result<ActiveInstalls, String> {
    use aileron_varlink::aileron_Models::VarlinkClientInterface;
    aileron_ipc::client::connect_with_timeout(std::time::Duration::from_secs(3))
        .map_err(|e| e.to_string())
        .and_then(|conn| {
            let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
            client
                .list_installs()
                .call()
                .map(|reply| ActiveInstalls::new(reply.installs))
                .map_err(|e| e.to_string())
        })
}

pub(super) fn is_runtime_download(id: &str) -> bool {
    runtime_image_ref(id).is_some()
}

fn matching_runtime_installs<'a>(
    profile_install: &InstallStatus,
    runtime_installs: &[&'a InstallStatus],
    profile_runtime_ids: &HashMap<String, String>,
) -> Vec<&'a InstallStatus> {
    if !is_runtime_setup_status(&profile_install.status) {
        return Vec::new();
    }
    let Some(runtime_id) = profile_runtime_ids.get(&profile_install.profile_id) else {
        return Vec::new();
    };

    runtime_installs
        .iter()
        .copied()
        .filter(|install| {
            runtime_download_runtime_id(&install.profile_id).as_deref() == Some(runtime_id.as_str())
        })
        .collect()
}

pub(super) fn install_is_terminal(install: &InstallStatus) -> bool {
    install_is_terminal_status(&install.status)
}

pub(super) fn is_runtime_setup_status(status: &str) -> bool {
    status.contains("runtime image")
}

pub(super) fn runtime_image_ref(profile_id: &str) -> Option<&str> {
    profile_id.strip_prefix("runtime:")
}

pub(super) fn runtime_download_runtime_id(profile_id: &str) -> Option<String> {
    let image_ref = runtime_image_ref(profile_id)?;
    Some(runtime_name_and_variant(image_ref).0.to_string())
}

pub(super) fn runtime_name_and_variant(image_ref: &str) -> (&str, &str) {
    let (name, variant) = aileron_varlink::models::image_name_and_tag(image_ref);
    (
        name.strip_prefix("aileron-runtime-").unwrap_or(name),
        variant.unwrap_or("runtime"),
    )
}

#[cfg(test)]
pub(super) fn install_status(profile_id: &str, status: &str) -> InstallStatus {
    InstallStatus {
        profile_id: profile_id.to_string(),
        bytes_pulled: 0,
        total_bytes: 0,
        bytes_per_second: 0,
        eta_seconds: -1,
        status: status.to_string(),
        cancel_requested: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_runtime_downloads_to_profile_runtime_ids() {
        let profile_a = install_status("profile-a", "Preparing runtime image...");
        let profile_b = install_status("profile-b", "Preparing runtime image...");
        let downloading_profile = install_status("profile-a", "Downloading model.gguf...");
        let runtime_a = install_status(
            "runtime:ghcr.io/example/aileron-runtime-runtime-a:cpu",
            "Pulling runtime image...",
        );
        let runtime_b = install_status(
            "runtime:ghcr.io/example/aileron-runtime-runtime-b:cpu",
            "Pulling runtime image...",
        );
        let profile_runtime_ids = HashMap::from([
            ("profile-a".to_string(), "runtime-a".to_string()),
            ("profile-b".to_string(), "runtime-b".to_string()),
        ]);

        assert_eq!(
            matching_runtime_installs(&profile_a, &[&runtime_a, &runtime_b], &profile_runtime_ids,)
                .iter()
                .map(|install| install.profile_id.as_str())
                .collect::<Vec<_>>(),
            vec![runtime_a.profile_id.as_str()]
        );
        assert_eq!(
            matching_runtime_installs(&profile_b, &[&runtime_a, &runtime_b], &profile_runtime_ids)
                .iter()
                .map(|install| install.profile_id.as_str())
                .collect::<Vec<_>>(),
            vec![runtime_b.profile_id.as_str()]
        );
        assert!(
            matching_runtime_installs(&downloading_profile, &[&runtime_b], &profile_runtime_ids,)
                .is_empty()
        );
    }

    #[test]
    fn shared_pull_is_one_record_but_appears_under_both_profiles() {
        let installs = ActiveInstalls::new(vec![
            install_status("a", "Preparing runtime image"),
            install_status("b", "Preparing runtime image"),
            install_status("runtime:model:cpu", "Pulling"),
            install_status("runtime:old:cpu", "Completed"),
        ]);
        let ids = HashMap::from([("a".into(), "model".into()), ("b".into(), "model".into())]);
        assert_eq!(installs.records().len(), 3);
        assert_eq!(installs.runtime_downloads().len(), 1);
        assert_eq!(installs.runtime_downloads()["model:cpu"].status, "Pulling");
        assert!(matches!(
            installs.downloads(&ids).as_slice(),
            [
                Download::Profile(_),
                Download::Runtime {
                    profile: Some("a"),
                    ..
                },
                Download::Profile(_),
                Download::Runtime {
                    profile: Some("b"),
                    ..
                }
            ]
        ));
    }
}
