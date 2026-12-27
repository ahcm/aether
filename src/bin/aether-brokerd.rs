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

fn parse_args() -> (PathBuf, PathBuf) {
    let mut broker_sock = PathBuf::from("/tmp/aether-broker.sock");
    let mut control_sock = PathBuf::from("/tmp/aether-control.sock");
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
            _ => {}
        }
    }
    (broker_sock, control_sock)
}

fn main() -> std::io::Result<()> {
    let (broker_sock, control_sock) = parse_args();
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

    let mut broker = PolicyBroker::bind(&broker_sock, control_link, PolicyConfig::default())?;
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
    Ok(())
}
