use mio::{Poll, Token};
use std::io::Result;

use crate::keybind::Action;

pub const TOKEN_DEV: Token = Token(0);
pub const TOKEN_SERVER: Token = Token(1);
pub const TOKEN_SIGNAL: Token = Token(2);
pub const TOKEN_MONITOR_SERVER: Token = Token(3);
pub const TOKEN_RO_SERVER: Token = Token(4);
pub const TOKEN_WS_SERVER: Token = Token(5);
pub const TOKEN_WS_RO_SERVER: Token = Token(6);
pub const TOKEN_DYNAMIC_START: Token = Token(7);
pub const TOKEN_MONITOR_CLIENT_START: Token = Token(1000);

/// Result of an I/O operation
#[derive(Debug)]
pub enum IoResult {
    /// Data
    Data(Vec<u8>),
    /// Action to be performed by the hub
    Action(Action),
    /// Nothing
    None,
}

pub trait IoInstance {
    fn connect(&mut self, poll: &mut Poll, token: Token) -> Result<()>;
    fn connected(&self) -> bool;

    fn disconnect_needed(&self) -> bool {
        false
    }

    fn disconnect(&mut self, poll: &mut Poll);

    fn read(&mut self) -> Result<IoResult>;
    fn write(&mut self, buf: &[u8]) -> Result<IoResult>;
    fn flush(&mut self);

    fn addr_as_string(&self) -> String;

    /// Whether input read from this instance should be forwarded to the device.
    /// Read-only clients return false: their input is drained and discarded so
    /// it never reaches the device. Default is true (read-write).
    fn forwards_input(&self) -> bool {
        true
    }

    /// Whether this instance is disconnected by a force-release (SIGUSR1).
    /// Only read-write TCP clients are force-releasable; the local console and
    /// read-only clients are not. Default is false.
    fn force_releasable(&self) -> bool {
        false
    }

    /// Return an announcement message to be sent to clients when the device
    /// connects. Default is "address: Connected".
    fn connected_announcement(&self) -> Option<String> {
        Some(format!("{}: Connected", self.addr_as_string()))
    }

    /// Called periodically to handle timeouts etc.
    fn tick(&mut self) -> Result<IoResult> {
        Ok(IoResult::None)
    }

    /// Write all bytes. Returns the number of bytes actually written.
    /// A short write indicates backpressure (e.g. WouldBlock).
    fn write_all(&mut self, buf: &[u8]) -> usize {
        let mut written = 0;
        while written < buf.len() {
            match self.write(&buf[written..]) {
                Ok(IoResult::Data(d)) if !d.is_empty() => written += d.len(),
                // Break on empty data (socket can't accept more) or error
                // to avoid spinning when no progress is made.
                _ => break,
            }
        }
        self.flush();
        written
    }

    /// Write an announcement message using a template.
    /// %m -> message, %s -> source, %t -> time(hh:mm:ss), %d -> date(yyyy-mm-dd), %% -> %
    fn write_announce(&mut self, template: &str, source: &str, msg: &str) {
        let expanded = crate::announce::expand_template(template, source, msg);
        self.write_all(expanded.as_bytes());
        self.flush();
    }

    /// Write output queued by earlier writes. Called when the instance
    /// becomes writable. Default is a no-op for instances without a queue.
    fn send_queued(&mut self) {}

    /// Set how many bytes of output may be queued before the instance is
    /// disconnected. Default is a no-op for instances without a queue.
    fn set_queue_limit(&mut self, _limit: usize) {}

    /// Stop or resume READABLE events, so that input collects in the kernel
    /// while paused and is read in one go when resumed. Default is a no-op.
    fn set_read_paused(&mut self, _poll: &mut Poll, _paused: bool) -> Result<()> {
        Ok(())
    }

    /// Request WRITABLE interest from the poll loop so that the caller is
    /// notified when the underlying socket can accept data again.
    /// Default is a no-op for devices that don't support this.
    fn set_writable_interest(&mut self, _poll: &mut Poll, _writable: bool) -> Result<()> {
        Ok(())
    }
}
