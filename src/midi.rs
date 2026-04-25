use std::{
    collections::{HashMap, HashSet},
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
        build_request_topology, decode_packet, parse_serial_response,
    },
};

const PROGRAM: &[u8] = include_bytes!("../assets/lumi_lights.bin");
const HEAP_SIZE: usize = 7200;
const TICK: Duration = Duration::from_millis(5);
const API_TIMEOUT: Duration = Duration::from_secs(6);
const MASTER_PING: Duration = Duration::from_millis(400);
const DNA_PING: Duration = Duration::from_millis(1666);
const STARTUP_TOPOLOGY_REFRESH: Duration = Duration::from_secs(20);
const STARTUP_SWEEP_DELAY: Duration = Duration::from_secs(2);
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
    Physical(Vec<u8>),
    Light(Vec<u8>),
}

#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    pub local_light: bool,
    pub verbose: bool,
    pub no_scan: bool,
}

#[derive(Debug, Clone)]
struct Device {
    uid: u64,
    topology_index: u8,
    serial: String,
    is_master: bool,
    base_note: u8,
    last_ack: Instant,
    last_ping: Instant,
    end_api_sent: bool,
}

pub struct MidiBridge {
    config: Config,
    options: RunOptions,
    rx: mpsc::Receiver<Event>,
    _physical_input: MidiInputConnection<()>,
    physical_output: MidiOutputConnection,
    virtual_keys: MidiOutputConnection,
    _virtual_lights: MidiInputConnection<()>,
    master_serial: Option<String>,
    devices: HashMap<u64, Device>,
    index_to_uid: HashMap<u8, u64>,
    incoming_devices: Vec<(u8, String)>,
    heaps: HashMap<u64, RemoteHeap>,
    active_api: HashSet<u64>,
    lights: LightState,
    dirty_lights: bool,
    startup_sweep: StartupSweep,
    started_at: Instant,
    last_topology_request: Instant,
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

    fn arm(&mut self) {
        if self.state == StartupSweepState::Waiting && self.ready_at.is_none() {
            self.ready_at = Some(Instant::now() + STARTUP_SWEEP_DELAY);
        }
    }

    fn restart(&mut self, now: Instant) {
        self.state = StartupSweepState::Waiting;
        self.ready_at = Some(now + STARTUP_SWEEP_DELAY);
        self.last_step_at = now;
        self.step = 0;
    }
}

impl MidiBridge {
    pub fn run(config: Config, options: RunOptions, shutdown: mpsc::Receiver<()>) -> Result<()> {
        let (tx, rx) = mpsc::channel::<Event>();

        let mut physical_input = MidiInput::new("lumi-bridge-blocks-input")?;
        physical_input.ignore(Ignore::None);
        let physical_output_api = MidiOutput::new("lumi-bridge-blocks-output")?;

        let input_port = physical_input
            .ports()
            .into_iter()
            .find(|port| {
                physical_input
                    .port_name(port)
                    .is_ok_and(|name| name.contains(&config.lumi_port))
            })
            .with_context(|| {
                format!(
                    "could not find input port containing {:?}",
                    config.lumi_port
                )
            })?;

        let output_port = physical_output_api
            .ports()
            .into_iter()
            .find(|port| {
                physical_output_api
                    .port_name(port)
                    .is_ok_and(|name| name.contains(&config.lumi_port))
            })
            .with_context(|| {
                format!(
                    "could not find output port containing {:?}",
                    config.lumi_port
                )
            })?;

        let event_tx = tx.clone();
        let physical_input = physical_input.connect(
            &input_port,
            "lumi-bridge-blocks-input",
            move |_timestamp, data, _| {
                let _ = event_tx.send(Event::Physical(data.to_vec()));
            },
            (),
        )?;

        let physical_output = MidiOutput::new("lumi-bridge-blocks-output")?
            .connect(&output_port, "lumi-bridge-blocks-output")?;

        let virtual_keys = MidiOutput::new("lumi-bridge-keys")?
            .create_virtual(&config.input_port)
            .context("could not create virtual key output")?;

        let light_tx = tx.clone();
        let mut virtual_light_input = MidiInput::new("lumi-bridge-lights")?;
        virtual_light_input.ignore(Ignore::None);
        let virtual_lights = virtual_light_input
            .create_virtual(
                &config.lights_port,
                move |_timestamp, data, _| {
                    let _ = light_tx.send(Event::Light(data.to_vec()));
                },
                (),
            )
            .context("could not create virtual light input")?;

        let key_count = config.key_count;
        let now = Instant::now();
        let mut bridge = Self {
            config,
            options,
            rx,
            _physical_input: physical_input,
            physical_output,
            virtual_keys,
            _virtual_lights: virtual_lights,
            master_serial: None,
            devices: HashMap::new(),
            index_to_uid: HashMap::new(),
            incoming_devices: Vec::new(),
            heaps: HashMap::new(),
            active_api: HashSet::new(),
            lights: LightState::new(key_count),
            dirty_lights: true,
            startup_sweep: if options.no_scan {
                StartupSweep::done(now)
            } else {
                StartupSweep::new(now)
            },
            started_at: now,
            last_topology_request: now,
        };

        if bridge.options.verbose {
            println!("select this as music input:  {}", bridge.config.input_port);
            println!("select this as light output: {}", bridge.config.lights_port);
            println!("running native Rust bridge; press Ctrl+C to stop");
        }

        bridge.send(SERIAL_DUMP_REQUEST)?;
        bridge.send(&build_request_topology(0))?;
        bridge.event_loop(shutdown)
    }

