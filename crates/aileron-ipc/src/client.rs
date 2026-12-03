use anyhow::Result;
use socket2::{Domain, SockAddr, Socket, Type};
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use varlink::Connection;

use crate::varlink_address;

/// Open a Varlink connection to the aileron daemon.
/// Returns an `Arc<RwLock<Connection>>` as required by the generated `VarlinkClient::new`.
pub fn connect() -> Result<Arc<RwLock<Connection>>> {
    let addr = varlink_address();
    let conn = Connection::with_address(&addr)?;
    Ok(conn)
}

/// Bound connection and I/O waits when probing a potentially stalled daemon.
pub fn connect_with_timeout(timeout: Duration) -> Result<Arc<RwLock<Connection>>> {
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.connect_timeout(&SockAddr::unix(crate::socket_path())?, timeout)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;
    let stream = UnixStream::from(socket);
    let mut conn = Connection::default();
    conn.reader = Some(BufReader::new(Box::new(stream.try_clone()?)));
    conn.writer = Some(Box::new(stream));
    Ok(Arc::new(RwLock::new(conn)))
}
