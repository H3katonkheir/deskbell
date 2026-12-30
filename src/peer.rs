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

/// Whether the client can still get an answer. It may have finished sending
/// (closed only its half of the connection) and be waiting for it.
pub fn is_connected(client: Option<SocketAddr>, port: u16) -> bool {
    // Windows lists that state and a closed socket alike. Closing is by far
    // the more likely, so there it counts as gone.
    #[cfg(windows)]
    if let Some(a) = client
        && matches!(win::connection(a.port(), port), Ok(Some(c)) if c.finished_sending)
    {
        return false;
    }
    look_up(client, port) != Peer::Gone
}

#[cfg(target_os = "linux")]
fn owner(client_port: u16, port: u16) -> Peer {
    use std::os::unix::fs::MetadataExt;
    let (Ok(mut table), Ok(me)) = (
        std::fs::read_to_string("/proc/net/tcp"),
        std::fs::metadata("/proc/self"),
    ) else {
        return Peer::Unknown;
    };
    // Clients can also reach 127.0.0.1 from an IPv6 socket. There is no such
    // table when IPv6 is off.
    table += &std::fs::read_to_string("/proc/net/tcp6").unwrap_or_default();
    match owner_in(&table, client_port, port) {
        None => Peer::Gone,
        Some(uid) if uid == me.uid() || uid == 0 => Peer::SameUser,
        Some(_) => Peer::OtherUser,
    }
}

