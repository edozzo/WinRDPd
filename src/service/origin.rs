//! Checks where a client comes from, because the network process may lie about it.

use std::net::SocketAddrV4;

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR, WIN32_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
};
use windows::Win32::Networking::WinSock::AF_INET;
use windows::core::Result;

/// The table may grow between two calls.
const TRIES: usize = 5;

/// Whether Windows knows a connection from this address to the port of this process.
pub fn is_connected(client: SocketAddrV4, process: u32, port: u16) -> Result<bool> {
    // The ports are in network byte order, in the lower half of the field.
    let port_of = |field: u32| u16::from_be(field as u16);
    Ok(connections()?.iter().any(|row| {
        row.dwOwningPid == process
            && port_of(row.dwLocalPort) == port
            && port_of(row.dwRemotePort) == client.port()
            && row.dwRemoteAddr.to_ne_bytes() == client.ip().octets()
    }))
}

fn connections() -> Result<Vec<MIB_TCPROW_OWNER_PID>> {
    let mut size = 0_u32;
    let mut buffer: Vec<u32> = Vec::new();
    for _ in 0..TRIES {
        // SAFETY: the buffer is writable for the given number of bytes and aligned for the table,
        // which consists of u32.
        let result = unsafe {
            GetExtendedTcpTable(
                (size > 0).then_some(buffer.as_mut_ptr().cast()),
                &mut size,
                false,
                AF_INET.0.into(),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        match WIN32_ERROR(result) {
            NO_ERROR => {
                const FIELDS: usize = size_of::<MIB_TCPROW_OWNER_PID>() / size_of::<u32>();
                let Some((count, rows)) = buffer.split_first() else {
                    return Ok(Vec::new());
                };
                let rows = rows.as_chunks::<FIELDS>().0.iter().take(*count as usize);
                return Ok(rows
                    .map(|row| MIB_TCPROW_OWNER_PID {
                        dwState: row[0],
                        dwLocalAddr: row[1],
                        dwLocalPort: row[2],
                        dwRemoteAddr: row[3],
                        dwRemotePort: row[4],
                        dwOwningPid: row[5],
                    })
                    .collect());
            }
            ERROR_INSUFFICIENT_BUFFER => {
                buffer = vec![0; (size as usize).div_ceil(size_of::<u32>())];
                size = size_of_val(buffer.as_slice()) as u32;
            }
            error => return Err(error.into()),
        }
    }
    Err(ERROR_INSUFFICIENT_BUFFER.into())
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};

    use super::*;

    #[test]
    fn only_real_connections_are_found() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_accepted, SocketAddr::V4(peer)) = listener.accept().unwrap() else {
            panic!("another protocol");
        };
        let own = std::process::id();
        assert!(is_connected(peer, own, port).unwrap());
        assert!(!is_connected(peer, own + 1, port).unwrap());
        assert!(!is_connected(peer, own, port ^ 1).unwrap());
        let foreign = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), peer.port());
        assert!(!is_connected(foreign, own, port).unwrap());
        drop(client);
    }
}
