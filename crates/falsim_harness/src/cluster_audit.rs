// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! In-process end-of-branch cluster auditor (`cladefs-cluster-audit cluster`) for Falsim
//! deterministic exploration.

use anyhow::{Context, Result, anyhow, bail};
use bucket_cell::buggify::falsim_device;
use bucket_cell::layout::{self, CellId};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};
use url::Url;

/// Default host data directory checked during host audit.
pub const DEFAULT_DATA_ROOT: &str = "/data";
/// Default daemon PID file path checked during host audit.
pub const DEFAULT_PID_FILE: &str = "/run/cladefsd/cladefsd.pid";
/// Default maximum open FD threshold for host audit.
pub const DEFAULT_MAX_FDS: usize = 256;
/// Default S3 endpoint URL used in Falsim clusters.
pub const DEFAULT_S3_URL: &str = "http://10.0.0.1:9000";
/// Default S3 bucket name audited in Falsim clusters.
pub const DEFAULT_BUCKET: &str = "cladefs";
/// Default `SIGTERM` clean-drain timeout in milliseconds for cluster audit.
pub const DEFAULT_CLUSTER_DRAIN_MS: u64 = 3000;
const MAX_S3_LIST_PAGES: usize = 1000;

/// Options for [`audit_cluster`].
#[derive(Clone, Debug)]
pub struct ClusterAuditOptions {
    /// S3 endpoint URL (`http://host:port`).
    pub s3: String,
    /// Primary bucket name to verify.
    pub bucket: String,
    /// Host `chaos-agent` TCP addresses (`ip:9100`).
    pub hosts: Vec<String>,
    /// `SIGTERM` clean-drain timeout passed to `cladefs-cluster-audit host`.
    pub check_drain_ms: u64,
    /// Maximum open FD limit passed to `cladefs-cluster-audit host`.
    pub max_fds: usize,
    /// Host data root passed to `cladefs-cluster-audit host`.
    pub data_root: String,
    /// Daemon PID file passed to `cladefs-cluster-audit host`.
    pub pid_file: String,
}

impl Default for ClusterAuditOptions {
    fn default() -> Self {
        Self {
            s3: DEFAULT_S3_URL.to_owned(),
            bucket: DEFAULT_BUCKET.to_owned(),
            hosts: Vec::new(),
            check_drain_ms: DEFAULT_CLUSTER_DRAIN_MS,
            max_fds: DEFAULT_MAX_FDS,
            data_root: DEFAULT_DATA_ROOT.to_owned(),
            pid_file: DEFAULT_PID_FILE.to_owned(),
        }
    }
}

fn audit_err(id: &str, tag: &str, msg: &str) -> anyhow::Error {
    falsim_device::always_fail(id, msg);
    eprintln!("{tag} {msg}");
    anyhow!("{tag} {msg}")
}

/// Collapse multiline text into a bounded single-line diagnostic string.
pub fn one_line(text: &str) -> String {
    let s = text.replace(['\r', '\n'], " ");
    let trimmed = s.trim();
    if trimmed.len() > 512 {
        let mut truncated: String = trimmed.chars().take(512).collect();
        truncated.push_str("...");
        truncated
    } else {
        trimmed.to_owned()
    }
}

fn uri_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

fn xml_unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml_unescape(&xml[start..end]))
}

fn decode_http_chunked(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_end) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = &raw[pos..pos + rel_end];
        let size_hex = size_line.split(|&b| b == b';').next().unwrap_or(size_line);
        let Ok(size_str) = std::str::from_utf8(size_hex) else {
            break;
        };
        let Ok(chunk_len) = usize::from_str_radix(size_str.trim(), 16) else {
            break;
        };
        pos += rel_end + 2;
        if chunk_len == 0 {
            break;
        }
        let end = pos.saturating_add(chunk_len).min(raw.len());
        out.extend_from_slice(&raw[pos..end]);
        pos = end;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    out
}

/// Parsed `http://` S3 endpoint address and `Host` header.
pub struct HttpEndpoint {
    /// Resolved socket address.
    pub addr: SocketAddr,
    /// Formatted `host:port` header value.
    pub host_header: String,
}

