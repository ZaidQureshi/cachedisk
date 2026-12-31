//! Which process owns the other end of a loopback connection. The Microsoft initiator's connections
//! belong to the process of its service, MSiSCSI, or to System (PID 4) when its driver opens them.
//! Accepting only those keeps other local programs out even if they learn the CHAP secret.

use std::io;

pub use imp::{remote_owner_pid, service_pid};

/// Whether a connection of process `pid` may proceed: only for one of `pids`, or the process that runs one
/// of `services`. Either result says why.
pub fn check_owner(pid: u32, pids: &[u32], services: &[String]) -> Result<String, String> {
    check_owner_with(pid, pids, services, service_pid)
}

fn check_owner_with(
    pid: u32,
    pids: &[u32],
    services: &[String],
    lookup: impl Fn(&str) -> io::Result<u32>,
) -> Result<String, String> {
    if pids.contains(&pid) {
        return Ok(format!("process {pid} is allowed"));
    }
    let mut others = Vec::new();
    for service in services {
        others.push(match lookup(service) {
            Ok(p) if p == pid => return Ok(format!("process {pid} runs the {service} service")),
            Ok(p) => format!("{service} runs as process {p}"),
            Err(e) => format!("{service}: {e}"),
        });
    }
    let mut why = format!("it belongs to process {pid}, which is not one of {pids:?}");
    if !others.is_empty() {
        why += &format!(" and runs none of the allowed services ({})", others.join("; "));
    }
    Err(why)
}

#[cfg(not(windows))]
mod imp {
    use std::io;
    use std::net::TcpStream;

    pub fn remote_owner_pid(_: &TcpStream) -> io::Result<u32> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "connection owners can only be checked on Windows"))
    }

    pub fn service_pid(_: &str) -> io::Result<u32> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "services exist only on Windows"))
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::io;
    use std::net::{SocketAddr, SocketAddrV4, TcpStream};
    use std::ptr::null;

    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_ALL: u32 = 5;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const SC_MANAGER_CONNECT: u32 = 0x1;
    const SERVICE_QUERY_STATUS: u32 = 0x4;
    const SC_STATUS_PROCESS_INFO: u32 = 0;

    /// SERVICE_STATUS_PROCESS.
    #[repr(C)]
    #[derive(Default)]
    struct ServiceStatusProcess {
        service_type: u32,
        current_state: u32,
        controls_accepted: u32,
        win32_exit_code: u32,
        service_exit_code: u32,
        check_point: u32,
        wait_hint: u32,
        process_id: u32,
        service_flags: u32,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenSCManagerW(machine: *const u16, database: *const u16, access: u32) -> *mut c_void;
        fn OpenServiceW(manager: *mut c_void, name: *const u16, access: u32) -> *mut c_void;
        fn QueryServiceStatusEx(service: *mut c_void, level: u32, buf: *mut u8, size: u32, needed: *mut u32) -> i32;
        fn CloseServiceHandle(handle: *mut c_void) -> i32;
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            table: *mut c_void,
            size: *mut u32,
            order: i32,
            af: u32,
            class: u32,
            reserved: u32,
        ) -> u32;
    }

    struct ServiceHandle(*mut c_void);

    impl ServiceHandle {
        fn new(handle: *mut c_void) -> io::Result<ServiceHandle> {
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(ServiceHandle(handle))
        }
    }

    impl Drop for ServiceHandle {
        fn drop(&mut self) {
            // SAFETY: an open handle of our own.
            unsafe { CloseServiceHandle(self.0) };
        }
    }

    /// The process of a running service.
    pub fn service_pid(name: &str) -> io::Result<u32> {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let mut status = ServiceStatusProcess::default();
        let (buf, size) = ((&mut status as *mut ServiceStatusProcess).cast(), size_of::<ServiceStatusProcess>() as u32);
        // SAFETY: the name ends in a NUL, `buf` is valid for `size` bytes, and the handles are open.
        unsafe {
            let manager = ServiceHandle::new(OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT))?;
            let service = ServiceHandle::new(OpenServiceW(manager.0, name.as_ptr(), SERVICE_QUERY_STATUS))?;
            if QueryServiceStatusEx(service.0, SC_STATUS_PROCESS_INFO, buf, size, &mut 0) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        match status.process_id {
            0 => Err(io::Error::new(io::ErrorKind::NotFound, "the service is not running")),
            pid => Ok(pid),
        }
    }

    /// The process at the remote end of an accepted IPv4 loopback connection.
    pub fn remote_owner_pid(stream: &TcpStream) -> io::Result<u32> {
        let (SocketAddr::V4(local), SocketAddr::V4(peer)) = (stream.local_addr()?, stream.peer_addr()?) else {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "only IPv4 connections can be checked"));
        };
        let mut table = Vec::new();
        let mut size = 0u32;
        // The table may grow between two calls.
        for _ in 0..8 {
            table.resize(size as usize + 4096, 0);
            size = table.len() as u32;
            // SAFETY: `table` is valid for `size` bytes.
            let r = unsafe {
                GetExtendedTcpTable(table.as_mut_ptr().cast(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0)
            };
            match r {
                0 => {
                    table.truncate(size as usize);
                    return owner(&table, peer, local).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "the connection is not in the TCP table")
                    });
                }
                ERROR_INSUFFICIENT_BUFFER => {}
                e => return Err(io::Error::from_raw_os_error(e as i32)),
            }
        }
        Err(io::Error::other("the TCP table kept growing"))
    }

    /// Looks up the end `near` of a connection to `far` in a MIB_TCPTABLE_OWNER_PID: a count, then rows of
    /// u32: state, local address and port, remote address and port, owner PID. Addresses are in network
    /// order, and so are ports, in the first two bytes.
    fn owner(table: &[u8], near: SocketAddrV4, far: SocketAddrV4) -> Option<u32> {
        let (count, rows) = table.split_at_checked(4)?;
        let count = u32::from_le_bytes(count.try_into().unwrap()) as usize;
        let is = |end: &[u8], a: SocketAddrV4| end[..4] == a.ip().octets() && end[4..6] == a.port().to_be_bytes();
        let row = rows.chunks_exact(24).take(count).find(|r| is(&r[4..], near) && is(&r[12..], far))?;
        Some(u32::from_le_bytes(row[20..].try_into().unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_are_checked_against_pids_and_services() {
        let services = vec!["MSiSCSI".to_string()];
        let lookup = |s: &str| if s == "MSiSCSI" { Ok(2804) } else { Err(io::Error::other("no such service")) };
        assert!(check_owner_with(4, &[4], &services, lookup).is_ok());
        let ok = check_owner_with(2804, &[4], &services, lookup).unwrap();
        assert!(ok.contains("MSiSCSI"), "{ok}");
        let err = check_owner_with(999, &[4], &services, lookup).unwrap_err();
        assert!(err.contains("process 999") && err.contains("MSiSCSI runs as process 2804"), "{err}");
        let stopped = |_: &str| Err(io::Error::new(io::ErrorKind::NotFound, "the service is not running"));
        let err = check_owner_with(2804, &[4], &services, stopped).unwrap_err();
        assert!(err.contains("not running"), "{err}");
        assert!(check_owner_with(2804, &[4], &[], lookup).is_err());
    }
}
