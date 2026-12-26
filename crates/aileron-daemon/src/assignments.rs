use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Assignments(pub HashMap<String, String>);

#[derive(Serialize, Deserialize)]
struct PendingProfileChange {
    profile_id: String,
    previous_user_profile: Option<String>,
    previous_assignments: Option<String>,
}

fn read_optional(path: &Path) -> std::io::Result<Option<String>> {
    std::fs::read_to_string(path).map(Some).or_else(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(error)
        }
    })
}

#[derive(Debug)]
#[must_use]
pub(crate) struct Published(std::io::Result<()>);

impl Published {
    pub(crate) fn check_durability(self) -> Result<()> {
        self.0.context("sync directory after publication")
    }
}

pub(crate) fn create_directory(dir: &Path) -> Result<()> {
    create_directory_with_sync(dir, &mut |parent| std::fs::File::open(parent)?.sync_all())
}

fn create_directory_with_sync(
    dir: &Path,
    sync: &mut impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let Some(parent) = dir.parent() else {
        return Ok(());
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    if !dir.is_dir() {
        create_directory_with_sync(parent, sync)?;
        match std::fs::create_dir(dir) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => (),
            Err(e) => return Err(e.into()),
        }
    }
    // A previous attempt can leave the directory visible after a failed sync.
    sync(parent)?;
    Ok(())
}

pub(crate) fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> Result<()>,
) -> Result<Published> {
    let parent = path.parent().context("missing parent directory")?;
    create_directory(parent)?;
    let directory = std::fs::File::open(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    write(staged.as_file_mut())?;
    staged.as_file().sync_all()?;
    staged.persist(path)?;
    Ok(Published(directory.sync_all()))
}

pub(crate) fn remove_atomic(path: &Path) -> Result<Published> {
    let directory = match std::fs::File::open(path.parent().context("missing parent directory")?) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Published(Ok(()))),
        result => result?,
    };
    match std::fs::remove_file(path) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(Published(directory.sync_all()))
}

impl PendingProfileChange {
    fn recover(dir: &Path) -> Result<()> {
        let journal = dir.join("pending-profile-change.json");
        let Some(data) = read_optional(&journal)? else {
            // A previous commit may have unlinked the journal but failed to
            // sync this directory. Fence that unlink before another change.
            match std::fs::File::open(dir) {
                Ok(directory) => directory.sync_all()?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            return Ok(());
        };
        let change: Self = serde_json::from_str(&data)?;
        let profile = crate::profiles::profile_path_in(dir, &change.profile_id)?;
        let assignments = Self::restore(&dir.join("assignments.json"), change.previous_assignments);
        let profile = Self::restore(&profile, change.previous_user_profile);
        assignments.and(profile)?;
        remove_atomic(&journal)?.check_durability()
    }

    fn restore(path: &Path, previous: Option<String>) -> Result<()> {
        let Some(contents) = previous else {
            return remove_atomic(path)?.check_durability();
        };
        if read_optional(path)?.as_ref() == Some(&contents) {
            // A previous recovery may have stopped after the rename.
            std::fs::File::open(path.parent().context("missing parent directory")?)?.sync_all()?;
            return Ok(());
        }
        use std::io::Write;
        write_atomic(path, |file| Ok(file.write_all(contents.as_bytes())?))?.check_durability()
    }
}

impl Assignments {
    fn path() -> PathBuf {
        crate::profiles::data_dir().join("assignments.json")
    }

    pub fn load() -> Result<Self> {
        PendingProfileChange::recover(&crate::profiles::data_dir())?;
        let path = Self::path();
        Self::load_from_path(&path)
    }

    fn load_from_path(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let data = std::fs::read_to_string(path)?;
        Ok(serde_json::from_str(&data)?)
    }

    fn save_to_path(&self, path: &Path) -> Result<Published> {
        write_atomic(path, |file| Ok(serde_json::to_writer_pretty(file, self)?))
    }

    fn update(&mut self, path: &Path, change: impl FnOnce(&mut Self)) -> Result<()> {
        let mut next = self.clone();
        change(&mut next);
        let publication = next.save_to_path(path)?;
        *self = next;
        publication.check_durability()
    }

    /// Return the profile assigned to a use-case, if any.
    pub fn get(&self, use_case: &str) -> Option<&str> {
        self.0.get(use_case).map(|s| s.as_str())
    }

    /// Assign (or replace) the profile for a use-case.
    pub fn assign(&mut self, use_case: String, profile_id: String) -> Result<()> {
        PendingProfileChange::recover(&crate::profiles::data_dir())?;
        self.update(&Self::path(), |next| {
            next.assign_in_memory(use_case, profile_id)
        })
    }

