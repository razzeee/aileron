/// Varlink service entry point for the daemon.
use anyhow::Result;
use std::io::{BufRead, BufReader};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::sync::Arc;
use varlink::ConnectionHandler;

tokio::task_local! { static PEER: Arc<OwnedFd>; }

pub(crate) fn connection_peer() -> Option<Arc<OwnedFd>> {
    PEER.try_with(Arc::clone).ok()
}

pub(crate) fn peer_disconnected(peer: &Arc<OwnedFd>) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    // HUP distinguishes a full disconnect from shutdown(SHUT_WR): clients
    // may finish writing their frame and still wait for its reply.
    let mut fds = [PollFd::new(peer, PollFlags::empty())];
    poll(&mut fds, Some(&Timespec::default())).is_ok()
        && fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR)
}
use tracing::info;

use crate::handlers::{InferenceHandler, ModelsHandler, PermissionsHandler, SessionsHandler};
use crate::state::SharedState;

pub async fn run(state: SharedState) -> Result<()> {
    let addr = aileron_ipc::varlink_address();
    info!("listening on {}", addr);

    // Spawn idle container eviction every 60 s.
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(60));
            loop {
                interval.tick().await;
                let mut containers = state.2.lock().await;
                containers.evict_idle();
            }
        });
    }

    let state_for_thread = state.clone();
    let rt = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || run_varlink_service(state_for_thread, rt, &addr)).await??;

    Ok(())
}

fn run_varlink_service(state: SharedState, rt: tokio::runtime::Handle, addr: &str) -> Result<()> {
    use aileron_varlink::aileron_Inference;
    use aileron_varlink::aileron_Models;
    use aileron_varlink::aileron_Permissions;
    use aileron_varlink::aileron_Sessions;

    let service = varlink::VarlinkService::new(
        "aileron",
        "Aileron local AI daemon",
        env!("CARGO_PKG_VERSION"),
        "https://github.com/aileron-project/aileron",
        vec![
            Box::new(aileron_Inference::new(Box::new(InferenceHandler::new(
                state.clone(),
                rt.clone(),
            )))),
            Box::new(aileron_Models::new(Box::new(ModelsHandler::new(
                state.clone(),
                rt.clone(),
            )))),
            Box::new(aileron_Permissions::new(Box::new(PermissionsHandler::new(
                state.clone(),
                rt.clone(),
            )))),
            Box::new(aileron_Sessions::new(Box::new(SessionsHandler::new(
                state.clone(),
                rt.clone(),
            )))),
        ],
    );

    // The generated call only exposes a writer. Retain the accepted peer for
    // numbered handlers so disconnect is observable before their first reply.
    let listener = varlink::Listener::new(addr)?;
    listener.set_nonblocking(false)?;
    let service = Arc::new(service);
    let slots = Arc::new(tokio::sync::Semaphore::new(
        varlink::ListenConfig::default().max_worker_threads,
    ));
    loop {
        let slot = rt.block_on(slots.clone().acquire_owned())?;
        let mut stream = listener.accept(0)?;
        let service = service.clone();
        rt.spawn_blocking(move || {
            let _slot = slot;
            let result = (|| -> Result<()> {
                // SAFETY: stream owns its descriptor throughout this borrow.
                let fd =
                    unsafe { BorrowedFd::borrow_raw(stream.as_raw_fd()) }.try_clone_to_owned()?;
                let (reader, mut writer) = stream.split()?;
                let mut reader = BufReader::new(reader);
                PEER.sync_scope(Arc::new(fd), || -> Result<()> {
                    let mut iface = None;
                    while !reader.fill_buf()?.is_empty() {
                        (_, iface) = service.handle(&mut reader, &mut writer, iface)?;
                    }
                    Ok(())
                })
            })();
            if let Err(error) = result {
                tracing::debug!(%error, "Varlink connection ended");
            }
        });
    }
}
