//! Footage for the web view over HTTP on 127.0.0.1.
//!
//! WebKitGTK only hands `<video>` URLs with schemes it knows to GStreamer, so
//! the `media://` protocol the Windows build uses can't play here. This serves
//! the same files the same way: a URL is `http://127.0.0.1:<port>/<token>/<the
//! file's path, percent-encoded>`, only files inside the recordings folder
//! are served, and every request answers exactly the range asked for. The
//! port is random and so is the token (new each run), so other local programs
//! and web pages can't read footage by guessing.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// A connection that has been silent this long is dropped (the web view keeps
/// connections alive between requests).
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_HEAD_LINE: u64 = 16 * 1024;

/// Where footage lives now; asked for on every request since the setting can change.
pub type RootFn = Arc<dyn Fn() -> PathBuf + Send + Sync>;

pub struct MediaServer {
    base: String,
}

impl MediaServer {
    /// Starts listening. The server thread runs for the life of the process.
    pub fn start(root: RootFn) -> std::io::Result<MediaServer> {
        let token = random_token()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let base = format!("http://127.0.0.1:{port}/{token}/");
        let token = Arc::new(token);
        std::thread::Builder::new().name("media-http".into()).spawn(move || {
            for conn in listener.incoming() {
                let conn = match conn {
                    Ok(c) => c,
                    Err(e) => {
                        log::warn!("media server: {e}");
                        // Don't spin if accept keeps failing (out of descriptors).
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                };
                let (root, token) = (root.clone(), token.clone());
                let spawned = std::thread::Builder::new().name("media-conn".into()).spawn(move || serve_conn(conn, &*root, &token));
                if let Err(e) = spawned {
                    log::warn!("media server: {e}");
                }
            }
        })?;
        log::info!("media server on 127.0.0.1:{port}");
        Ok(MediaServer { base })
    }

    /// The URL prefix; a file's percent-encoded path goes after it.
    pub fn base_url(&self) -> &str {
        &self.base
    }
}

fn random_token() -> std::io::Result<String> {
    let mut b = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse "bytes=a-b" / "bytes=a-" / "bytes=-n" into an inclusive range.
fn parse_range(h: &str, len: u64) -> Option<(u64, u64)> {
    let r = h.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = r.split_once('-')?;
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        (len.saturating_sub(n), len.checked_sub(1)?)
    } else {
        let s: u64 = a.parse().ok()?;
        let e = if b.is_empty() { len.checked_sub(1)? } else { b.parse::<u64>().ok()?.min(len.checked_sub(1)?) };
        (s, e)
    };
    (start <= end && start < len).then_some((start, end))
}

/// The same check as the Windows `media` handler: the file must exist and be
/// inside the recordings folder once symlinks and `..` are resolved. The error
/// is the HTTP status to answer with.
fn resolve(root: &Path, raw: &str) -> Result<PathBuf, u16> {
    // Paths in URLs are absolute (the web view is given the files' full paths);
    // a relative one would be read against this process's folder.
    if !Path::new(raw).is_absolute() {
        return Err(404);
    }
    let (Ok(p), Ok(r)) = (PathBuf::from(raw).canonicalize(), root.canonicalize()) else { return Err(404) };
    if !p.starts_with(&r) {
        return Err(403);
    }
    if !p.is_file() {
        return Err(404);
    }
    Ok(p)
}

fn content_type(p: &Path) -> &'static str {
    match p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).as_deref() {
        Some("mp4") => "video/mp4",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

/// What to send for one request: a head, and for a file the byte span of it.
struct Reply {
    head: String,
    body: Option<(File, u64, u64)>,
}

fn status_only(code: u16, extra: &str) -> Reply {
    let text = match code {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        _ => "Internal Server Error",
    };
    Reply { head: format!("HTTP/1.1 {code} {text}\r\n{extra}Content-Length: 0\r\n\r\n"), body: None }
}

fn answer(root: &Path, token: &str, method: &str, target: &str, range: Option<&str>) -> Reply {
    if method != "GET" && method != "HEAD" {
        return status_only(405, "Allow: GET, HEAD\r\n");
    }
    let path = target.split(['?', '#']).next().unwrap_or("");
    let Some(rest) = path.strip_prefix('/').and_then(|p| p.strip_prefix(token)).and_then(|p| p.strip_prefix('/')) else {
        return status_only(404, "");
    };
    let p = match resolve(root, &percent_decode(rest)) {
        Ok(p) => p,
        Err(code) => return status_only(code, ""),
    };
    let Ok(f) = File::open(&p) else { return status_only(404, "") };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let (start, end, partial) = match range.map(|h| parse_range(h, len)) {
        Some(Some((s, e))) => (s, e, true),
        Some(None) => return status_only(416, &format!("Content-Range: bytes */{len}\r\n")),
        None => (0, len.saturating_sub(1), false),
    };
    let n = if len == 0 { 0 } else { end - start + 1 };
    let (status, content_range) = if partial {
        ("206 Partial Content", format!("Content-Range: bytes {start}-{end}/{len}\r\n"))
    } else {
        ("200 OK", String::new())
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\n{content_range}Content-Length: {n}\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\n\r\n",
        content_type(&p)
    );
    Reply { head, body: (method == "GET").then_some((f, start, n)) }
}

/// Reads one header line; `None` when the client is gone, or sends a line too long to be one.
fn read_line(rd: &mut impl BufRead) -> Option<String> {
    let mut line = String::new();
    let n = rd.take(MAX_HEAD_LINE).read_line(&mut line).ok()?;
    (n > 0 && line.ends_with('\n')).then_some(line)
}

fn serve_conn(mut s: TcpStream, root: &(dyn Fn() -> PathBuf + Send + Sync), token: &str) {
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(IDLE_TIMEOUT));
    let _ = s.set_write_timeout(Some(IDLE_TIMEOUT));
    let Ok(clone) = s.try_clone() else { return };
    let mut rd = BufReader::new(clone);
    loop {
        let Some(line) = read_line(&mut rd) else { return };
        let mut parts = line.split_whitespace();
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            let _ = s.write_all(status_only(400, "Connection: close\r\n").head.as_bytes());
            return;
        };
        let (method, target) = (method.to_string(), target.to_string());
        let mut range = None;
        let mut close = false;
        loop {
            let Some(h) = read_line(&mut rd) else { return };
            if h.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.eq_ignore_ascii_case("range") {
                    range = Some(v.trim().to_string());
                } else if k.eq_ignore_ascii_case("connection") && v.trim().eq_ignore_ascii_case("close") {
                    close = true;
                }
            }
        }
        let reply = answer(&root(), token, &method, &target, range.as_deref());
        if s.write_all(reply.head.as_bytes()).is_err() {
            return;
        }
        if let Some((mut f, start, n)) = reply.body {
            if f.seek(SeekFrom::Start(start)).is_err() {
                return;
            }
            let mut left = n;
            let mut buf = vec![0u8; 256 * 1024];
            while left > 0 {
                let want = left.min(buf.len() as u64) as usize;
                let k = f.read(&mut buf[..want]).unwrap_or(0);
                // A short file or a client that aborted (a seek): the connection is done.
                if k == 0 || s.write_all(&buf[..k]).is_err() {
                    return;
                }
                left -= k as u64;
            }
        }
        if close {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("frl-media-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn enc(p: &Path) -> String {
        p.to_string_lossy().bytes().map(|b| format!("%{b:02X}")).collect()
    }

    /// One request on a fresh connection; returns the status line and the body.
    fn get(base: &str, target: &str, method: &str, range: Option<&str>) -> (String, Vec<u8>) {
        let hostport = base.trim_start_matches("http://").split('/').next().unwrap_or("").to_string();
        let mut c = TcpStream::connect(&hostport).expect("connect");
        c.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
        let r = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
        write!(c, "{method} {target} HTTP/1.1\r\nHost: {hostport}\r\n{r}Connection: close\r\n\r\n").expect("send");
        let mut all = Vec::new();
        let _ = c.read_to_end(&mut all);
        let split = all.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4).unwrap_or(all.len());
        (String::from_utf8_lossy(&all[..split]).into_owned(), all[split..].to_vec())
    }

    fn server(root: &Path) -> MediaServer {
        let root = root.to_path_buf();
        MediaServer::start(Arc::new(move || root.clone())).expect("start")
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 99)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 19)));
        assert_eq!(parse_range("bytes=90-200", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }

    #[test]
    fn decodes_percent_escapes() {
        assert_eq!(percent_decode("%2Fhome%2Fme%20x.mp4"), "/home/me x.mp4");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%2"), "%zz%2");
    }

    #[test]
    fn serves_exact_ranges_and_refuses_the_rest() {
        let root = scratch("serve");
        let f = root.join("a b.mp4");
        std::fs::write(&f, (0u8..=255).collect::<Vec<_>>()).expect("write");
        let srv = server(&root);
        let url = |p: &Path| format!("/{}", srv.base_url().splitn(4, '/').nth(3).unwrap_or("").to_string() + &enc(p));

        let (head, body) = get(srv.base_url(), &url(&f), "GET", Some("bytes=16-31"));
        assert!(head.starts_with("HTTP/1.1 206"), "{head}");
        assert!(head.contains("Content-Range: bytes 16-31/256"));
        assert_eq!(body, (16u8..=31).collect::<Vec<_>>());

        let (head, body) = get(srv.base_url(), &url(&f), "GET", Some("bytes=-4"));
        assert!(head.starts_with("HTTP/1.1 206"));
        assert_eq!(body, vec![252, 253, 254, 255]);

        let (head, body) = get(srv.base_url(), &url(&f), "GET", None);
        assert!(head.starts_with("HTTP/1.1 200"));
        assert!(head.contains("Accept-Ranges: bytes") && head.contains("video/mp4"));
        assert_eq!(body.len(), 256);

        let (head, body) = get(srv.base_url(), &url(&f), "HEAD", None);
        assert!(head.starts_with("HTTP/1.1 200") && head.contains("Content-Length: 256"));
        assert!(body.is_empty());

        let (head, _) = get(srv.base_url(), &url(&f), "GET", Some("bytes=256-"));
        assert!(head.starts_with("HTTP/1.1 416"), "{head}");
        assert!(head.contains("Content-Range: bytes */256"));

        let (head, _) = get(srv.base_url(), &url(&f), "POST", None);
        assert!(head.starts_with("HTTP/1.1 405"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_a_wrong_token_and_paths_outside_the_folder() {
        let root = scratch("deny-root");
        let other = scratch("deny-other");
        let inside = root.join("a.mp4");
        let outside = other.join("secret.mp4");
        std::fs::write(&inside, b"in").expect("write");
        std::fs::write(&outside, b"out").expect("write");
        // A symlink inside the folder pointing out of it.
        std::os::unix::fs::symlink(&outside, root.join("link.mp4")).expect("symlink");
        let srv = server(&root);
        let prefix = format!("/{}", srv.base_url().splitn(4, '/').nth(3).unwrap_or(""));

        let (head, body) = get(srv.base_url(), &format!("{prefix}{}", enc(&inside)), "GET", None);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(body, b"in");

        for p in [outside.clone(), root.join("link.mp4"), root.join("..").join(other.file_name().expect("name")).join("secret.mp4")] {
            let (head, body) = get(srv.base_url(), &format!("{prefix}{}", enc(&p)), "GET", None);
            assert!(head.starts_with("HTTP/1.1 403"), "{p:?}: {head}");
            assert!(body.is_empty());
        }
        // Plain "../" in the URL itself is just a path that doesn't exist.
        let (head, _) = get(srv.base_url(), &format!("{prefix}../../etc/passwd"), "GET", None);
        assert!(head.starts_with("HTTP/1.1 404"), "{head}");
        // A folder is not a file.
        let (head, _) = get(srv.base_url(), &format!("{prefix}{}", enc(&root)), "GET", None);
        assert!(head.starts_with("HTTP/1.1 404"), "{head}");

        for bad in [format!("/{}", "0".repeat(32) + "/" + &enc(&inside)), format!("/{}", enc(&inside)), "/".to_string()] {
            let (head, body) = get(srv.base_url(), &bad, "GET", None);
            assert!(head.starts_with("HTTP/1.1 404"), "{bad}: {head}");
            assert!(body.is_empty());
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn keeps_a_connection_for_several_requests() {
        let root = scratch("keepalive");
        let f = root.join("a.mp4");
        std::fs::write(&f, (0u8..100).collect::<Vec<_>>()).expect("write");
        let srv = server(&root);
        let target = format!("/{}", srv.base_url().splitn(4, '/').nth(3).unwrap_or("").to_string() + &enc(&f));
        let hostport = srv.base_url().trim_start_matches("http://").split('/').next().unwrap_or("").to_string();
        let mut c = TcpStream::connect(&hostport).expect("connect");
        c.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
        let mut rd = BufReader::new(c.try_clone().expect("clone"));
        for (a, b) in [(0u64, 9u64), (50, 59)] {
            write!(c, "GET {target} HTTP/1.1\r\nRange: bytes={a}-{b}\r\n\r\n").expect("send");
            let mut status = String::new();
            rd.read_line(&mut status).expect("status");
            assert!(status.starts_with("HTTP/1.1 206"), "{status}");
            loop {
                let mut h = String::new();
                rd.read_line(&mut h).expect("header");
                if h.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; 10];
            rd.read_exact(&mut body).expect("body");
            assert_eq!(body, (a as u8..=b as u8).collect::<Vec<_>>());
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
