use super::*;
use axum::{Router, extract::State, http::HeaderMap, http::Uri, response::IntoResponse};
use std::sync::{Arc, Mutex};

const FILE: &[u8] = b"PK\x03\x04fixture";

#[derive(Default)]
struct Mock {
    calls: Vec<(String, bool)>,
    weight: u64,
    apply: (u16, String),
    link: String,
    file: Vec<u8>,
}
type Shared = Arc<Mutex<Mock>>;

async fn endpoint(State(mock): State<Shared>, uri: Uri, headers: HeaderMap) -> impl IntoResponse {
    let mut mock = mock.lock().unwrap();
    let signed = headers.contains_key("x-mbx-apikey")
        && uri.query().is_some_and(|q| q.contains("signature="));
    mock.calls.push((uri.to_string(), signed));
    let (status, body) = match uri.path() {
        "/fapi/v1/time" => (
            200,
            format!("{{\"serverTime\":{}}}", Utc::now().timestamp_millis()).into_bytes(),
        ),
        APPLY_PATH => (mock.apply.0, mock.apply.1.clone().into_bytes()),
        LINK_PATH => (200, mock.link.clone().into_bytes()),
        "/file" => (200, mock.file.clone()),
        _ => (404, Vec::new()),
    };
    (
        axum::http::StatusCode::from_u16(status).unwrap(),
        [("x-mbx-used-weight-1m", mock.weight.to_string())],
        body,
    )
}

struct Fixture {
    dir: tempfile::TempDir,
    source: SourceConfig,
    client: Client,
    mock: Shared,
    base: String,
}