    pub fn unassign(&mut self, use_case: &str) -> Result<()> {
        PendingProfileChange::recover(&crate::profiles::data_dir())?;
        self.update(&Self::path(), |next| {
            next.0.remove(use_case);
        })
    }

    pub(crate) fn with_profile_change(
        &mut self,
        dir: &Path,
        profile_id: &str,
        change: impl FnOnce(&mut Self),
        persist_profile: impl FnOnce() -> Result<Published>,
    ) -> Result<Published> {
        PendingProfileChange::recover(dir)?;
        let mut next = self.clone();
        change(&mut next);
        if self.0 == next.0 {
            return persist_profile();
        }
        let path = dir.join("assignments.json");
        let journal = dir.join("pending-profile-change.json");
        let undo = PendingProfileChange {
            profile_id: profile_id.into(),
            previous_user_profile: read_optional(&crate::profiles::profile_path_in(
                dir, profile_id,
            )?)?,
            previous_assignments: read_optional(&path)?,
        };
        write_atomic(&journal, |file| Ok(serde_json::to_writer(file, &undo)?))?
            .check_durability()?;
        let result = (|| {
            next.save_to_path(&path)?.check_durability()?;
            persist_profile()?.check_durability()?;
            remove_atomic(&journal)
        })();
        match result {
            Ok(publication) => {
                *self = next;
                Ok(publication)
            }
            Err(error) => {
                PendingProfileChange::recover(dir).map_err(|rollback| {
                    anyhow::anyhow!(
                        "{error}; could not restore profile and assignments: {rollback}"
                    )
                })?;
                Err(error)
            }
        }
    }

    pub(crate) fn assign_in_memory(&mut self, use_case: String, profile_id: String) {
        self.0.insert(use_case, profile_id);
    }

    /// Return all assignments.
    pub fn all(&self) -> &HashMap<String, String> {
        &self.0
    }

