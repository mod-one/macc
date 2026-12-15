use super::error;
use crate::Result;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Instant,
};

// The ADB host service returns the same serial, transport state and attributes as adb devices -l.
// It never sends a device command, authorizes a device or selects a default serial.
pub(super) fn inventory(address: SocketAddr, deadline: Instant) -> Result<Value> {
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "ADB observation timed out")
            })
    };
    let query = || -> std::io::Result<Vec<u8>> {
        let mut socket = TcpStream::connect_timeout(&address, remaining()?)?;
        socket.set_write_timeout(Some(remaining()?))?;
        socket.write_all(b"000ehost:devices-l")?;
        let mut read = |buf: &mut [u8]| -> std::io::Result<()> {
            let mut offset = 0;
            while offset < buf.len() {
                socket.set_read_timeout(Some(remaining()?))?;
                let n = socket.read(&mut buf[offset..])?;
                if n == 0 {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                offset += n;
            }
            Ok(())
        };
        let mut header = [0; 4];
        read(&mut header)?;
        if &header != b"OKAY" {
            return Err(std::io::Error::other("ADB refused device enumeration"));
        }
        read(&mut header)?;
        let length = std::str::from_utf8(&header)
            .ok()
            .and_then(|s| usize::from_str_radix(s, 16).ok())
            .ok_or_else(|| std::io::Error::other("Invalid ADB reply length"))?;
        let mut bytes = vec![0; length];
        read(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = query().map_err(|e| {
        error(format!(
            "Cannot list the runner's devices. Check the local ADB server: {e}"
        ))
    })?;
    let list = std::str::from_utf8(&bytes).map_err(|_| error("Invalid ADB inventory"))?;
    let mut devices = vec![];
    for line in list.lines().filter(|l| !l.trim().is_empty()) {
        let mut parts = line.split_whitespace();
        let (Some(serial), Some(state)) = (parts.next(), parts.next()) else {
            return Err(error("Incomplete ADB device record"));
        };
        let attributes: std::collections::BTreeMap<_, _> =
            parts.filter_map(|s| s.split_once(':')).collect();
        devices.push(json!({"serial":serial,"state":state,"attributes":attributes}));
    }
    Ok(Value::Array(devices))
}

// Only these fixed read-only services are exposed. A serial is a transport
// selector and never part of a shell command.
fn read_service(serial: &str, command: &str, deadline: Instant) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind};
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| Error::from(ErrorKind::TimedOut))
    };
    let mut socket =
        TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], 5037)), remaining()?)?;
    for request in [
        format!("host:transport:{serial}"),
        format!("shell:{command}"),
    ] {
        socket.set_write_timeout(Some(remaining()?))?;
        socket.write_all(format!("{:04x}{request}", request.len()).as_bytes())?;
        let mut reply = [0; 4];
        socket.set_read_timeout(Some(remaining()?))?;
        socket.read_exact(&mut reply)?;
        if &reply != b"OKAY" {
            return Err(Error::other(
                "ADB refused the selected device or observation",
            ));
        }
    }
    let mut data = Vec::new();
    let mut buf = [0; 8192];
    loop {
        socket.set_read_timeout(Some(remaining()?))?;
        let n = socket.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if data.len() + n > 1024 * 1024 {
            return Err(Error::other("ADB observation too large"));
        }
        data.extend_from_slice(&buf[..n]);
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn access(serial: &str, trust: &str, windows: &str) -> Result<Value> {
    let current = trust
        .lines()
        .find(|line| line.contains("(current)"))
        .ok_or_else(|| error("Cannot identify active Android user"))?;
    let locked = current
        .split([',', ' '])
        .find_map(|s| s.strip_prefix("deviceLocked="));
    let locked = match locked {
        Some("0" | "false") => false,
        Some("1" | "true") => true,
        _ => return Err(error("Cannot verify Android lock state")),
    };
    let foreground = windows
        .lines()
        .find_map(|l| l.trim().strip_prefix("mCurrentFocus="))
        .and_then(|s| {
            s.split_whitespace()
                .find_map(|word| word.split_once('/').map(|x| x.0))
        });
    Ok(json!({"serial":serial,"state":"device","locked":locked,"foreground":foreground}))
}

pub(super) fn device_session(serial: &str, deadline: Instant) -> Result<Value> {
    let devices = inventory(SocketAddr::from(([127, 0, 0, 1], 5037)), deadline)?;
    let Some(device) = devices
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["serial"] == serial && d["state"] == "device")
    else {
        return Ok(json!({"serial":serial,"state":"unavailable"}));
    };
    let trust = read_service(serial, "dumpsys trust", deadline).map_err(error)?;
    let windows = read_service(serial, "dumpsys window windows", deadline).map_err(error)?;
    access(device["serial"].as_str().unwrap(), &trust, &windows)
}

#[test]
fn session_observation_is_scoped_and_fails_closed() {
    let result = access(
        "device1",
        "User (current): deviceLocked=0, flags=0",
        " mCurrentFocus=Window{f1 u0 demo.app/Main}",
    )
    .unwrap();
    assert_eq!(result["foreground"], "demo.app");
    assert_eq!(result["locked"], false);
    assert!(access("device1", "deviceLocked=0", "").is_err());
}

#[test]
fn unlock_requires_current_user_and_reserved_serial() {
    for (serial, locked, status) in [
        ("A", true, "waiting"),
        ("B", false, "waiting"),
        ("A", false, "ready"),
    ] {
        let input =
            json!({"target":"A","observation":{"serial":serial,"state":"device","locked":locked}});
        let result = super::verifier::evaluate(
            include_str!("../../../../docs/resume-checks/adb-session.sql"),
            &input,
            Instant::now() + std::time::Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(serde_json::to_value(result).unwrap()["status"], status);
    }
}
