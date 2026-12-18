use log::{error, info, trace};
use mio::event::Event;
use mio::{Events, Interest, Poll, Token};
use signal_hook::consts::signal::{SIGINT, SIGTERM, SIGUSR1};
use signal_hook_mio::v1_0::Signals;
use std::collections::HashMap;
use std::io::{Result, Write};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::io::TcpServer;
use crate::io::tcp_server::DEFAULT_QUEUE_LIMIT;
use crate::keybind::Action;
use crate::monitor::DeviceMonitor;
use crate::traits::{
    IoInstance, IoResult, TOKEN_DEV, TOKEN_DYNAMIC_START, TOKEN_MONITOR_SERVER, TOKEN_RO_SERVER,
    TOKEN_SERVER, TOKEN_SIGNAL, TOKEN_WS_RO_SERVER, TOKEN_WS_SERVER,
};

/// Configuration for the read-write server that supports force-release.
pub struct RwConfig {
    /// The address the RW listener is bound to, also on re-bind.
    pub bind_addr: IpAddr,
    /// The configured bind port. 0 means "OS-assigned random port"; on each
    /// force-release a new random port is obtained. A fixed port is re-bound
    /// as-is (still disconnecting all RW clients).
    pub bind_port: u16,
    /// Optional file to publish the current RW port (and pid) to. Written on
    /// startup and after every force-release; deleted on graceful shutdown.
    pub port_file: Option<PathBuf>,
}

pub struct IoHub {
    poll: Poll,
    instances: HashMap<Token, Box<dyn IoInstance>>,

    // The device is special, which is why we do not want it as part of the
    // instances (despite it is has a compatible type).
    device: Box<dyn IoInstance>,

    /// Read-write server: bidirectional clients (bots/users). Rebuilt on
    /// force-release. `None` if no RW server was configured.
    server: Option<TcpServer>,

    /// Configuration used to re-bind the RW server on force-release and to
    /// publish its port. `None` when there is no RW server.
    rw_config: Option<RwConfig>,

    /// Read-only server: clients receive a raw mirror of the device output but
    /// their input is discarded. Never affected by force-release.
    ro_server: Option<TcpServer>,

    /// WebSocket counterparts of the three servers above. The read-write one
    /// is rotated by force-release together with `server`.
    ws_server: Option<TcpServer>,
    ws_rw_config: Option<RwConfig>,
    ws_ro_server: Option<TcpServer>,

    monitor: Option<DeviceMonitor>,

    signals: Signals,

    quit_requested: bool,

    announce: bool,

    /// When true the device's send buffer is full.  We stop reading from
    /// clients so that TCP backpressure propagates all the way to the
    /// senders.  Cleared when the device fires a WRITABLE event.
    device_write_blocked: bool,

    /// Bytes that could not be written to the device during a partial write.
    /// Flushed first when the device becomes writable again.
    pending_device_write: Vec<u8>,

    /// Last status message for the device (e.g. Connected or Error)
    last_device_status_msg: Option<String>,

    /// Template for announcements (e.g. "MSG-%m")
    announce_template: String,

    /// Device output not yet written to the clients. Serial adapters may
    /// deliver one byte per read, so output is collected and written in
    /// batches, which keeps every TCP segment from carrying a single byte.
    pending_output: Vec<u8>,

    /// Minimum time between two writes of device output to the clients.
    /// Zero writes every device read right away.
    flush_interval: Duration,

    /// When device output was last written to the clients.
    last_flush: Option<Instant>,

    /// Bytes of output each TCP client may have queued before it is
    /// disconnected as too slow.
    queue_limit: usize,

    /// When device reads paused by `pause_device_reads` resume.
    device_read_resume: Option<Instant>,
}

const OUTPUT_BATCH_MAX: usize = 4096;

const MAX_READ_PAUSE: Duration = Duration::from_millis(50);

const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_millis(10);

