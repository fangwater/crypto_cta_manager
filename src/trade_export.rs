//! Official Binance USD-M trade-history export (`/fapi/v1/trade/asyn`).
//!
//! Each application spends one of the account's five monthly exports, shared with
//! the website, so a job is durable before it is sent and is never re-sent while
//! its outcome is unknown. Requests use the non-trading egress unless the
//! operator names one of the account's own trading addresses.
use crate::config::{AppConfig, SourceConfig};
use crate::exchange_leverage::{binance_trade_export_base, binance_trade_export_get};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use reqwest::{Client, Response, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const APPLY_PATH: &str = "/fapi/v1/trade/asyn";
const LINK_PATH: &str = "/fapi/v1/trade/asyn/id";
pub const MONTHLY_LIMIT: usize = 5;
const MAX_DAYS: i64 = 365;
/// The application costs 1000 of the IP's 2400/minute. Leave the rest to the
/// Kline cache that shares this egress.
const MAX_USED_WEIGHT: u64 = 700;
const MAX_CLOCK_SKEW_MS: i64 = 2_000;
const MAX_FILE_BYTES: u64 = 8 << 30;
const DOWNLOAD_HOSTS: [&str; 3] = ["binance.com", "binance.vision", "amazonaws.com"];
/// The distribution Binance's link API returned on 2026-12-30. Anyone can own a
/// cloudfront.net subdomain, so only this exact name is accepted.
const DOWNLOAD_CDN: &str = "d11ggcthlh2gdm.cloudfront.net";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Sent, or about to be sent, without a confirmed answer. May have used quota.
    Unknown,
    /// Binance answered with an explicit error; no download was created.
    Rejected,
    Submitted,
    /// The link lapsed before the file was saved.
    Expired,
    Downloaded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub source_id: String,
    /// UTC days, end exclusive.
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub requested_at: DateTime<Utc>,
    pub state: JobState,
    pub download_id: Option<String>,
    pub file: Option<String>,
    pub bytes: Option<u64>,
    pub sha256: Option<String>,
}

impl Job {
    fn stem(&self) -> String {
        format!(
            "{}_{}_{}",
            self.start,
            self.end,
            self.requested_at.timestamp_millis()
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum FetchOutcome {
    Processing,
    Expired,
    Downloaded(PathBuf),
}

/// One source's private export directory, exclusively locked while in use.
#[derive(Debug)]
pub struct Store {
    root: PathBuf,
    _lock: File,
}

impl Store {
    pub fn open(output: &Path, source: &SourceConfig) -> Result<Self> {
        ensure!(output.is_absolute(), "output directory must be absolute");
        ensure!(
            !source.id.is_empty()
                && source
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "source id is not a safe directory name"
        );
        let root = output.join(&source.id);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .with_context(|| format!("create {}", root.display()))?;
        // Resolve symlinks before checking that Exec's store is not the target.
        let root = root.canonicalize()?;
        if let Ok(exec) = source.rocksdb_path.canonicalize() {
            ensure!(
                !root.starts_with(&exec) && !exec.starts_with(&root),
                "output directory overlaps the Exec RocksDB"
            );
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(root.join("export.lock"))?;
        // SAFETY: the descriptor is owned by `lock` and valid for this call.
        ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "another trade export is using this source"
        );
        Ok(Self { root, _lock: lock })
    }

    pub fn jobs(&self) -> Result<Vec<Job>> {
        let mut jobs = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                let job: Job = serde_json::from_slice(&fs::read(&path)?)
                    .with_context(|| format!("invalid job record {}", path.display()))?;
                jobs.push(job);
            }
        }
        jobs.sort_by_key(|job| job.requested_at);
        Ok(jobs)
    }

    fn save(&self, job: &Job) -> Result<()> {
        let path = self.root.join(format!("{}.json", job.stem()));
        let next = path.with_extension("json.next");
        let mut file = private_file(&next)?;
        file.write_all(&serde_json::to_vec_pretty(job)?)?;
        file.sync_all()?;
        fs::rename(&next, &path)?;
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }
}

fn private_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("create {}", path.display()))
}