    /// Remove all assignments for a given profile.
    pub(crate) fn remove_profile_in_memory(&mut self, profile_id: &str) {
        self.0.retain(|_, v| v != profile_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn directory_retry_syncs_visible_parent_before_creating_children() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("aileron");
        let models = store.join("models");
        let result = create_directory_with_sync(&models, &mut |dir| {
            if dir == root.path() {
                Err(std::io::Error::other("injected parent sync failure"))
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert!(store.is_dir());
        assert!(!models.exists());

        let mut synced = Vec::new();
        create_directory_with_sync(&models, &mut |dir| {
            synced.push(dir.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(synced, [root.path(), &store]);
        assert!(models.is_dir());
    }

    #[test]
    fn interrupted_profile_write_leaves_undo_record_until_commit() {
        let dir = tempfile::tempdir().unwrap();
        let profile = crate::profiles::profile_path_in(dir.path(), "model").unwrap();
        let mappings = dir.path().join("assignments.json");
        std::fs::create_dir(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, "{}").unwrap();
        let interrupted = std::panic::catch_unwind(|| {
            Assignments::default().with_profile_change(
                dir.path(),
                "model",
                |next| next.assign_in_memory("language.extract".into(), "model".into()),
                || {
                    std::fs::write(&profile, r#"{"updated":true}"#)?;
                    panic!("interrupted before commit")
                },
            )
        });
        assert!(interrupted.is_err());
        assert_eq!(
            Assignments::load_from_path(&mappings)
                .unwrap()
                .get("language.extract"),
            Some("model")
        );
        PendingProfileChange::recover(dir.path()).unwrap();
        PendingProfileChange::recover(dir.path()).unwrap();
        assert!(!mappings.exists());
        assert_eq!(std::fs::read_to_string(profile).unwrap(), "{}");
    }

    #[test]
    fn profile_sync_failure_restores_both_records_after_publication() {
        let dir = tempfile::tempdir().unwrap();
        let profile = crate::profiles::profile_path_in(dir.path(), "model").unwrap();
        let mappings = dir.path().join("assignments.json");
        let mut assignments = Assignments::default();
        assignments
            .update(&mappings, |next| {
                next.assign_in_memory("language.extract".into(), "model".into());
            })
            .unwrap();
        std::fs::create_dir(profile.parent().unwrap()).unwrap();
        for remove in [false, true] {
            std::fs::write(&profile, "original").unwrap();
            let result = assignments.with_profile_change(
                dir.path(),
                "model",
                |next| next.remove_profile_in_memory("model"),
                || {
                    if remove {
                        std::fs::remove_file(&profile)?;
                    } else {
                        std::fs::write(&profile, "replacement")?;
                    }
                    Ok(Published(Err(std::io::Error::other(
                        "injected sync failure",
                    ))))
                },
            );
            assert!(result.is_err());
            assert_eq!(assignments.get("language.extract"), Some("model"));
            assert_eq!(
                Assignments::load_from_path(&mappings).unwrap().0,
                assignments.0
            );
            assert_eq!(std::fs::read_to_string(&profile).unwrap(), "original");
            assert!(!dir.path().join("pending-profile-change.json").exists());
        }
    }

    #[test]
    fn failed_recovery_restores_other_record_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let mappings = dir.path().join("assignments.json");
        let profile = crate::profiles::profile_path_in(dir.path(), "model").unwrap();
        let journal = dir.path().join("pending-profile-change.json");
        let undo = PendingProfileChange {
            profile_id: "model".into(),
            previous_assignments: None,
            previous_user_profile: Some("original".into()),
        };
        std::fs::create_dir(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, "replacement").unwrap();
        std::fs::write(&journal, serde_json::to_vec(&undo).unwrap()).unwrap();
        std::fs::create_dir(&mappings).unwrap();
        assert!(PendingProfileChange::recover(dir.path()).is_err());
        assert!(journal.exists());
        assert_eq!(std::fs::read_to_string(&profile).unwrap(), "original");
        std::fs::remove_dir(&mappings).unwrap();
        PendingProfileChange::recover(dir.path()).unwrap();
        assert!(!journal.exists());
    }

    #[hegel::test]
    fn assign_replaces_generated_use_case_mapping(tc: TestCase) {
        let use_case = tc.draw(gs::sampled_from(vec![
            "language.summarize".to_string(),
            "speech.transcribe".to_string(),
            "vision.describe".to_string(),
        ]));
        let first = tc.draw(gs::sampled_from(vec![
            "profile-a".to_string(),
            "profile-b".to_string(),
        ]));
        let second = tc.draw(gs::sampled_from(vec![
            "profile-c".to_string(),
            "profile-d".to_string(),
        ]));
        let mut assignments = Assignments::default();

        assignments.assign_in_memory(use_case.clone(), first);
        assignments.assign_in_memory(use_case.clone(), second.clone());

        assert_eq!(assignments.get(&use_case), Some(second.as_str()));
        assert_eq!(assignments.all().len(), 1);
    }

    #[hegel::test]
    fn remove_profile_removes_only_generated_matching_profile(tc: TestCase) {
        let removed_profile = tc.draw(gs::sampled_from(vec![
            "profile-a".to_string(),
            "profile-b".to_string(),
        ]));
        let kept_profile = tc.draw(gs::sampled_from(vec![
            "profile-c".to_string(),
            "profile-d".to_string(),
        ]));
        let mut assignments = Assignments(HashMap::from([
            ("language.summarize".to_string(), removed_profile.clone()),
            ("speech.transcribe".to_string(), kept_profile.clone()),
            ("vision.describe".to_string(), removed_profile.clone()),
        ]));

        assignments.remove_profile_in_memory(&removed_profile);

        assert_eq!(
            assignments.get("speech.transcribe"),
            Some(kept_profile.as_str())
        );
        assert!(
            !assignments
                .all()
                .values()
                .any(|profile_id| profile_id == &removed_profile)
        );
    }

    #[test]
    fn failed_replacement_preserves_live_assignment() {
        let dir = tempfile::tempdir().unwrap();
        let mut assignments = Assignments::default();
        assignments.assign_in_memory("language.summarize".into(), "original".into());
        let result = assignments.update(dir.path(), |next| {
            next.assign_in_memory("language.summarize".into(), "replacement".into())
        });
        assert!(result.is_err());
        assert_eq!(assignments.get("language.summarize"), Some("original"));
    }

    #[test]
    fn save_and_load_round_trips_assignments_file() {
        let dir = test_dir("assignments-roundtrip");
        let path = dir.join("aileron").join("assignments.json");
        let assignments = Assignments(HashMap::from([(
            "language.summarize".to_string(),
            "profile-a".to_string(),
        )]));

        assignments
            .save_to_path(&path)
            .unwrap()
            .check_durability()
            .unwrap();
        let loaded = Assignments::load_from_path(&path).expect("load assignments");

        assert_eq!(loaded.get("language.summarize"), Some("profile-a"));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("aileron-{name}-{}", std::process::id()))
    }
}
