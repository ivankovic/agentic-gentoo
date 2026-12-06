//! The scanner, over eSCL: AirPrint's scanning, HTTP(S) and XML, so no SANE and no driver.
//! A job is POSTed to `ScanJobs`, the page fetched from the job's `NextDocument`. Over HTTPS
//! (some printers answer only there) its own certificate is pinned (http.rs).

use crate::http::Client;
use anyhow::{Context, Result, bail};
use std::time::{Duration, Instant};

const SCAN: &str = "http://schemas.hp.com/imaging/escl/2011/05/03";
const PWG: &str = "http://www.pwg.org/schemas/2010/12/sm";
/// A4 in eSCL's units, 1/300 inch: what the glass takes.
const A4: (u32, u32) = (2480, 3508);
pub struct Scanner {
    pub base: String,
    http: Client,
}

/// What the scanner says it can do.
pub struct Capabilities {
    pub model: String,
    pub sources: Vec<String>,
    pub resolutions: Vec<u32>,
    pub color_modes: Vec<String>,
    pub formats: Vec<String>,
}

impl Scanner {
    /// `pin`: the fingerprint of the scanner's certificate, for https.
    pub fn new(base: &str, pin: Option<String>, timeout: Duration) -> Scanner {
        Scanner {
            base: base.trim_end_matches('/').to_string(),
            http: Client { pin, timeout },
        }
    }

    fn get(&self, url: &str) -> Result<(u16, Vec<u8>)> {
        let r = self
            .http
            .request("GET", url, None)
            .with_context(|| self.unreachable())?;
        Ok((r.status, r.body))
    }

    fn unreachable(&self) -> String {
        format!("the scanner doesn't answer at {}", self.base)
    }

    /// The scanner's state: Idle, Processing, Testing, Stopped or Down.
    pub fn status(&self) -> Result<String> {
        let (status, body) = self.get(&format!("{}/ScannerStatus", self.base))?;
        if status != 200 {
            bail!("the scanner's status: HTTP {status}");
        }
        let xml = String::from_utf8_lossy(&body);
        let doc = roxmltree::Document::parse(&xml).context("reading the scanner's status")?;
        Ok(texts(&doc, PWG, "State")
            .into_iter()
            .next()
            .unwrap_or_else(|| "?".into()))
    }

    pub fn capabilities(&self) -> Result<Capabilities> {
        let (status, body) = self.get(&format!("{}/ScannerCapabilities", self.base))?;
        if status != 200 {
            bail!("the scanner's capabilities: HTTP {status}");
        }
        let xml = String::from_utf8_lossy(&body);
        let doc = roxmltree::Document::parse(&xml).context("reading the scanner's capabilities")?;
        let mut resolutions: Vec<u32> = texts(&doc, SCAN, "XResolution")
            .iter()
            .filter_map(|r| r.parse().ok())
            .collect();
        resolutions.sort();
        resolutions.dedup();
        let mut formats = texts(&doc, PWG, "DocumentFormat");
        formats.extend(texts(&doc, SCAN, "DocumentFormatExt"));
        let sources = doc
            .root_element()
            .children()
            .filter(|n| n.is_element() && matches!(n.tag_name().name(), "Platen" | "Adf"))
            .map(|n| n.tag_name().name().to_string())
            .collect();
        Ok(Capabilities {
            model: texts(&doc, PWG, "MakeAndModel")
                .into_iter()
                .next()
                .unwrap_or_default(),
            sources,
            resolutions,
            color_modes: dedup(texts(&doc, SCAN, "ColorMode")),
            formats: dedup(formats),
        })
    }

    pub fn settings(dpi: u32, color: bool) -> String {
        let (w, h) = A4;
        let mode = if color { "RGB24" } else { "Grayscale8" };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScanSettings xmlns:scan="{SCAN}" xmlns:pwg="{PWG}">
  <pwg:Version>2.6</pwg:Version>
  <scan:Intent>Document</scan:Intent>
  <pwg:ScanRegions><pwg:ScanRegion>
    <pwg:ContentRegionUnits>escl:ThreeHundredthsOfInches</pwg:ContentRegionUnits>
    <pwg:XOffset>0</pwg:XOffset><pwg:YOffset>0</pwg:YOffset>
    <pwg:Width>{w}</pwg:Width><pwg:Height>{h}</pwg:Height>
  </pwg:ScanRegion></pwg:ScanRegions>
  <pwg:InputSource>Platen</pwg:InputSource>
  <scan:ColorMode>{mode}</scan:ColorMode>
  <scan:XResolution>{dpi}</scan:XResolution><scan:YResolution>{dpi}</scan:YResolution>
  <pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat>
  <scan:DocumentFormatExt>image/jpeg</scan:DocumentFormatExt>
</scan:ScanSettings>
"#
        )
    }

    /// One page from the glass, as JPEG. A scanner waking up, or busy, answers 503 (or 409) for
    /// a while: it's asked again until `wait` is up.
    pub fn scan(&self, dpi: u32, color: bool, wait: Duration) -> Result<Vec<u8>> {
        let deadline = Instant::now() + wait;
        let jobs = format!("{}/ScanJobs", self.base);
        let settings = Scanner::settings(dpi, color);
        let location = loop {
            let r = self
                .http
                .request("POST", &jobs, Some(("text/xml", settings.as_bytes())))
                .with_context(|| self.unreachable())?;
            match r.status {
                201 => break r.location,
                503 | 409 if Instant::now() < deadline => std::thread::sleep(Duration::from_secs(2)),
                s => bail!("the scanner refused the scan: HTTP {s}"),
            }
        };
        let job = join(
            &self.base,
            location
                .as_deref()
                .context("the scanner gave no job to fetch the page from")?,
        );
        loop {
            let (status, body) = self.get(&format!("{job}/NextDocument"))?;
            match status {
                200 if !body.is_empty() => {
                    // Some scanners want the job ended; others have ended it: either is fine.
                    let _ = self.http.request("DELETE", &job, None);
                    return Ok(body);
                }
                503 | 409 if Instant::now() < deadline => std::thread::sleep(Duration::from_secs(1)),
                s => bail!("no page from the scanner: HTTP {s}"),
            }
        }
    }
}