/// Parse an `http://host:port` S3 endpoint URL.
pub fn parse_http_endpoint(raw_url: &str) -> Result<HttpEndpoint> {
    let parsed = Url::parse(raw_url).with_context(|| format!("parsing --s3 URL {raw_url:?}"))?;
    if parsed.scheme() != "http" {
        bail!("--s3 URL must use http:// (got {raw_url:?})");
    }
    let host =
        parsed.host_str().ok_or_else(|| anyhow!("--s3 URL {raw_url:?} is missing a host"))?;
    let port = parsed.port_or_known_default().unwrap_or(80);
    let host_header = format!("{host}:{port}");
    let addr = host_header
        .to_socket_addrs()
        .with_context(|| format!("resolving {host_header}"))?
        .next()
        .ok_or_else(|| anyhow!("no socket address resolved for {host_header}"))?;
    Ok(HttpEndpoint { addr, host_header })
}

fn http_get(
    endpoint: &HttpEndpoint,
    path_and_query: &str,
    timeout: Duration,
) -> Result<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect_timeout(&endpoint.addr, timeout)
        .with_context(|| format!("connecting to {}", endpoint.host_header))?;
    // Not zero, as connect_timeout's was: can't fail.
    let _ = stream.set_read_timeout(Some(timeout));
    // Not zero, as connect_timeout's was: can't fail.
    let _ = stream.set_write_timeout(Some(timeout));

    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        endpoint.host_header
    );
    stream.write_all(req.as_bytes()).context("writing HTTP GET request")?;
    stream.flush().context("flushing HTTP GET request")?;

    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).context("reading HTTP GET response")?;

    let Some(hdr_end) = resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        bail!("malformed HTTP response from {} (missing header terminator)", endpoint.host_header);
    };
    let hdr_text = std::str::from_utf8(&resp[..hdr_end]).context("non-UTF8 HTTP headers")?;
    let mut lines = hdr_text.lines();
    let status_line = lines.next().ok_or_else(|| anyhow!("empty HTTP status line"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("missing HTTP status code in {status_line:?}"))?
        .parse()
        .with_context(|| format!("parsing HTTP status code in {status_line:?}"))?;
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    });
    let body_raw = &resp[hdr_end + 4..];
    let body = if chunked { decode_http_chunked(body_raw) } else { body_raw.to_vec() };
    Ok((status, body))
}

enum FetchKeysOutcome {
    Keys(BTreeSet<String>),
    BucketMissing,
}

fn fetch_s3_list_v2_once(endpoint: &HttpEndpoint, bucket: &str) -> Result<FetchKeysOutcome> {
    let mut keys = BTreeSet::new();
    let mut token: Option<String> = None;
    let bucket_enc = uri_encode_component(bucket);

    for _page in 0..MAX_S3_LIST_PAGES {
        let path_and_query = match &token {
            Some(tok) => format!(
                "/{bucket_enc}?list-type=2&continuation-token={}",
                uri_encode_component(tok)
            ),
            None => format!("/{bucket_enc}?list-type=2"),
        };
        let (status, body) = http_get(endpoint, &path_and_query, Duration::from_millis(1000))?;
        if status == 404 {
            return Ok(FetchKeysOutcome::BucketMissing);
        }
        if status != 200 {
            bail!("S3 ListObjectsV2 {path_and_query} returned HTTP {status}");
        }
        let xml = String::from_utf8_lossy(&body);
        let mut rest = xml.as_ref();
        while let Some(a) = rest.find("<Key>") {
            rest = &rest[a + 5..];
            if let Some(b) = rest.find("</Key>") {
                keys.insert(xml_unescape(&rest[..b]));
                rest = &rest[b + 6..];
            } else {
                break;
            }
        }
        let truncated =
            extract_xml_tag(&xml, "IsTruncated").is_some_and(|v| v.eq_ignore_ascii_case("true"));
        if !truncated {
            return Ok(FetchKeysOutcome::Keys(keys));
        }
        let Some(next) = extract_xml_tag(&xml, "NextContinuationToken") else {
            return Ok(FetchKeysOutcome::Keys(keys));
        };
        if token.as_deref() == Some(next.as_str()) {
            return Ok(FetchKeysOutcome::Keys(keys));
        }
        token = Some(next);
    }
    bail!("S3 ListObjectsV2 pagination exceeded {MAX_S3_LIST_PAGES} pages for bucket {bucket:?}");
}

