use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use blake2::{Blake2b, Digest, digest::consts::U8};
use midir::{Ignore, MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};

#[cfg(unix)]
use midir::os::unix::{VirtualInput, VirtualOutput};

use crate::{
    config::Config,
    heap::RemoteHeap,
    lights::{LightState, Rgb, frame_from_colors},
    protocol::{
        DeviceMessage, SERIAL_DUMP_REQUEST, build_begin_api_mode, build_end_api_mode, build_ping,
        build_request_topology, decode_packet_detailed, parse_serial_response,
    },
};

/// Controllers 102-119 have no assigned meaning in MIDI; button `n` is sent as `102 + n`.
const BUTTON_CC_BASE: u8 = 102;
const BUTTON_CC_LAST: u8 = 119;
const PROGRAM: &[u8] = include_bytes!("../assets/lumi_lights.bin");
const HEAP_SIZE: usize = 7200;
const ACTIVE_TICK: Duration = Duration::from_millis(5);
const IDLE_TICK: Duration = Duration::from_millis(25);
const DISCONNECTED_TICK: Duration = Duration::from_millis(200);
const PORT_SCAN_INTERVAL: Duration = Duration::from_secs(1);
const SERIAL_REQUEST_INTERVAL: Duration = Duration::from_millis(500);
const SERIAL_REQUEST_WINDOW: Duration = Duration::from_secs(5);
const TOPOLOGY_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const STARTUP_TOPOLOGY_REFRESH: Duration = Duration::from_secs(10);
const STARTUP_TOPOLOGY_INTERVAL: Duration = Duration::from_secs(2);
const API_RESET_SETTLE: Duration = Duration::from_millis(60);
const API_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const API_TIMEOUT: Duration = Duration::from_secs(6);
const PHYSICAL_SILENCE_RECONNECT: Duration = Duration::from_secs(8);
const MASTER_PING: Duration = Duration::from_millis(400);
const DNA_PING: Duration = Duration::from_millis(1666);
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_millis(200);
const SHUTDOWN_DRAIN_DELAY: Duration = Duration::from_millis(30);
const STARTUP_SWEEP_DELAY: Duration = Duration::from_millis(250);
const STARTUP_SWEEP_STEP: Duration = Duration::from_millis(30);
const STARTUP_SWEEP_LOOPS: u16 = 2;
const STARTUP_SOLID_STEPS: u16 = 18;
const STARTUP_SWEEP_COLORS: [Rgb; 6] = [
    Rgb(255, 32, 32),
    Rgb(255, 160, 0),
    Rgb(255, 255, 0),
    Rgb(0, 255, 80),
    Rgb(0, 150, 255),
    Rgb(160, 80, 255),
];