/// A job's Location, as the scanner gives it (whole, or a path on its host), as a URL.
fn join(base: &str, location: &str) -> String {
    let location = location.trim_end_matches('/');
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    if location.starts_with('/') {
        let host_end = base.find("://").map_or(0, |i| i + 3);
        let host_end = base[host_end..].find('/').map_or(base.len(), |i| host_end + i);
        return format!("{}{location}", &base[..host_end]);
    }
    format!("{base}/ScanJobs/{location}")
}

fn texts(doc: &roxmltree::Document, ns: &str, name: &str) -> Vec<String> {
    doc.descendants()
        .filter(|n| n.has_tag_name((ns, name)))
        .filter_map(|n| n.text().map(|t| t.trim().to_string()))
        .filter(|t| !t.is_empty())
        .collect()
}

fn dedup(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A scanner on localhost: busy (503) for `busy` tries, then the job and its page. Logs
    /// each request's method and path.
    fn fake(busy: usize) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/eSCL", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(vec![]));
        let seen = log.clone();
        std::thread::spawn(move || {
            let mut busy = busy;
            for stream in listener.incoming() {
                let mut s = stream.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let (mut len, mut h) = (0usize, String::new());
                loop {
                    h.clear();
                    r.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                let req: Vec<&str> = line.split_whitespace().collect();
                seen.lock().unwrap().push(format!("{} {}", req[0], req[1]));
                let (status, headers, out): (&str, &str, &[u8]) = match (req[0], req[1]) {
                    ("POST", "/eSCL/ScanJobs") if busy > 0 => {
                        busy -= 1;
                        ("503 Busy", "", b"")
                    }
                    ("POST", "/eSCL/ScanJobs") => {
                        assert!(String::from_utf8_lossy(&body).contains("<pwg:InputSource>Platen"));
                        ("201 Created", "Location: /eSCL/ScanJobs/42\r\n", b"")
                    }
                    ("GET", "/eSCL/ScanJobs/42/NextDocument") => ("200 OK", "", b"\xff\xd8 a page"),
                    ("DELETE", _) => ("200 OK", "", b""),
                    ("GET", "/eSCL/ScannerStatus") => (
                        "200 OK",
                        "",
                        br#"<scan:ScannerStatus xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm"><pwg:Version>2.6</pwg:Version><pwg:State>Idle</pwg:State></scan:ScannerStatus>"#,
                    ),
                    _ => ("404 Not Found", "", b""),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    out.len()
                );
                s.write_all(head.as_bytes()).unwrap();
                s.write_all(out).unwrap();
            }
        });
        (base, log)
    }

    #[test]
    fn scans_a_page_from_a_waking_scanner() {
        let (base, log) = fake(1);
        let s = Scanner::new(&base, None, Duration::from_secs(10));
        assert_eq!(s.status().unwrap(), "Idle");
        assert_eq!(
            s.scan(300, true, Duration::from_secs(10)).unwrap(),
            b"\xff\xd8 a page"
        );
        assert_eq!(
            *log.lock().unwrap(),
            [
                "GET /eSCL/ScannerStatus",
                "POST /eSCL/ScanJobs",
                "POST /eSCL/ScanJobs",
                "GET /eSCL/ScanJobs/42/NextDocument",
                "DELETE /eSCL/ScanJobs/42"
            ]
        );
    }

    #[test]
    fn not_there() {
        let s = Scanner::new("http://127.0.0.1:9/eSCL", None, Duration::from_secs(2));
        assert!(s.scan(300, true, Duration::from_secs(0)).is_err());
    }

    #[test]
    fn settings_and_locations() {
        let x = Scanner::settings(600, false);
        assert!(x.contains("<scan:ColorMode>Grayscale8</scan:ColorMode>"));
        assert!(x.contains("<scan:XResolution>600</scan:XResolution>"));
        assert!(x.contains("<pwg:Width>2480</pwg:Width><pwg:Height>3508</pwg:Height>"));
        let base = "http://198.51.100.5/eSCL";
        assert_eq!(
            join(base, "/eSCL/ScanJobs/7/"),
            "http://198.51.100.5/eSCL/ScanJobs/7"
        );
        assert_eq!(
            join(base, "http://198.51.100.5:80/eSCL/ScanJobs/7"),
            "http://198.51.100.5:80/eSCL/ScanJobs/7"
        );
        assert_eq!(join(base, "7"), "http://198.51.100.5/eSCL/ScanJobs/7");
    }
}