    fn event_loop(&mut self, shutdown: mpsc::Receiver<()>) -> Result<()> {
        loop {
            if shutdown.try_recv().is_ok() {
                self.clear_lights();
                self.flush_all_heaps()?;
                break;
            }

            while let Ok(event) = self.rx.try_recv() {
                match event {
                    Event::Physical(data) => self.handle_physical(&data)?,
                    Event::Light(data) => self.handle_light(&data),
                }
            }

            let now = Instant::now();
            if now.duration_since(self.last_topology_request) >= Duration::from_secs(1)
                && (self.devices.is_empty()
                    || now.duration_since(self.started_at) <= STARTUP_TOPOLOGY_REFRESH)
            {
                self.send(&build_request_topology(0))?;
                self.last_topology_request = now;
            }

            self.activate_api()?;
            self.send_pings(now)?;
            self.check_timeouts(now);

            self.update_startup_sweep(now);
            if self.startup_sweep.state == StartupSweepState::Done {
                if self.lights.expire_blinks() {
                    self.dirty_lights = true;
                }
                if self.dirty_lights {
                    self.write_light_frames();
                    self.dirty_lights = false;
                }
            }
            self.flush_all_heaps()?;

            thread::sleep(TICK);
        }
        Ok(())
    }

    fn handle_physical(&mut self, data: &[u8]) -> Result<()> {
        if let Some(serial) = parse_serial_response(data) {
            self.master_serial.get_or_insert(serial);
            return Ok(());
        }

        for message in decode_packet(data)? {
            match message {
                DeviceMessage::TopologyBegin => self.incoming_devices.clear(),
                DeviceMessage::TopologyDevice { index, serial, .. } => {
                    if serial.starts_with("LKB") {
                        self.incoming_devices.push((index, serial));
                    }
                }
                DeviceMessage::TopologyEnd => self.commit_topology()?,
                DeviceMessage::PacketAck {
                    device_index,
                    counter,
                } => self.handle_ack(device_index, counter)?,
                DeviceMessage::ProgramEvent { device_index, data } => {
                    self.handle_program_event(device_index, data)?;
                }
                DeviceMessage::ApiActivity { device_index } => {
                    self.mark_api_activity(device_index)?
                }
            }
        }
        Ok(())
    }