fn fetch_bucket_keys_once(endpoint: &HttpEndpoint, bucket: &str) -> Result<FetchKeysOutcome> {
    let audit_path = format!("/_audit/keys?bucket={}", uri_encode_component(bucket));
    let (status, body) = http_get(endpoint, &audit_path, Duration::from_millis(1000))?;
    match status {
        200 => {
            let parsed: Value = serde_json::from_slice(&body)
                .with_context(|| format!("parsing JSON from {audit_path}"))?;
            let arr = parsed
                .get("keys")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("{audit_path} JSON missing \"keys\" array"))?;
            let mut keys = BTreeSet::new();
            for entry in arr {
                if let Some(k) = entry.as_str() {
                    keys.insert(k.to_owned());
                }
            }
            Ok(FetchKeysOutcome::Keys(keys))
        }
        404 | 405 | 400 | 501 => fetch_s3_list_v2_once(endpoint, bucket),
        other => bail!("GET {audit_path} returned HTTP {other}"),
    }
}

/// Fetches live keys for `bucket` from `--s3`, retrying up to 6s so a transient nemesis
/// partition between `driver` and `bucket` heals cleanly.
fn fetch_bucket_keys(endpoint: &HttpEndpoint, bucket: &str) -> Result<FetchKeysOutcome> {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        match fetch_bucket_keys_once(endpoint, bucket) {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn bucket_has_live_cell(keys: &BTreeSet<String>, raw_id: &str) -> (bool, bool) {
    if let Ok(cell_id) = raw_id.parse::<CellId>() {
        let prefix = cell_id.prefix();
        let nested_prefix = format!("/{prefix}");
        let head_key = layout::head(cell_id);
        let nested_head = format!("/{head_key}");
        let mut has_any = false;
        let mut has_head = false;
        for k in keys {
            if k.starts_with(&prefix) || k.contains(&nested_prefix) {
                has_any = true;
                if k.as_str() == head_key || k.ends_with(&nested_head) {
                    has_head = true;
                    break;
                }
            }
        }
        return (has_any, has_head);
    }

    // Fallback if a model uses a raw cell ID without `<tenant>/`.
    let needle = match base32_id::parse(raw_id) {
        Some(n) => format!("/cells/{}/", base32_id::Padded(n)),
        None => format!("/{raw_id}/"),
    };
    let has_any = keys.iter().any(|k| k.contains(&needle));
    (has_any, has_any)
}

enum AgentReply {
    Ok(i32, String),
    Timeout(String),
    Unreachable(String),
}

fn shell_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn agent_exec_once(addr: SocketAddr, timeout_ms: u64, cmd: &str) -> AgentReply {
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
        Ok(s) => s,
        Err(err) => return AgentReply::Unreachable(format!("connect {addr}: {err}")),
    };
    let io_timeout = Duration::from_millis(timeout_ms.saturating_add(2000));
    // Not zero: can't fail.
    let _ = stream.set_read_timeout(Some(io_timeout));
    // Not zero: can't fail.
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let req = format!("EXEC {timeout_ms} {cmd}\n");
    if let Err(err) = stream.write_all(req.as_bytes()).and_then(|()| stream.flush()) {
        return AgentReply::Unreachable(format!("write {addr}: {err}"));
    }

    let mut reader = BufReader::new(stream);
    let mut hdr = String::new();
    if let Err(err) = reader.read_line(&mut hdr) {
        return AgentReply::Unreachable(format!("read header {addr}: {err}"));
    }
    let parts: Vec<&str> = hdr.split_whitespace().collect();
    match parts.as_slice() {
        ["RC", rc_s, len_s] => {
            let rc = rc_s.parse::<i32>().unwrap_or(1);
            let len = len_s.parse::<usize>().unwrap_or(0).min(64 * 1024);
            let mut buf = vec![0u8; len];
            // Its output cut short: for diagnostics alone; the verdict is its rc, read already.
            let _ = reader.read_exact(&mut buf);
            AgentReply::Ok(rc, String::from_utf8_lossy(&buf).into_owned())
        }
        ["TIMEOUT", len_s] => {
            let len = len_s.parse::<usize>().unwrap_or(0).min(64 * 1024);
            let mut buf = vec![0u8; len];
            // Its output cut short: for diagnostics alone; the verdict, a timeout, is read
            // already.
            let _ = reader.read_exact(&mut buf);
            AgentReply::Timeout(String::from_utf8_lossy(&buf).into_owned())
        }
        _ => AgentReply::Unreachable(format!("malformed reply from {addr}: {:?}", hdr.trim())),
    }
}

/// Invokes `cmd` on `host_addr` over `chaos-agent`'s TCP `EXEC` protocol, retrying briefly
/// across nemesis partitions/pauses/restarts without stalling past `max_virtual_ms`.
fn agent_exec_with_retry(host_addr: &str, timeout_ms: u64, cmd: &str) -> AgentReply {
    // Unresolvable: answered unreachable, naming the address.
    let addr = match host_addr.to_socket_addrs().ok().and_then(|mut it| it.next()) {
        Some(a) => a,
        None => return AgentReply::Unreachable(format!("invalid host address {host_addr:?}")),
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match agent_exec_once(addr, timeout_ms, cmd) {
            AgentReply::Unreachable(_) if attempts < 2 || Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(150));
            }
            reply => return reply,
        }
    }
}

