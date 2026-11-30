/// Shared mutable daemon state.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use tokio::sync::Mutex;

use crate::assignments::Assignments;
use crate::config::Config;
use crate::container::{ContainerHandle, ContainerPool};
use crate::hardware::Variant;
use crate::manifests::RuntimeManifestStore;
use crate::permissions::PermissionStore;
use crate::profiles::ProfileStore;

pub type ActiveContainerEntry = (String, ContainerHandle, u64);
pub type ActiveContainerRequests = HashMap<String, Vec<ActiveContainerEntry>>;
pub type SharedActiveContainerRequests = Arc<StdMutex<ActiveContainerRequests>>;

// Process-lifetime IDs: no reuse, including across sessions and registry removal.
static NEXT_REGISTRATION: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub struct ProfileExecutionState {
    pub pending_interactive: u64,
    pub active_interactive: u64,
    pub active_background: Vec<BackgroundExecutionEntry>,
}

pub struct BackgroundExecutionEntry {
    pub handle: ContainerHandle,
    pub preempted: Arc<AtomicBool>,
}

pub type ProfileExecutionStates = HashMap<String, ProfileExecutionState>;
pub type SharedProfileExecutionStates = Arc<StdMutex<ProfileExecutionStates>>;

#[derive(Debug, Clone)]
pub struct InstallRecord {
    pub bytes_pulled: u64,
    pub total_bytes: u64,
    pub status: String,
    pub cancel_requested: bool,
    pub samples: VecDeque<InstallSample>,
}

#[derive(Debug, Clone)]
pub struct InstallSample {
    pub at: chrono::DateTime<chrono::Utc>,
    pub bytes_pulled: u64,
}

#[derive(Debug, Clone)]
pub struct RuntimeUpdateCheck {
    pub local_digest: String,
    pub available: bool,
    pub status: String,
    pub checking: bool,
    pub checked_at: chrono::DateTime<chrono::Utc>,
}

/// Protected by the session table lock. The inference task owns the strong
/// flag; once it exits, no retirement callback or per-request tombstone is needed.
#[derive(Debug, Clone, Default)]
pub struct NumberedRequests {
    last_admitted: i64,
    cancelled_through: i64,
    active: HashMap<i64, Weak<AtomicBool>>,
}

pub enum AdmissionError {
    Cancelled,
    Invalid(&'static str),
}

impl NumberedRequests {
    pub fn admit(&mut self, number: i64) -> Result<Arc<AtomicBool>, AdmissionError> {
        if number <= 0 {
            return Err(AdmissionError::Invalid("request_number must be positive"));
        }
        if number <= self.cancelled_through {
            return Err(AdmissionError::Cancelled);
        }
        if number <= self.last_admitted {
            return Err(AdmissionError::Invalid("request_number must increase"));
        }
        // A terminal socket reply can reach the client just before its handler
        // returns. Keep both flags distinct during that overlap.
        self.active.retain(|_, flag| flag.strong_count() != 0);
        if self.active.len() >= 16 {
            return Err(AdmissionError::Invalid("too many active numbered requests"));
        }
        let flag = Arc::new(AtomicBool::new(false));
        self.last_admitted = number;
        self.active.insert(number, Arc::downgrade(&flag));
        Ok(flag)
    }

