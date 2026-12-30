//! Who is at the other end of a connection to the local endpoint.
//!
//! Every account on the computer can reach `127.0.0.1`, but the bell only
//! serves the user whose desktop it is on. The system's TCP table says who
//! owns the client's socket, so agents need no password or extra setup.

use std::net::{Ipv4Addr, SocketAddr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peer {
    /// The user running the bell (or root, which can do anything anyway).
    SameUser,
    OtherUser,
    /// The client has closed the connection.
    Gone,
    /// The system wouldn't say. Never the case for a connection that is
    /// merely missing from the table.
    Unknown,
}

/// Look up the client at `client`, connected to our `port` on 127.0.0.1.
pub fn look_up(client: Option<SocketAddr>, port: u16) -> Peer {
    match client {
        Some(SocketAddr::V4(a)) if *a.ip() == Ipv4Addr::LOCALHOST => owner(a.port(), port),
        // We only listen on 127.0.0.1; no address means it's already closed.
        _ => Peer::Gone,
    }
}

#[cfg(target_os = "linux")]
fn owner(client_port: u16, port: u16) -> Peer {
    use std::os::unix::fs::MetadataExt;
    let (Ok(table), Ok(me)) = (
        std::fs::read_to_string("/proc/net/tcp"),
        std::fs::metadata("/proc/self"),
    ) else {
        return Peer::Unknown;
    };
    match owner_in(&table, client_port, port) {
        None => Peer::Gone,
        Some(uid) if uid == me.uid() || uid == 0 => Peer::SameUser,
        Some(_) => Peer::OtherUser,
    }
}

/// The user id of an established connection in `/proc/net/tcp`. Closed
/// sockets are listed as root's, so only that state counts.
#[cfg(target_os = "linux")]
fn owner_in(table: &str, client_port: u16, port: u16) -> Option<u32> {
    const ESTABLISHED: &str = "01";
    let ip = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
    let local = format!("{ip:08X}:{client_port:04X}");
    let remote = format!("{ip:08X}:{port:04X}");
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (f.len() > 7 && f[1] == local && f[2] == remote && f[3] == ESTABLISHED)
            .then(|| f[7].parse().ok())
            .flatten()
    })
}

#[cfg(target_os = "macos")]
fn owner(client_port: u16, port: u16) -> Peer {
    let Some(table) = pcb_list() else {
        return Peer::Unknown;
    };
    // SAFETY: no arguments, can't fail.
    let me = unsafe { libc::geteuid() };
    match owner_in(&table, client_port, port) {
        None => Peer::Gone,
        Some(uid) if uid == me || uid == 0 => Peer::SameUser,
        Some(_) => Peer::OtherUser,
    }
}

