use crate::io::ws_client::WsClient;
use crate::traits::{IoInstance, IoResult};
use log::{error, info};
use mio::net::{TcpListener, TcpStream};
use mio::{Interest, Poll, Token};
use std::io::{ErrorKind, Read, Result, Write};
use std::net::{IpAddr, Shutdown, SocketAddr};

pub struct TcpServer {
    listener: TcpListener,
    read_only: bool,
    /// Accepted connections speak WebSocket instead of raw TCP.
    websocket: bool,
}

impl TcpServer {
    pub fn new(ip: IpAddr, port: u16) -> Result<Self> {
        Self::bind(ip, port, false, false)
    }

    /// Create a read-only server. Clients accepted from it have their input
    /// drained and discarded (never forwarded to the device).
    pub fn new_ro(ip: IpAddr, port: u16) -> Result<Self> {
        Self::bind(ip, port, true, false)
    }

    /// Create a read-write server whose clients speak WebSocket.
    pub fn new_ws(ip: IpAddr, port: u16) -> Result<Self> {
        Self::bind(ip, port, false, true)
    }

    /// Create a read-only server whose clients speak WebSocket.
    pub fn new_ws_ro(ip: IpAddr, port: u16) -> Result<Self> {
        Self::bind(ip, port, true, true)
    }

    fn bind(ip: IpAddr, port: u16, read_only: bool, websocket: bool) -> Result<Self> {
        let listener = TcpListener::bind(SocketAddr::new(ip, port))?;
        if websocket {
            info!("Listening on {} (WebSocket)", listener.local_addr()?);
        } else {
            info!("Listening on {}", listener.local_addr()?);
        }

        Ok(TcpServer {
            listener,
            read_only,
            websocket,
        })
    }

    /// The actual port the listener is bound to. Useful when binding to port 0
    /// (OS-assigned random port).
    pub fn port(&self) -> Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }

    pub fn register(&mut self, poll: &mut Poll, token: Token) -> Result<()> {
        poll.registry()
            .register(&mut self.listener, token, Interest::READABLE)
    }

    pub fn deregister(&mut self, poll: &mut Poll) -> Result<()> {
        poll.registry().deregister(&mut self.listener)
    }

    pub fn accept(&mut self) -> Option<Box<dyn IoInstance>> {
        match self.listener.accept() {
            Ok((stream, addr)) => {
                info!("{}: New client connected", addr);
                let _ = stream.set_nodelay(true);
                if self.websocket {
                    return Some(Box::new(WsClient::new(stream, addr, self.read_only)));
                }
                let client = TcpClient {
                    stream,
                    addr,
                    connected: true,
                    read_only: self.read_only,
                };
                Some(Box::new(client))
            }

            Err(ref e) if e.kind() == ErrorKind::WouldBlock => None,

            Err(e) => {
                error!("Accept error: {}", e);
                None
            }
        }
    }
}

pub struct TcpClient {
    stream: TcpStream,
    addr: SocketAddr,
    connected: bool,
    read_only: bool,
}

impl TcpClient {
    fn close(&mut self) {
        self.connected = false;
        if let Err(e) = self.stream.shutdown(Shutdown::Both) {
            error!("{}: Shutdown error: {}", self.addr, e);
        }
    }
}

impl IoInstance for TcpClient {
    fn connect(&mut self, poll: &mut Poll, token: Token) -> Result<()> {
        poll.registry()
            .register(&mut self.stream, token, Interest::READABLE)
            .map_err(|e| {
                error!("{}: Register error: {}", self.addr, e);
                e
            })
    }

    fn connected(&self) -> bool {
        self.connected
    }

    fn forwards_input(&self) -> bool {
        !self.read_only
    }

    fn force_releasable(&self) -> bool {
        !self.read_only
    }

    fn addr_as_string(&self) -> String {
        self.stream
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| self.addr.to_string())
    }

    fn disconnect(&mut self, poll: &mut Poll) {
        self.close();

        if let Err(e) = poll.registry().deregister(&mut self.stream) {
            error!("{}: Deregister error: {}", self.addr, e);
        }
    }

    fn read(&mut self) -> Result<IoResult> {
        let mut tmp = [0u8; 1024];

        match self.stream.read(&mut tmp) {
            Ok(0) => Ok(IoResult::None),

            Ok(n) => Ok(IoResult::Data(tmp[..n].to_vec())),

            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                // Not ready yet — ignore and wait for next event
                Ok(IoResult::None)
            }

            Err(e) => {
                info!("{}: Read error: {}", self.addr, e);
                self.close();
                Err(e)
            }
        }
    }

    fn write(&mut self, buf: &[u8]) -> Result<IoResult> {
        match self.stream.write(buf) {
            Ok(n) => Ok(IoResult::Data(buf[..n].to_vec())),

            // WouldBlock is also fatal - this is how we ensure that
            // that we do not attempt back-preasure the device.
            // AKA: If a client is slower than the device, then it is kicked out.
            Err(e) => {
                info!("{}: Write error: {}", self.addr, e);
                self.close();
                Err(e)
            }
        }
    }

    fn flush(&mut self) {
        if let Err(e) = self.stream.flush() {
            info!("{}: Flush error: {}", self.addr, e);
            self.close();
        }
    }
}

impl Drop for TcpClient {
    fn drop(&mut self) {
        info!("{}: dropped", self.addr);
    }
}