    fn commit_topology(&mut self) -> Result<()> {
        let mut changed = false;
        for (topology_index, serial) in self.incoming_devices.clone() {
            let uid = uid_from_serial(&serial);
            let block_index = self
                .config
                .serial_order
                .iter()
                .position(|value| value == &serial)
                .unwrap_or_else(|| self.devices.len());
            let base_note = self
                .config
                .base_note
                .saturating_add((block_index as u8).saturating_mul(self.config.block_span));
            let is_master = self
                .master_serial
                .as_ref()
                .map(|master| master == &serial)
                .unwrap_or(self.devices.is_empty());

            self.index_to_uid.insert(topology_index, uid);
            match self.devices.entry(uid) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let device = entry.get_mut();
                    if device.topology_index != topology_index || device.base_note != base_note {
                        changed = true;
                    }
                    device.topology_index = topology_index;
                    device.base_note = base_note;
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    changed = true;
                    entry.insert(Device {
                        uid,
                        topology_index,
                        serial: serial.clone(),
                        is_master,
                        base_note,
                        last_ack: Instant::now(),
                        last_ping: Instant::now(),
                        end_api_sent: false,
                    });
                }
            }
        }

        if changed {
            if self.options.verbose {
                println!("topology: {} LUMI block(s)", self.devices.len());
            }
            if !self.options.no_scan && self.startup_sweep.state != StartupSweepState::Waiting {
                self.startup_sweep.restart(Instant::now());
            }
        }
        Ok(())
    }

    fn activate_api(&mut self) -> Result<()> {
        let pending: Vec<u64> = self
            .devices
            .values()
            .filter(|device| !self.active_api.contains(&device.uid))
            .map(|device| device.uid)
            .collect();

        for uid in pending {
            let (topology_index, send_end) = {
                let device = self.devices.get_mut(&uid).expect("device exists");
                let send_end = !device.end_api_sent;
                device.end_api_sent = true;
                (device.topology_index, send_end)
            };
            if send_end {
                self.send(&build_end_api_mode(topology_index))?;
            }
            self.send(&build_begin_api_mode(topology_index))?;
        }
        Ok(())
    }

    fn handle_ack(&mut self, device_index: u8, counter: u16) -> Result<()> {
        self.mark_api_activity(device_index)?;
        if let Some(uid) = self.index_to_uid.get(&device_index).copied() {
            if let Some(heap) = self.heaps.get_mut(&uid) {
                heap.handle_ack(counter);
            }
        }
        Ok(())
    }

    fn mark_api_activity(&mut self, device_index: u8) -> Result<()> {
        let Some(uid) = self.index_to_uid.get(&device_index).copied() else {
            return Ok(());
        };
        if let Some(device) = self.devices.get_mut(&uid) {
            device.last_ack = Instant::now();
        }
        if self.active_api.insert(uid) {
            self.install_program(uid)?;
            if !self.options.no_scan {
                self.startup_sweep.arm();
            }
        }
        Ok(())
    }

    fn install_program(&mut self, uid: u64) -> Result<()> {
        let Some(device) = self.devices.get(&uid) else {
            return Ok(());
        };
        let mut heap = RemoteHeap::new(HEAP_SIZE);
        heap.set_bytes(0, PROGRAM);
        heap.set_bytes(PROGRAM.len(), &self.lights.frame_bytes(device.base_note));
        if self.options.verbose {
            println!(
                "queued LUMI LED program: {} bytes for {} notes {}-{}",
                PROGRAM.len(),
                device.serial,
                device.base_note,
                device.base_note + self.config.key_count - 1
            );
        }
        self.heaps.insert(uid, heap);
        Ok(())
    }

    fn handle_program_event(&mut self, device_index: u8, data: [u32; 3]) -> Result<()> {
        self.mark_api_activity(device_index)?;
        let Some(uid) = self.index_to_uid.get(&device_index).copied() else {
            return Ok(());
        };
        let Some(device) = self.devices.get(&uid) else {
            return Ok(());
        };
        let event_type = data[0];
        let key_index = data[1] as u8;
        let value = data[2].min(127) as u8;
        let note = device.base_note.saturating_add(key_index).min(127);
        match event_type {
            1 => {
                self.virtual_keys.send(&[0x90, note, value.max(1)])?;
                if self.options.local_light {
                    self.lights.local_note_on(note);
                    self.dirty_lights = true;
                }
            }
            0 => {
                self.virtual_keys.send(&[0x80, note, value])?;
                if self.options.local_light {
                    self.lights.local_note_off(note);
                    self.dirty_lights = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_light(&mut self, data: &[u8]) {
        let Some(status) = data.first().copied() else {
            return;
        };
        let channel = status & 0x0f;
        match status & 0xf0 {
            0x90 if data.len() >= 3 && data[2] > 0 => self.lights.note_on(channel, data[1]),
            0x80 if data.len() >= 2 => self.lights.note_off(data[1]),
            0x90 if data.len() >= 2 => self.lights.note_off(data[1]),
            0xb0 if data.len() >= 2 && matches!(data[1], 120 | 121 | 123) => self.lights.clear(),
            _ => return,
        }
        self.dirty_lights = true;
    }

    fn update_startup_sweep(&mut self, now: Instant) {
        if self.devices.is_empty() || self.active_api.len() < self.devices.len() {
            return;
        }

        match self.startup_sweep.state {
            StartupSweepState::Waiting => {
                if !self.heaps_are_idle() {
                    return;
                }
                self.startup_sweep.arm();
                if self
                    .startup_sweep
                    .ready_at
                    .is_some_and(|ready_at| now >= ready_at)
                {
                    self.startup_sweep.state = StartupSweepState::Running;
                    self.startup_sweep.last_step_at = now;
                    self.startup_sweep.step = 0;
                    if self.options.verbose {
                        println!(
                            "startup LED scan: {} block(s), {} multi-color loop(s)",
                            self.devices.len(),
                            STARTUP_SWEEP_LOOPS
                        );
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
                    self.startup_sweep.state = StartupSweepState::Done;
                    self.dirty_lights = true;
                    self.write_light_frames();
                    if self.options.verbose {
                        println!("startup LED scan complete");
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
            if let Some(heap) = self.heaps.get_mut(&device.uid) {
                heap.set_bytes(PROGRAM.len(), &self.lights.frame_bytes(device.base_note));
            }
        }
    }

    fn clear_lights(&mut self) {
        self.lights.clear();
        self.write_light_frames();
    }

    fn flush_all_heaps(&mut self) -> Result<()> {
        let mut devices: Vec<_> = self.devices.values().cloned().collect();
        devices.sort_by_key(|device| device.base_note);
        let now = Instant::now();

        for device in &devices {
            let uid = device.uid;
            if !self.heaps.contains_key(&uid) {
                continue;
            }
            if let Some(packet) = self
                .heaps
                .get_mut(&uid)
                .and_then(|heap| heap.get_retransmit(now))
            {
                self.send(&packet)?;
                return Ok(());
            }
        }

        if devices.iter().any(|device| {
            self.heaps
                .get(&device.uid)
                .is_some_and(|heap| heap.in_flight_count() > 0)
        }) {
            return Ok(());
        }

        for device in devices {
            let uid = device.uid;
            let topology_index = device.topology_index;
            if let Some(packet) = self
                .heaps
                .get_mut(&uid)
                .and_then(|heap| heap.send_changes(topology_index, now))
            {
                self.send(&packet)?;
                break;
            }
        }
        Ok(())
    }

    fn send_pings(&mut self, now: Instant) -> Result<()> {
        let mut packets = Vec::new();
        for device in self.devices.values_mut() {
            if !self.active_api.contains(&device.uid) {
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
            self.send(&packet)?;
        }
        Ok(())
    }

    fn check_timeouts(&mut self, now: Instant) {
        let expired: Vec<u64> = self
            .devices
            .values()
            .filter(|device| {
                self.active_api.contains(&device.uid)
                    && now.duration_since(device.last_ack) >= API_TIMEOUT
            })
            .map(|device| device.uid)
            .collect();
        for uid in expired {
            if self.options.verbose
                && let Some(device) = self.devices.get(&uid)
            {
                println!("api timeout: {}", device.serial);
            }
            self.active_api.remove(&uid);
            self.heaps.remove(&uid);
        }
    }

    fn send(&mut self, data: &[u8]) -> Result<()> {
        self.physical_output.send(data)?;
        Ok(())
    }
}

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