/// The kernel's TCP connections, as `netstat` reads them.
#[cfg(target_os = "macos")]
fn pcb_list() -> Option<Vec<u8>> {
    let name = c"net.inet.tcp.pcblist_n";
    for _ in 0..5 {
        let mut len = 0usize;
        // SAFETY: a null buffer asks for the size needed.
        let r = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return None;
        }
        len += len / 4 + 4096;
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` has `len` writable bytes.
        let r = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r == 0 {
            buf.truncate(len);
            return Some(buf);
        }
        // The table outgrew the buffer; ask again.
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOMEM) {
            return None;
        }
    }
    None
}

/// The table is a header, then for each connection a run of records that
/// start with their length and kind and are padded to 8 bytes. The offsets
/// are those of `xinpcb_n` (in_pcb.h) and `xsocket_n` (socketvar.h) in xnu,
/// both packed to 4 bytes.
#[cfg(any(target_os = "macos", test))]
fn owner_in_pcb_list(table: &[u8], client_port: u16, port: u16) -> Option<u32> {
    const XSO_SOCKET: u32 = 0x1;
    const XSO_INPCB: u32 = 0x10;
    const SS_ISCONNECTED: u16 = 0x2;
    const SS_CANTSENDMORE: u16 = 0x10;
    let ip = Ipv4Addr::LOCALHOST.octets();
    let u32_at = |r: &[u8], i: usize| {
        r.get(i..i + 4)
            .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
    };
    let mut at = u32_at(table, 0)? as usize;
    let mut matches = false;
    while let Some(len) = table.get(at..).and_then(|r| u32_at(r, 0)) {
        let len = len as usize;
        let Some(record) = table.get(at..at + len).filter(|_| len >= 8) else {
            break;
        };
        match u32_at(record, 4)? {
            XSO_INPCB => {
                matches = record.get(16..18) == Some(&port.to_be_bytes()[..])
                    && record.get(18..20) == Some(&client_port.to_be_bytes()[..])
                    && record.get(60..64) == Some(&ip[..])
                    && record.get(76..80) == Some(&ip[..]);
            }
            XSO_SOCKET if matches => {
                let state = u16::from_ne_bytes(record.get(26..28)?.try_into().unwrap());
                if state & SS_ISCONNECTED != 0 && state & SS_CANTSENDMORE == 0 {
                    return u32_at(record, 64);
                }
            }
            _ => {}
        }
        at += len.next_multiple_of(8);
    }
    None
}

#[cfg(target_os = "macos")]
use owner_in_pcb_list as owner_in;

#[cfg(windows)]
fn owner(client_port: u16, port: u16) -> Peer {
    match win::connection_pid(client_port, port) {
        Err(()) => Peer::Unknown,
        Ok(None) => Peer::Gone,
        Ok(Some(pid)) if win::same_user(pid) => Peer::SameUser,
        Ok(Some(_)) => Peer::OtherUser,
    }
}

#[cfg(windows)]
mod win {
    use std::net::Ipv4Addr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, NO_ERROR,
    };
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCPROW_OWNER_PID,
        TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const AF_INET: u32 = 2;

    /// The process that owns the client's end of the connection.
    pub fn connection_pid(client_port: u16, port: u16) -> Result<Option<u32>, ()> {
        let ip = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
        let table = table()?;
        // The layout is a row count followed by the rows, all u32 fields.
        let count = table[0] as usize;
        const FIELDS: usize = size_of::<MIB_TCPROW_OWNER_PID>() / size_of::<u32>();
        Ok(table[1..]
            .as_chunks::<FIELDS>()
            .0
            .iter()
            .take(count)
            // SAFETY: each chunk is exactly one row, which is plain u32s.
            .map(|c| unsafe { *c.as_ptr().cast::<MIB_TCPROW_OWNER_PID>() })
            .find(|r| {
                r.dwState == MIB_TCP_STATE_ESTAB as u32
                    && r.dwLocalAddr == ip
                    && r.dwRemoteAddr == ip
                    && u16::from_be(r.dwLocalPort as u16) == client_port
                    && u16::from_be(r.dwRemotePort as u16) == port
            })
            .map(|r| r.dwOwningPid))
    }

    fn table() -> Result<Vec<u32>, ()> {
        let mut buf = vec![0u32; 4096];
        for _ in 0..5 {
            let mut bytes = (buf.len() * size_of::<u32>()) as u32;
            // SAFETY: `buf` has `bytes` writable bytes.
            let r = unsafe {
                GetExtendedTcpTable(
                    buf.as_mut_ptr().cast(),
                    &mut bytes,
                    0,
                    AF_INET,
                    TCP_TABLE_OWNER_PID_CONNECTIONS,
                    0,
                )
            };
            match r {
                NO_ERROR => return Ok(buf),
                // The table can grow between two calls.
                ERROR_INSUFFICIENT_BUFFER => buf.resize(bytes as usize / 4 + 1024, 0),
                _ => return Err(()),
            }
        }
        Err(())
    }

    /// Other accounts are signed in to sessions of their own. The user can
    /// also have processes outside this session (e.g. over SSH), which only
    /// the account tells apart.
    pub fn same_user(pid: u32) -> bool {
        // SAFETY: no arguments, can't fail.
        let me = unsafe { GetCurrentProcessId() };
        let same_session = session(pid).is_some_and(|s| Some(s) == session(me));
        same_session || same_account(pid, me)
    }

    fn session(pid: u32) -> Option<u32> {
        let mut id = 0;
        // SAFETY: plain Win32 call.
        (unsafe { ProcessIdToSessionId(pid, &mut id) } != 0).then_some(id)
    }

    fn same_account(a: u32, b: u32) -> bool {
        let (Some(a), Some(b)) = (token_user(a), token_user(b)) else {
            return false;
        };
        // SAFETY: both buffers hold a TOKEN_USER whose SID is in the same buffer.
        unsafe {
            EqualSid(
                (*a.as_ptr().cast::<TOKEN_USER>()).User.Sid,
                (*b.as_ptr().cast::<TOKEN_USER>()).User.Sid,
            ) != 0
        }
    }

    /// A `TOKEN_USER` and the SID it points to.
    fn token_user(pid: u32) -> Option<Vec<u64>> {
        struct Handle(HANDLE);
        impl Drop for Handle {
            fn drop(&mut self) {
                // SAFETY: we own the handle.
                unsafe { CloseHandle(self.0) };
            }
        }
        // SAFETY: plain Win32 calls; `buf` has the size we pass.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            let process = Handle(process);
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(process.0, TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let token = Handle(token);
            let mut buf = vec![0u64; 32]; // a SID is at most 68 bytes
            let mut len = 0;
            let ok = GetTokenInformation(
                token.0,
                TokenUser,
                buf.as_mut_ptr().cast(),
                (buf.len() * size_of::<u64>()) as u32,
                &mut len,
            );
            (ok != 0).then_some(buf)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn accounts_are_compared() {
            let me = std::process::id();
            assert!(same_account(me, me));
            assert!(session(me).is_some());
            // The System process: session 0, and not ours to open.
            assert!(!same_account(4, me));
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn owner(_client_port: u16, _port: u16) -> Peer {
    Peer::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn recognises_our_own_connection_until_it_closes() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (_accepted, addr) = server.accept().unwrap();
        assert_eq!(look_up(Some(addr), port), Peer::SameUser);
        // Not a connection to this port.
        assert_eq!(look_up(Some(addr), port ^ 1), Peer::Gone);
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while look_up(Some(addr), port) != Peer::Gone {
            assert!(Instant::now() < deadline, "still listed after closing");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_the_owner_from_proc() {
        let ip = format!("{:08X}", u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets()));
        let row = |state: &str, uid: u32| {
            format!(
                "header\n   1: {ip}:C350 {ip}:B8D9 {state} 00000000:00000000 00:00000000 00000000 {uid} 0 123 1\n"
            )
        };
        assert_eq!(owner_in(&row("01", 1001), 50000, 47321), Some(1001));
        assert_eq!(owner_in(&row("05", 0), 50000, 47321), None);
        assert_eq!(owner_in(&row("01", 1001), 50001, 47321), None);
        assert_eq!(owner_in("header\n", 50000, 47321), None);
    }

    #[test]
    fn reads_the_owner_from_a_pcb_list() {
        let record = |len: usize, kind: u32, fields: &[(usize, &[u8])]| {
            let mut r = vec![0u8; len.next_multiple_of(8)];
            r[..4].copy_from_slice(&(len as u32).to_ne_bytes());
            r[4..8].copy_from_slice(&kind.to_ne_bytes());
            for (at, bytes) in fields {
                r[*at..at + bytes.len()].copy_from_slice(bytes);
            }
            r
        };
        let connection = |from: u16, to: u16, state: u16, uid: u32| {
            let pcb = record(
                104,
                0x10,
                &[
                    (16, &to.to_be_bytes()),
                    (18, &from.to_be_bytes()),
                    (60, &[127, 0, 0, 1]),
                    (76, &[127, 0, 0, 1]),
                ],
            );
            let socket = record(
                100,
                0x1,
                &[(26, &state.to_ne_bytes()), (64, &uid.to_ne_bytes())],
            );
            [pcb, socket, record(36, 0x2, &[])].concat()
        };
        let table = [
            record(24, 0, &[]),
            connection(47321, 50000, 0x2, 7), // our own end
            connection(50000, 47321, 0x2, 501),
            connection(50001, 47321, 0x30, 502), // closing
        ]
        .concat();
        assert_eq!(owner_in_pcb_list(&table, 50000, 47321), Some(501));
        assert_eq!(owner_in_pcb_list(&table, 50001, 47321), None);
        assert_eq!(owner_in_pcb_list(&table, 50002, 47321), None);
        assert_eq!(owner_in_pcb_list(&table[..60], 50000, 47321), None);
        assert_eq!(owner_in_pcb_list(&[], 50000, 47321), None);
    }
}
