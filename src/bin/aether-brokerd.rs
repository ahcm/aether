#![forbid(unsafe_code)]

//! `aether-brokerd`: epoll-driven Policy Broker daemon (Control Plane).
//!
//! Usage:
//!   aether-brokerd --broker-socket <path> --control-socket <path>

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use aether_broker::{PolicyBroker, PolicyConfig};
use aether_wire::{Epoll, SeqPacketStream, install_termination_handler};

fn print_help() {
    print!(
        "\
aether-brokerd - Aether Control Plane capability policy broker daemon

USAGE:
    aether-brokerd [OPTIONS]

OPTIONS:
    --broker-socket <PATH>    Standard client broker socket (default: /tmp/aether-broker.sock)
    --control-socket <PATH>   Compositor control link socket (default: /tmp/aether-control.sock)
    --trusted-socket <PATH>   Optional privileged shell socket (layout, capture, hotkeys)
    -h, --help                Print this help text and exit
"
    );
}

fn parse_args() -> (PathBuf, PathBuf, Option<PathBuf>) {
    for arg in env::args().skip(1) {
        if matches!(arg.as_str(), "-h" | "--help") {
            print_help();
            std::process::exit(0);
        }
    }
    let mut broker_sock = PathBuf::from("/tmp/aether-broker.sock");
    let mut control_sock = PathBuf::from("/tmp/aether-control.sock");
    let mut trusted_sock: Option<PathBuf> = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--broker-socket" => {
                if let Some(v) = args.next() {
                    broker_sock = PathBuf::from(v);
                }
            }
            "--control-socket" => {
                if let Some(v) = args.next() {
                    control_sock = PathBuf::from(v);
                }
            }
            "--trusted-socket" => {
                if let Some(v) = args.next() {
                    trusted_sock = Some(PathBuf::from(v));
                }
            }
            _ => {}
        }
    }
    (broker_sock, control_sock, trusted_sock)
}

fn main() -> std::io::Result<()> {
    let (broker_sock, control_sock, trusted_sock) = parse_args();
    let terminate = install_termination_handler();

    // Retry connecting to compositor control socket during daemon startup.
    let control_link = loop {
        if terminate.load(Ordering::Acquire) {
            return Ok(());
        }
        match SeqPacketStream::connect(&control_sock) {
            Ok(s) => break s,
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    };

    let mut broker = PolicyBroker::bind_with_trusted_socket(
        &broker_sock,
        trusted_sock.as_deref(),
        control_link,
        PolicyConfig::default(),
    )?;
    let mut epoll = Epoll::create()?;

    while !terminate.load(Ordering::Acquire) {
        {
            let watched = broker.watched_fds();
            epoll.sync_fds(&watched)?;
        }
        let _ = epoll.wait(50)?;
        let _ = broker.poll_once()?;
    }

    let _ = fs::remove_file(&broker_sock);
    if let Some(ref ts) = trusted_sock {
        let _ = fs::remove_file(ts);
    }
    Ok(())
}