/// Exports recorded here this UTC month. Website exports are not visible.
pub fn used_this_month(jobs: &[Job], now: DateTime<Utc>) -> usize {
    jobs.iter()
        .filter(|job| job.state != JobState::Rejected)
        .filter(|job| {
            (job.requested_at.year(), job.requested_at.month()) == (now.year(), now.month())
        })
        .count()
}

/// Every check that needs no network.
pub fn check_request(
    jobs: &[Job],
    start: NaiveDate,
    end: NaiveDate,
    now: DateTime<Utc>,
    retry_unknown: bool,
) -> Result<()> {
    ensure!(start < end, "start must be before end");
    ensure!(
        (end - start).num_days() <= MAX_DAYS,
        "Binance limits one export to a year; split the range"
    );
    ensure!(
        end <= now.date_naive(),
        "end must not be after today's UTC date; only complete days are exported"
    );
    for job in jobs.iter().filter(|j| j.start < end && start < j.end) {
        let range = format!("{}..{}", job.start, job.end);
        match job.state {
            JobState::Rejected | JobState::Expired => {}
            JobState::Downloaded => bail!("range overlaps downloaded export {range}"),
            JobState::Submitted => bail!("range overlaps pending export {range}; run fetch"),
            JobState::Unknown => ensure!(
                retry_unknown,
                "export {range} has an unknown outcome and may have used quota; \
                 check Binance's download page, then pass --retry-unknown"
            ),
        }
    }
    let used = used_this_month(jobs, now);
    ensure!(
        used < MONTHLY_LIMIT,
        "{used} exports already recorded this month (limit {MONTHLY_LIMIT})"
    );
    Ok(())
}

/// Local address to bind and the public address it must show.
///
/// Defaults to the host's Kline egress, never a trading address, even where public
/// market data has an explicit exception. `trading_ip` is the operator's explicit
/// one-off exception and must be one of this account's own trading addresses.
pub fn validate_egress(
    config: &AppConfig,
    source: &SourceConfig,
    trading_ip: Option<IpAddr>,
) -> Result<(IpAddr, IpAddr)> {
    ensure!(source.enabled, "source is disabled");
    let egress = if let Some(ip) = trading_ip {
        ensure!(
            !ip.is_unspecified()
                && !ip.is_loopback()
                && crate::bfusd_auto::load_account_ips(source)?.contains(&ip),
            "--trading-ip must be one of this account's configured trading addresses"
        );
        (ip, ip)
    } else {
        let local = config
            .kline
            .local_ip
            .context("kline.local_ip is required")?;
        let public = config
            .kline
            .public_ip
            .context("kline.public_ip is required")?;
        let mut egress = config.clone();
        egress.kline.enabled = true;
        egress.kline.allow_trading_ip = false;
        crate::kline::validate_host_configs(&egress)
            .context("trade export needs an egress that no account trades on")?;
        crate::bfusd_auto::validate_treasury_ip(source, local)
            .context("trade export egress conflicts with this account's trading IP")?;
        (local, public)
    };
    binance_trade_export_base(source)?;
    Ok(egress)
}

fn http_client(local: Option<IpAddr>) -> Result<Client> {
    Client::builder()
        .local_address(local)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .context("cannot build trade export HTTP client")
}

/// Validated, bound client whose public address has been observed.
pub async fn connect(
    config: &AppConfig,
    source: &SourceConfig,
    trading_ip: Option<IpAddr>,
) -> Result<Client> {
    let (local, public) = validate_egress(config, source, trading_ip)?;
    let client = http_client(Some(local))?;
    let observed = read_limited(
        client
            .get("https://api.ipify.org")
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("cannot verify the export public IP")?,
    )
    .await?;
    ensure!(
        observed.1.trim().parse().ok() == Some(public),
        "public IP does not match the expected egress; nothing was requested"
    );
    Ok(client)
}

async fn read_limited(mut response: Response) -> Result<(u16, String)> {
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        body.extend_from_slice(&chunk);
        ensure!(body.len() <= 1 << 20, "response is unexpectedly large");
    }
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

