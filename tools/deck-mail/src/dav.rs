//! The archive's server, over WebDAV: folders made as needed, and files put there only as new
//! ones. A name taken gets " (2)", " (3)"… (or -2, -3… in the hyphens style); a file already
//! there with the same bytes is the one sent before, whose answer was lost. A client
//! certificate when the server asks for one (`cert`).

use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::time::Duration;
use ureq::tls::{ClientCert, PemItem, TlsConfig};

pub struct Dav {
    /// The WebDAV root, ending in /.
    base: String,
    auth: String,
    agent: ureq::Agent,
    made: HashSet<String>,
    hyphens: bool,
    /// Seconds to wait before trying a PUT again (the tests don't).
    pub pause: fn(u64),
}

/// A path in the archive as a URL path: each part percent-encoded, the slashes kept.
pub fn quote(rel: &str) -> String {
    let mut out = String::new();
    for b in rel.bytes() {
        if b.is_ascii_alphanumeric() || b"/_.-~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn basic(user: &str, password: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let data = format!("{user}:{password}");
    let data = data.as_bytes();
    let mut out = String::from("Basic ");
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() {
                T[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

impl Dav {
    /// `url`: the WebDAV root; `cert`: a PEM file with the client certificate and its key.
    pub fn new(url: &str, user: &str, password: &str, cert: Option<&str>, hyphens: bool) -> Result<Dav> {
        let mut config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .allow_non_standard_methods(true)
            .timeout_global(Some(Duration::from_secs(120)))
            .user_agent("deck-mail");
        if let Some(cert) = cert {
            let path = crate::paths::expand(cert);
            let pem = std::fs::read(&path)
                .with_context(|| format!("reading the client certificate {}", path.display()))?;
            let (mut certs, mut key) = (vec![], None);
            for item in ureq::tls::parse_pem(&pem) {
                match item.with_context(|| format!("reading {}", path.display()))? {
                    PemItem::Certificate(c) => certs.push(c),
                    PemItem::PrivateKey(k) => key = Some(k),
                    _ => {}
                }
            }
            let key = key.with_context(|| format!("{}: no private key", path.display()))?;
            config = config.tls_config(
                TlsConfig::builder()
                    .client_cert(Some(ClientCert::new_with_certs(&certs, key)))
                    .build(),
            );
        }
        Ok(Dav {
            base: format!("{}/", url.trim_end_matches('/')),
            auth: basic(user, password),
            agent: config.build().into(),
            made: HashSet::new(),
            hyphens,
            pause: |s| std::thread::sleep(Duration::from_secs(s)),
        })
    }

    /// One request: its status and body. Err only when the server can't be reached.
    fn request(
        &self,
        method: &str,
        rel: &str,
        body: Option<&[u8]>,
        headers: &[(&str, &str)],
    ) -> Result<(u16, Vec<u8>)> {
        let mut b = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{}", self.base, quote(rel)))
            .header("Authorization", &self.auth);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let response = match body {
            Some(data) => self.agent.run(b.body(data)?),
            None => self.agent.run(b.body(())?),
        };
        let mut r = response.with_context(|| format!("{method} {rel}"))?;
        let status = r.status().as_u16();
        let data = if method == "HEAD" {
            vec![]
        } else {
            r.body_mut()
                .with_config()
                .limit(1 << 30)
                .read_to_vec()
                .unwrap_or_default()
        };
        Ok((status, data))
    }

    pub fn status(&self, method: &str, rel: &str) -> Result<u16> {
        self.request(method, rel, None, &[]).map(|(s, _)| s)
    }

    /// Whether the folder is there (PROPFIND answers 207).
    pub fn has_folder(&self, rel: &str) -> Result<bool> {
        Ok(self.request("PROPFIND", rel, None, &[("Depth", "0")])?.0 == 207)
    }

    /// Puts `data` at `rel`, making its folders; never over another file. Returns the path used.
    pub fn put(&mut self, rel: &str, data: &[u8]) -> Result<String> {
        let parts: Vec<&str> = rel.split('/').collect();
        for i in 1..parts.len() {
            let dir = parts[..i].join("/");
            if !self.made.contains(&dir) {
                let s = self.status("MKCOL", &dir)?;
                if s != 201 && s != 405 {
                    bail!("WebDAV: can't create {dir} ({s})");
                }
                self.made.insert(dir);
            }
        }
        let stem = rel.strip_suffix(".pdf").unwrap_or(rel).to_string();
        let (mut rel, mut n, mut tries, mut status) = (rel.to_string(), 1, 0u64, None);
        loop {
            // Also after a failed PUT: a gateway timeout often comes after the server stored it.
            let head = self.status("HEAD", &rel)?;
            if head != 200 && head != 404 {
                bail!("WebDAV: can't tell whether {rel} is there ({head})");
            }
            if head == 200 {
                let (s, there) = self.request("GET", &rel, None, &[])?;
                if s == 200 && there == data {
                    return Ok(rel);
                }
                n += 1;
                rel = if self.hyphens {
                    format!("{stem}-{n}.pdf")
                } else {
                    format!("{stem} ({n}).pdf")
                };
                continue;
            }
            if tries == 4 {
                bail!(
                    "WebDAV: uploading {rel} failed ({})",
                    status.map_or("no answer".into(), |s: u16| s.to_string())
                );
            }
            tries += 1;
            // Only as a new file: the server refuses (412) one that has appeared since.
            status = self
                .request("PUT", &rel, Some(data), &[("If-None-Match", "*")])
                .ok()
                .map(|(s, _)| s);
            match status {
                Some(201 | 204) => return Ok(rel),
                Some(412) => continue,
                Some(s) if s < 500 => bail!("WebDAV: uploading {rel} failed ({s})"),
                _ => (self.pause)(10 * tries),
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A WebDAV server on localhost: `files` by path, `head` a status HEAD answers instead,
    /// `race` bytes that appear at a path just before the first PUT to it, `put` a status PUT
    /// answers instead of storing. Every request is logged as (method, path).
    #[derive(Default)]
    pub struct Fake {
        pub files: HashMap<String, Vec<u8>>,
        pub head: Option<u16>,
        pub race: Option<Vec<u8>>,
        pub put: Option<u16>,
        pub log: Vec<(String, String)>,
    }

    pub fn serve(fake: Fake) -> (String, Arc<Mutex<Fake>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/dav", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(fake));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut s = stream.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let (mut len, mut if_none) = (0, false);
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    let lower = h.to_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if lower.starts_with("if-none-match: *") {
                        if_none = true;
                    }
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                let req: Vec<&str> = line.split_whitespace().collect();
                let (method, path) = (
                    req[0].to_string(),
                    req[1].strip_prefix("/dav/").unwrap_or(req[1]).to_string(),
                );
                let path = percent_decode(&path);
                let mut f = shared.lock().unwrap();
                f.log.push((method.clone(), path.clone()));
                let (status, out): (u16, Vec<u8>) = match method.as_str() {
                    "MKCOL" => (201, vec![]),
                    "PROPFIND" => (207, b"<multistatus/>".to_vec()),
                    "HEAD" => (
                        f.head
                            .unwrap_or(if f.files.contains_key(&path) { 200 } else { 404 }),
                        vec![],
                    ),
                    "GET" => match f.files.get(&path) {
                        Some(d) => (200, d.clone()),
                        None => (404, vec![]),
                    },
                    "PUT" => {
                        assert!(if_none, "a PUT that could replace a file");
                        if let Some(race) = f.race.take() {
                            f.files.insert(path.clone(), race);
                        }
                        if f.files.contains_key(&path) {
                            (412, vec![])
                        } else if let Some(s) = f.put {
                            (s, vec![])
                        } else {
                            f.files.insert(path, body);
                            (201, vec![])
                        }
                    }
                    _ => (404, vec![]),
                };
                drop(f);
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    out.len()
                );
                let _ = s.write_all(head.as_bytes());
                if method != "HEAD" {
                    let _ = s.write_all(&out);
                }
            }
        });
        (url, state)
    }

    fn percent_decode(s: &str) -> String {
        let b = s.as_bytes();
        let (mut out, mut i) = (vec![], 0);
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() + 1 {
                out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16).unwrap());
                i += 3;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    fn put(fake: Fake, hyphens: bool) -> (Result<String>, Arc<Mutex<Fake>>) {
        let (url, state) = serve(fake);
        let mut dav = Dav::new(&url, "u", "secret", None, hyphens).unwrap();
        dav.pause = |_| {};
        (dav.put("2026/11/a b.pdf", b"%PDF new"), state)
    }

    fn files(pairs: &[(&str, &[u8])]) -> HashMap<String, Vec<u8>> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_vec())).collect()
    }

    fn puts(state: &Arc<Mutex<Fake>>) -> usize {
        state
            .lock()
            .unwrap()
            .log
            .iter()
            .filter(|(m, _)| m == "PUT")
            .count()
    }

    #[test]
    fn new_file_and_its_folders() {
        let (got, state) = put(Fake::default(), false);
        assert_eq!(got.unwrap(), "2026/11/a b.pdf");
        let f = state.lock().unwrap();
        assert_eq!(f.files["2026/11/a b.pdf"], b"%PDF new");
        let made: Vec<&str> = f
            .log
            .iter()
            .filter(|(m, _)| m == "MKCOL")
            .map(|(_, p)| p.as_str())
            .collect();
        assert_eq!(made, ["2026", "2026/11"]);
    }

    #[test]
    fn name_taken_gets_the_next() {
        let fake = Fake {
            files: files(&[
                ("2026/11/a b.pdf", b"%PDF other"),
                ("2026/11/a b (2).pdf", b"%PDF 3"),
            ]),
            ..Default::default()
        };
        let (got, state) = put(fake, false);
        assert_eq!(got.unwrap(), "2026/11/a b (3).pdf");
        assert_eq!(state.lock().unwrap().files["2026/11/a b.pdf"], b"%PDF other");
        let fake = Fake {
            files: files(&[("2026/11/a b.pdf", b"x")]),
            ..Default::default()
        };
        assert_eq!(put(fake, true).0.unwrap(), "2026/11/a b-2.pdf");
    }

    #[test]
    fn same_bytes_already_there() {
        let fake = Fake {
            files: files(&[("2026/11/a b.pdf", b"%PDF new")]),
            ..Default::default()
        };
        let (got, state) = put(fake, false);
        assert_eq!(got.unwrap(), "2026/11/a b.pdf");
        assert_eq!(puts(&state), 0);
    }

    #[test]
    fn head_other_than_404_is_an_error_not_absence() {
        for status in [401, 403, 429, 500, 503] {
            let fake = Fake {
                files: files(&[("2026/11/a b.pdf", b"%PDF kept")]),
                head: Some(status),
                ..Default::default()
            };
            let (got, state) = put(fake, false);
            assert!(got.is_err(), "{status}");
            assert_eq!(puts(&state), 0);
            assert_eq!(state.lock().unwrap().files["2026/11/a b.pdf"], b"%PDF kept");
        }
    }

    #[test]
    fn a_file_appearing_before_the_put_is_kept() {
        let (got, state) = put(
            Fake {
                race: Some(b"%PDF someone's".to_vec()),
                ..Default::default()
            },
            false,
        );
        assert_eq!(got.unwrap(), "2026/11/a b (2).pdf");
        let f = state.lock().unwrap();
        assert_eq!(f.files["2026/11/a b.pdf"], b"%PDF someone's");
        assert_eq!(f.files["2026/11/a b (2).pdf"], b"%PDF new");
        let (got, state) = put(
            Fake {
                race: Some(b"%PDF new".to_vec()),
                ..Default::default()
            },
            false,
        );
        assert_eq!(got.unwrap(), "2026/11/a b.pdf");
        assert_eq!(state.lock().unwrap().files.len(), 1);
    }

    #[test]
    fn refused_put_fails_at_once_and_server_errors_are_retried() {
        let (got, state) = put(
            Fake {
                put: Some(403),
                ..Default::default()
            },
            false,
        );
        assert!(got.is_err());
        assert_eq!(puts(&state), 1);
        let (got, state) = put(
            Fake {
                put: Some(502),
                ..Default::default()
            },
            false,
        );
        assert!(got.is_err());
        assert_eq!(puts(&state), 4);
    }

    #[test]
    fn quoting() {
        assert_eq!(
            quote("2026/11/17-Računi - a (2).pdf"),
            "2026/11/17-Ra%C4%8Duni%20-%20a%20%282%29.pdf"
        );
        assert_eq!(basic("u", "secret"), "Basic dTpzZWNyZXQ=");
    }
}
