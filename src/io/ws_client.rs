use crate::io::websocket::{
    BAD_REQUEST_RESPONSE, CLOSE_GOING_AWAY, CLOSE_PROTOCOL_ERROR, FrameDecoder, Handshake,
    OPCODE_BINARY, OPCODE_CLOSE, OPCODE_CONTINUATION, OPCODE_PING, OPCODE_PONG, OPCODE_TEXT,
    encode_close, encode_frame, parse_handshake,
};
use crate::traits::{IoInstance, IoResult};
use log::{error, info};
use mio::net::TcpStream;
use mio::{Interest, Poll, Token};
use std::io::{ErrorKind, Read, Result, Write};
use std::net::{Shutdown, SocketAddr};
use std::time::{Duration, Instant};

/// A client that has not completed the upgrade handshake within this time is
/// dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Device output arriving while the handshake is still in progress is held
/// back (so e.g. the connect announcement is not lost), up to this many bytes.
const EARLY_BUFFER_LIMIT: usize = 64 * 1024;

enum State {
    /// Waiting for the HTTP upgrade request.
    Handshake { buf: Vec<u8>, since: Instant },
    /// Upgrade done, exchanging frames.
    Open,
}

/// A WebSocket client. Towards the hub it behaves like a `TcpClient`: bytes in
/// are the payloads of the data frames received, and bytes out are sent as one
/// binary frame per write.
pub struct WsClient {
    stream: TcpStream,
    addr: SocketAddr,
    connected: bool,
    read_only: bool,
    state: State,
    decoder: FrameDecoder,
    /// Output produced before the handshake completed.
    early: Vec<u8>,
}

impl WsClient {
    pub fn new(stream: TcpStream, addr: SocketAddr, read_only: bool) -> Self {
        WsClient {
            stream,
            addr,
            connected: true,
            read_only,
            state: State::Handshake {
                buf: Vec::new(),
                since: Instant::now(),
            },
            decoder: FrameDecoder::default(),
            early: Vec::new(),
        }
    }

    fn close(&mut self) {
        self.connected = false;
        if let Err(e) = self.stream.shutdown(Shutdown::Both) {
            error!("{}: Shutdown error: {}", self.addr, e);
        }
    }