    pub fn cancel(&mut self, number: i64) {
        self.cancelled_through = self.cancelled_through.max(number);
        if let Some(flag) = self.active.remove(&number).and_then(|flag| flag.upgrade()) {
            flag.store(true, Ordering::Release);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Session {
    pub numbered_requests: NumberedRequests,
    pub tools: Arc<StdMutex<crate::tool_conversations::ToolConversation>>,
    pub session_id: String,
    pub app_id: String,
    pub use_case: String,
    pub profile_id: String,
    /// A reinstall can reuse voice IDs for different speakers.
    pub voice_profile_epoch: Option<u64>,
    pub instructions: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
}

pub struct Inner {
    pub config: Config,
    pub permissions: PermissionStore,
    pub assignments: Assignments,
    pub profiles: ProfileStore,
    pub profile_epochs: HashMap<String, u64>,
    pub runtimes: RuntimeManifestStore,
    pub sessions: HashMap<String, Session>,
    pub installing_profiles: HashMap<String, InstallRecord>,
    pub runtime_downloads: HashMap<String, InstallRecord>,
    pub runtime_download_owners: HashMap<String, String>,
    pub runtime_update_checks: HashMap<String, RuntimeUpdateCheck>,
    pub recent_installs: VecDeque<(String, InstallRecord)>,
    pub recent_runtime_downloads: VecDeque<(String, InstallRecord)>,
    /// Best available hardware variant, detected once at startup.
    pub variant: Variant,
}

#[derive(Clone)]
pub struct SharedState(
    pub Arc<Mutex<Inner>>,
    pub Arc<StdMutex<HashMap<String, u64>>>,
    pub Arc<Mutex<ContainerPool>>,
    pub Arc<StdMutex<HashSet<String>>>,
    pub SharedActiveContainerRequests,
    pub Arc<StdMutex<HashMap<String, u64>>>,
    pub SharedProfileExecutionStates,
    pub Arc<StdMutex<HashMap<String, u64>>>,
);

impl SharedState {
    pub async fn load(config: Config) -> anyhow::Result<Self> {
        let permissions = PermissionStore::load()?;
        let mut assignments = Assignments::load()?;
        let profiles = ProfileStore::load()?;
        // An automatic assignment may have reached disk just before an interrupted install.
        assignments
            .0
            .retain(|task, id| profiles.get(id).is_some_and(|p| p.supports_use_case(task)));
        let runtimes = RuntimeManifestStore::load()?;
        let mut containers = ContainerPool::new();
        containers.idle_timeout_secs = config.idle_timeout_secs;
        containers.memory_limit = config.container_memory.clone();
        containers.oci_store = config
            .oci_store
            .clone()
            .unwrap_or_else(crate::container::default_oci_store);
        let variant = crate::hardware::detect();
        Ok(Self(
            Arc::new(Mutex::new(Inner {
                config,
                permissions,
                assignments,
                profiles,
                profile_epochs: HashMap::new(),
                runtimes,
                sessions: HashMap::new(),
                installing_profiles: HashMap::new(),
                runtime_downloads: HashMap::new(),
                runtime_download_owners: HashMap::new(),
                runtime_update_checks: HashMap::new(),
                recent_installs: VecDeque::new(),
                recent_runtime_downloads: VecDeque::new(),
                variant,
            })),
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(Mutex::new(containers)),
            Arc::new(StdMutex::new(HashSet::new())),
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(StdMutex::new(HashMap::new())),
        ))
    }

    pub fn cancel_session_requests(&self, session_id: &str) {
        // Whenever both locks are needed, epochs precedes closed sessions.
        let mut epochs = self.7.lock().expect("request epoch mutex poisoned");
        self.3
            .lock()
            .expect("session cancellation mutex poisoned")
            .insert(session_id.to_string());
        let epoch = epochs.entry(session_id.to_owned()).or_default();
        *epoch = epoch.saturating_add(1);
    }

    pub fn request_epoch(&self, session_id: &str) -> u64 {
        self.7.lock().unwrap().get(session_id).copied().unwrap_or(0)
    }

    pub fn cancel_active_requests(&self, session_id: &str) -> Vec<ContainerHandle> {
        let mut epochs = self.7.lock().unwrap();
        let epoch = epochs.entry(session_id.to_owned()).or_default();
        *epoch = epoch.saturating_add(1);
        // Snapshot and terminate before permitting capture of the new epoch.
        // Do not enumerate again after releasing the lock: that could kill later work.
        let active = self.4.lock().expect("active request mutex poisoned");
        let handles: Vec<_> = active
            .get(session_id)
            .into_iter()
            .flatten()
            .map(|(_, handle, _)| handle.clone())
            .collect();
        for handle in &handles {
            handle.terminate();
        }
        handles
    }

    pub fn is_request_cancelled(&self, session_id: &str, captured: u64) -> bool {
        let epochs = self.7.lock().expect("request epoch mutex poisoned");
        let closed = self.3.lock().expect("session cancellation mutex poisoned");
        let current = epochs.get(session_id).copied().unwrap_or(0);
        // MAX is a permanent exhausted tombstone, never an admissible epoch.
        closed.contains(session_id) || current == u64::MAX || current != captured
    }

    pub fn is_session_cancelled(&self, session_id: &str) -> bool {
        self.3
            .lock()
            .expect("session cancellation mutex poisoned")
            .contains(session_id)
    }

    pub fn clear_session_cancelled(&self, session_id: &str) {
        // Keep the epoch tombstone: reopening must not revive old guards.
        let _epochs = self.7.lock().expect("request epoch mutex poisoned");
        self.3
            .lock()
            .expect("session cancellation mutex poisoned")
            .remove(session_id);
    }

    pub fn set_profile_epoch(&self, profile_id: &str, epoch: u64) {
        self.5
            .lock()
            .expect("profile epoch mutex poisoned")
            .insert(profile_id.to_string(), epoch);
    }

    pub fn current_profile_epoch(&self, profile_id: &str) -> u64 {
        self.5
            .lock()
            .expect("profile epoch mutex poisoned")
            .get(profile_id)
            .copied()
            .unwrap_or_default()
    }

    pub fn begin_container_request(
        &self,
        profile_id: &str,
        session_id: &str,
        handle: ContainerHandle,
    ) -> u64 {
        let registration = NEXT_REGISTRATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .expect("request registration IDs exhausted");
        self.4
            .lock()
            .expect("active request mutex poisoned")
            .entry(session_id.to_string())
            .or_default()
            .push((profile_id.to_string(), handle, registration));
        registration
    }

    pub fn end_container_request(&self, session_id: &str, registration: u64) {
        let mut active = self.4.lock().expect("active request mutex poisoned");
        let Some(handles) = active.get_mut(session_id) else {
            return;
        };
        handles.retain(|(_, _, entry)| *entry != registration);
        if handles.is_empty() {
            active.remove(session_id);
        }
    }

    pub fn active_container_handles(
        &self,
        profile_id: &str,
        session_id: &str,
    ) -> Vec<ContainerHandle> {
        self.4
            .lock()
            .expect("active request mutex poisoned")
            .get(session_id)
            .map(|handles| {
                handles
                    .iter()
                    .filter(|(active_profile, _, _)| active_profile == profile_id)
                    .map(|(_, handle, _)| handle.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn terminate_active_container_handles(
        &self,
        profile_id: &str,
        session_id: &str,
    ) -> Vec<ContainerHandle> {
        let active = self.4.lock().expect("active request mutex poisoned");
        let handles: Vec<ContainerHandle> = active
            .get(session_id)
            .map(|handles| {
                handles
                    .iter()
                    .filter(|(active_profile, _, _)| active_profile == profile_id)
                    .map(|(_, handle, _)| handle.clone())
                    .collect()
            })
            .unwrap_or_default();
        for handle in &handles {
            handle.terminate();
        }
        handles
    }

    pub fn begin_interactive_execution(&self, profile_id: &str) {
        let mut states = self.6.lock().expect("execution state mutex poisoned");
        let state = states.entry(profile_id.to_string()).or_default();
        state.pending_interactive = state.pending_interactive.saturating_add(1);
        for background in &state.active_background {
            background.preempted.store(true, Ordering::SeqCst);
            background.handle.terminate();
        }
    }

    pub fn activate_interactive_execution(&self, profile_id: &str) {
        let mut states = self.6.lock().expect("execution state mutex poisoned");
        let state = states.entry(profile_id.to_string()).or_default();
        state.pending_interactive = state.pending_interactive.saturating_sub(1);
        state.active_interactive = state.active_interactive.saturating_add(1);
    }

    pub fn cancel_pending_interactive_execution(&self, profile_id: &str) {
        let mut states = self.6.lock().expect("execution state mutex poisoned");
        let Some(state) = states.get_mut(profile_id) else {
            return;
        };
        state.pending_interactive = state.pending_interactive.saturating_sub(1);
        if state.pending_interactive == 0
            && state.active_interactive == 0
            && state.active_background.is_empty()
        {
            states.remove(profile_id);
        }
    }

    pub fn end_interactive_execution(&self, profile_id: &str) {
        let mut states = self.6.lock().expect("execution state mutex poisoned");
        let Some(state) = states.get_mut(profile_id) else {
            return;
        };
        state.active_interactive = state.active_interactive.saturating_sub(1);
        if state.pending_interactive == 0
            && state.active_interactive == 0
            && state.active_background.is_empty()
        {
            states.remove(profile_id);
        }
    }

    pub fn background_execution_can_start(&self, profile_id: &str) -> bool {
        self.6
            .lock()
            .expect("execution state mutex poisoned")
            .get(profile_id)
            .is_none_or(|state| state.pending_interactive == 0 && state.active_interactive == 0)
    }

    pub fn begin_background_execution(
        &self,
        profile_id: &str,
        handle: ContainerHandle,
    ) -> Option<Arc<AtomicBool>> {
        let mut states = self.6.lock().expect("execution state mutex poisoned");
        let state = states.entry(profile_id.to_string()).or_default();
        if state.pending_interactive > 0 || state.active_interactive > 0 {
            return None;
        }
        let preempted = Arc::new(AtomicBool::new(false));
        state.active_background.push(BackgroundExecutionEntry {
            handle,
            preempted: preempted.clone(),
        });
        Some(preempted)
    }

    pub fn end_background_execution(&self, profile_id: &str, handle: &ContainerHandle) {
        let mut states = self.6.lock().expect("execution state mutex poisoned");
        let Some(state) = states.get_mut(profile_id) else {
            return;
        };
        state
            .active_background
            .retain(|active| !active.handle.ptr_eq(handle));
        if state.pending_interactive == 0
            && state.active_interactive == 0
            && state.active_background.is_empty()
        {
            states.remove(profile_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_allocator_stops_before_reusing_an_id() {
        // Exercise the production try_update protocol without modifying the
        // process-global allocator or affecting concurrently running tests.
        let counter = AtomicU64::new(u64::MAX - 1);
        let allocate = || {
            counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
        };
        assert_eq!(allocate(), Ok(u64::MAX - 1));
        assert_eq!(allocate(), Err(u64::MAX));
        assert_eq!(allocate(), Err(u64::MAX));
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
    }
}