#[derive(Debug, Clone)]
enum Event {
    Physical {
        conn_id: u64,
        data: Vec<u8>,
        received_at: Instant,
    },
    Light {
        data: Vec<u8>,
        received_at: Instant,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct ShutdownSignal(mpsc::Sender<Event>);

impl ShutdownSignal {
    pub fn trigger(&self) {
        let _ = self.0.send(Event::Shutdown);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    pub local_light: bool,
    pub verbose: bool,
    pub trace: bool,
    pub no_scan: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApiState {
    NeedsReset,
    ResetSettling { sent_at: Instant },
    Activating { last_sent_at: Instant },
    Active,
}

#[derive(Debug, Clone)]
struct Device {
    uid: u64,
    topology_index: u8,
    serial: String,
    is_master: bool,
    block_index: usize,
    base_note: u8,
    api_state: ApiState,
    program_loaded: bool,
    last_ack: Instant,
    last_ping: Instant,
}

struct PhysicalConnection {
    id: u64,
    input_port_name: String,
    output_port_name: String,
    _input: MidiInputConnection<()>,
    output: MidiOutputConnection,
    connected_at: Instant,
    last_physical_rx: Instant,
    last_serial_request: Instant,
    last_topology_request: Instant,
    topology_received: bool,
}

pub struct MidiBridge {
    config: Config,
    options: RunOptions,
    trace: bool,
    started_at: Instant,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
    scan_input: MidiInput,
    scan_output: MidiOutput,
    next_conn_id: u64,
    physical: Option<PhysicalConnection>,
    last_port_scan: Option<Instant>,
    virtual_keys: MidiOutputConnection,
    _virtual_lights: MidiInputConnection<()>,
    held_virtual_notes: HashSet<u8>,
    master_serial: Option<String>,
    devices: HashMap<u64, Device>,
    index_to_uid: HashMap<u8, u64>,
    incoming_devices: Vec<(u8, String)>,
    heaps: HashMap<u64, RemoteHeap>,
    lights: LightState,
    dirty_lights: bool,
    startup_sweep: StartupSweep,
}

#[derive(Debug, Clone)]
struct StartupSweep {
    state: StartupSweepState,
    ready_at: Option<Instant>,
    last_step_at: Instant,
    step: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupSweepState {
    Waiting,
    Running,
    Done,
}

impl StartupSweep {
    fn new(now: Instant) -> Self {
        Self {
            state: StartupSweepState::Waiting,
            ready_at: None,
            last_step_at: now,
            step: 0,
        }
    }

    fn done(now: Instant) -> Self {
        Self {
            state: StartupSweepState::Done,
            ready_at: None,
            last_step_at: now,
            step: 0,
        }
    }

    fn arm(&mut self, now: Instant) {
        if self.state == StartupSweepState::Waiting && self.ready_at.is_none() {
            self.ready_at = Some(now + STARTUP_SWEEP_DELAY);
        }
    }

    fn restart(&mut self, now: Instant) {
        self.state = StartupSweepState::Waiting;
        self.ready_at = None;
        self.last_step_at = now;
        self.step = 0;
    }

    fn finish(&mut self) {
        self.state = StartupSweepState::Done;
        self.ready_at = None;
    }
}

impl MidiBridge {
    pub fn run(
        config: Config,
        options: RunOptions,
        install_shutdown: impl FnOnce(ShutdownSignal) -> Result<()>,
    ) -> Result<()> {
        let (tx, rx) = mpsc::channel::<Event>();
        install_shutdown(ShutdownSignal(tx.clone()))?;

        let (virtual_keys, virtual_lights) = create_virtual_ports(&config, tx.clone())?;
        let scan_input = MidiInput::new("lumi-bridge-scanner-in")
            .context("could not initialize MIDI input scanner")?;
        let scan_output = MidiOutput::new("lumi-bridge-scanner-out")
            .context("could not initialize MIDI output scanner")?;

        let key_count = config.key_count;
        let now = Instant::now();
        let mut bridge = Self {
            config,
            options,
            trace: options.trace || std::env::var_os("LUMI_BRIDGE_TRACE").is_some(),
            started_at: now,
            tx,
            rx,
            scan_input,
            scan_output,
            next_conn_id: 1,
            physical: None,
            last_port_scan: None,
            virtual_keys,
            _virtual_lights: virtual_lights,
            held_virtual_notes: HashSet::new(),
            master_serial: None,
            devices: HashMap::new(),
            index_to_uid: HashMap::new(),
            incoming_devices: Vec::new(),
            heaps: HashMap::new(),
            lights: LightState::new(key_count),
            dirty_lights: true,
            startup_sweep: if options.no_scan {
                StartupSweep::done(now)
            } else {
                StartupSweep::new(now)
            },
        };

        if bridge.options.verbose || bridge.trace {
            log_line(&format!(
                "select this as music input:  {}",
                bridge.config.input_port
            ));
            log_line(&format!(
                "select this as light output: {}",
                bridge.config.lights_port
            ));
            log_line(&format!(
                "running native Rust bridge (trace={}); press Ctrl+C to stop",
                bridge.trace
            ));
        }

        bridge.try_connect_physical(now);
        if bridge.physical.is_none() && bridge.options.verbose {
            log_line(&format!(
                "waiting for physical MIDI device matching {:?}...",
                bridge.config.lumi_port
            ));
        }

        bridge.event_loop()
    }

    fn event_loop(&mut self) -> Result<()> {
        loop {
            let timeout = self.next_wait_duration();
            let mut shutdown_requested = false;

            match self.rx.recv_timeout(timeout) {
                Ok(event) => {
                    if self.handle_event(event) {
                        shutdown_requested = true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }

            if !shutdown_requested {
                while let Ok(event) = self.rx.try_recv() {
                    if self.handle_event(event) {
                        shutdown_requested = true;
                        break;
                    }
                }
            }

            if shutdown_requested {
                self.shutdown_gracefully();
                break;
            }

            let now = Instant::now();
            self.poll_physical_ports(now);

            if self.physical.is_some() {
                self.request_discovery_if_needed(now);
                self.drive_api_handshake(now);
                self.send_pings(now);
                self.check_timeouts(now);
                self.update_program_loaded_flags(now);
                self.update_startup_sweep(now);

                if self.startup_sweep.state == StartupSweepState::Done {
                    if self.lights.expire_blinks() {
                        self.dirty_lights = true;
                    }
                    if self.dirty_lights && self.any_program_loaded() {
                        self.write_light_frames();
                        self.dirty_lights = false;
                    }
                }
                self.flush_all_heaps(now);
            }
        }
        Ok(())
    }

    fn next_wait_duration(&self) -> Duration {
        if self.physical.is_none() {
            return DISCONNECTED_TICK;
        }
        if self.startup_sweep.state == StartupSweepState::Running
            || self.lights.has_pending_blinks()
            || self.heaps.values().any(|heap| !heap.is_idle())
            || self
                .devices
                .values()
                .any(|device| device.api_state != ApiState::Active)
        {
            return ACTIVE_TICK;
        }
        IDLE_TICK
    }

    /// Returns `true` when shutdown was requested.
    fn handle_event(&mut self, event: Event) -> bool {
        match event {
            Event::Shutdown => true,
            Event::Physical {
                conn_id,
                data,
                received_at,
            } => {
                if self.physical.as_ref().is_some_and(|conn| conn.id == conn_id) {
                    self.handle_physical(&data, received_at);
                }
                false
            }
            Event::Light { data, received_at } => {
                self.handle_light(&data, received_at);
                false
            }
        }
    }

    fn poll_physical_ports(&mut self, now: Instant) {
        if self
            .last_port_scan
            .is_some_and(|last| now.duration_since(last) < PORT_SCAN_INTERVAL)
        {
            return;
        }
        self.last_port_scan = Some(now);
        pump_coremidi_runloop();

        match self.physical.as_ref() {
            None => self.try_connect_physical(now),
            Some(conn) => {
                if !self.port_pair_exists(&conn.input_port_name, &conn.output_port_name) {
                    self.disconnect_physical("device unplugged", now);
                } else if now.duration_since(conn.last_physical_rx) >= PHYSICAL_SILENCE_RECONNECT {
                    self.disconnect_physical("physical port unresponsive; reconnecting", now);
                    self.try_connect_physical(now);
                }
            }
        }
    }

    fn try_connect_physical(&mut self, now: Instant) {
        self.last_port_scan = Some(now);
        let Some((input_port_name, output_port_name, input_port, output_port)) =
            self.find_matching_physical_ports()
        else {
            return;
        };

        let mut physical_input = match MidiInput::new("lumi-bridge-blocks-input") {
            Ok(api) => api,
            Err(err) => {
                if self.options.verbose {
                    eprintln!("could not initialize MIDI input: {err}");
                }
                return;
            }
        };
        physical_input.ignore(Ignore::None);

        let conn_id = self.next_conn_id;
        self.next_conn_id = self.next_conn_id.wrapping_add(1).max(1);

        let event_tx = self.tx.clone();
        let input_conn = match physical_input.connect(
            &input_port,
            "lumi-bridge-blocks-input",
            move |_timestamp, data, _| {
                let _ = event_tx.send(Event::Physical {
                    conn_id,
                    data: data.to_vec(),
                    received_at: Instant::now(),
                });
            },
            (),
        ) {
            Ok(conn) => conn,
            Err(err) => {
                if self.options.verbose {
                    eprintln!("could not open physical input {input_port_name:?}: {err}");
                }
                return;
            }
        };

        let output_api = match MidiOutput::new("lumi-bridge-blocks-output") {
            Ok(api) => api,
            Err(err) => {
                if self.options.verbose {
                    eprintln!("could not initialize MIDI output: {err}");
                }
                return;
            }
        };
        let output_conn = match output_api.connect(&output_port, "lumi-bridge-blocks-output") {
            Ok(conn) => conn,
            Err(err) => {
                if self.options.verbose {
                    eprintln!("could not open physical output {output_port_name:?}: {err}");
                }
                return;
            }
        };

        self.reset_device_session(now);
        self.physical = Some(PhysicalConnection {
            id: conn_id,
            input_port_name: input_port_name.clone(),
            output_port_name: output_port_name.clone(),
            _input: input_conn,
            output: output_conn,
            connected_at: now,
            last_physical_rx: now,
            last_serial_request: now,
            last_topology_request: now,
            topology_received: false,
        });

        if self.options.verbose {
            if input_port_name == output_port_name {
                log_line(&format!("connected to physical MIDI port: {input_port_name}"));
            } else {
                log_line(&format!(
                    "connected to physical MIDI ports: in={input_port_name:?}, out={output_port_name:?}"
                ));
            }
        }

        if self.send_physical(SERIAL_DUMP_REQUEST, now) {
            let _ = self.send_physical(&build_request_topology(0), now);
        }
    }

    fn disconnect_physical(&mut self, reason: &str, now: Instant) {
        let Some(conn) = self.physical.take() else {
            return;
        };
        drop(conn);

        self.release_all_virtual_notes();
        self.lights.clear_local();
        self.reset_device_session(now);

        if self.options.verbose {
            log_line(&format!(
                "disconnected from physical MIDI port ({reason}); waiting for {:?}...",
                self.config.lumi_port
            ));
        }
    }

    fn reset_device_session(&mut self, now: Instant) {
        self.master_serial = None;
        self.devices.clear();
        self.index_to_uid.clear();
        self.incoming_devices.clear();
        self.heaps.clear();
        self.dirty_lights = true;
        self.startup_sweep = if self.options.no_scan {
            StartupSweep::done(now)
        } else {
            StartupSweep::new(now)
        };
    }

    fn request_discovery_if_needed(&mut self, now: Instant) {
        let (need_serial, need_topology) = {
            let Some(conn) = self.physical.as_mut() else {
                return;
            };

            let need_serial = self.master_serial.is_none()
                && now.duration_since(conn.connected_at) <= SERIAL_REQUEST_WINDOW
                && now.duration_since(conn.last_serial_request) >= SERIAL_REQUEST_INTERVAL;
            if need_serial {
                conn.last_serial_request = now;
            }

            let need_topology = if self.devices.is_empty() || !conn.topology_received {
                now.duration_since(conn.last_topology_request) >= TOPOLOGY_RETRY_INTERVAL
            } else {
                now.duration_since(conn.connected_at) <= STARTUP_TOPOLOGY_REFRESH
                    && now.duration_since(conn.last_topology_request) >= STARTUP_TOPOLOGY_INTERVAL
            };
            if need_topology {
                conn.last_topology_request = now;
            }

            (need_serial, need_topology)
        };

        if need_serial && !self.send_physical(SERIAL_DUMP_REQUEST, now) {
            return;
        }
        if need_topology {
            let _ = self.send_physical(&build_request_topology(0), now);
        }
    }

    fn handle_physical(&mut self, data: &[u8], received_at: Instant) {
        let now = Instant::now();
        let queue_us = now.duration_since(received_at).as_micros();
        if let Some(conn) = self.physical.as_mut() {
            conn.last_physical_rx = now;
        }
        if let Some(serial) = parse_serial_response(data) {
            if self.trace {
                self.trace_line(
                    now,
                    &format!(
                        "PHY_RX q={queue_us}us len={} serial={serial} hex=[{}]",
                        data.len(),
                        format_hex(data)
                    ),
                );
            }
            if self.master_serial.is_none() {
                if self.options.verbose {
                    log_line(&format!("master serial: {serial}"));
                }
                self.master_serial = Some(serial);
                // Re-apply master/block ordering if topology already arrived.
                if !self.devices.is_empty() {
                    self.recompute_device_assignments();
                }
            }
            return;
        }

        let decoded = match decode_packet_detailed(data) {
            Ok(decoded) => {
                if self.trace {
                    let is_plain_ack = decoded.issue.is_none()
                        && decoded.messages.len() == 1
                        && matches!(decoded.messages[0], DeviceMessage::PacketAck { .. });
                    let is_zero_aftertouch = decoded.issue.is_none()
                        && decoded.messages.len() == 1
                        && matches!(
                            decoded.messages[0],
                            DeviceMessage::ProgramEvent { data: [2, _, 0], .. }
                        );
                    if is_zero_aftertouch {
                        // Skip zero-pressure aftertouch spam while holding a key.
                    } else if is_plain_ack {
                        self.trace_line(
                            now,
                            &format!(
                                "PHY_RX q={queue_us}us dev={:?} ts={:?} len={} msgs={:?}",
                                decoded.device_index,
                                decoded.timestamp,
                                data.len(),
                                decoded.messages
                            ),
                        );
                    } else {
                        self.trace_line(
                            now,
                            &format!(
                                "PHY_RX q={queue_us}us dev={:?} ts={:?} len={} msgs={:?} issue={:?} hex=[{}]",
                                decoded.device_index,
                                decoded.timestamp,
                                data.len(),
                                decoded.messages,
                                decoded.issue,
                                format_hex(data)
                            ),
                        );
                    }
                }
                decoded
            }
            Err(err) => {
                if self.options.verbose || self.trace {
                    self.trace_line(
                        now,
                        &format!(
                            "PHY_RX_ERR q={queue_us}us len={} err={err} hex=[{}]",
                            data.len(),
                            format_hex(data)
                        ),
                    );
                }
                return;
            }
        };

        for message in decoded.messages {
            match message {
                DeviceMessage::TopologyBegin => self.incoming_devices.clear(),
                DeviceMessage::TopologyExtend => {}
                DeviceMessage::TopologyDevice { index, serial, .. } => {
                    if serial.starts_with("LKB")
                        && !self
                            .incoming_devices
                            .iter()
                            .any(|(_, existing)| existing == &serial)
                    {
                        self.incoming_devices.push((index, serial));
                    }
                }
                DeviceMessage::TopologyEnd => self.commit_topology(now),
                DeviceMessage::PacketAck {
                    device_index,
                    counter,
                } => self.handle_ack(device_index, counter, now),
                DeviceMessage::ProgramEvent { device_index, data } => {
                    self.handle_program_event(device_index, data, now);
                }
                DeviceMessage::Button {
                    device_index,
                    id,
                    pressed,
                } => self.handle_button(device_index, id, pressed, now),
                DeviceMessage::ApiActivity { device_index } => {
                    self.mark_api_activity(device_index, false, now);
                }
            }
        }
    }

    fn commit_topology(&mut self, now: Instant) {
        if let Some(conn) = self.physical.as_mut() {
            conn.topology_received = true;
        }

        let incoming = self.incoming_devices.clone();
        let incoming_uids: HashSet<u64> = incoming
            .iter()
            .map(|(_, serial)| uid_from_serial(serial))
            .collect();

        // Prune detached DNA blocks cleanly.
        let removed_uids: Vec<u64> = self
            .devices
            .keys()
            .copied()
            .filter(|uid| !incoming_uids.contains(uid))
            .collect();
        for uid in removed_uids {
            if let Some(removed) = self.devices.remove(&uid) {
                if self.options.verbose {
                    log_line(&format!("topology: removed LUMI block {}", removed.serial));
                }
                self.release_virtual_notes_in_range(
                    removed.base_note,
                    removed.base_note.saturating_add(self.config.key_count),
                );
            }
            self.heaps.remove(&uid);
        }

        self.index_to_uid.clear();
        let serials: Vec<String> = incoming.iter().map(|(_, serial)| serial.clone()).collect();
        let assignments = assign_block_indices(
            &serials,
            self.master_serial.as_deref(),
            &self.config.serial_order,
        );

        let mut added_device = false;
        let mut layout_changed = false;

        for (topology_index, serial) in incoming {
            let uid = uid_from_serial(&serial);
            let block_index = *assignments.get(&serial).unwrap_or(&0);
            let base_note = self
                .config
                .base_note
                .saturating_add((block_index as u8).saturating_mul(self.config.block_span));
            let is_master = self
                .master_serial
                .as_ref()
                .map(|master| master == &serial)
                .unwrap_or(block_index == 0);

            self.index_to_uid.insert(topology_index, uid);
            match self.devices.entry(uid) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let device = entry.get_mut();
                    if device.topology_index != topology_index
                        || device.base_note != base_note
                        || device.block_index != block_index
                        || device.is_master != is_master
                    {
                        layout_changed = true;
                        device.topology_index = topology_index;
                        device.block_index = block_index;
                        device.base_note = base_note;
                        device.is_master = is_master;
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    added_device = true;
                    entry.insert(Device {
                        uid,
                        topology_index,
                        serial,
                        is_master,
                        block_index,
                        base_note,
                        api_state: ApiState::NeedsReset,
                        program_loaded: false,
                        last_ack: now,
                        last_ping: now,
                    });
                }
            }
        }

        if added_device || layout_changed {
            self.dirty_lights = true;
            if self.options.verbose {
                let mut summary: Vec<_> = self
                    .devices
                    .values()
                    .map(|d| (d.base_note, d.serial.as_str(), d.topology_index))
                    .collect();
                summary.sort_by_key(|(base, _, _)| *base);
                log_line(&format!(
                    "topology: {} LUMI block(s): {:?}",
                    summary.len(),
                    summary
                ));
            }
        }

        if added_device && !self.options.no_scan && self.startup_sweep.state != StartupSweepState::Waiting {
            self.startup_sweep.restart(now);
        }
    }

    fn recompute_device_assignments(&mut self) {
        let serials: Vec<String> = self.devices.values().map(|d| d.serial.clone()).collect();
        let assignments = assign_block_indices(
            &serials,
            self.master_serial.as_deref(),
            &self.config.serial_order,
        );
        let mut changed = false;
        for device in self.devices.values_mut() {
            let block_index = *assignments.get(&device.serial).unwrap_or(&0);
            let base_note = self
                .config
                .base_note
                .saturating_add((block_index as u8).saturating_mul(self.config.block_span));
            let is_master = self
                .master_serial
                .as_ref()
                .map(|master| master == &device.serial)
                .unwrap_or(block_index == 0);
            if device.block_index != block_index
                || device.base_note != base_note
                || device.is_master != is_master
            {
                device.block_index = block_index;
                device.base_note = base_note;
                device.is_master = is_master;
                changed = true;
            }
        }
        if changed {
            self.dirty_lights = true;
        }
    }

    fn drive_api_handshake(&mut self, now: Instant) {
        let mut ordered_uids: Vec<u64> = self.devices.keys().copied().collect();
        ordered_uids.sort_by_key(|uid| {
            let d = &self.devices[uid];
            (!d.is_master, d.base_note)
        });

        let mut actions = Vec::new();
        for uid in ordered_uids {
            let Some(device) = self.devices.get_mut(&uid) else {
                continue;
            };
            match device.api_state {
                ApiState::NeedsReset => {
                    actions.push((device.topology_index, true));
                    device.api_state = ApiState::ResetSettling { sent_at: now };
                }
                ApiState::ResetSettling { sent_at } => {
                    if now.duration_since(sent_at) >= API_RESET_SETTLE {
                        actions.push((device.topology_index, false));
                        device.api_state = ApiState::Activating { last_sent_at: now };
                    }
                }
                ApiState::Activating { last_sent_at } => {
                    if now.duration_since(last_sent_at) >= API_RETRY_INTERVAL {
                        actions.push((device.topology_index, false));
                        device.api_state = ApiState::Activating { last_sent_at: now };
                    }
                }
                ApiState::Active => {}
            }
        }

        for (index, (topology_index, is_end_api)) in actions.into_iter().enumerate() {
            if index > 0 {
                thread::sleep(Duration::from_millis(10));
            }
            let packet = if is_end_api {
                build_end_api_mode(topology_index)
            } else {
                build_begin_api_mode(topology_index)
            };
            if !self.send_physical(&packet, now) {
                break;
            }
        }
    }

    fn handle_ack(&mut self, device_index: u8, counter: u16, now: Instant) {
        let Some(uid) = self.mark_api_activity(device_index, true, now) else {
            return;
        };
        if let Some(heap) = self.heaps.get_mut(&uid) {
            heap.handle_ack(counter);
        }
        self.update_program_loaded_flags(now);
        self.flush_all_heaps(now);
    }

    /// Records API activity for a device once it is in `Activating` or `Active` state.
    /// Ignores stale messages received during `NeedsReset` / `ResetSettling`.
    ///
    /// Only a packet ack completes the activation. Other messages can still come from the block's
    /// previous program; writing the heap before the block has acked `beginAPIMode` makes it drop
    /// the first packet, and that late ack then looks like the ack of the dropped packet.
    fn mark_api_activity(
        &mut self,
        device_index: u8,
        is_ack: bool,
        now: Instant,
    ) -> Option<u64> {
        let Some(uid) = self.index_to_uid.get(&device_index).copied() else {
            // Unknown topology index while connected: ask for a fresh topology.
            let _ = self.send_physical(&build_request_topology(0), now);
            return None;
        };

        let became_active = {
            let Some(device) = self.devices.get_mut(&uid) else {
                return None;
            };
            match device.api_state {
                state if !accepts_activity(state, is_ack) => return None,
                ApiState::NeedsReset
                | ApiState::ResetSettling { .. }
                | ApiState::Activating { .. } => {
                    device.api_state = ApiState::Active;
                    device.program_loaded = false;
                    device.last_ack = now;
                    device.last_ping = now;
                    true
                }
                ApiState::Active => {
                    device.last_ack = now;
                    false
                }
            }
        };

        if became_active {
            self.install_program(uid);
        }
        Some(uid)
    }

    fn install_program(&mut self, uid: u64) {
        let Some(device) = self.devices.get(&uid) else {
            return;
        };
        let mut heap = RemoteHeap::new(HEAP_SIZE);
        heap.set_bytes(0, PROGRAM);
        heap.set_bytes(PROGRAM.len(), &self.lights.frame_bytes(device.base_note));
        if self.options.verbose {
            log_line(&format!(
                "queued LUMI LED program: {} bytes for {} (notes {}-{})",
                PROGRAM.len(),
                device.serial,
                device.base_note,
                device.base_note + self.config.key_count - 1
            ));
        }
        self.heaps.insert(uid, heap);
    }

    fn update_program_loaded_flags(&mut self, now: Instant) {
        let mut newly_loaded = Vec::new();
        for device in self.devices.values_mut() {
            if device.api_state != ApiState::Active || device.program_loaded {
                continue;
            }
            if self
                .heaps
                .get(&device.uid)
                .is_some_and(RemoteHeap::is_idle)
            {
                device.program_loaded = true;
                newly_loaded.push((device.serial.clone(), device.base_note));
            }
        }

        if !newly_loaded.is_empty() {
            if self.options.verbose {
                for (serial, base_note) in newly_loaded {
                    log_line(&format!(
                        "loaded Littlefoot program on {} (notes {}-{})",
                        serial,
                        base_note,
                        base_note + self.config.key_count - 1
                    ));
                }
            }
            if self.options.no_scan || self.lights.has_active_notes() {
                self.startup_sweep.finish();
                self.dirty_lights = true;
            } else if self.all_programs_loaded() {
                self.startup_sweep.arm(now);
            }
        }
    }

    fn any_program_loaded(&self) -> bool {
        self.devices
            .values()
            .any(|device| device.api_state == ApiState::Active && device.program_loaded)
    }

    fn all_programs_loaded(&self) -> bool {
        !self.devices.is_empty()
            && self
                .devices
                .values()
                .all(|device| device.api_state == ApiState::Active && device.program_loaded)
    }

    /// Forwards the control buttons (not the piano keys) as undefined MIDI controllers.
    fn handle_button(&mut self, device_index: u8, id: u16, pressed: bool, now: Instant) {
        self.mark_api_activity(device_index, false, now);
        let Some(message) = button_message(id, pressed) else {
            return;
        };
        let result = self.virtual_keys.send(&message);
        if self.trace {
            self.trace_line(
                now,
                &format!(
                    "BUTTON dev={device_index} id={id} pressed={pressed} ok={}",
                    result.is_ok()
                ),
            );
        }
    }

    fn handle_program_event(&mut self, device_index: u8, data: [u32; 3], now: Instant) {
        let Some(uid) = self.mark_api_activity(device_index, false, now) else {
            if self.trace {
                self.trace_line(
                    now,
                    &format!("KEY_DROP dev={device_index} raw={data:?} reason=no_active_uid"),
                );
            }
            return;
        };
        let Some(device) = self.devices.get(&uid) else {
            return;
        };
        let serial = device.serial.clone();
        let base_note = device.base_note;
        let event_type = data[0];
        let key_index = data[1] as u8;
        let value = data[2].min(127) as u8;
        let note = base_note.saturating_add(key_index).min(127);
        match event_type {
            1 => {
                let vel = value.max(1);
                let res = self.virtual_keys.send(&[0x90, note, vel]);
                if self.trace {
                    self.trace_line(
                        now,
                        &format!(
                            "KEY_TX ON  serial={serial} dev={device_index} key={key_index} base={base_note} note={note} vel={vel} raw={data:?} ok={}",
                            res.is_ok()
                        ),
                    );
                }
                self.held_virtual_notes.insert(note);
                if self.options.local_light {
                    self.lights.local_note_on(note);
                    self.dirty_lights = true;
                }
            }
            0 => {
                let res = self.virtual_keys.send(&[0x80, note, value]);
                if self.trace {
                    self.trace_line(
                        now,
                        &format!(
                            "KEY_TX OFF serial={serial} dev={device_index} key={key_index} base={base_note} note={note} vel={value} raw={data:?} ok={}",
                            res.is_ok()
                        ),
                    );
                }
                self.held_virtual_notes.remove(&note);
                if self.options.local_light {
                    self.lights.local_note_off(note);
                    self.dirty_lights = true;
                }
            }
            2 => {
                // Polyphonic pressure/aftertouch from Littlefoot; ignore zero-pressure idle chatter.
                if self.trace && value > 0 {
                    self.trace_line(
                        now,
                        &format!(
                            "KEY_AT serial={serial} dev={device_index} key={key_index} note={note} pressure={value}"
                        ),
                    );
                }
            }
            _ => {
                if self.trace {
                    self.trace_line(
                        now,
                        &format!(
                            "KEY_UNK serial={serial} dev={device_index} raw={data:?}"
                        ),
                    );
                }
            }
        }
    }

    fn handle_light(&mut self, data: &[u8], received_at: Instant) {
        let now = Instant::now();
        if self.trace {
            let queue_us = now.duration_since(received_at).as_micros();
            self.trace_line(
                now,
                &format!("LIGHT_RX q={queue_us}us hex=[{}]", format_hex(data)),
            );
        }
        let Some(status) = data.first().copied() else {
            return;
        };
        let channel = status & 0x0f;
        let mut received_note_on = false;
        match status & 0xf0 {
            0x90 if data.len() >= 3 && data[2] > 0 => {
                self.lights.note_on(channel, data[1]);
                received_note_on = true;
            }
            0x80 if data.len() >= 2 => self.lights.note_off(channel, data[1]),
            0x90 if data.len() >= 2 => self.lights.note_off(channel, data[1]),
            0xb0 if data.len() >= 2 && matches!(data[1], 120 | 121 | 123) => self.lights.clear(),
            _ => return,
        }
        // If an app starts sending live note lights while the startup sweep is running,
        // hand control to the app immediately once the Littlefoot program is loaded.
        if received_note_on
            && self.startup_sweep.state != StartupSweepState::Done
            && self.any_program_loaded()
        {
            self.startup_sweep.finish();
        }
        self.dirty_lights = true;
    }

    fn update_startup_sweep(&mut self, now: Instant) {
        if !self.all_programs_loaded() {
            return;
        }

        match self.startup_sweep.state {
            StartupSweepState::Waiting => {
                if !self.heaps_are_idle() {
                    return;
                }
                self.startup_sweep.arm(now);
                if self
                    .startup_sweep
                    .ready_at
                    .is_some_and(|ready_at| now >= ready_at)
                {
                    self.startup_sweep.state = StartupSweepState::Running;
                    self.startup_sweep.last_step_at = now;
                    self.startup_sweep.step = 0;
                    if self.options.verbose {
                        log_line(&format!(
                            "startup LED scan: {} block(s), {} multi-color loop(s)",
                            self.devices.len(),
                            STARTUP_SWEEP_LOOPS
                        ));
                    }
                    self.write_startup_sweep_frame();
                }
            }
            StartupSweepState::Running => {
                if now.duration_since(self.startup_sweep.last_step_at) < STARTUP_SWEEP_STEP {
                    return;
                }
                if !self.heaps_are_idle() {
                    return;
                }
                self.startup_sweep.last_step_at = now;
                self.startup_sweep.step += 1;

                let total_steps = STARTUP_SOLID_STEPS
                    + self.devices.len() as u16
                        * self.config.key_count as u16
                        * STARTUP_SWEEP_LOOPS;
                if self.startup_sweep.step >= total_steps {
                    self.startup_sweep.finish();
                    self.dirty_lights = true;
                    self.write_light_frames();
                    if self.options.verbose {
                        log_line("startup LED scan complete");
                    }
                } else {
                    self.write_startup_sweep_frame();
                }
            }
            StartupSweepState::Done => {}
        }
    }

    fn write_startup_sweep_frame(&mut self) {
        let mut devices: Vec<_> = self.devices.values().cloned().collect();
        devices.sort_by_key(|device| device.base_note);

        if devices.is_empty() {
            return;
        }

        let keys_per_block = self.config.key_count as u16;
        let block_count = devices.len() as u16;
        let sweep_step = self.startup_sweep.step.saturating_sub(STARTUP_SOLID_STEPS);
        let position = sweep_step % (block_count * keys_per_block);
        let active_block = position / keys_per_block;
        let active_key = (position % keys_per_block) as u8;
        let solid_intro = self.startup_sweep.step < STARTUP_SOLID_STEPS;

        for (block_index, device) in devices.iter().enumerate() {
            let is_active_block = block_index as u16 == active_block;
            let block_color = STARTUP_SWEEP_COLORS[block_index % STARTUP_SWEEP_COLORS.len()];
            let next_color = STARTUP_SWEEP_COLORS[(block_index + 1) % STARTUP_SWEEP_COLORS.len()];
            let frame = frame_from_colors(self.config.key_count, |key| {
                if solid_intro {
                    block_color
                } else if is_active_block && key == active_key {
                    Rgb(255, 255, 255)
                } else if is_active_block && key.abs_diff(active_key) <= 1 {
                    block_color
                } else if is_active_block && key.abs_diff(active_key) <= 3 {
                    dim(block_color, 4)
                } else if is_active_block {
                    dim(next_color, 10)
                } else {
                    dim(block_color, 16)
                }
            });

            if let Some(heap) = self.heaps.get_mut(&device.uid) {
                heap.set_bytes(PROGRAM.len(), &frame);
            }
        }
    }

    fn heaps_are_idle(&self) -> bool {
        self.devices
            .values()
            .all(|device| self.heaps.get(&device.uid).is_some_and(RemoteHeap::is_idle))
    }

    fn write_light_frames(&mut self) {
        for device in self.devices.values() {
            if device.api_state != ApiState::Active || !device.program_loaded {
                continue;
            }
            if let Some(heap) = self.heaps.get_mut(&device.uid) {
                heap.set_bytes(PROGRAM.len(), &self.lights.frame_bytes(device.base_note));
            }
        }
    }

    fn flush_all_heaps(&mut self, now: Instant) {
        let mut devices: Vec<_> = self.devices.values().cloned().collect();
        devices.sort_by_key(|device| device.base_note);

        for device in devices {
            if device.api_state != ApiState::Active {
                continue;
            }
            let uid = device.uid;
            let topology_index = device.topology_index;

            let packet = match self.heaps.get_mut(&uid) {
                Some(heap) => {
                    if let Some(retransmit) = heap.get_retransmit(now) {
                        Some(retransmit)
                    } else if heap.in_flight_count() == 0 {
                        heap.send_changes(topology_index, now)
                    } else {
                        None
                    }
                }
                None => None,
            };

            if let Some(packet) = packet {
                if !self.send_physical(&packet, now) {
                    return;
                }
            }
        }
    }

    fn send_pings(&mut self, now: Instant) {
        let mut packets = Vec::new();
        for device in self.devices.values_mut() {
            if device.api_state != ApiState::Active {
                continue;
            }
            let interval = if device.is_master {
                MASTER_PING
            } else {
                DNA_PING
            };
            if now.duration_since(device.last_ping) >= interval {
                packets.push(build_ping(device.topology_index));
                device.last_ping = now;
            }
        }
        for packet in packets {
            if !self.send_physical(&packet, now) {
                return;
            }
        }
    }

    fn check_timeouts(&mut self, now: Instant) {
        let expired: Vec<u64> = self
            .devices
            .values()
            .filter(|device| {
                device.api_state == ApiState::Active
                    && now.duration_since(device.last_ack) >= API_TIMEOUT
            })
            .map(|device| device.uid)
            .collect();

        if expired.is_empty() {
            return;
        }

        for uid in expired {
            if let Some(device) = self.devices.get_mut(&uid) {
                if self.options.verbose {
                    log_line(&format!("api timeout: {} — resetting API session", device.serial));
                }
                device.api_state = ApiState::NeedsReset;
                device.program_loaded = false;
                let base = device.base_note;
                let end = base.saturating_add(self.config.key_count);
                self.release_virtual_notes_in_range(base, end);
            }
            self.heaps.remove(&uid);
        }

        // Check if the port disappeared before attempting to re-request topology.
        if let Some((in_name, out_name)) = self
            .physical
            .as_ref()
            .map(|conn| (conn.input_port_name.clone(), conn.output_port_name.clone()))
        {
            if !self.port_pair_exists(&in_name, &out_name) {
                self.disconnect_physical("device timed out and port disappeared", now);
                return;
            }
        }

        let _ = self.send_physical(&build_request_topology(0), now);
    }

    fn shutdown_gracefully(&mut self) {
        if self.options.verbose {
            log_line("shutting down lumi-bridge gracefully...");
        }
        self.release_all_virtual_notes();

        if self.physical.is_some() {
            let dark_frame = frame_from_colors(self.config.key_count, |_| Rgb(0, 0, 0));
            let active_devices: Vec<(u64, u8)> = self
                .devices
                .values()
                .filter(|device| device.api_state == ApiState::Active)
                .map(|device| (device.uid, device.topology_index))
                .collect();

            for (uid, _) in &active_devices {
                if let Some(heap) = self.heaps.get_mut(uid) {
                    heap.set_bytes(PROGRAM.len(), &dark_frame);
                }
            }

            // Briefly flush dark frames and drain ACKs so every connected block clears cleanly.
            let deadline = Instant::now() + SHUTDOWN_FLUSH_TIMEOUT;
            while Instant::now() < deadline && self.physical.is_some() {
                let now = Instant::now();
                self.flush_all_heaps(now);
                if active_devices
                    .iter()
                    .all(|(uid, _)| self.heaps.get(uid).is_none_or(RemoteHeap::is_idle))
                {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                match self.rx.recv_timeout(remaining.min(ACTIVE_TICK)) {
                    Ok(Event::Physical {
                        conn_id,
                        data,
                        received_at,
                    }) => {
                        if self.physical.as_ref().is_some_and(|conn| conn.id == conn_id) {
                            self.handle_physical(&data, received_at);
                        }
                    }
                    Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }

            // Exit API mode on every active device so hardware returns immediately to standalone mode.
            let now = Instant::now();
            for (_, topology_index) in active_devices {
                if !self.send_physical(&build_end_api_mode(topology_index), now) {
                    break;
                }
            }

            // Allow CoreMIDI / ALSA output queue to drain before closing connections.
            thread::sleep(SHUTDOWN_DRAIN_DELAY);
        }

        self.physical = None;
    }

    fn release_all_virtual_notes(&mut self) {
        for note in self.held_virtual_notes.drain() {
            let _ = self.virtual_keys.send(&[0x80, note, 0]);
        }
        let _ = self.virtual_keys.send(&[0xb0, 123, 0]);
    }

    fn release_virtual_notes_in_range(&mut self, start: u8, end_exclusive: u8) {
        let to_release: Vec<u8> = self
            .held_virtual_notes
            .iter()
            .copied()
            .filter(|note| *note >= start && *note < end_exclusive)
            .collect();
        for note in to_release {
            self.held_virtual_notes.remove(&note);
            let _ = self.virtual_keys.send(&[0x80, note, 0]);
        }
    }

    /// Sends raw MIDI bytes to the physical device; on failure, tears down the physical
    /// connection gracefully and returns `false` instead of terminating the bridge.
    fn send_physical(&mut self, data: &[u8], now: Instant) -> bool {
        let result = match self.physical.as_mut() {
            Some(conn) => conn.output.send(data),
            None => return false,
        };
        if self.trace {
            let dev_idx = data.get(5).map(|b| b & 0x3f);
            let msg_kind = data.get(6).copied();
            // Skip logging pure ping packets (len 10, cmd=0x01, ping=0x03) unless send failed.
            let is_ping = data.len() == 10 && msg_kind == Some(0x01) && data.get(7) == Some(&0x03);
            if !is_ping || result.is_err() {
                self.trace_line(
                    now,
                    &format!(
                        "PHY_TX dev={dev_idx:?} len={} ok={} hex=[{}]",
                        data.len(),
                        result.is_ok(),
                        format_hex(data)
                    ),
                );
            }
        }
        if let Err(err) = result {
            self.disconnect_physical(&format!("MIDI send error: {err}"), now);
            return false;
        }
        true
    }

    fn trace_line(&self, now: Instant, message: &str) {
        let elapsed = now.duration_since(self.started_at);
        log_line(&format!(
            "[+{:06}.{:03}s] {message}",
            elapsed.as_secs(),
            elapsed.subsec_millis()
        ));
    }
    fn find_matching_physical_ports(
        &self,
    ) -> Option<(String, String, midir::MidiInputPort, midir::MidiOutputPort)> {
        let inputs: Vec<(String, midir::MidiInputPort)> = self
            .scan_input
            .ports()
            .into_iter()
            .filter_map(|port| {
                let name = self.scan_input.port_name(&port).ok()?;
                if name == self.config.input_port || name == self.config.lights_port {
                    return None;
                }
                if name.contains(&self.config.lumi_port) {
                    Some((name, port))
                } else {
                    None
                }
            })
            .collect();

        let outputs: Vec<(String, midir::MidiOutputPort)> = self
            .scan_output
            .ports()
            .into_iter()
            .filter_map(|port| {
                let name = self.scan_output.port_name(&port).ok()?;
                if name == self.config.input_port || name == self.config.lights_port {
                    return None;
                }
                if name.contains(&self.config.lumi_port) {
                    Some((name, port))
                } else {
                    None
                }
            })
            .collect();

        // Prefer an exact input/output port name match (avoids mixing USB and Bluetooth ports).
        for (in_name, in_port) in &inputs {
            if let Some((out_name, out_port)) =
                outputs.iter().find(|(out_name, _)| out_name == in_name)
            {
                return Some((
                    in_name.clone(),
                    out_name.clone(),
                    in_port.clone(),
                    out_port.clone(),
                ));
            }
        }

        // Fallback when a driver suffixes input/output names differently (e.g. "... In" / "... Out").
        let (in_name, in_port) = inputs.into_iter().next()?;
        let (out_name, out_port) = outputs.into_iter().next()?;
        Some((in_name, out_name, in_port, out_port))
    }

    fn port_pair_exists(&self, input_port_name: &str, output_port_name: &str) -> bool {
        pump_coremidi_runloop();
        let has_in = self.scan_input.ports().iter().any(|port| {
            self.scan_input
                .port_name(port)
                .is_ok_and(|name| name == input_port_name)
        });
        let has_out = self.scan_output.ports().iter().any(|port| {
            self.scan_output
                .port_name(port)
                .is_ok_and(|name| name == output_port_name)
        });

        has_in && has_out
    }
}

fn button_message(id: u16, pressed: bool) -> Option<[u8; 3]> {
    let controller = u8::try_from(id).ok()?.checked_add(BUTTON_CC_BASE)?;
    (controller <= BUTTON_CC_LAST).then_some([0xb0, controller, if pressed { 127 } else { 0 }])
}

fn format_hex(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().saturating_mul(3));
    for (idx, byte) in data.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{byte:02x}"));
    }
    out
}

fn log_line(message: &str) {
    println!("{message}");
    let _ = io::stdout().flush();
}
#[cfg(unix)]
fn create_virtual_ports(
    config: &Config,
    tx: mpsc::Sender<Event>,
) -> Result<(MidiOutputConnection, MidiInputConnection<()>)> {
    let virtual_keys = MidiOutput::new("lumi-bridge-keys")?
        .create_virtual(&config.input_port)
        .context("could not create virtual key output")?;

    let mut virtual_light_input = MidiInput::new("lumi-bridge-lights")?;
    virtual_light_input.ignore(Ignore::None);
    let virtual_lights = virtual_light_input
        .create_virtual(
            &config.lights_port,
            move |_timestamp, data, _| {
                let _ = tx.send(Event::Light {
                    data: data.to_vec(),
                    received_at: Instant::now(),
                });
            },
            (),
        )
        .context("could not create virtual light input")?;

    Ok((virtual_keys, virtual_lights))
}

/// Windows (WinMM) cannot create virtual MIDI ports, so the bridge attaches to two
/// loopback ports made beforehand by a tool such as loopMIDI. Each loopback port has both
/// ends: the bridge writes to the key port and reads from the light port.
#[cfg(windows)]
fn create_virtual_ports(
    config: &Config,
    tx: mpsc::Sender<Event>,
) -> Result<(MidiOutputConnection, MidiInputConnection<()>)> {
    let key_output = MidiOutput::new("lumi-bridge-keys")?;
    let key_port = key_output
        .ports()
        .into_iter()
        .find(|port| {
            key_output
                .port_name(port)
                .is_ok_and(|name| name == config.input_port)
        })
        .with_context(|| missing_loopback_port(&config.input_port))?;

    let mut light_input = MidiInput::new("lumi-bridge-lights")?;
    light_input.ignore(Ignore::None);
    let light_port = light_input
        .ports()
        .into_iter()
        .find(|port| {
            light_input
                .port_name(port)
                .is_ok_and(|name| name == config.lights_port)
        })
        .with_context(|| missing_loopback_port(&config.lights_port))?;

    let virtual_keys = key_output
        .connect(&key_port, "lumi-bridge-keys")
        .map_err(|err| anyhow::anyhow!("could not open {:?}: {err}", config.input_port))?;
    let virtual_lights = light_input
        .connect(
            &light_port,
            "lumi-bridge-lights",
            move |_timestamp, data, _| {
                let _ = tx.send(Event::Light {
                    data: data.to_vec(),
                    received_at: Instant::now(),
                });
            },
            (),
        )
        .map_err(|err| anyhow::anyhow!("could not open {:?}: {err}", config.lights_port))?;

    Ok((virtual_keys, virtual_lights))
}

#[cfg(windows)]
fn missing_loopback_port(name: &str) -> String {
    format!("MIDI port {name:?} not found; start loopMIDI and add a port with exactly this name")
}

#[cfg(not(any(unix, windows)))]
fn create_virtual_ports(
    _config: &Config,
    _tx: mpsc::Sender<Event>,
) -> Result<(MidiOutputConnection, MidiInputConnection<()>)> {
    anyhow::bail!("virtual MIDI ports are not supported on this platform");
}

/// Assigns stable left-to-right block indices for all currently attached LUMI serials.
///
/// Serials listed in `serial_order` keep their configured slots; any remaining blocks are
/// ordered deterministically (master first, then lexicographically by serial) and assigned
/// the lowest unused indices so repeated topology refreshes never shift `base_note`.
fn assign_block_indices(
    serials: &[String],
    master_serial: Option<&str>,
    serial_order: &[String],
) -> HashMap<String, usize> {
    let mut assigned = HashMap::new();
    let mut used = HashSet::new();
    let mut remaining = Vec::new();

    for serial in serials {
        if let Some(pos) = serial_order.iter().position(|configured| configured == serial) {
            assigned.insert(serial.clone(), pos);
            used.insert(pos);
        } else if !assigned.contains_key(serial) {
            remaining.push(serial.clone());
        }
    }

    remaining.sort_by(|a, b| {
        let a_master = master_serial.is_some_and(|master| master == a);
        let b_master = master_serial.is_some_and(|master| master == b);
        b_master.cmp(&a_master).then_with(|| a.cmp(b))
    });
    remaining.dedup();

    let mut next_slot = 0usize;
    for serial in remaining {
        while used.contains(&next_slot) {
            next_slot += 1;
        }
        assigned.insert(serial, next_slot);
        used.insert(next_slot);
        next_slot += 1;
    }

    assigned
}

/// On macOS, CoreMIDI caches the endpoint list per process and only refreshes it when
/// the CFRunLoop that registered the MIDIClient drains pending notifications. Pumping
/// the default runloop mode briefly ensures hot-plugged/unplugged USB and Bluetooth
/// MIDI ports are immediately visible to `midir`.
#[cfg(target_os = "macos")]
fn pump_coremidi_runloop() {
    use std::ffi::c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopRunInMode(
            mode: *const c_void,
            seconds: f64,
            return_after_source_handled: u8,
        ) -> i32;
    }

    unsafe {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.005, 0);
    }
}

#[cfg(not(target_os = "macos"))]
fn pump_coremidi_runloop() {}

fn dim(Rgb(r, g, b): Rgb, factor: u8) -> Rgb {
    let factor = factor.max(1);
    Rgb(r / factor, g / factor, b / factor)
}

fn uid_from_serial(serial: &str) -> u64 {
    let mut hasher = Blake2b::<U8>::new();
    hasher.update(serial.as_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(digest.into())
}

/// Whether a message from a block counts in this state; see `mark_api_activity`.
fn accepts_activity(state: ApiState, is_ack: bool) -> bool {
    match state {
        ApiState::NeedsReset | ApiState::ResetSettling { .. } => false,
        ApiState::Activating { .. } => is_ack,
        ApiState::Active => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_packet_ack_completes_the_activation() {
        let now = Instant::now();
        let activating = ApiState::Activating { last_sent_at: now };
        assert!(!accepts_activity(activating, false));
        assert!(accepts_activity(activating, true));
        assert!(!accepts_activity(ApiState::NeedsReset, true));
        assert!(!accepts_activity(
            ApiState::ResetSettling { sent_at: now },
            true
        ));
        assert!(accepts_activity(ApiState::Active, false));
    }

    #[test]
    fn buttons_become_undefined_controllers() {
        assert_eq!(button_message(0, true), Some([0xb0, 102, 127]));
        assert_eq!(button_message(1, false), Some([0xb0, 103, 0]));
        assert_eq!(button_message(17, true), Some([0xb0, 119, 127]));
        assert_eq!(button_message(18, true), None);
        assert_eq!(button_message(4095, true), None);
    }

    #[test]
    fn block_index_assignment_is_stable_across_topology_refreshes() {
        let serials = vec!["LKB0000000000001".to_string()];
        let first = assign_block_indices(&serials, Some("LKB0000000000001"), &[]);
        let second = assign_block_indices(&serials, Some("LKB0000000000001"), &[]);
        assert_eq!(first.get("LKB0000000000001"), Some(&0));
        assert_eq!(first, second);
    }

    #[test]
    fn block_index_assignment_prefers_master_then_serial_and_respects_serial_order() {
        let serials = vec![
            "LKB0000000000002".to_string(),
            "LKB0000000000001".to_string(),
        ];

        // Without serial_order: master gets 0, second gets 1.
        let default_order = assign_block_indices(&serials, Some("LKB0000000000002"), &[]);
        assert_eq!(default_order.get("LKB0000000000002"), Some(&0));
        assert_eq!(default_order.get("LKB0000000000001"), Some(&1));

        // With explicit serial_order: configured order wins.
        let configured = vec![
            "LKB0000000000001".to_string(),
            "LKB0000000000002".to_string(),
        ];
        let custom_order = assign_block_indices(&serials, Some("LKB0000000000002"), &configured);
        assert_eq!(custom_order.get("LKB0000000000001"), Some(&0));
        assert_eq!(custom_order.get("LKB0000000000002"), Some(&1));
    }

    #[test]
    fn block_index_assignment_fills_unused_slots_with_partial_serial_order() {
        let serials = vec![
            "LKB0000000000001".to_string(),
            "LKB0000000000002".to_string(),
        ];
        // Reserve slot 1 for block 2; block 1 should take slot 0.
        let configured = vec![
            "LKB9999999999999".to_string(),
            "LKB0000000000002".to_string(),
        ];
        let assigned = assign_block_indices(&serials, Some("LKB0000000000001"), &configured);
        assert_eq!(assigned.get("LKB0000000000001"), Some(&0));
        assert_eq!(assigned.get("LKB0000000000002"), Some(&1));
    }
}
