//! Independent host watchdog. It needs neither Manager nor a trading process.
use std::collections::BTreeSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tracing::{info, warn};

use super::{
    AlertTracker, DingTalkSender, Duration, HeartbeatSchedule, Instant, MonitorIssue,
    in_quiet_window, print_dry_run, shanghai_hour_of_day, shanghai_now_secs,
};
use crate::config::{KlineConfig, MonitorConfig, SourceKind};
use crate::runtime_mode::RuntimeMode;

const GIB: u64 = 1 << 30;
const DISK_MIN: u64 = 10 * GIB;
const MEMORY_MIN: u64 = 2 * GIB;

// Do not deserialize the dashboard, account catalog, Redis or database settings.
// A new Web-only field must not break watchdog restarts.
#[derive(Deserialize)]
struct WatchConfig {
    #[serde(default)]
    mode: RuntimeMode,
    monitor: MonitorConfig,
    kline: Option<Storage>,
    archive: Option<Archive>,
    sources: Vec<Store>,
}

#[derive(Deserialize)]
struct Storage {
    rocksdb_path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Archive {
    cold: Option<Cold>,
}

#[derive(Deserialize)]
struct Cold {
    root: PathBuf,
}

#[derive(Deserialize)]
struct Store {
    #[serde(default)]
    kind: SourceKind,
    enabled: Option<bool>,
    #[serde(default)]
    rocksdb_path: PathBuf,
}

impl WatchConfig {
    fn paths(&self) -> Result<Vec<PathBuf>> {
        ensure!(
            self.mode == RuntimeMode::Crypto,
            "resource monitor requires crypto mode"
        );
        let m = &self.monitor;
        let cfg = &m.dingtalk;
        ensure!(
            m.poll_interval_secs > 0 && m.repeat_alert_secs > 0,
            "invalid monitor interval"
        );
        ensure!(
            m.heartbeat_quiet_start_hour < 24 && m.heartbeat_quiet_end_hour < 24,
            "invalid quiet hours"
        );
        ensure!(
            cfg.request_timeout_secs > 0 && cfg.retry_attempts > 0 && cfg.retry_backoff_ms > 0,
            "invalid alert retry settings"
        );
        ensure!(
            !m.enabled
                || (!cfg.order_webhook_url_env.trim().is_empty()
                    && cfg
                        .order_secret_env
                        .as_ref()
                        .is_none_or(|v| !v.trim().is_empty())),
            "invalid order alert environment settings"
        );
        let hot = self
            .kline
            .as_ref()
            .and_then(|k| k.rocksdb_path.clone())
            .unwrap_or_else(|| KlineConfig::default().rocksdb_path);
        let mut paths = vec![PathBuf::from("/"), hot];
        if let Some(cold) = self.archive.as_ref().and_then(|a| a.cold.as_ref()) {
            paths.push(cold.root.clone());
        }
        paths.extend(
            self.sources
                .iter()
                .filter(|s| s.enabled.unwrap_or(true) && s.kind == SourceKind::Exec)
                .map(|s| s.rocksdb_path.clone()),
        );
        ensure!(
            paths.iter().all(|p| p.is_absolute()),
            "resource monitor requires absolute storage paths"
        );
        Ok(paths)
    }
}

fn usage(path: &Path) -> Result<libc::statvfs> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: path is NUL terminated. Only a successful statvfs initializes stat.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { stat.assume_init() })
}

fn gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / GIB as f64)
}

fn disk_issue(path: &Path, device: u64, stat: &libc::statvfs) -> (u64, Option<MonitorIssue>) {
    let bytes = stat.f_bavail.saturating_mul(stat.f_frsize);
    let reason = if stat.f_flag & libc::ST_RDONLY != 0 {
        "文件系统只读"
    } else if stat.f_files > 0 && stat.f_favail == 0 {
        "可用 inode 已耗尽"
    } else if bytes < DISK_MIN {
        "低于 10 GiB"
    } else {
        return (bytes, None);
    };
    let mut issue = MonitorIssue::new(
        "disk",
        &device.to_string(),
        "host",
        format!("磁盘 {} 可用 {}，{reason}", path.display(), gib(bytes)),
    );
    issue.notification_value = Some(reason.into());
    (bytes, Some(issue))
}

