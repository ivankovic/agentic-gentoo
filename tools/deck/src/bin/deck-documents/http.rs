//! A small HTTP/1.1 client for the scanner: one request a connection, plain or over TLS. Over TLS
//! the scanner's own certificate is pinned (its SHA-256 fingerprint, `scanner-cert` in the
//! config): printers sign their own, for a name no CA vouches for, so a CA can't say it's ours;
//! the fingerprint can. The handshake's signatures are still checked, so the other end has to
//! hold that certificate's key.

use anyhow::{Context, Result, bail};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The most a response may be: a colour page at 600 dpi is tens of MB.
const LIMIT: usize = 512 << 20;

pub struct Response {
    pub status: u16,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

/// A certificate's SHA-256, as `sha256:` and hex.
pub fn fingerprint(der: &[u8]) -> String {
    let hex: String = Sha256::digest(der).iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// Accepts exactly one certificate (by fingerprint), or with `pin` None, none at all while
/// noting the one it was shown (to learn it).
#[derive(Debug)]
struct Pinned {
    pin: Option<String>,
    seen: Mutex<Option<String>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = fingerprint(end_entity);
        *self.seen.lock().expect("not poisoned") = Some(got.clone());
        match &self.pin {
            Some(pin) if pin.eq_ignore_ascii_case(&got) => Ok(ServerCertVerified::assertion()),
            _ => Err(rustls::Error::General(format!(
                "the scanner's certificate is {got}, not the one pinned"
            ))),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

struct Url {
    tls: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse(url: &str) -> Result<Url> {
    let (tls, rest) = match url.split_once("://") {
        Some(("https", r)) => (true, r),
        Some(("http", r)) => (false, r),
        _ => bail!("not an http or https address: {url}"),
    };
    let (hostport, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => {
            (h.to_string(), p.parse().context("a port")?)
        }
        _ => (hostport.to_string(), if tls { 443 } else { 80 }),
    };
    Ok(Url {
        tls,
        host: host.trim_matches(['[', ']']).to_string(),
        port,
        path: if path.is_empty() { "/".into() } else { path.into() },
    })
}

pub struct Client {
    pub pin: Option<String>,
    pub timeout: Duration,
}

impl Client {
    fn connect(&self, u: &Url) -> Result<TcpStream> {
        let addr = (u.host.as_str(), u.port)
            .to_socket_addrs()?
            .next()
            .context("no address")?;
        let tcp = TcpStream::connect_timeout(&addr, self.timeout)?;
        tcp.set_read_timeout(Some(self.timeout))?;
        tcp.set_write_timeout(Some(self.timeout))?;
        Ok(tcp)
    }

    fn tls(&self, u: &Url, pin: Option<String>) -> Result<(rustls::ClientConnection, Arc<Pinned>)> {
        // ring, as deck-mail uses: a printer offers no post-quantum key exchange, which is all
        // the deprecation is about, and aws-lc would add a C toolchain build for one TLS link.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = Arc::new(Pinned {
            pin,
            seen: Mutex::new(None),
            provider: provider.clone(),
        });
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_no_client_auth();
        let name = ServerName::try_from(u.host.clone())?;
        Ok((rustls::ClientConnection::new(Arc::new(config), name)?, verifier))
    }

    /// The certificate the server at `url` shows, by its fingerprint: to pin it once.
    pub fn learn(&self, url: &str) -> Result<String> {
        let u = parse(url)?;
        if !u.tls {
            bail!("{url} isn't https: nothing to pin");
        }
        let mut tcp = self.connect(&u)?;
        let (mut conn, verifier) = self.tls(&u, None)?;
        while conn.is_handshaking() {
            if conn.complete_io(&mut tcp).is_err() {
                break; // refused on purpose, once the certificate was seen
            }
        }
        let seen = verifier.seen.lock().expect("not poisoned").clone();
        seen.context("the scanner showed no certificate")
    }

    pub fn request(&self, method: &str, url: &str, body: Option<(&str, &[u8])>) -> Result<Response> {
        let u = parse(url)?;
        let mut head = format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: deck-documents\r\nConnection: close\r\n",
            u.path, u.host
        );
        if let Some((ctype, data)) = body {
            head += &format!("Content-Type: {ctype}\r\nContent-Length: {}\r\n", data.len());
        } else if method == "POST" || method == "PUT" {
            head += "Content-Length: 0\r\n";
        }
        head += "\r\n";
        let tcp = self.connect(&u)?;
        let raw = if u.tls {
            if self.pin.is_none() {
                bail!("{url} is https: its certificate must be pinned first (deck documents check)");
            }
            let (conn, _) = self.tls(&u, self.pin.clone())?;
            exchange(
                rustls::StreamOwned::new(conn, tcp),
                head.as_bytes(),
                body.map(|b| b.1),
            )?
        } else {
            exchange(tcp, head.as_bytes(), body.map(|b| b.1))?
        };
        response(&raw)
    }
}

/// Sends the request and reads the whole answer (the server closes the connection after it).
fn exchange(mut s: impl Read + Write, head: &[u8], body: Option<&[u8]>) -> Result<Vec<u8>> {
    s.write_all(head)?;
    if let Some(b) = body {
        s.write_all(b)?;
    }
    s.flush()?;
    let mut out = vec![];
    let mut buf = [0u8; 65536];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > LIMIT {
                    bail!("the scanner's answer is over {} MB", LIMIT >> 20);
                }
            }
            // A TLS peer that closes without saying so: what came is all there is.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !out.is_empty() => break,
            Err(e) => return Err(e).context("reading the scanner's answer"),
        }
    }
    Ok(out)
}

