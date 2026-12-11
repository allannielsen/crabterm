use log::info;
use mio::{Interest, Poll, Token, net::TcpStream};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::SocketAddr;

use crate::traits::{IoInstance, IoResult};

pub struct TcpDevice {
    stream: Option<TcpStream>,
    addr: SocketAddr,
    zombie: bool,
    /// True while connection is in progress (not yet verified)
    connecting: bool,
    /// Token used for poll registration (needed for re-registration)
    token: Option<Token>,
    registered: bool,
    read_paused: bool,
    writable: bool,
}

impl TcpDevice {
    pub fn new(addr: SocketAddr) -> Result<Self> {
        Ok(TcpDevice {
            stream: None,
            addr,
            zombie: false,
            connecting: false,
            token: None,
            registered: false,
            read_paused: false,
            writable: false,
        })
    }

    fn update_interest(&mut self, poll: &mut Poll) -> Result<()> {
        let (Some(s), Some(token)) = (&mut self.stream, self.token) else {
            return Ok(());
        };
        let interest = match (self.read_paused, self.writable) {
            (false, false) => Some(Interest::READABLE),
            (false, true) => Some(Interest::READABLE | Interest::WRITABLE),
            (true, true) => Some(Interest::WRITABLE),
            (true, false) => None,
        };
        match (interest, self.registered) {
            (Some(i), true) => poll.registry().reregister(s, token, i)?,
            (Some(i), false) => poll.registry().register(s, token, i)?,
            (None, true) => poll.registry().deregister(s)?,
            (None, false) => {}
        }
        self.registered = interest.is_some();
        Ok(())
    }

    fn err_handle_zombie(&mut self, method: &'static str, err: Error) -> Result<IoResult> {
        info!("{}: {} {} -> zombie", self.addr_as_string(), method, err);
        self.zombie = true;
        Err(err)
    }
}

impl IoInstance for TcpDevice {
    fn connect(&mut self, poll: &mut Poll, token: Token) -> Result<()> {
        // Already connecting - check if connection completed
        if self.connecting
            && let Some(s) = &mut self.stream
        {
            if let Ok(Some(err)) = s.take_error() {
                // Connection failed
                info!("{}: connect {} -> zombie", self.addr_as_string(), err);
                self.zombie = true;
                self.connecting = false;
                return Err(err);
            }
            // Connection succeeded - re-register for READABLE only (not WRITABLE)
            poll.registry().reregister(s, token, Interest::READABLE)?;
            let _ = s.set_nodelay(true);
            info!("{}: Connection verified", self.addr_as_string());
            self.connecting = false;
            return Ok(());
        }

        // Already connected
        if self.stream.is_some() {
            return Ok(());
        }

        info!("{}: Try connect", self.addr_as_string());
        let mut s = TcpStream::connect(self.addr)?;

        // Register for WRITABLE to detect connection completion, plus READABLE for data
        poll.registry()
            .register(&mut s, token, Interest::READABLE | Interest::WRITABLE)?;

        self.stream = Some(s);
        self.connecting = true; // Connection in progress, not yet verified
        self.token = Some(token);
        self.registered = true;
        self.read_paused = false;
        self.writable = false;

        // Return WouldBlock to indicate connection is in progress
        Err(Error::new(ErrorKind::WouldBlock, "Connection in progress"))
    }

    fn addr_as_string(&self) -> String {
        self.addr.to_string()
    }

    fn connected_announcement(&self) -> Option<String> {
        // TCP device connection is a transport link.  We avoid the "Connected"
        // message to reduce redundancy, especially when connecting to another
        // terminal hub that will send its own device status announcement.
        None
    }

    fn connected(&self) -> bool {
        self.stream.is_some() && !self.connecting
    }

    fn disconnect_needed(&self) -> bool {
        self.zombie
    }

    fn disconnect(&mut self, poll: &mut Poll) {
        if let Some(s) = &mut self.stream
            && self.registered
        {
            poll.registry()
                .deregister(s)
                .expect("BUG: Deregister failed!");
        }
        self.registered = false;
        self.zombie = false;
        self.connecting = false;
        self.stream = None;
    }

    fn read(&mut self) -> Result<IoResult> {
        let mut tmp = [0u8; 1024];

        // If still connecting, wait for connect() to verify
        if self.connecting {
            return Ok(IoResult::None);
        }

        if let Some(s) = &mut self.stream {
            match s.read(&mut tmp) {
                Ok(0) => {
                    info!("{}: EOF", self.addr_as_string());
                    self.zombie = true;
                    Err(Error::other("Disconnected".to_string()))
                }

                Ok(n) => Ok(IoResult::Data(tmp[..n].to_vec())),

                Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                    // Not ready yet — ignore and wait for next event
                    Ok(IoResult::None)
                }

                Err(e) => self.err_handle_zombie("read", e),
            }
        } else {
            Err(Error::other("Device not connected".to_string()))
        }
    }

    fn write(&mut self, buf: &[u8]) -> Result<IoResult> {
        if let Some(s) = &mut self.stream {
            match s.write(buf) {
                Ok(n) => Ok(IoResult::Data(buf[..n].to_vec())),

                // Send buffer full — signal backpressure, not a fatal error
                Err(ref e) if e.kind() == ErrorKind::WouldBlock => Ok(IoResult::None),

                Err(e) => self.err_handle_zombie("write", e),
            }
        } else {
            Err(Error::other("Device not connected".to_string()))
        }
    }

    fn set_writable_interest(&mut self, poll: &mut Poll, writable: bool) -> Result<()> {
        self.writable = writable;
        self.update_interest(poll)
    }

    fn set_read_paused(&mut self, poll: &mut Poll, paused: bool) -> Result<()> {
        if self.connecting {
            return Ok(());
        }
        self.read_paused = paused;
        let result = self.update_interest(poll);
        if result.is_err() && !paused {
            self.zombie = true;
        }
        result
    }

    fn flush(&mut self) {
        if let Some(s) = &mut self.stream
            && let Err(e) = s.flush()
        {
            let _ = self.err_handle_zombie("flush", e);
        }
    }
}