/// The keys `bucket` has now at the S3 server `s3`, of `cell` alone.
pub fn cell_keys(s3: &str, bucket: &str, cell: &str) -> Result<Vec<String>> {
    let prefix = cell.parse::<CellId>().map_err(|err| anyhow!("{cell:?}: {err}"))?.prefix();
    match fetch_bucket_keys(&parse_http_endpoint(s3)?, bucket)? {
        FetchKeysOutcome::Keys(keys) => {
            Ok(keys.into_iter().filter(|key| key.contains(&prefix)).collect())
        }
        FetchKeysOutcome::BucketMissing => bail!("no bucket {bucket} at {s3}"),
    }
}

/// Classify a failed `cladefs-cluster-audit host` output into a Falsim failure ID.
pub fn classify_host_failure(out: &str) -> &'static str {
    if out.contains("FD_LEAK_CORRUPT") {
        "fd_leak"
    } else if out.contains("DRAIN_WEDGE_CORRUPT") {
        "drain_wedge"
    } else if out.contains("DAEMON_PANIC_CORRUPT")
        || out.contains("panicked at")
        || out.contains("BUGGIFY VIOLATION")
    {
        "cladefsd_panic"
    } else if out.contains("METADATA_HYGIENE_CORRUPT") {
        "metadata_hygiene"
    } else {
        "host_audit_failed"
    }
}

