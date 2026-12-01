//! Use a foreground Serve session. tailscaled owns its lifetime and refuses
//! foreground/background port conflicts. Never edit or remove a saved route.
use super::{
    decision_security::{self, Access},
    transport::error,
};
use axum::Router;
use macc_core::Result;
use serde_json::Value;
use std::{future::IntoFuture, net::SocketAddr, process::Stdio};
use tokio::{net::TcpListener, process::Command};

async fn status(args: &[&str]) -> Result<Value> {
    let output = Command::new("tailscale")
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| error(format!("Run tailscale {}: {e}", args.join(" "))))?;
    if !output.status.success() {
        return Err(error(format!(
            "tailscale {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    serde_json::from_slice(&output.stdout).map_err(error)
}

fn occupied(config: &Value, port: u16) -> bool {
    let port_string = port.to_string();
    config
        .get("TCP")
        .is_some_and(|tcp| tcp.get(&port_string).is_some())
        || ["Web", "AllowFunnel"].iter().any(|key| {
            config[key].as_object().is_some_and(|entries| {
                entries
                    .keys()
                    .any(|host| host.rsplit_once(':').is_some_and(|(_, p)| p == port_string))
            })
        })
        || ["Foreground", "Services"].iter().any(|key| {
            config[key]
                .as_object()
                .is_some_and(|entries| entries.values().any(|child| occupied(child, port)))
        })
}

// A saved route can reference a local backend even while it is offline.
fn references_backend(config: &Value, port: u16) -> bool {
    let Some(fields) = config.as_object() else {
        return false;
    };
    fields.iter().any(|(key, value)| {
        if matches!(key.as_str(), "Proxy" | "TCPForward") {
            return value
                .as_str()
                .and_then(|target| target.parse::<axum::http::Uri>().ok()?.port_u16())
                == Some(port);
        }
        references_backend(value, port)
    })
}

fn available_on_interface(addr: SocketAddr) -> bool {
    match std::net::TcpListener::bind(addr) {
        Ok(_) => true,
        // With userspace networking the tailnet IP is managed entirely by tailscaled.
        Err(err) => err.kind() == std::io::ErrorKind::AddrNotAvailable,
    }
}

pub async fn serve(
    mut listener: TcpListener,
    mut addr: SocketAddr,
    app: Router,
    access: Access,
) -> Result<()> {
    let node = status(&["status", "--json"]).await?;
    if node["BackendState"] != "Running" {
        return Err(error(
            "Tailscale is offline. Connect with tailscale up, then retry.",
        ));
    }
    let dns = node["Self"]["DNSName"]
        .as_str()
        .map(|s| s.trim_end_matches('.'))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| error("Tailscale did not report a MagicDNS hostname"))?;
    let config = status(&["serve", "status", "--json"]).await?;
    while references_backend(&config, addr.port()) {
        (listener, addr) = super::transport::bind(SocketAddr::new(addr.ip(), 0), false).await?;
    }
    let ips: Vec<std::net::IpAddr> = node["TailscaleIPs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str()?.parse().ok())
        .collect();
    let port = std::iter::once(443)
        .chain(8443..=8543)
        .find(|p| {
            !occupied(&config, *p)
                && ips
                    .iter()
                    .all(|ip| available_on_interface(SocketAddr::new(*ip, *p)))
        })
        .ok_or_else(|| error("All candidate Tailscale HTTPS ports are occupied"))?;
    let origin = if port == 443 {
        format!("https://{dns}")
    } else {
        format!("https://{dns}:{port}")
    };
    let app = decision_security::protect(app, access, origin);
    let mut command = Command::new("tailscale");
    command
        .args([
            "serve",
            &format!("--https={port}"),
            &format!("http://{addr}"),
        ])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // Also end the foreground Serve session if MACC is killed abruptly.
    #[cfg(target_os = "linux")]
    {
        let parent = std::process::id();
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(std::io::Error::other("MACC exited"));
                }
                Ok(())
            });
        }
    }
    let mut child = command.spawn().map_err(error)?;
    // Serve prints the private URL itself once tailscaled accepts this session.
    tokio::select! {
        result = axum::serve(listener, app).into_future() => result.map_err(error),
        result = child.wait() => Err(error(format!("Tailscale Serve ended ({}). Check tailscale serve status and tailnet HTTPS permissions.",result.map_err(error)?))),
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_background_foreground_and_funnel_ports() {
        let config = serde_json::json!({"TCP":{"443":{"HTTPS":true}},"Foreground":{"x":{"Web":{"host:8443":{}}}},"AllowFunnel":{"host:8444":true}});
        for p in [443, 8443, 8444] {
            assert!(occupied(&config, p));
        }
        assert!(!occupied(&config, 8445));
        let route = serde_json::json!({"Web":{"host:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:3450"}}}}});
        assert!(references_backend(&route, 3450));
    }
}
