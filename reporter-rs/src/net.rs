//! Conecta un socket TCP sin bloquear, como lo hace libuv (`net.connect`): con un
//! tope corto, así un puerto cerrado no espera los ~2 s de reintentos de SYN de
//! `connect()` bloqueante y el reporter reintenta cada ~5 s igual que el JS.

use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::windows::io::FromRawSocket;
use std::os::windows::io::RawSocket;
use std::time::Duration;

use windows_sys::Win32::Networking::WinSock::{
    closesocket, connect, getsockopt, ioctlsocket, socket, WSAGetLastError, WSAPoll, AF_INET,
    AF_INET6, FD_CONNECT, FIONBIO, IPPROTO_TCP, POLLOUT, SOCKADDR, SOCK_STREAM, SOL_SOCKET,
    SO_ERROR, WSAPOLLFD, WSAEWOULDBLOCK, WSADATA, WSAStartup,
};

/// Tope del `connect()`. En Windows un puerto cerrado recién informa el rechazo
/// después de ~2 s de reintentar el SYN; con 500 ms el reporter reintenta cada ~5,5 s
/// (el JS, que usa ConnectEx, cada 5 s). Un server de LAN contesta el SYN en ms.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// `WSAStartup` una sola vez (std lo hace perezoso: si tocamos WinSock antes que
/// std, hay que inicializarlo nosotros).
fn wsa_startup() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: WSADATA válido para escritura; WinSock es un proceso global.
        unsafe {
            let mut data: WSADATA = std::mem::zeroed();
            WSAStartup(0x0202, &mut data);
        }
    });
}

/// `connect()` no bloqueante con tope real: Err si el host rechaza, no responde
/// dentro de `timeout` o no se puede crear el socket.
pub fn connect_nonblocking(addr: SocketAddr, timeout: Duration) -> Result<TcpStream, std::io::Error> {
    wsa_startup();
    // SAFETY: ver cada llamada; el socket se cierra en toda ruta de error.
    unsafe {
        let family: i32 = match addr.ip() {
            IpAddr::V4(_) => AF_INET as i32,
            IpAddr::V6(_) => AF_INET6 as i32,
        };
        let (raw, len) = sockaddr_bytes(addr);
        let sock = socket(family, SOCK_STREAM, IPPROTO_TCP);
        if sock == usize::MAX {
            return Err(std::io::Error::last_os_error());
        }
        let close = |err: std::io::Error| {
            closesocket(sock);
            err
        };
        let mut nonblocking: u32 = 1;
        if ioctlsocket(sock, FIONBIO, &mut nonblocking) != 0 {
            return Err(close(std::io::Error::last_os_error()));
        }
        if connect(sock, raw.as_ptr() as *const SOCKADDR, len) != 0 {
            let err = WSAGetLastError();
            if err != WSAEWOULDBLOCK {
                return Err(close(std::io::Error::from_raw_os_error(err)));
            }
            let mut pfd = WSAPOLLFD { fd: sock, events: POLLOUT, revents: 0 };
            let waited = WSAPoll(&mut pfd, 1, timeout.as_millis().min(i32::MAX as u128) as i32);
            if waited != 1 {
                return Err(close(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "el host no respondió",
                )));
            }
            let mut so_error: i32 = 0;
            let mut so_len = std::mem::size_of::<i32>() as i32;
            let got = getsockopt(
                sock,
                SOL_SOCKET,
                SO_ERROR,
                &mut so_error as *mut i32 as *mut u8,
                &mut so_len,
            );
            if got != 0 || so_error != 0 {
                let code = if so_error != 0 { so_error } else { WSAGetLastError() };
                return Err(close(std::io::Error::from_raw_os_error(code)));
            }
            if pfd.revents & FD_CONNECT as i16 == 0 {
                return Err(close(std::io::Error::other("connect sin FD_CONNECT")));
            }
        }
        let mut blocking: u32 = 0;
        if ioctlsocket(sock, FIONBIO, &mut blocking) != 0 {
            return Err(close(std::io::Error::last_os_error()));
        }
        Ok(TcpStream::from_raw_socket(sock as RawSocket))
    }
}

/// `sockaddr_in` / `sockaddr_in6` como bytes (family LE, puerto BE, dirección).
fn sockaddr_bytes(addr: SocketAddr) -> ([u8; 28], i32) {
    let mut raw = [0u8; 28];
    match addr.ip() {
        IpAddr::V4(ip) => {
            raw[0..2].copy_from_slice(&AF_INET.to_ne_bytes());
            raw[2..4].copy_from_slice(&addr.port().to_be_bytes());
            raw[4..8].copy_from_slice(&ip.octets());
            (raw, 16)
        }
        IpAddr::V6(ip) => {
            raw[0..2].copy_from_slice(&AF_INET6.to_ne_bytes());
            raw[2..4].copy_from_slice(&addr.port().to_be_bytes());
            raw[8..24].copy_from_slice(&ip.octets());
            // scope_id no es parte de `IpAddr`; en una URL `ws://host` no viene.
            (raw, 28)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_port_fails_within_connect_timeout() {
        // Un puerto sin listener no debe esperar los ~2 s de reintentos de SYN de Winsock.
        let start = std::time::Instant::now();
        let err = connect_nonblocking("127.0.0.1:1".parse().unwrap(), CONNECT_TIMEOUT);
        assert!(err.is_err());
        assert!(start.elapsed() < Duration::from_millis(1500), "{:?}", start.elapsed());
    }

    #[test]
    fn connects_to_a_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _stream = connect_nonblocking(addr, Duration::from_secs(5)).unwrap();
        assert!(listener.accept().is_ok());
    }
}
