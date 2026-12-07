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
    pub model_id: Option<String>,
    pub runtime_refs: Vec<String>,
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
    pub claim: Option<uuid::Uuid>,
    pub checked_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct NumberedRequests {
    last_admitted: i64,
    cancelled_through: i64,
    cancellation_flags: HashMap<i64, Weak<AtomicBool>>,
}

pub enum AdmissionError {
    Cancelled,
    Invalid(&'static str),
}

impl NumberedRequests {
    pub fn can_link(&self, number: i64) -> bool {
        number > self.last_admitted && number > self.cancelled_through
    }

    pub fn link_is_current(&self, number: i64) -> bool {
        number >= self.last_admitted && number > self.cancelled_through
    }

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
        self.cancellation_flags
            .retain(|_, flag| flag.strong_count() != 0);
        if self.cancellation_flags.len() >= 16 {
            return Err(AdmissionError::Invalid("too many active numbered requests"));
        }
        let flag = Arc::new(AtomicBool::new(false));
        self.last_admitted = number;
        self.cancellation_flags
            .insert(number, Arc::downgrade(&flag));
        Ok(flag)
    }

    pub fn cancel(&mut self, number: i64) {
        self.cancelled_through = self.cancelled_through.max(number);
        if let Some(flag) = self
            .cancellation_flags
            .remove(&number)
            .and_then(|flag| flag.upgrade())
        {
            flag.store(true, Ordering::Release);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromptInput {
    Image,
    Audio,
}

impl PromptInput {
    pub fn capability(self) -> &'static str {
        match self {
            Self::Image => "vision.image_to_text",
            Self::Audio => "language.audio_input",
        }
    }
}

#[derive(Debug, Default)]
pub struct SessionCancellation {
    epoch: AtomicU64,
    closed: AtomicBool,
}

impl SessionCancellation {
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn cancel_active(&self) {
        self.epoch
            .update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
                epoch.saturating_add(1)
            });
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub fn is_cancelled(&self, captured: u64) -> bool {
        self.is_closed() || captured == u64::MAX || self.epoch() != captured
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentRequest {
    pub session_id: String,
    pub request_number: i64,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub spoken_parent: Option<ParentRequest>,
    pub cancellation: Arc<SessionCancellation>,
    pub prompt_grants: HashSet<PromptInput>,
    pub numbered_requests: NumberedRequests,
    pub tools: Arc<StdMutex<crate::tool_conversations::ToolConversation>>,
    pub session_id: String,
    pub app_id: String,
    pub use_case: String,
    pub profile_id: String,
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

impl Inner {
    pub fn revoke_sessions(&mut self, app_id: &str, capability: &str) -> Vec<Session> {
        let mut revoked: HashSet<_> = self
            .sessions
            .values()
            .filter(|session| {
                session.app_id == app_id
                    && (crate::permissions::capability(&session.use_case) == capability
                        || session
                            .prompt_grants
                            .iter()
                            .any(|grant| grant.capability() == capability))
            })
            .map(|session| session.session_id.clone())
            .collect();
        let parents: Vec<_> = revoked
            .iter()
            .filter_map(|id| self.sessions[id].spoken_parent.clone())
            .collect();
        for link in parents {
            if let Some(parent) = self.sessions.get_mut(&link.session_id) {
                if parent
                    .numbered_requests
                    .link_is_current(link.request_number)
                {
                    revoked.insert(link.session_id);
                } else {
                    parent.numbered_requests.cancel(link.request_number);
                }
            }
        }
        let mut removed = Vec::new();
        for (_, session) in self.sessions.extract_if(|id, session| {
            revoked.contains(id)
                || session
                    .spoken_parent
                    .as_ref()
                    .is_some_and(|link| revoked.contains(&link.session_id))
        }) {
            session.cancellation.close();
            session.tools.lock().unwrap().cancel();
            removed.push(session);
        }
        removed
    }

    fn remove_spoken_replies(&mut self, parent: &str, request_number: Option<i64>) {
        self.sessions.retain(|_, session| {
            if let Some(link) = &session.spoken_parent
                && link.session_id == parent
                && request_number.is_none_or(|requested| requested == link.request_number)
            {
                session.cancellation.close();
                return false;
            }
            true
        });
    }

    pub fn cancel_request(&mut self, id: &str, number: i64) -> bool {
        let Some(session) = self.sessions.get_mut(id) else {
            return false;
        };
        session.numbered_requests.cancel(number);
        self.remove_spoken_replies(id, Some(number));
        true
    }

    pub fn remove_session(&mut self, id: &str) -> Option<Session> {
        let session = self.sessions.remove(id)?;
        session.cancellation.close();
        if session.spoken_parent.is_none() {
            self.remove_spoken_replies(id, None);
        }
        Some(session)
    }
}

#[derive(Clone)]
pub struct SharedState(
    pub Arc<Mutex<Inner>>,
    pub Arc<StdMutex<HashMap<String, u64>>>,
    pub Arc<Mutex<ContainerPool>>,
    pub SharedActiveContainerRequests,
    pub Arc<StdMutex<HashMap<String, u64>>>,
    pub SharedProfileExecutionStates,
);

fn remove_unsupported_classify_assignment(assignments: &mut Assignments, profiles: &ProfileStore) {
    if assignments
        .get("language.classify")
        .and_then(|id| profiles.get(id))
        .is_none_or(|profile| !profile.supports_use_case("language.classify"))
    {
        assignments.0.remove("language.classify");
    }
}

impl SharedState {
    pub async fn load(config: Config) -> anyhow::Result<Self> {
        let permissions = PermissionStore::load()?;
        let mut assignments = Assignments::load()?;
        let profiles = ProfileStore::load()?;
        remove_unsupported_classify_assignment(&mut assignments, &profiles);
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
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(StdMutex::new(HashMap::new())),
        ))
    }

    pub fn cancel_active_requests(
        &self,
        session_id: &str,
        cancellation: &SessionCancellation,
    ) -> Vec<ContainerHandle> {
        let active = self.3.lock().expect("active request mutex poisoned");
        cancellation.cancel_active();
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

    pub fn advance_profile_epoch(&self, state: &mut Inner, profile_id: &str) {
        let epoch = state
            .profile_epochs
            .entry(profile_id.to_owned())
            .or_default();
        *epoch = epoch.saturating_add(1);
        self.4
            .lock()
            .expect("profile epoch mutex poisoned")
            .insert(profile_id.to_string(), *epoch);
    }

    pub fn current_profile_epoch(&self, profile_id: &str) -> u64 {
        self.4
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
        self.3
            .lock()
            .expect("active request mutex poisoned")
            .entry(session_id.to_string())
            .or_default()
            .push((profile_id.to_string(), handle, registration));
        registration
    }

    pub fn end_container_request(&self, session_id: &str, registration: u64) {
        let mut active = self.3.lock().expect("active request mutex poisoned");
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
        self.3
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
        let active = self.3.lock().expect("active request mutex poisoned");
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
        let mut states = self.5.lock().expect("execution state mutex poisoned");
        let state = states.entry(profile_id.to_string()).or_default();
        state.pending_interactive = state.pending_interactive.saturating_add(1);
        for background in &state.active_background {
            background.preempted.store(true, Ordering::SeqCst);
            background.handle.terminate();
        }
    }

    pub fn activate_interactive_execution(&self, profile_id: &str) {
        let mut states = self.5.lock().expect("execution state mutex poisoned");
        let state = states.entry(profile_id.to_string()).or_default();
        state.pending_interactive = state.pending_interactive.saturating_sub(1);
        state.active_interactive = state.active_interactive.saturating_add(1);
    }

    pub fn cancel_pending_interactive_execution(&self, profile_id: &str) {
        let mut states = self.5.lock().expect("execution state mutex poisoned");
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
        let mut states = self.5.lock().expect("execution state mutex poisoned");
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
        self.5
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
        let mut states = self.5.lock().expect("execution state mutex poisoned");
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
        let mut states = self.5.lock().expect("execution state mutex poisoned");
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
    fn epoch_exhaustion_permanently_cancels_requests() {
        let session = SessionCancellation {
            epoch: AtomicU64::new(u64::MAX - 1),
            ..Default::default()
        };
        let before = session.epoch();
        session.cancel_active();
        session.cancel_active();
        assert_eq!(session.epoch(), u64::MAX);
        assert!(session.is_cancelled(before));
        assert!(session.is_cancelled(session.epoch()));
    }

    #[test]
    fn registration_allocator_stops_before_reusing_an_id() {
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
