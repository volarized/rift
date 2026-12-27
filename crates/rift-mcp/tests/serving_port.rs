//! Loopback ports the fixtures pin for their servers, each held by one test process.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Mutex, PoisonError};

/// The lowest port a fixture pins, above the ports Rift serves on by default.
///
/// The ports up to [`PORT_COUNT`] above it lie below the ones an operating system hands out by
/// itself: by default from 32768 on Linux and from 49152 on macOS and Windows. No listener that
/// asks for any free port and no outgoing connection gets one of them there.
const PORT_MIN: u16 = 20_000;
/// How many ports the fixtures of all test processes share.
const PORT_COUNT: u16 = 10_000;

/// The lock files of the ports this process holds, until it ends.
static HELD: Mutex<Vec<File>> = Mutex::new(Vec::new());

/// The file whose lock says which process holds `port`.
fn lock_file(port: u16) -> io::Result<File> {
    let folder = std::env::temp_dir().join("rift-test-ports");
    fs::create_dir_all(&folder)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder.join(port.to_string()))
}

/// A free loopback port that no other test process gets while this one runs.
///
/// Nextest runs each test in a process of its own, in parallel. A port that the operating
/// system assigned and that is free again goes to the next one that asks, before the server of
/// the fixture binds it. This one is held by a lock from here on, and each call answers another.
pub(crate) fn assigned_port() -> io::Result<u16> {
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    let first = std::process::id() % u32::from(PORT_COUNT);
    for port in (PORT_MIN..PORT_MIN + PORT_COUNT)
        .cycle()
        .skip(usize::try_from(first).unwrap_or_default())
        .take(usize::from(PORT_COUNT))
    {
        let lock = lock_file(port)?;
        if lock.try_lock().is_ok() && TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            held.push(lock);
            return Ok(port);
        }
    }
    Err(io::Error::other("every port of the fixtures is held"))
}

/// Each call answers another port, and nobody else gets one of them.
#[test]
fn an_assigned_port_stays_with_its_process() -> io::Result<()> {
    let first = assigned_port()?;
    let second = assigned_port()?;
    assert_ne!(first, second);
    for port in [first, second] {
        assert!(lock_file(port)?.try_lock().is_err(), "{port} is held");
    }
    Ok(())
}