/// Binance's own error, or a status alone. Never echoes the body: a link
/// response carries a signed URL.
fn api_error(status: u16, body: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    match (value["code"].as_i64(), value["msg"].as_str()) {
        (Some(code), Some(msg)) => format!(
            "HTTP {status} code={code} {}",
            msg.chars().take(200).collect::<String>()
        ),
        _ => format!("HTTP {status}"),
    }
}

/// Weight-1 probe: confirms IP headroom and clock before spending quota.
async fn preflight(client: &Client, base: &str) -> Result<()> {
    let response = client
        .get(format!("{base}/fapi/v1/time"))
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Binance time request failed")?;
    let used: u64 = response
        .headers()
        .get("x-mbx-used-weight-1m")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .unwrap_or(u64::MAX);
    let (status, body) = read_limited(response).await?;
    ensure!(status == 200, "Binance time: {}", api_error(status, &body));
    ensure!(
        used <= MAX_USED_WEIGHT,
        "this IP's request weight is unknown or above {MAX_USED_WEIGHT}; try again in a minute"
    );
    let server = serde_json::from_str::<serde_json::Value>(&body)?["serverTime"]
        .as_i64()
        .context("Binance time response is invalid")?;
    ensure!(
        (Utc::now().timestamp_millis() - server).abs() <= MAX_CLOCK_SKEW_MS,
        "local clock differs from Binance; nothing was requested"
    );
    Ok(())
}

/// Spend one monthly export on `[start, end)`.
pub async fn request(
    client: &Client,
    source: &SourceConfig,
    store: &Store,
    start: NaiveDate,
    end: NaiveDate,
    retry_unknown: bool,
) -> Result<Job> {
    check_request(&store.jobs()?, start, end, Utc::now(), retry_unknown)?;
    let base = binance_trade_export_base(source)?;
    preflight(client, &base).await?;
    let midnight_ms = |day: NaiveDate| {
        day.and_hms_opt(0, 0, 0)
            .expect("midnight is valid")
            .and_utc()
            .timestamp_millis()
    };
    let mut job = Job {
        source_id: source.id.clone(),
        start,
        end,
        requested_at: Utc::now(),
        state: JobState::Unknown,
        download_id: None,
        file: None,
        bytes: None,
        sha256: None,
    };
    // Durable first: a crash or timeout must not lead to a silent second request.
    store.save(&job)?;
    let params = BTreeMap::from([
        ("startTime".into(), midnight_ms(start).to_string()),
        ("endTime".into(), (midnight_ms(end) - 1).to_string()),
    ]);
    let unknown = "outcome is unknown and was recorded; it will not be retried automatically";
    let response = binance_trade_export_get(client, source, APPLY_PATH, params)
        .await
        .context(unknown)?;
    let (status, body) = read_limited(response).await.context(unknown)?;
    if (400..500).contains(&status) && status != 408 {
        job.state = JobState::Rejected;
        store.save(&job)?;
        bail!("Binance rejected the export: {}", api_error(status, &body));
    }
    ensure!(status == 200, "{}; {unknown}", api_error(status, &body));
    let value: serde_json::Value = serde_json::from_str(&body).context(unknown)?;
    let id = value["downloadId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .with_context(|| format!("{}; {unknown}", api_error(status, &body)))?;
    job.download_id = Some(id.to_string());
    job.state = JobState::Submitted;
    store.save(&job)?;
    Ok(job)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Link {
    download_id: String,
    status: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    expiration_timestamp: i64,
    #[serde(default)]
    is_expired: serde_json::Value,
}

/// Fields of an unknown response without its text: the link in it is signed.
fn shape(body: &str) -> String {
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(body) else {
        return format!("{} bytes that are not an object", body.len());
    };
    let fields = fields.iter().map(|(name, value)| match value {
        serde_json::Value::String(text) if name == "status" => format!("{name}={text:.40}"),
        serde_json::Value::String(text) => format!("{name}: text of {}", text.len()),
        other => format!("{name}={other:.40}"),
    });
    fields.collect::<Vec<_>>().join(", ")
}

/// Look up one submitted job once and save its file when ready.
pub async fn fetch(
    client: &Client,
    source: &SourceConfig,
    store: &Store,
    job: &mut Job,
) -> Result<FetchOutcome> {
    fetch_with(client, source, store, job, validate_download_url).await
}

async fn fetch_with(
    client: &Client,
    source: &SourceConfig,
    store: &Store,
    job: &mut Job,
    validate_url: fn(&str) -> Result<Url>,
) -> Result<FetchOutcome> {
    ensure!(job.source_id == source.id, "job belongs to another source");
    ensure!(job.state == JobState::Submitted, "job is not pending");
    let id = job.download_id.clone().context("job has no download id")?;
    let params = BTreeMap::from([("downloadId".into(), id.clone())]);
    let response = binance_trade_export_get(client, source, LINK_PATH, params).await?;
    let (status, body) = read_limited(response).await?;
    ensure!(status == 200, "Binance link: {}", api_error(status, &body));
    let link: Link = serde_json::from_str(&body)
        .map_err(|_| anyhow::anyhow!("unexpected Binance link response: {}", shape(&body)))?;
    ensure!(
        link.download_id == id,
        "Binance returned another download id"
    );
    let expired = link.is_expired == serde_json::Value::Bool(true)
        || link.is_expired.as_str() == Some("true")
        || (link.expiration_timestamp > 0
            && link.expiration_timestamp <= Utc::now().timestamp_millis());
    match link.status.as_str() {
        "processing" => return Ok(FetchOutcome::Processing),
        "completed" if expired => {
            job.state = JobState::Expired;
            store.save(job)?;
            return Ok(FetchOutcome::Expired);
        }
        "completed" => {}
        other => bail!("unexpected export status {other:?}"),
    }
    let url = validate_url(&link.url)?;
    let part = store.root.join(format!("{}.part", job.stem()));
    // No account header or signature goes to the file host.
    let (bytes, sha256, extension) = download(client, url, &part).await?;
    let name = format!("{}.{extension}", job.stem());
    let path = store.root.join(&name);
    fs::rename(&part, &path)?;
    job.file = Some(name);
    job.bytes = Some(bytes);
    job.sha256 = Some(sha256);
    job.state = JobState::Downloaded;
    store.save(job)?;
    Ok(FetchOutcome::Downloaded(path))
}

fn validate_download_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw)
        .or_else(|_| Url::parse(&format!("https://{raw}")))
        .map_err(|_| anyhow::anyhow!("Binance returned an invalid download link"))?;
    let host = url.host_str().unwrap_or_default();
    ensure!(
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && (host == DOWNLOAD_CDN
                || DOWNLOAD_HOSTS
                    .iter()
                    .any(|d| host == *d || host.ends_with(&format!(".{d}")))),
        "refusing unexpected download host {host:?}"
    );
    Ok(url)
}