/// Run the end-of-branch cluster audit against live S3 keys and every host agent.
pub fn audit_cluster(cfg: &ClusterAuditOptions, model: Option<&Value>) -> Result<()> {
    let endpoint = parse_http_endpoint(&cfg.s3)?;

    // 1. Bucket completeness audit.
    let primary_keys = match fetch_bucket_keys(&endpoint, &cfg.bucket) {
        Ok(FetchKeysOutcome::Keys(keys)) => keys,
        Ok(FetchKeysOutcome::BucketMissing) => BTreeSet::new(),
        Err(err) => {
            return Err(audit_err(
                "bucket_audit_unreachable",
                "BUCKET_AUDIT_UNREACHABLE",
                &format!("s3={} bucket={} err={err:#}", cfg.s3, cfg.bucket),
            ));
        }
    };
    let total_primary_keys = primary_keys.len();
    let mut bucket_cache: HashMap<String, Option<BTreeSet<String>>> = HashMap::new();
    bucket_cache.insert(cfg.bucket.clone(), Some(primary_keys));

    let mut verified_cells = 0usize;
    if let Some(cells) = model.and_then(|m| m.get("cells")).and_then(Value::as_array) {
        for cell in cells {
            let Some(id) = cell.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let kind = cell.get("kind").and_then(Value::as_str).unwrap_or("");
            let deleted = cell.get("deleted").and_then(Value::as_bool).unwrap_or(false);
            let is_ephemeral = cell.get("ephemeral").and_then(Value::as_bool).unwrap_or(false);
            let expected_min_commits =
                cell.get("expected_min_commits").and_then(Value::as_u64).unwrap_or(0);
            if deleted || kind == "ephemeral" || is_ephemeral || expected_min_commits == 0 {
                continue;
            }

            let cell_bucket = cell
                .get("bucket")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(cfg.bucket.as_str());

            if !bucket_cache.contains_key(cell_bucket) {
                // Secondary bucket name in multi-bucket suites: audit if hosted on `--s3`,
                // skip if absent on this S3 endpoint (served by a separate S3 node).
                let fetched = match fetch_bucket_keys(&endpoint, cell_bucket) {
                    Ok(FetchKeysOutcome::Keys(keys)) => Some(keys),
                    Ok(FetchKeysOutcome::BucketMissing) => None,
                    Err(err) => {
                        return Err(audit_err(
                            "bucket_audit_unreachable",
                            "BUCKET_AUDIT_UNREACHABLE",
                            &format!("s3={} bucket={cell_bucket} err={err:#}", cfg.s3),
                        ));
                    }
                };
                bucket_cache.insert(cell_bucket.to_owned(), fetched);
            }

            let Some(keys) = bucket_cache.get(cell_bucket).and_then(Option::as_ref) else {
                continue;
            };

            let (has_any, has_head) = bucket_has_live_cell(keys, id);
            if !has_any || !has_head {
                let owner = cell.get("owner_host").and_then(Value::as_str).unwrap_or("unknown");
                return Err(audit_err(
                    "bucket_cell_vanished",
                    "BUCKET_DATA_LOSS_CORRUPT",
                    &format!(
                        "live committed cell {id} (kind={kind} bucket={cell_bucket} \
                         owner={owner} expected_min_commits={expected_min_commits}) \
                         missing from bucket (has_any={has_any} has_head={has_head} \
                         bucket_keys={})",
                        keys.len()
                    ),
                ));
            }
            verified_cells += 1;
        }
    }

    // 2. Per-host audits via `chaos-agent` TCP EXEC protocol.
    let host_cmd = format!(
        "cladefs-cluster-audit host --data-root {} --pid-file {} --max-fds {} \
         --check-drain-ms {} --s3 {}",
        shell_quote(&cfg.data_root),
        shell_quote(&cfg.pid_file),
        cfg.max_fds,
        cfg.check_drain_ms,
        shell_quote(&cfg.s3),
    );
    let exec_timeout_ms = cfg.check_drain_ms.saturating_mul(2).saturating_add(5_000).max(5000);

    let mut hosts_verified = 0usize;
    let mut unreachable_hosts: Vec<String> = Vec::new();
    for host in &cfg.hosts {
        match agent_exec_with_retry(host, exec_timeout_ms, &host_cmd) {
            AgentReply::Ok(0, out) => {
                hosts_verified += 1;
                println!("HOST_AUDIT_PASS host={host} {}", one_line(&out));
            }
            AgentReply::Ok(rc, out) => {
                let fail_id = classify_host_failure(&out);
                return Err(audit_err(
                    fail_id,
                    "HOST_AUDIT_CORRUPT",
                    &format!("host={host} rc={rc} output={}", one_line(&out)),
                ));
            }
            AgentReply::Timeout(out) => {
                return Err(audit_err(
                    "host_audit_timeout",
                    "HOST_AUDIT_TIMEOUT",
                    &format!("host={host} timeout_ms={exec_timeout_ms} output={}", one_line(&out)),
                ));
            }
            AgentReply::Unreachable(err) => {
                // Under active nemesis (`max_crashed = 1`), one host VM may currently be
                // powered off or partitioned; skip it if at least one peer host is audited,
                // and fail hard only if NO host in the cluster could be audited.
                println!("HOST_AUDIT_SKIPPED_UNREACHABLE host={host} err={err}");
                unreachable_hosts.push(format!("{host}: {err}"));
            }
        }
    }
    if !cfg.hosts.is_empty() && hosts_verified == 0 {
        return Err(audit_err(
            "host_audit_unreachable",
            "HOST_AUDIT_UNREACHABLE",
            &format!("no hosts reachable for audit: {}", unreachable_hosts.join("; ")),
        ));
    }

    // 3. Emit Falsim coverage probe on clean pass.
    falsim_device::probe("cluster_audit_passed");
    println!(
        "CLUSTER_AUDIT_PASSED bucket={} bucket_keys={} live_cells_verified={} \
         hosts_verified={} hosts_skipped_unreachable={}",
        cfg.bucket,
        total_primary_keys,
        verified_cells,
        hosts_verified,
        unreachable_hosts.len(),
    );
    Ok(())
}