struct Memory {
    available: u64,
    swap: Option<(u64, u64)>,
}

impl Memory {
    fn parse(raw: &str) -> Result<Self> {
        let kib = |key: &str| {
            let mut fields = raw
                .lines()
                .find_map(|line| line.strip_prefix(key))?
                .split_whitespace();
            let n = fields.next()?.parse::<u64>().ok()?;
            if fields.next()? != "kB" {
                return None;
            }
            n.checked_mul(1024)
        };
        let available = kib("MemAvailable:").context("MemAvailable 不可用")?;
        let swap = kib("SwapTotal:")
            .zip(kib("SwapFree:"))
            .filter(|(total, free)| *total > 0 && free <= total);
        Ok(Self { available, swap })
    }

    fn summary(&self) -> String {
        let mut text = format!("内存可用 {}", gib(self.available));
        if let Some((total, free)) = self.swap {
            text.push_str(&format!(
                "，Swap 已用 {} / {}",
                gib(total - free),
                gib(total)
            ));
        }
        text
    }
}

#[derive(Default)]
struct Sample {
    issues: Vec<MonitorIssue>,
    disks: Vec<String>,
    memory: String,
}

impl Sample {
    fn observe_memory(&mut self, result: Result<Memory>) {
        let (reason, detail) = match result {
            Ok(m) => {
                self.memory = m.summary();
                if m.available >= MEMORY_MIN {
                    return;
                }
                ("low", format!("{}，可用内存低于 2 GiB", self.memory))
            }
            Err(_) => ("unknown", "内存检查失败，无法读取 MemAvailable".to_owned()),
        };
        // Same key on read failure so an unknown sample never reports recovery.
        let mut issue = MonitorIssue::new("memory", "available", "host", detail);
        issue.notification_value = Some(reason.into());
        self.issues.push(issue);
    }

    fn heartbeat(&self) -> String {
        format!(
            "资源监控正常，{}，磁盘可用 {}",
            self.memory,
            self.disks.join("、")
        )
    }
}

fn check(paths: &[PathBuf]) -> Sample {
    let mut seen = BTreeSet::new();
    let mut sample = Sample::default();
    let memory = std::fs::read_to_string("/proc/meminfo")
        .context("read meminfo")
        .and_then(|raw| Memory::parse(&raw));
    sample.observe_memory(memory);
    for path in paths {
        let result = std::fs::metadata(path)
            .map_err(anyhow::Error::from)
            .and_then(|meta| {
                if seen.contains(&meta.dev()) {
                    return Ok(());
                }
                let stat = usage(path)?;
                seen.insert(meta.dev());
                let (available, issue) = disk_issue(path, meta.dev(), &stat);
                sample
                    .disks
                    .push(format!("{} {}", path.display(), gib(available)));
                sample.issues.extend(issue);
                Ok(())
            });
        if let Err(error) = result {
            sample.issues.push(MonitorIssue::new(
                "disk",
                &format!("path:{}", path.display()),
                "host",
                format!("磁盘检查失败 {}，可用空间未知，{error}", path.display()),
            ));
        }
    }
    sample
}

fn heartbeat_due(
    schedule: &mut HeartbeatSchedule,
    now: i64,
    m: &MonitorConfig,
    healthy: bool,
) -> bool {
    let quiet = in_quiet_window(
        shanghai_hour_of_day(now),
        m.heartbeat_quiet_start_hour,
        m.heartbeat_quiet_end_hour,
    );
    schedule.due(now, quiet || !healthy)
}

