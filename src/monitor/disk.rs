//! Standalone filesystem watchdog. No log or state files are required to notify.
use std::collections::BTreeSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::{
    AlertTracker, AppConfig, DingTalkSender, Duration, Instant, MonitorIssue, Result,
    print_dry_run, warn,
};

fn usage(path: &Path) -> Result<libc::statvfs> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: path is NUL terminated. Only a successful statvfs initializes stat.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { stat.assume_init() })
}

fn assess(path: &Path, device: u64, stat: &libc::statvfs) -> Option<MonitorIssue> {
    let bytes = stat.f_bavail as f64 * stat.f_frsize as f64;
    let gib = bytes / 1_073_741_824.;
    let remaining = 100. * stat.f_bavail as f64 / stat.f_blocks.max(1) as f64;
    let inodes = (stat.f_files > 0).then(|| 100. * stat.f_favail as f64 / stat.f_files as f64);
    let readonly = stat.f_flag & libc::ST_RDONLY != 0;
    let level = if readonly || remaining <= 5. || gib <= 3. || inodes.is_some_and(|n| n <= 3.) {
        "紧急"
    } else if remaining <= 15. || gib <= 10. || inodes.is_some_and(|n| n <= 10.) {
        "预警"
    } else {
        return None;
    };
    let inode_text = inodes.map_or_else(|| "未知".into(), |n| format!("{n:.2}%"));
    let mode = if readonly {
        "，文件系统只读"
    } else {
        ""
    };
    let mut issue = MonitorIssue::new(
        "disk",
        &device.to_string(),
        "host",
        format!(
            "磁盘{level} {} 可用 {gib:.2} GiB（{remaining:.2}%），可用 inode {inode_text}{mode}",
            path.display()
        ),
    );
    issue.notification_value = Some(level.into());
    Some(issue)
}

fn check(paths: &[&Path]) -> Vec<MonitorIssue> {
    let mut seen = BTreeSet::new();
    let mut issues = Vec::new();
    for &path in paths {
        let result = std::fs::metadata(path)
            .map_err(anyhow::Error::from)
            .and_then(|meta| {
                if seen.contains(&meta.dev()) {
                    return Ok(None);
                }
                let stat = usage(path)?;
                seen.insert(meta.dev());
                Ok(assess(path, meta.dev(), &stat))
            });
        match result {
            Ok(issue) => issues.extend(issue),
            Err(error) => issues.push(MonitorIssue::new(
                "disk",
                &format!("path:{}", path.display()),
                "host",
                format!("磁盘检查失败 {}，可用空间未知，{error}", path.display()),
            )),
        }
    }
    issues
}

pub async fn run(config: &AppConfig, once: bool, dry_run: bool) -> Result<()> {
    let monitor = &config.monitor;
    if !monitor.enabled && !dry_run {
        anyhow::bail!("disk watchdog requires monitor.enabled");
    }
    let mut paths = vec![Path::new("/"), config.kline.rocksdb_path.as_path()];
    if let Some(cold) = &config.archive.cold {
        paths.push(&cold.root);
    }
    paths.extend(
        config
            .sources
            .iter()
            .filter(|s| s.enabled && !s.is_paper())
            .map(|s| s.rocksdb_path.as_path()),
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
    loop {
        let issues = check(&paths);
        if let Some(sender) = &sender {
            let pending = tracker.pending(&issues, Instant::now(), monitor.repeat_alert_secs);
            for batch in pending.chunks(30) {
                match sender
                    .send_with_retry(batch, cfg.retry_attempts, cfg.retry_backoff_ms)
                    .await
                {
                    Ok(()) => tracker.mark_sent(batch, Instant::now()),
                    Err(error) if once => return Err(error),
                    Err(_) => warn!("disk alert delivery failed, retrying next poll"),
                }
            }
        } else {
            print_dry_run(&issues);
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
    fn low_space_escalates_immediately_and_recovers_once() {
        let path = Path::new("/");
        let mut stat = usage(path).unwrap();
        stat.f_frsize = 1024 * 1024;
        stat.f_blocks = 100 * 1024;
        stat.f_bavail = 16 * 1024;
        stat.f_files = 0;
        stat.f_flag = 0;
        assert!(assess(path, 42, &stat).is_none());
        stat.f_bavail = 15 * 1024;
        let warning = assess(path, 42, &stat).unwrap();
        assert!(warning.message.contains("预警"));
        let now = Instant::now();
        let mut tracker = AlertTracker::default();
        let issues = [warning];
        let first = tracker.pending(&issues, now, 300);
        assert_eq!(first.len(), 1);
        // Unsent notices stay pending.
        assert_eq!(tracker.pending(&issues, now, 300).len(), 1);
        tracker.mark_sent(&first, now);
        assert!(tracker.pending(&issues, now, 300).is_empty());
        stat.f_bavail = 5 * 1024;
        let urgent = tracker.pending(&[assess(path, 42, &stat).unwrap()], now, 300);
        assert_eq!(urgent.len(), 1);
        assert!(urgent[0].message.contains("紧急"));
        tracker.mark_sent(&urgent, now);
        let recovery = tracker.pending(&[], now, 300);
        assert_eq!(recovery.len(), 1);
        assert!(recovery[0].recovery);
        tracker.mark_sent(&recovery, now);
        assert!(tracker.pending(&[], now, 300).is_empty());
    }

    #[test]
    fn inode_or_readonly_exhaustion_is_independent_of_space() {
        let path = Path::new("/");
        let mut stat = usage(path).unwrap();
        stat.f_frsize = 4096;
        stat.f_blocks = 10_000_000;
        stat.f_bavail = 9_000_000;
        stat.f_files = 1000;
        stat.f_favail = 100;
        stat.f_flag = 0;
        assert!(assess(path, 1, &stat).unwrap().message.contains("预警"));
        stat.f_favail = 0;
        assert!(assess(path, 1, &stat).unwrap().message.contains("紧急"));
        stat.f_favail = 1000;
        assert!(assess(path, 1, &stat).is_none());
        stat.f_flag = libc::ST_RDONLY;
        assert!(assess(path, 1, &stat).unwrap().message.contains("只读"));
        let missing = Path::new("/dev/null/not-a-directory");
        let alerts = check(&[path, path, missing]);
        assert!(alerts.iter().any(|i| i.message.contains("检查失败")));
        assert!(alerts.len() <= 2);
    }
}