    /// Write all of `data`. A would-block is an error, exactly like for TCP
    /// clients: a client too slow to keep up is kicked out, which also means a
    /// frame is never left half written on a connection that stays open.
    fn send(&mut self, data: &[u8]) -> Result<()> {
        let mut written = 0;
        while written < data.len() {
            match self.stream.write(&data[written..]) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => written += n,
                Err(ref e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn send_or_close(&mut self, data: &[u8]) {
        if let Err(e) = self.send(data) {
            info!("{}: Write error: {}", self.addr, e);
            self.close();
        }
    }

    /// Handle bytes received while in the handshake state. Returns false if
    /// the connection was closed.
    fn handle_handshake(&mut self, data: &[u8]) -> bool {
        let State::Handshake { buf, .. } = &mut self.state else {
            return true;
        };
        buf.extend_from_slice(data);

        match parse_handshake(buf) {
            Handshake::Incomplete => true,

            Handshake::Invalid(reason) => {
                info!("{}: Bad WebSocket handshake: {}", self.addr, reason);
                let _ = self.send(BAD_REQUEST_RESPONSE.as_bytes());
                self.close();
                false
            }

            Handshake::Complete { response, consumed } => {
                let rest = buf.split_off(consumed);
                self.state = State::Open;
                info!("{}: WebSocket handshake complete", self.addr);

                if let Err(e) = self.send(response.as_bytes()) {
                    info!("{}: Write error: {}", self.addr, e);
                    self.close();
                    return false;
                }

                if !self.early.is_empty() {
                    let early = std::mem::take(&mut self.early);
                    self.send_or_close(&encode_frame(OPCODE_BINARY, &early));
                }

                self.decoder.push(&rest);
                self.connected
            }
        }
    }

    /// Decode all complete frames. Payload of data frames is appended to
    /// `out`; control frames are answered here.
    fn handle_frames(&mut self, out: &mut Vec<u8>) {
        while self.connected {
            match self.decoder.next_frame() {
                Ok(None) => break,

                Ok(Some(frame)) => match frame.opcode {
                    // The stream is treated as plain bytes, so fragments do
                    // not need to be reassembled, and text is not validated.
                    OPCODE_TEXT | OPCODE_BINARY | OPCODE_CONTINUATION => {
                        out.extend_from_slice(&frame.payload)
                    }
                    OPCODE_PING => self.send_or_close(&encode_frame(OPCODE_PONG, &frame.payload)),
                    OPCODE_CLOSE => {
                        // Echo the status code (if any) back, then we are done.
                        let echo = &frame.payload[..frame.payload.len().min(2)];
                        let _ = self.send(&encode_frame(OPCODE_CLOSE, echo));
                        self.close();
                    }
                    _ => {} // Pong: nothing to do
                },

                Err(reason) => {
                    info!("{}: WebSocket protocol error: {}", self.addr, reason);
                    let _ = self.send(&encode_close(CLOSE_PROTOCOL_ERROR));
                    self.close();
                }
            }
        }
    }
}

impl IoInstance for WsClient {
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
        // Tell a live client why it is going away, so it sees a clean close.
        if self.connected && matches!(self.state, State::Open) {
            let _ = self.send(&encode_close(CLOSE_GOING_AWAY));
        }
        self.close();

        if let Err(e) = poll.registry().deregister(&mut self.stream) {
            error!("{}: Deregister error: {}", self.addr, e);
        }
    }

    fn read(&mut self) -> Result<IoResult> {
        let mut tmp = [0u8; 4096];
        let mut out = Vec::new();

        // The hub stops draining at the first empty result, and the poller is
        // edge-triggered. So keep reading until there is payload to hand over
        // or the socket is empty; handshake bytes and control frames alone
        // must not end the loop early.
        while self.connected && out.is_empty() {
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    info!("{}: Peer closed connection", self.addr);
                    self.close();
                }

                Ok(n) => {
                    if matches!(self.state, State::Handshake { .. }) {
                        if !self.handle_handshake(&tmp[..n]) {
                            break;
                        }
                    } else {
                        self.decoder.push(&tmp[..n]);
                    }
                    self.handle_frames(&mut out);
                }

                Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(ref e) if e.kind() == ErrorKind::Interrupted => {}

                Err(e) => {
                    info!("{}: Read error: {}", self.addr, e);
                    self.close();
                    return Err(e);
                }
            }
        }

        if out.is_empty() {
            Ok(IoResult::None)
        } else {
            Ok(IoResult::Data(out))
        }
    }

    fn write(&mut self, buf: &[u8]) -> Result<IoResult> {
        if !self.connected || buf.is_empty() {
            return Ok(IoResult::Data(buf.to_vec()));
        }

        if matches!(self.state, State::Handshake { .. }) {
            // Not a WebSocket yet, so nothing can be framed. Hold the data
            // back; whatever does not fit is dropped.
            let room = EARLY_BUFFER_LIMIT.saturating_sub(self.early.len());
            self.early.extend_from_slice(&buf[..buf.len().min(room)]);
            return Ok(IoResult::Data(buf.to_vec()));
        }

        match self.send(&encode_frame(OPCODE_BINARY, buf)) {
            Ok(()) => Ok(IoResult::Data(buf.to_vec())),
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

    fn tick(&mut self) -> Result<IoResult> {
        if let State::Handshake { since, .. } = &self.state
            && self.connected
            && since.elapsed() > HANDSHAKE_TIMEOUT
        {
            info!("{}: WebSocket handshake timed out", self.addr);
            self.close();
        }
        Ok(IoResult::None)
    }
}

impl Drop for WsClient {
    fn drop(&mut self) {
        info!("{}: dropped", self.addr);
    }
}