impl IoHub {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: Box<dyn IoInstance>,
        server: Option<TcpServer>,
        rw_config: Option<RwConfig>,
        ro_server: Option<TcpServer>,
        ws_server: Option<TcpServer>,
        ws_rw_config: Option<RwConfig>,
        ws_ro_server: Option<TcpServer>,
        monitor: Option<DeviceMonitor>,
        announce: bool,
        announce_template: String,
    ) -> Result<Self> {
        let mut signals = Signals::new([SIGINT, SIGTERM, SIGUSR1])?;
        let poll = Poll::new()?;

        poll.registry()
            .register(&mut signals, TOKEN_SIGNAL, Interest::READABLE)?;

        let mut io_hub = IoHub {
            poll,
            instances: HashMap::new(),
            device,
            server,
            rw_config,
            ro_server,
            ws_server,
            ws_rw_config,
            ws_ro_server,
            monitor,
            signals,
            quit_requested: false,
            announce,
            device_write_blocked: false,
            pending_device_write: Vec::new(),
            last_device_status_msg: None,
            announce_template,
            pending_output: Vec::new(),
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            last_flush: None,
            queue_limit: DEFAULT_QUEUE_LIMIT,
            device_read_resume: None,
        };

        if let Some(s) = &mut io_hub.server {
            s.register(&mut io_hub.poll, TOKEN_SERVER)?;
        }

        if let Some(s) = &mut io_hub.ro_server {
            s.register(&mut io_hub.poll, TOKEN_RO_SERVER)?;
        }

        if let Some(s) = &mut io_hub.ws_server {
            s.register(&mut io_hub.poll, TOKEN_WS_SERVER)?;
        }

        if let Some(s) = &mut io_hub.ws_ro_server {
            s.register(&mut io_hub.poll, TOKEN_WS_RO_SERVER)?;
        }

        if let Some(m) = &mut io_hub.monitor {
            m.register(&mut io_hub.poll, TOKEN_MONITOR_SERVER)?;
        }

        // Publish the initial RW ports to the port files (if configured).
        io_hub.write_port_files();

        Ok(io_hub)
    }

    fn next_free_token(&self) -> Token {
        let mut token_id = TOKEN_DYNAMIC_START.0;

        loop {
            let token = Token(token_id);
            if !self.instances.contains_key(&token) {
                return token;
            }
            token_id += 1;
        }
    }

    pub fn add(&mut self, mut instance: Box<dyn IoInstance>) -> Result<()> {
        self.flush_output();
        let token = self.next_free_token();
        let addr = instance.addr_as_string();
        instance.set_queue_limit(self.queue_limit);

        if let Err(e) = instance.connect(&mut self.poll, token) {
            error!("Hub({:?}): {} Failed to register {}", token, addr, e);
            return Err(e);
        }

        self.instances.insert(token, instance);

        info!("Hub({:?}): {} registered", token, addr);

        if self.announce
            && let Some(msg) = &self.last_device_status_msg
            && let Some(client) = self.instances.get_mut(&token)
        {
            client.write_announce(&self.announce_template, &client.addr_as_string(), msg);
        }

        Ok(())
    }

    /// Force-release: re-bind the fresh read-write listeners (TCP and
    /// WebSocket) and disconnect all RW clients. With a random bind port (0)
    /// this yields a new port each time; with a fixed port the same port is
    /// re-bound. The new ports are published to the port files. Read-only
    /// clients and the local console are untouched.
    fn force_release(&mut self) {
        // Only meaningful if a RW server is configured.
        if self.server.is_none() && self.ws_server.is_none() {
            info!("force_release: no read-write server configured, ignoring");
            return;
        }

        self.flush_output();

        let rw_rebound = Self::rebind(
            &mut self.poll,
            &mut self.server,
            self.rw_config.as_ref(),
            TOKEN_SERVER,
            TcpServer::new,
            "RW",
        );
        let ws_rebound = Self::rebind(
            &mut self.poll,
            &mut self.ws_server,
            self.ws_rw_config.as_ref(),
            TOKEN_WS_SERVER,
            TcpServer::new_ws,
            "WebSocket RW",
        );
        if !rw_rebound && !ws_rebound {
            return;
        }

        // Disconnect all force-releasable clients (RW TCP and WebSocket clients).
        let tokens: Vec<Token> = self
            .instances
            .iter()
            .filter(|(_, c)| c.force_releasable())
            .map(|(&t, _)| t)
            .collect();
        for token in tokens {
            if let Some(mut client) = self.instances.remove(&token) {
                info!(
                    "force_release: disconnecting RW client {:?} {}",
                    token,
                    client.addr_as_string()
                );
                client.send_queued();
                client.disconnect(&mut self.poll);
            }
        }

        // Publish the new ports.
        self.write_port_files();

        if rw_rebound && let Some(port) = self.server.as_ref().and_then(|s| s.port().ok()) {
            let msg = format!("Force-release: read-write server now at port {}", port);
            info!("{}", msg);
            self.all_clients_announce(&msg);
        }
        if ws_rebound && let Some(port) = self.ws_server.as_ref().and_then(|s| s.port().ok()) {
            let msg = format!(
                "Force-release: WebSocket read-write server now at port {}",
                port
            );
            info!("{}", msg);
            self.all_clients_announce(&msg);
        }
    }

    /// Re-bind the read-write listener in `slot`. Returns true if a new
    /// listener is now in place. `label` is only used for logging.
    fn rebind(
        poll: &mut Poll,
        slot: &mut Option<TcpServer>,
        cfg: Option<&RwConfig>,
        token: Token,
        bind: fn(IpAddr, u16) -> Result<TcpServer>,
        label: &str,
    ) -> bool {
        if slot.is_none() {
            return false;
        }

        let Some(cfg) = cfg else {
            error!(
                "force_release: {} server has no configuration, ignoring",
                label
            );
            return false;
        };
        let (bind_addr, bind_port) = (cfg.bind_addr, cfg.bind_port);

        // Bind the new listener first so a failure leaves the old one intact.
        // A random port (0) always yields a fresh free port. For a fixed port
        // the old listener still holds it, so we drop the old one first and
        // then rebind the same port.
        let mut new_server = match bind(bind_addr, bind_port) {
            Ok(s) => s,
            Err(ref e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if let Some(mut old) = slot.take() {
                    let _ = old.deregister(poll);
                }
                match bind(bind_addr, bind_port) {
                    Ok(s) => s,
                    Err(e) => {
                        error!(
                            "force_release: failed to re-bind {} listener on port {}: {}",
                            label, bind_port, e
                        );
                        return false;
                    }
                }
            }
            Err(e) => {
                error!(
                    "force_release: failed to bind new {} listener on port {}: {} — keeping existing server",
                    label, bind_port, e
                );
                return false;
            }
        };

        if let Err(e) = new_server.register(poll, token) {
            error!(
                "force_release: failed to register new {} listener: {}",
                label, e
            );
            return false;
        }

        // Swap in the new listener; deregister and drop the old one (if the
        // fixed-port path above did not already take it).
        if let Some(mut old) = slot.replace(new_server) {
            let _ = old.deregister(poll);
        }
        true
    }

    fn write_port_files(&self) {
        Self::write_port_file(self.rw_config.as_ref(), self.server.as_ref(), "RW");
        Self::write_port_file(
            self.ws_rw_config.as_ref(),
            self.ws_server.as_ref(),
            "WebSocket RW",
        );
    }

    /// Write the current read-write port (and pid) to the configured port file,
    /// atomically (write to a temp file in the same directory, then rename).
    /// No-op if there is no port file or no RW server.
    fn write_port_file(cfg: Option<&RwConfig>, server: Option<&TcpServer>, label: &str) {
        let Some(path) = cfg.and_then(|c| c.port_file.as_ref()) else {
            return;
        };
        let Some(port) = server.and_then(|s| s.port().ok()) else {
            return;
        };

        let contents = format!("pid={}\nport={}\n", std::process::id(), port);
        let tmp = path.with_extension("tmp");

        let write_result = std::fs::File::create(&tmp)
            .and_then(|mut f| f.write_all(contents.as_bytes()).map(|_| f))
            .and_then(|mut f| f.flush())
            .and_then(|_| std::fs::rename(&tmp, path));

        match write_result {
            Ok(()) => info!(
                "Wrote {} port file {}: port={}",
                label,
                path.display(),
                port
            ),
            Err(e) => {
                error!(
                    "Failed to write {} port file {}: {}",
                    label,
                    path.display(),
                    e
                );
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    fn all_clients_str(&mut self, msg: String) {
        self.all_clients_announce(&msg);
    }

    pub fn set_flush_interval(&mut self, interval: Duration) {
        self.flush_interval = interval;
    }

    pub fn set_queue_limit(&mut self, limit: usize) {
        self.queue_limit = limit;
        if let Some(m) = &mut self.monitor {
            m.set_queue_limit(limit);
        }
    }

    fn has_pending_output(&self) -> bool {
        !self.pending_output.is_empty() || self.monitor.as_ref().is_some_and(|m| m.has_pending())
    }

    /// Write pending output now if it is due: the batch is full, or nothing
    /// was written during the last `flush_interval`. An isolated byte, such as
    /// the echo of a keystroke, is therefore not delayed.
    fn maybe_flush_output(&mut self) {
        if !self.has_pending_output() {
            return;
        }
        let due = self.pending_output.len() >= OUTPUT_BATCH_MAX
            || self
                .last_flush
                .is_none_or(|t| t.elapsed() >= self.flush_interval);
        if due {
            self.flush_output();
        }
    }

    fn flush_output(&mut self) {
        if !self.has_pending_output() {
            return;
        }
        let buf = std::mem::take(&mut self.pending_output);
        if !buf.is_empty() {
            for (_, client) in self.instances.iter_mut() {
                if client.connected() {
                    client.write_all(&buf);
                }
            }
        }
        if let Some(m) = &mut self.monitor {
            m.flush();
        }
        self.last_flush = Some(Instant::now());
    }

    fn output_timeout(&self) -> Option<Duration> {
        if !self.has_pending_output() {
            return None;
        }
        Some(self.last_flush.map_or(Duration::ZERO, |t| {
            self.flush_interval.saturating_sub(t.elapsed())
        }))
    }

    /// Read the device until WouldBlock. Returns true if data was read.
    fn read_device(&mut self) -> bool {
        let mut got_data = false;
        // Must loop until WouldBlock because mio uses edge-triggered epoll.
        // A single edge may signal multiple readable chunks.
        loop {
            match self.device.read() {
                Ok(IoResult::Data(buf)) => {
                    got_data = true;
                    if let Some(m) = &mut self.monitor {
                        m.rx(&buf);
                    }
                    self.pending_output.extend_from_slice(&buf);
                    if self.pending_output.len() >= OUTPUT_BATCH_MAX {
                        self.flush_output();
                    }
                }
                Ok(IoResult::None) => {
                    self.maybe_flush_output();
                    break;
                }
                Ok(IoResult::Action(_)) => {}
                Err(e) => {
                    let msg = format!("{}: {}", self.device.addr_as_string(), e);
                    self.last_device_status_msg = Some(msg.clone());
                    self.all_clients_str(msg);
                    break;
                }
            }
        }
        got_data
    }

    /// Stop reading the device until the next flush is due. Device output
    /// that arrives meanwhile would not be written before then anyway, so it
    /// is left in the kernel and read in one go, instead of waking up for
    /// every byte of an adapter that sends one byte per USB packet.
    fn pause_device_reads(&mut self) {
        let Some(last) = self.last_flush else {
            return;
        };
        let due = last + self.flush_interval;
        let now = Instant::now();
        if due <= now {
            return;
        }
        if let Err(e) = self.device.set_read_paused(&mut self.poll, true) {
            error!("Failed to pause device reads: {}", e);
            return;
        }
        self.device_read_resume = Some(due.min(now + MAX_READ_PAUSE));
    }

    /// Resume reading the device once the pause is over, and read what
    /// arrived meanwhile.
    fn resume_device_reads_if_due(&mut self) {
        let Some(at) = self.device_read_resume else {
            return;
        };
        if Instant::now() < at {
            return;
        }
        self.device_read_resume = None;
        if let Err(e) = self.device.set_read_paused(&mut self.poll, false) {
            error!("Failed to resume device reads: {}", e);
        }
        if self.read_device() {
            self.pause_device_reads();
        }
    }

    fn all_clients_announce(&mut self, msg: &str) {
        self.flush_output();
        info!("Announce: {}", msg.trim());
        if self.announce {
            for (_, client) in self.instances.iter_mut() {
                client.write_announce(&self.announce_template, &client.addr_as_string(), msg);
            }
        }
    }

    /// Forward client data to the device.  Sets `device_write_blocked` and
    /// registers WRITABLE interest when the device cannot accept the data.
    /// Unwritten bytes are saved in `pending_device_write` to avoid data loss.
    fn forward_to_device(&mut self, bytes: &[u8]) {
        if self.device_read_resume.is_some() {
            self.read_device();
        }
        if let Some(m) = &mut self.monitor {
            m.tx(bytes);
        }
        self.maybe_flush_output();
        Self::try_device_write(
            &mut *self.device,
            &mut self.pending_device_write,
            &mut self.device_write_blocked,
            &mut self.poll,
            bytes,
        );
    }

    fn handle_read_result(&mut self, result: IoResult) {
        match result {
            IoResult::Data(bytes) => {
                self.forward_to_device(&bytes);
            }
            IoResult::Action(action) => {
                info!("Hub received action: {:?}", action);
                self.handle_action(action);
                info!(
                    "Hub handle_action returned, quit_requested = {}",
                    self.quit_requested
                );
            }
            IoResult::None => {}
        }
        trace!("handle_read_result returning");
    }

    fn handle_action(&mut self, action: Action) {
        match action {
            Action::Quit => {
                info!("Hub handling Quit action - setting quit_requested = true");
                self.quit_requested = true;
                info!("Hub quit_requested is now: {}", self.quit_requested);
            }
            Action::Send(bytes) => {
                info!("Hub handling Send action with {} bytes", bytes.len());
                self.forward_to_device(&bytes);
            }
            Action::FilterToggle(_) => {
                // Handled locally in Console, should not reach hub
                info!("Hub received FilterToggle (should be handled locally)");
            }
        }
        trace!("handle_action returning");
    }

    /// Try to write `bytes` to the device, buffering any remainder.
    /// Returns true if the device became blocked.
    fn try_device_write(
        device: &mut dyn IoInstance,
        pending: &mut Vec<u8>,
        blocked: &mut bool,
        poll: &mut Poll,
        bytes: &[u8],
    ) -> bool {
        let n = device.write_all(bytes);
        if n < bytes.len() {
            pending.extend_from_slice(&bytes[n..]);
            if !*blocked {
                info!("Device write blocked — enabling backpressure");
                *blocked = true;
                if let Err(e) = device.set_writable_interest(poll, true) {
                    error!("Failed to set writable interest: {}", e);
                }
            }
            true
        } else {
            false
        }
    }

    /// Read and forward data from a single client until WouldBlock or the
    /// device becomes write-blocked.
    fn drain_client(&mut self, token: Token) {
        trace!("drain_client({:?}): starting", token);
        loop {
            trace!(
                "drain_client({:?}): loop iteration, quit_requested={}",
                token, self.quit_requested
            );
            let (result, forwards_input) = match self.instances.get_mut(&token) {
                Some(client) if client.connected() => {
                    let forwards_input = client.forwards_input();
                    match client.read() {
                        Ok(IoResult::None) => {
                            trace!("drain_client({:?}): read returned None, breaking", token);
                            break;
                        }
                        Ok(result) => (result, forwards_input),
                        Err(_) => {
                            trace!("drain_client({:?}): read returned error, breaking", token);
                            break;
                        }
                    }
                }
                _ => {
                    trace!(
                        "drain_client({:?}): client not found or disconnected, breaking",
                        token
                    );
                    break;
                }
            };
            if forwards_input {
                trace!("drain_client({:?}): calling handle_read_result", token);
                self.handle_read_result(result);
                trace!("drain_client({:?}): handle_read_result returned", token);
            } else {
                // Read-only client: input is drained (to detect disconnect and
                // keep the socket buffer clear) but never forwarded.
                trace!("drain_client({:?}): read-only, discarding input", token);
            }
            if self.device_write_blocked {
                trace!("drain_client({:?}): device_write_blocked, breaking", token);
                break;
            }
            if self.quit_requested {
                trace!("drain_client({:?}): quit_requested, breaking", token);
                break;
            }
        }
        trace!("drain_client({:?}): exiting", token);
    }

    /// Drain pending client data after backpressure is lifted.
    ///
    /// With edge-triggered epoll we will not get new READABLE events for data
    /// that arrived while we were blocked, so we must explicitly read from
    /// every client once the device can accept data again.
    fn drain_pending_client_data(&mut self) {
        let tokens: Vec<Token> = self.instances.keys().copied().collect();
        for token in tokens {
            self.drain_client(token);
            if self.device_write_blocked {
                return;
            }
        }
    }

    /// Accept all pending connections on `server`.
    ///
    /// Must loop until WouldBlock because mio uses edge-triggered epoll.
    /// A single edge may signal multiple pending connections.
    fn accept_all(server: &mut Option<TcpServer>) -> Vec<Box<dyn IoInstance>> {
        let mut new_clients = Vec::new();
        if let Some(s) = server {
            while let Some(c) = s.accept() {
                new_clients.push(c);
            }
        }
        new_clients
    }

    pub fn handle_event(&mut self, event: &Event) -> Result<()> {
        let token_event = event.token();
        trace!("handle_event");

        if token_event == TOKEN_DEV {
            // Handle backpressure relief: device can accept writes again.
            if event.is_writable() && self.device_write_blocked {
                info!("Device write unblocked — flushing pending data");
                self.device_write_blocked = false;
                self.device.set_writable_interest(&mut self.poll, false)?;

                // Flush any bytes saved from a previous partial write.
                if !self.pending_device_write.is_empty() {
                    let pending = std::mem::take(&mut self.pending_device_write);
                    self.forward_to_device(&pending);
                }

                // Only drain clients if the pending flush didn't block again.
                if !self.device_write_blocked {
                    self.drain_pending_client_data();
                }
            }

            if self.read_device() {
                self.pause_device_reads();
            }
        } else if token_event == TOKEN_SERVER {
            let new_clients = Self::accept_all(&mut self.server);
            for c in new_clients {
                self.add(c)?;
            }
        } else if token_event == TOKEN_RO_SERVER {
            // Read-only listen-in clients. Same accept path as the RW server;
            // the accepted clients are tagged read-only so their input is
            // discarded and they are immune to force-release.
            let new_clients = Self::accept_all(&mut self.ro_server);
            for c in new_clients {
                self.add(c)?;
            }
        } else if token_event == TOKEN_WS_SERVER {
            let new_clients = Self::accept_all(&mut self.ws_server);
            for c in new_clients {
                self.add(c)?;
            }
        } else if token_event == TOKEN_WS_RO_SERVER {
            let new_clients = Self::accept_all(&mut self.ws_ro_server);
            for c in new_clients {
                self.add(c)?;
            }
        } else if token_event == TOKEN_MONITOR_SERVER {
            if let Some(m) = &mut self.monitor {
                m.accept(&mut self.poll)?;
            }
        } else if token_event == TOKEN_SIGNAL {
            for signal in self.signals.pending() {
                match signal {
                    SIGUSR1 => {
                        info!("Received SIGUSR1, performing force-release");
                        self.force_release();
                    }
                    _ => {
                        info!("Received signal {}, initiating graceful shutdown", signal);
                        self.quit_requested = true;
                    }
                }
            }
        } else if self.instances.contains_key(&token_event) {
            if event.is_writable()
                && let Some(client) = self.instances.get_mut(&token_event)
            {
                client.send_queued();
            }
            // NOTICE: The 'console' is also a client
            if !self.device_write_blocked {
                self.drain_client(token_event);
            }
        } else if let Some(m) = &mut self.monitor
            && m.has_client(token_event)
        {
            if event.is_writable() {
                m.send_queued(token_event);
            }
        } else {
            // With edge-triggered epoll, stale events can arrive for tokens that were
            // removed earlier in the same event batch. This is expected and harmless.
            trace!("Ignoring event for unknown token: {}", token_event.0);
        }

        // Clean up all instances not connected ///////////////////////////////
        let mut disconnected_tokens = Vec::new();
        for (&t, client) in self.instances.iter_mut() {
            if !client.connected() {
                let addr = client.addr_as_string();
                info!("Hub({:?}): {}: disconnect()", t, addr);
                client.disconnect(&mut self.poll);
                disconnected_tokens.push(t);
            }
        }

        for t in disconnected_tokens {
            info!("Hub({:?}): Remove", t);
            self.instances.remove(&t);
        }

        Ok(())
    }

    pub fn is_quit_requested(&self) -> bool {
        self.quit_requested
    }

    pub fn run(&mut self) -> std::io::Result<()> {
        let mut events = Events::with_capacity(128);
        let tick = Duration::from_millis(100);
        let mut last_tick = Instant::now();

        loop {
            if self.device.disconnect_needed() {
                self.device.disconnect(&mut self.poll);
                self.device_read_resume = None;
                // Keep device_write_blocked set — clients stay blocked until
                // the device reconnects and can accept data again.
                // Discard pending data — the device connection is gone.
                self.pending_device_write.clear();
            }

            // This will ensure devices are re-connected. If a device cannot be connected right
            // away, then print a message to warn the user that nothing is connected.
            // If a device is dis-connected at a later point, then a message will be printed when
            // disconnected.
            // Always print once connected.
            if !self.device.connected() {
                let status_msg = match self.device.connect(&mut self.poll, TOKEN_DEV) {
                    Ok(()) => {
                        self.device_write_blocked = false;
                        self.device_read_resume = None;
                        self.device.connected_announcement()
                    }

                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        // Connection in progress - silently wait
                        None
                    }

                    Err(e) => Some(format!("{}: {}", self.device.addr_as_string(), e)),
                };

                if let Some(msg) = status_msg
                    && Some(&msg) != self.last_device_status_msg.as_ref()
                {
                    self.last_device_status_msg = Some(msg.clone());
                    self.all_clients_announce(&msg);
                }
            }

            let mut timeout = self.output_timeout().map_or(tick, |t| t.min(tick));
            if let Some(at) = self.device_read_resume {
                timeout = timeout.min(at.saturating_duration_since(Instant::now()));
            }
            match self.poll.poll(&mut events, Some(timeout)) {
                Ok(()) => {}
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    // EINTR - signal received, loop will continue and signal
                    // will be processed on next poll iteration
                }
                Err(e) => return Err(e),
            }

            for event in events.iter() {
                self.handle_event(event)?;
            }
            trace!("Finished processing {} events", events.iter().count());

            // Process timeouts for all instances (e.g., keybind timeouts in Console)
            let results: Vec<_> = self
                .instances
                .values_mut()
                .filter_map(|c| c.tick().ok())
                .collect();
            for result in results {
                self.handle_read_result(result);
            }
            trace!("Finished processing timeouts");

            self.resume_device_reads_if_due();
            self.maybe_flush_output();

            // Check if quit was requested
            trace!("Checking quit_requested: {}", self.quit_requested);
            if self.quit_requested {
                self.flush_output();
                for client in self.instances.values_mut() {
                    client.send_queued();
                }
                info!("Quit requested - exiting hub.run()");
                return Ok(());
            }

            let now = Instant::now();
            while now.duration_since(last_tick) >= tick {
                last_tick = now;
            }
        }
    }
}

impl Drop for IoHub {
    fn drop(&mut self) {
        // Remove the RW port files on shutdown so the reservation system does
        // not attempt to connect to a port that is no longer served.
        for (cfg, label) in [
            (self.rw_config.as_ref(), "RW"),
            (self.ws_rw_config.as_ref(), "WebSocket RW"),
        ] {
            if let Some(path) = cfg.and_then(|c| c.port_file.as_ref()) {
                match std::fs::remove_file(path) {
                    Ok(()) => info!("Removed {} port file {}", label, path.display()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => error!(
                        "Failed to remove {} port file {}: {}",
                        label,
                        path.display(),
                        e
                    ),
                }
            }
        }
    }
}