pub async fn run(path: &Path, once: bool, dry_run: bool) -> Result<()> {
    let raw = std::fs::read_to_string(path).context("read resource monitor settings")?;
    let config: WatchConfig = toml::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("resource monitor settings: {}", e.message()))?;
    let paths = config.paths()?;
    let monitor = &config.monitor;
    ensure!(
        monitor.enabled || dry_run,
        "resource watchdog requires monitor.enabled"
    );
    let cfg = &monitor.dingtalk;
    let sender = (!dry_run)
        .then(|| {
            DingTalkSender::from_env(
                &cfg.order_webhook_url_env,
                cfg.order_secret_env.as_deref(),
                cfg.request_timeout_secs,
                cfg.at_mobiles.clone(),
                cfg.is_at_all,
                &monitor.host_tag,
            )
        })
        .transpose()?;
    let mut tracker = AlertTracker::default();
    let mut schedule = HeartbeatSchedule::new(4, shanghai_now_secs());
    info!(
        poll_secs = monitor.poll_interval_secs,
        repeat_secs = monitor.repeat_alert_secs,
        "resource monitor started, disk < 10 GiB, available memory < 2 GiB, heartbeat every 4 hours"
    );
    loop {
        let sample = check(&paths);
        if let Some(sender) = &sender {
            let pending =
                tracker.pending(&sample.issues, Instant::now(), monitor.repeat_alert_secs);
            let beat = heartbeat_due(
                &mut schedule,
                shanghai_now_secs(),
                monitor,
                sample.issues.is_empty() && pending.is_empty(),
            );
            for batch in pending.chunks(30) {
                match sender
                    .send_with_retry(batch, cfg.retry_attempts, cfg.retry_backoff_ms)
                    .await
                {
                    Ok(()) => {
                        tracker.mark_sent(batch, Instant::now());
                        for notice in batch {
                            info!(issue_key=%notice.key,recovery=notice.recovery,"resource notice sent");
                        }
                    }
                    Err(error) if once => return Err(error),
                    Err(_) => warn!("resource alert delivery failed, retrying next poll"),
                }
            }
            if beat {
                match sender
                    .send_heartbeat(
                        &sample.heartbeat(),
                        cfg.retry_attempts,
                        cfg.retry_backoff_ms,
                    )
                    .await
                {
                    Ok(()) => info!("resource heartbeat sent"),
                    Err(_) => warn!("resource heartbeat delivery failed"),
                }
            }
        } else {
            print_dry_run(&sample.issues);
            if sample.issues.is_empty() {
                println!("{}", sample.heartbeat());
            }
        }
        if once {
            return Ok(());
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(monitor.poll_interval_secs)) => {}
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_config_ignores_web_changes_and_skips_paper() {
        let text = r#"
            [dashboard]
            future_field = true
            agg_trade_sources = ["live"]
            [monitor]
            poll_interval_secs = 10
            [kline]
            rocksdb_path = "/hot"
            [archive.cold]
            root = "/cold"
            [[sources]]
            kind = "paper"
            [[sources]]
            enabled = false
            [[sources]]
            rocksdb_path = "/exec"
            extra_field = 42
        "#;
        let parse = |s: &str| toml::from_str::<WatchConfig>(s).unwrap().paths();
        assert_eq!(
            parse(text).unwrap(),
            ["/", "/hot", "/cold", "/exec"].map(PathBuf::from)
        );
        assert!(parse(&text.replace("/exec", "relative")).is_err());
        assert!(parse(&text.replace("secs = 10", "secs = 0")).is_err());
        assert!(
            parse(include_str!(
                "../../deploy/crypto_cta_manager/cta-manager.toml"
            ))
            .is_ok()
        );
    }

    #[test]
    fn strict_disk_limit_deduplicates_devices_and_reports_unwritable_paths() {
        let path = Path::new("/");
        let mut stat = usage(path).unwrap();
        stat.f_frsize = 4096;
        stat.f_blocks = 1_000_000_000;
        stat.f_bavail = DISK_MIN / stat.f_frsize;
        stat.f_flag = 0;
        stat.f_files = 1000;
        stat.f_favail = 10;
        assert!(disk_issue(path, 42, &stat).1.is_none());
        stat.f_bavail -= 1;
        assert!(
            disk_issue(path, 42, &stat)
                .1
                .unwrap()
                .message
                .contains("低于")
        );
        stat.f_bavail += 1;
        stat.f_favail = 0;
        assert!(
            disk_issue(path, 42, &stat)
                .1
                .unwrap()
                .message
                .contains("inode")
        );
        stat.f_files = 0;
        stat.f_flag = libc::ST_RDONLY;
        assert!(
            disk_issue(path, 42, &stat)
                .1
                .unwrap()
                .message
                .contains("只读")
        );
        let sample = check(&[path.into(), path.into(), "/dev/null/missing".into()]);
        assert_eq!(sample.disks.len(), 1);
        assert!(sample.issues.iter().any(|i| i.message.contains("检查失败")));
    }

    fn memory(kib: u64) -> Sample {
        let mut sample = Sample::default();
        sample.observe_memory(Memory::parse(&format!(
            "MemFree: 1 kB\nMemAvailable: {kib} kB\nSwapTotal: 4194304 kB\nSwapFree: 0 kB"
        )));
        sample
    }

    #[test]
    fn swap_full_alone_is_healthy_and_missing_available_never_means_recovery() {
        let ok = memory(MEMORY_MIN / 1024);
        assert!(ok.issues.is_empty());
        assert!(ok.heartbeat().contains("Swap 已用 4.00 GiB"));
        let low = memory(MEMORY_MIN / 1024 - 1);
        assert_eq!(low.issues.len(), 1);
        let mut unknown = Sample::default();
        unknown.observe_memory(Memory::parse("MemFree: 12345 kB"));
        assert_eq!(low.issues[0].key, unknown.issues[0].key);
        assert_ne!(
            low.issues[0].notification_value,
            unknown.issues[0].notification_value
        );
        assert!(Memory::parse("MemAvailable: 321 MB").is_err());
        assert!(
            Memory::parse("MemAvailable: 321 kB")
                .unwrap()
                .swap
                .is_none()
        );
    }

    #[test]
    fn healthy_beats_only_in_daytime_and_faults_repeat_until_recovered() {
        let m = MonitorConfig::default();
        let mut schedule = HeartbeatSchedule::new(4, 23 * 3600);
        for (hour, healthy, due) in [
            (24, true, false),
            (28, true, false),
            (30, true, false),
            (32, true, true),
            (32, true, false),
            (36, false, false),
            (37, true, false),
            (40, true, true),
            (44, true, true),
        ] {
            assert_eq!(heartbeat_due(&mut schedule, hour * 3600, &m, healthy), due);
        }
        let mut tracker = AlertTracker::default();
        let t = Instant::now();
        let low = memory(12345);
        let first = tracker.pending(&low.issues, t, 600);
        assert_eq!(first.len(), 1);
        assert_eq!(tracker.pending(&low.issues, t, 600).len(), 1);
        tracker.mark_sent(&first, t);
        assert!(
            tracker
                .pending(&low.issues, t + Duration::from_secs(599), 600)
                .is_empty()
        );
        let repeat = tracker.pending(&low.issues, t + Duration::from_secs(600), 600);
        assert_eq!(repeat.len(), 1);
        tracker.mark_sent(&repeat, t + Duration::from_secs(600));
        let recovered = tracker.pending(&[], t + Duration::from_secs(610), 600);
        assert_eq!(recovered.len(), 1);
        assert!(recovered[0].recovery);
        tracker.mark_sent(&recovered, t + Duration::from_secs(610));
        assert!(
            tracker
                .pending(&[], t + Duration::from_secs(620), 600)
                .is_empty()
        );
    }
}