async fn download(client: &Client, url: Url, part: &Path) -> Result<(u64, String, &'static str)> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("export download failed")?;
    let status = response.status().as_u16();
    ensure!(status == 200, "export download returned HTTP {status}");
    let expected = response.content_length();
    let mut file = private_file(part)?;
    let (mut hash, mut bytes, mut head) = (Sha256::new(), 0u64, Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("export download was interrupted")?
    {
        bytes += chunk.len() as u64;
        ensure!(bytes <= MAX_FILE_BYTES, "export exceeds the size limit");
        if head.len() < 512 {
            head.extend(chunk.iter().take(512 - head.len()));
        }
        hash.update(&chunk);
        file.write_all(&chunk)?;
    }
    ensure!(bytes > 0, "export file is empty");
    ensure!(
        expected.is_none_or(|expected| expected == bytes),
        "export download is incomplete"
    );
    file.sync_all()?;
    Ok((bytes, hex::encode(hash.finalize()), file_kind(&head)?))
}

/// The container format is undocumented, so name it by content and keep it raw.
fn file_kind(head: &[u8]) -> Result<&'static str> {
    if head.starts_with(b"PK") {
        return Ok("zip");
    }
    if head.starts_with(&[0x1f, 0x8b]) {
        return Ok("gz");
    }
    let start = String::from_utf8_lossy(head);
    ensure!(
        !start.trim_start().starts_with(['<', '{']),
        "download returned an error page instead of an export"
    );
    Ok(if start.contains(',') { "csv" } else { "bin" })
}

#[cfg(test)]
#[path = "trade_export/tests.rs"]
mod tests;
