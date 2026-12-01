use super::decision_security::{self, Access};
use axum::Router;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use macc_core::{MaccError, Result};
use std::{
    fmt::Display,
    net::{IpAddr, SocketAddr, UdpSocket},
    path::PathBuf,
    process::Command,
    sync::Arc,
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_rustls::{
    rustls::{
        self,
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    },
    TlsAcceptor,
};

pub(super) fn error(e: impl Display) -> MaccError {
    MaccError::Validation(e.to_string())
}

pub async fn bind(addr: SocketAddr, fallback: bool) -> Result<(TcpListener, SocketAddr)> {
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) if fallback && e.kind() == std::io::ErrorKind::AddrInUse => {
            TcpListener::bind((addr.ip(), 0)).await.map_err(error)?
        }
        Err(e) => return Err(error(format!("Bind web server at {addr}: {e}"))),
    };
    let addr = listener.local_addr().map_err(error)?;
    Ok((listener, addr))
}

pub fn print_local_url(addr: SocketAddr) {
    println!("Open http://{addr}");
    if let Some(ip) = std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|s| s.split_whitespace().nth(2)?.parse::<IpAddr>().ok())
    {
        let user = std::env::var("USER").unwrap_or_default();
        let user = if !user.is_empty()
            && user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            format!("{user}@")
        } else {
            String::new()
        };
        let port = addr.port();
        let ssh_port = std::env::var("SSH_CONNECTION")
            .ok()
            .and_then(|s| s.split_whitespace().nth(3)?.parse::<u16>().ok())
            .unwrap_or(22);
        println!("From PowerShell: ssh -N -p {ssh_port} -L 127.0.0.1:{port}:{addr} {user}{ip}\nThen open http://127.0.0.1:{port}");
    }
}

fn configured_certificate() -> Result<Option<(PathBuf, PathBuf)>> {
    match (
        std::env::var_os("MACC_WEB_TLS_CERT"),
        std::env::var_os("MACC_WEB_TLS_KEY"),
    ) {
        (Some(c), Some(k)) => Ok(Some((c.into(), k.into()))),
        (None, None) => Ok(None),
        _ => Err(error(
            "Set both MACC_WEB_TLS_CERT and MACC_WEB_TLS_KEY to PEM files",
        )),
    }
}
pub fn require_daemon_certificate() -> Result<()> {
    configured_certificate()?.ok_or_else(||error("For remote daemon mode set MACC_WEB_TLS_CERT and MACC_WEB_TLS_KEY, or run the server in the foreground to view its certificate fingerprint."))?;
    Ok(())
}

fn tls(ip: IpAddr) -> Result<TlsAcceptor> {
    let temp;
    let (cert, key) = match configured_certificate()? {
        Some(files) => files,
        None => {
            temp = tempfile::tempdir().map_err(error)?;
            let cert = temp.path().join("cert.pem");
            let key = temp.path().join("key.pem");
            let output = Command::new("openssl")
                .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                    "-nodes", "-days", "7", "-subj", "/CN=MACC", "-addext",
                    &format!("subjectAltName=IP:{ip}"), "-keyout"])
                .arg(&key).arg("-out").arg(&cert).output()
                .map_err(|e| error(format!("Generate LAN certificate with openssl: {e}. Alternatively set MACC_WEB_TLS_CERT and MACC_WEB_TLS_KEY.")))?;
            if !output.status.success() {
                return Err(error(String::from_utf8_lossy(&output.stderr)));
            }
            let fp = Command::new("openssl")
                .args(["x509", "-noout", "-fingerprint", "-sha256", "-in"])
                .arg(&cert)
                .output()
                .map_err(error)?;
            if !fp.status.success() {
                return Err(error("Cannot verify LAN certificate fingerprint"));
            }
            println!("Temporary LAN certificate. Verify this fingerprint in the browser before pairing:\n{}",String::from_utf8_lossy(&fp.stdout).trim());
            (cert, key)
        }
    };
    let certs = CertificateDer::pem_file_iter(cert)
        .map_err(error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(error)?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(error)?;
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(error)?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(error)?;
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

pub async fn serve_https(
    listener: TcpListener,
    mut addr: SocketAddr,
    app: Router,
    access: Access,
) -> Result<()> {
    if addr.ip().is_unspecified() {
        let socket = UdpSocket::bind(SocketAddr::new(addr.ip(), 0)).map_err(error)?;
        socket
            .connect(if addr.is_ipv4() {
                "192.0.2.1:9"
            } else {
                "[2001:db8::1]:9"
            })
            .map_err(|e| {
                error(format!(
                    "Detect LAN address: {e}. Use --host with the desired LAN IP."
                ))
            })?;
        addr.set_ip(socket.local_addr().map_err(error)?.ip());
    }
    let acceptor = tls(addr.ip())?;
    let origin = if addr.port() == 443 {
        format!(
            "https://{}",
            axum::http::uri::Authority::from_maybe_shared(addr.to_string())
                .map_err(error)?
                .host()
        )
    } else {
        format!("https://{addr}")
    };
    let app = decision_security::protect(app, access, origin.clone());
    println!("Open {origin}");
    loop {
        let (stream, _) = listener.accept().await.map_err(error)?;
        let acceptor = acceptor.clone();
        let service = TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            if let Ok(Ok(stream)) =
                tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await
            {
                let _ = Builder::new(TokioExecutor::new())
                    .serve_connection_with_upgrades(TokioIo::new(stream), service)
                    .await;
            }
        });
    }
}