/// The status, Location and body of a whole HTTP/1.1 answer (chunked or not).
fn response(raw: &[u8]) -> Result<Response> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("an answer without headers")?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .context("no HTTP status")?;
    let (mut location, mut chunked, mut length) = (None, false, None);
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        match k.trim().to_ascii_lowercase().as_str() {
            "location" => location = Some(v.trim().to_string()),
            "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
            "content-length" => length = v.trim().parse::<usize>().ok(),
            _ => {}
        }
    }
    let rest = &raw[end + 4..];
    let body = if chunked {
        dechunk(rest)?
    } else {
        match length {
            Some(n) if n <= rest.len() => rest[..n].to_vec(),
            Some(n) => bail!("the answer stopped at {} of {n} bytes", rest.len()),
            None => rest.to_vec(),
        }
    };
    Ok(Response {
        status,
        location,
        body,
    })
}

fn dechunk(mut b: &[u8]) -> Result<Vec<u8>> {
    let mut out = vec![];
    loop {
        let eol = b
            .windows(2)
            .position(|w| w == b"\r\n")
            .context("a chunk without its size")?;
        let size = std::str::from_utf8(&b[..eol])?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let n = usize::from_str_radix(size, 16).context("a chunk size")?;
        b = &b[eol + 2..];
        if n == 0 {
            return Ok(out);
        }
        if b.len() < n {
            bail!("the answer stopped inside a chunk");
        }
        out.extend_from_slice(&b[..n]);
        b = b.get(n + 2..).unwrap_or(&[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        let r = response(
            b"HTTP/1.1 201 Created\r\nLocation: /eSCL/ScanJobs/7\r\nContent-Length: 2\r\n\r\nokEXTRA",
        )
        .unwrap();
        assert_eq!(
            (r.status, r.location.as_deref(), r.body.as_slice()),
            (201, Some("/eSCL/ScanJobs/7"), &b"ok"[..])
        );
        let r = response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x\r\nde\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(r.body, b"abcde");
        assert!(response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort").is_err());
        assert_eq!(response(b"HTTP/1.1 503 Busy\r\n\r\n").unwrap().status, 503);
    }

    #[test]
    fn addresses() {
        let u = parse("https://198.51.100.5/eSCL").unwrap();
        assert_eq!(
            (u.tls, u.host.as_str(), u.port, u.path.as_str()),
            (true, "198.51.100.5", 443, "/eSCL")
        );
        let u = parse("http://scanner.test:8080").unwrap();
        assert_eq!((u.tls, u.port, u.path.as_str()), (false, 8080, "/"));
        assert!(parse("ftp://x").is_err());
    }
}