async fn fixture() -> Fixture {
    let mock = Shared::default();
    mock.lock().unwrap().apply = (200, r#"{"downloadId":"77"}"#.into());
    mock.lock().unwrap().file = FILE.to_vec();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(endpoint).with_state(mock.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let mut source = AppConfig::load(Path::new("config/cta-manager.example.toml"))
        .unwrap()
        .sources
        .remove(0);
    source.enabled = true;
    source.venue = "binance-futures".into();
    source.rocksdb_path = dir.path().join("exec/data/persist_manager");
    source.env_path = Some(dir.path().join("env.sh"));
    write_env(&source, "STANDARD", &base);
    Fixture {
        dir,
        source,
        client: http_client(None).unwrap(),
        mock,
        base,
    }
}

fn write_env(source: &SourceConfig, mode: &str, base: &str) {
    fs::write(
        source.env_path(),
        format!("BINANCE_API_KEY=k\nBINANCE_API_SECRET=s\nBINANCE_ACCOUNT_MODE={mode}\nBINANCE_FAPI_URL={base}\n"),
    )
    .unwrap();
}

fn day(value: &str) -> NaiveDate {
    value.parse().unwrap()
}

fn local_url(raw: &str) -> Result<Url> {
    Ok(Url::parse(raw)?)
}

impl Fixture {
    fn store(&self) -> Store {
        Store::open(&self.dir.path().join("out"), &self.source).unwrap()
    }
    async fn request(&self, store: &Store, retry: bool) -> Result<Job> {
        let (start, end) = (day("2025-01-01"), day("2026-01-01"));
        request(&self.client, &self.source, store, start, end, retry).await
    }
    fn applications(&self) -> usize {
        let mock = self.mock.lock().unwrap();
        mock.calls
            .iter()
            .filter(|(uri, _)| uri.starts_with("/fapi/v1/trade/asyn?"))
            .count()
    }
    fn link(&self, status: &str, expires: i64) {
        self.mock.lock().unwrap().link = serde_json::json!({
            "downloadId": "77", "status": status, "url": format!("{}/file", self.base),
            "notified": false, "expirationTimestamp": expires, "isExpired": "null",
        })
        .to_string();
    }
}

#[tokio::test]
async fn applies_once_then_polls_and_saves_the_original_file() {
    let f = fixture().await;
    let store = f.store();
    let mut job = f.request(&store, false).await.unwrap();
    assert_eq!(job.state, JobState::Submitted);
    {
        let mock = f.mock.lock().unwrap();
        let (uri, signed) = mock.calls.last().unwrap();
        // 2025-01-01T00:00:00Z up to the last millisecond of 2025.
        assert!(uri.contains("startTime=1735689600000") && uri.contains("endTime=1767225599999"));
        assert!(signed);
    }
    f.link("processing", -1);
    let outcome = fetch_with(&f.client, &f.source, &store, &mut job, local_url).await;
    assert_eq!(outcome.unwrap(), FetchOutcome::Processing);
    f.link("completed", Utc::now().timestamp_millis() + 60_000);
    let outcome = fetch_with(&f.client, &f.source, &store, &mut job, local_url).await;
    let FetchOutcome::Downloaded(path) = outcome.unwrap() else {
        panic!("not downloaded")
    };
    assert_eq!(fs::read(&path).unwrap(), FILE);
    assert_eq!(path.extension().unwrap(), "zip");
    let saved = store.jobs().unwrap().remove(0);
    assert_eq!(saved.state, JobState::Downloaded);
    assert_eq!(saved.sha256.unwrap(), hex::encode(Sha256::digest(FILE)));
    // Credentials never reach the file host.
    let file_call = ("/file".to_string(), false);
    assert_eq!(f.mock.lock().unwrap().calls.last(), Some(&file_call));
    // The same range cannot spend a second export.
    assert!(f.request(&store, true).await.is_err());
    assert_eq!(f.applications(), 1);
}

#[tokio::test]
async fn unknown_outcomes_count_and_need_explicit_retry_but_rejections_do_not() {
    let f = fixture().await;
    let store = f.store();
    f.mock.lock().unwrap().apply = (503, "busy".into());
    assert!(f.request(&store, false).await.is_err());
    assert_eq!(store.jobs().unwrap()[0].state, JobState::Unknown);
    assert!(f.request(&store, false).await.is_err());
    assert_eq!(f.applications(), 1);
    f.mock.lock().unwrap().apply = (400, r#"{"code":-2015,"msg":"Invalid API-key, IP"}"#.into());
    let error = f.request(&store, true).await.unwrap_err().to_string();
    assert!(error.contains("-2015"), "{error}");
    assert_eq!(used_this_month(&store.jobs().unwrap(), Utc::now()), 1);
}

#[tokio::test]
async fn busy_ip_and_unified_accounts_never_apply() {
    let f = fixture().await;
    let store = f.store();
    f.mock.lock().unwrap().weight = MAX_USED_WEIGHT + 1;
    assert!(f.request(&store, false).await.is_err());
    f.mock.lock().unwrap().weight = 0;
    write_env(&f.source, "UNIFIED", &f.base);
    assert!(f.request(&store, false).await.is_err());
    assert_eq!(f.applications(), 0);
    assert!(store.jobs().unwrap().is_empty());
}

#[tokio::test]
async fn expired_links_and_error_pages_are_not_saved_as_exports() {
    let f = fixture().await;
    let store = f.store();
    let mut job = f.request(&store, false).await.unwrap();
    f.link("completed", Utc::now().timestamp_millis() + 60_000);
    f.mock.lock().unwrap().file = b"<Error>denied</Error>".to_vec();
    let failed = fetch_with(&f.client, &f.source, &store, &mut job, local_url).await;
    assert!(failed.is_err());
    assert_eq!(store.jobs().unwrap()[0].state, JobState::Submitted);
    f.link("completed", 1);
    let outcome = fetch_with(&f.client, &f.source, &store, &mut job, local_url).await;
    assert_eq!(outcome.unwrap(), FetchOutcome::Expired);
    assert_eq!(store.jobs().unwrap()[0].state, JobState::Expired);
}

#[test]
fn ranges_quota_and_overlaps_are_checked_offline() {
    let now: DateTime<Utc> = "2026-12-30T06:00:00Z".parse().unwrap();
    let check = |jobs: &[Job], a: &str, b: &str| check_request(jobs, day(a), day(b), now, false);
    assert!(check(&[], "2025-01-01", "2026-01-01").is_ok());
    assert!(check(&[], "2025-01-01", "2026-01-02").is_err());
    assert!(check(&[], "2026-01-01", "2026-01-01").is_err());
    assert!(check(&[], "2026-12-01", "2026-12-31").is_err());
    let job = |start: &str, end: &str, at: &str, state| Job {
        source_id: "s".into(),
        start: day(start),
        end: day(end),
        requested_at: at.parse().unwrap(),
        state,
        download_id: None,
        file: None,
        bytes: None,
        sha256: None,
    };
    let done = [job(
        "2026-01-01",
        "2026-02-01",
        "2026-11-30T23:00:00Z",
        JobState::Downloaded,
    )];
    assert!(check(&done, "2026-01-31", "2026-03-01").is_err());
    assert!(check(&done, "2026-02-01", "2026-03-01").is_ok());
    let mut month: Vec<_> = (1..=5)
        .map(|_| {
            job(
                "2024-01-01",
                "2024-02-01",
                "2026-12-02T00:00:00Z",
                JobState::Expired,
            )
        })
        .collect();
    assert!(check(&month, "2026-02-01", "2026-03-01").is_err());
    month[0].state = JobState::Rejected;
    assert!(check(&month, "2026-02-01", "2026-03-01").is_ok());
}

#[test]
fn download_links_must_be_https_on_known_hosts() {
    for good in [
        "https://x.s3.ap-northeast-1.amazonaws.com/a?sig=1",
        "www.binance.com/a",
        "https://d11ggcthlh2gdm.cloudfront.net/a?sig=1",
    ] {
        assert!(validate_download_url(good).is_ok(), "{good}");
    }
    for bad in [
        "http://www.binance.com/a",
        "https://binance.com.evil.test/a",
        "https://other.cloudfront.net/a",
        "https://x.d11ggcthlh2gdm.cloudfront.net/a",
        "https://evilbinance.com/a",
        "https://binance.com@evil.test/a",
        "https://www.binance.com:8443/a",
        "",
    ] {
        assert!(validate_download_url(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn trading_egress_is_refused_even_with_the_market_data_exception() {
    let f = fixture().await;
    let engine = f.dir.path().join("trade_engine.toml");
    fs::write(&engine, "local_ips = ['198.18.0.1']\n").unwrap();
    let mut config = AppConfig::load(Path::new("config/cta-manager.example.toml")).unwrap();
    config.sources = vec![f.source.clone()];
    config.kline.trade_engine_configs = vec![engine];
    config.kline.allow_trading_ip = true;
    config.kline.local_ip = Some("198.18.0.3".parse().unwrap());
    config.kline.public_ip = config.kline.local_ip;
    validate_egress(&config, &f.source, None).unwrap();
    config.kline.local_ip = Some("198.18.0.1".parse().unwrap());
    assert!(validate_egress(&config, &f.source, None).is_err());

    // The explicit exception takes only this account's own trading address.
    let own = "198.18.0.1".parse().unwrap();
    assert_eq!(
        validate_egress(&config, &f.source, Some(own)).unwrap(),
        (own, own)
    );
    for other in ["198.18.0.3", "0.0.0.0", "127.0.0.1"] {
        assert!(validate_egress(&config, &f.source, Some(other.parse().unwrap())).is_err());
    }
}

#[tokio::test]
async fn one_process_per_source() {
    let f = fixture().await;
    let _held = f.store();
    assert!(Store::open(&f.dir.path().join("out"), &f.source).is_err());
}
