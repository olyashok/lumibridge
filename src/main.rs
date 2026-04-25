mod config;
mod heap;
mod lights;
mod midi;
mod protocol;

use std::{
    env,
    path::Path,
    process::{self, Command},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};

fn main() -> Result<()> {
    let cli = parse_args()?;
    if cli.help {
        print_help();
        return Ok(());
    }

    if cli.kill_existing {
        kill_existing_instances(cli.verbose)?;
    }

    let config = config::load_config()?;
    let (shutdown_tx, shutdown_rx) = mpsc::channel();

    ctrlc::set_handler(move || {
        let _ = shutdown_tx.send(());
    })?;

    midi::MidiBridge::run(config, cli.into(), shutdown_rx)
}

#[derive(Debug, Clone, Copy)]
struct CliOptions {
    local_light: bool,
    verbose: bool,
    no_scan: bool,
    kill_existing: bool,
    help: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            local_light: false,
            verbose: false,
            no_scan: false,
            kill_existing: true,
            help: false,
        }
    }
}

impl From<CliOptions> for midi::RunOptions {
    fn from(value: CliOptions) -> Self {
        Self {
            local_light: value.local_light,
            verbose: value.verbose,
            no_scan: value.no_scan,
        }
    }
}

fn parse_args() -> Result<CliOptions> {
    let mut options = CliOptions::default();

    for arg in env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => options.help = true,
            "-v" | "--verbose" => options.verbose = true,
            "--local-light" | "--local-lights" => options.local_light = true,
            "--no-scan" => options.no_scan = true,
            "--no-kill" | "--keep-existing" => options.kill_existing = false,
            _ => bail!("unknown option {arg:?}; run with --help for usage"),
        }
    }

    Ok(options)
}

fn print_help() {
    println!(
        "\
Usage: lumi-bridge [OPTIONS]

Options:
      --local-light    Light physically pressed keys locally; off by default
      --no-scan        Skip the startup LED scan
  -v, --verbose        Print topology, scan, and setup messages
      --no-kill        Do not terminate another running lumi-bridge process
  -h, --help           Show this help
"
    );
}

#[cfg(unix)]
fn kill_existing_instances(verbose: bool) -> Result<()> {
    let current_pid = process::id();
    let output = Command::new("ps")
        .args(["-axo", "pid=,args="])
        .output()
        .context("could not list processes")?;

    if !output.status.success() {
        return Ok(());
    }

    let mut pids = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let line = line.trim_start();
        let Some((pid, args)) = parse_ps_line(line) else {
            continue;
        };
        if pid == current_pid {
            continue;
        }
        if is_lumi_bridge_process(args) {
            pids.push(pid);
        }
    }

    if pids.is_empty() {
        return Ok(());
    }

    let killed_count = pids.len();
    for pid in &pids {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status();
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut alive = pids;
    while !alive.is_empty() && Instant::now() < deadline {
        alive.retain(|pid| process_exists(*pid));
        if !alive.is_empty() {
            thread::sleep(Duration::from_millis(100));
        }
    }

    for pid in &alive {
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(pid.to_string())
            .status();
    }

    if verbose && killed_count > 0 {
        println!("terminated {killed_count} existing lumi-bridge process(es)");
    }

    Ok(())
}

#[cfg(not(unix))]
fn kill_existing_instances(_verbose: bool) -> Result<()> {
    Ok(())
}

fn parse_ps_line(line: &str) -> Option<(u32, &str)> {
    let mut split_at = 0;
    for (index, ch) in line.char_indices() {
        if ch.is_whitespace() {
            split_at = index;
            break;
        }
    }

    if split_at == 0 {
        return None;
    }

    let pid = line[..split_at].parse().ok()?;
    let args = line[split_at..].trim_start();
    Some((pid, args))
}

fn is_lumi_bridge_process(args: &str) -> bool {
    let Some(command) = args.split_whitespace().next() else {
        return false;
    };
    Path::new(command)
        .file_name()
        .is_some_and(|name| name == "lumi-bridge")
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .is_ok_and(|status| status.success())
}