/// The user id of a connection in `/proc/net/tcp` and `tcp6`. Sockets no process has
/// open any more can be listed as root's, but have no inode.
#[cfg(target_os = "linux")]
fn owner_in(table: &str, client_port: u16, port: u16) -> Option<u32> {
    // Established, or the client has finished sending (FIN_WAIT1 and 2).
    const OPEN: [&str; 3] = ["01", "04", "05"];
    let ip = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
    // The same address in IPv6 is ::ffff:127.0.0.1, listed as four words.
    let mapped = u32::from_ne_bytes([0, 0, 0xff, 0xff]);
    let ends = ["".to_string(), format!("{:016X}{mapped:08X}", 0)].map(|prefix| {
        let end = |port: u16| format!("{prefix}{ip:08X}:{port:04X}");
        [end(client_port), end(port)]
    });
    table.lines().find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (f.len() > 9 && ends.iter().any(|e| f[1..3] == *e) && OPEN.contains(&f[3]) && f[9] != "0")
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
    const SS_NOFDREF: u16 = 0x1; // no process has it open any more
    const SS_ISCONNECTED: u16 = 0x2;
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
                if state & SS_ISCONNECTED != 0 && state & SS_NOFDREF == 0 {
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
    match win::connection(client_port, port) {
        Err(()) => Peer::Unknown,
        Ok(None) => Peer::Gone,
        Ok(Some(c)) if win::same_user(c.pid) => Peer::SameUser,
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
        GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCP_STATE_FIN_WAIT1, MIB_TCP_STATE_FIN_WAIT2,
        MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_PROCESS_INFOW, WTSEnumerateProcessesW, WTSFreeMemory,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const AF_INET: u32 = 2;

    /// The client's end of a connection.
    pub struct Connection {
        pub pid: u32,
        pub finished_sending: bool,
    }

    pub fn connection(client_port: u16, port: u16) -> Result<Option<Connection>, ()> {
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
                [
                    MIB_TCP_STATE_ESTAB,
                    MIB_TCP_STATE_FIN_WAIT1,
                    MIB_TCP_STATE_FIN_WAIT2,
                ]
                .contains(&(r.dwState as i32))
                    && r.dwLocalAddr == ip
                    && r.dwRemoteAddr == ip
                    && u16::from_be(r.dwLocalPort as u16) == client_port
                    && u16::from_be(r.dwRemotePort as u16) == port
            })
            .map(|r| Connection {
                pid: r.dwOwningPid,
                finished_sending: r.dwState != MIB_TCP_STATE_ESTAB as u32,
            }))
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

    pub fn same_user(pid: u32) -> bool {
        // SAFETY: no arguments, can't fail.
        let Some(me) = token_user(unsafe { GetCurrentProcessId() }) else {
            return false;
        };
        let me = sid(&me);
        match token_user(pid) {
            // SAFETY: both are valid SIDs in live buffers.
            Some(other) => unsafe { EqualSid(sid(&other), me) != 0 },
            // The user's own elevated programs don't let us look; the
            // system's process list still names their account.
            None => listed_as(pid, me),
        }
    }

    /// The SID in a `token_user` buffer, valid as long as the buffer.
    fn sid(token_user: &[u64]) -> PSID {
        // SAFETY: the buffer holds a TOKEN_USER and is aligned for it.
        unsafe { (*token_user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    /// Whether the system's process list says `pid` belongs to `user`. For
    /// processes of other accounts it may not give one.
    fn listed_as(pid: u32, user: PSID) -> bool {
        let mut list: *mut WTS_PROCESS_INFOW = std::ptr::null_mut();
        let mut count = 0;
        // SAFETY: on success `list` points to `count` entries until it's
        // freed, and each SID in them is null or valid.
        unsafe {
            if WTSEnumerateProcessesW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut list, &mut count) == 0 {
                return false;
            }
            let found = std::slice::from_raw_parts(list, count as usize)
                .iter()
                .any(|p| {
                    p.ProcessId == pid && !p.pUserSid.is_null() && EqualSid(p.pUserSid, user) != 0
                });
            WTSFreeMemory(list.cast());
            found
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
            assert!(same_user(me));
            let user = token_user(me).unwrap();
            assert!(listed_as(me, sid(&user)));
            // The System process.
            assert!(!same_user(4));
            assert!(!listed_as(4, sid(&user)));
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
        assert!(is_connected(Some(addr), port));
        // Finished sending, but still able to get an answer.
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(look_up(Some(addr), port), Peer::SameUser);
        assert_eq!(is_connected(Some(addr), port), !cfg!(windows));
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while is_connected(Some(addr), port) {
            assert!(Instant::now() < deadline, "still listed after closing");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn recognises_a_connection_from_an_ipv6_socket() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let Ok(client) = TcpStream::connect(format!("[::ffff:127.0.0.1]:{port}")) else {
            return; // no IPv6 on this computer
        };
        let (_accepted, addr) = server.accept().unwrap();
        assert_eq!(look_up(Some(addr), port), Peer::SameUser);
        drop(client);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_the_owner_from_proc() {
        let ip = format!("{:08X}", u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets()));
        let row = |state: &str, uid: u32, inode: u32| {
            format!(
                "header\n   1: {ip}:C350 {ip}:B8D9 {state} 00000000:00000000 00:00000000 00000000 {uid} 0 {inode} 1\n"
            )
        };
        assert_eq!(owner_in(&row("01", 1001, 123), 50000, 47321), Some(1001));
        assert_eq!(owner_in(&row("05", 1001, 123), 50000, 47321), Some(1001));
        assert_eq!(owner_in(&row("05", 0, 0), 50000, 47321), None);
        assert_eq!(owner_in(&row("01", 1001, 123), 50001, 47321), None);
        assert_eq!(owner_in("header\n", 50000, 47321), None);
        // From /proc/net/tcp6 on x86 and ARM.
        #[cfg(target_endian = "little")]
        assert_eq!(
            owner_in(
                "  0: 0000000000000000FFFF00000100007F:C350 0000000000000000FFFF00000100007F:B8D9 \
                 01 00000000:00000000 00:00000000 00000000 1001 0 123 1",
                50000,
                47321
            ),
            Some(1001)
        );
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
            connection(50001, 47321, 0x39, 501), // closed
            connection(50003, 47321, 0x12, 501), // finished sending
        ]
        .concat();
        assert_eq!(owner_in_pcb_list(&table, 50000, 47321), Some(501));
        assert_eq!(owner_in_pcb_list(&table, 50001, 47321), None);
        assert_eq!(owner_in_pcb_list(&table, 50003, 47321), Some(501));
        assert_eq!(owner_in_pcb_list(&table, 50002, 47321), None);
        assert_eq!(owner_in_pcb_list(&table[..60], 50000, 47321), None);
        assert_eq!(owner_in_pcb_list(&[], 50000, 47321), None);
    }
}
