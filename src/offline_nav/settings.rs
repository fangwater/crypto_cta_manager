//! Users, per-account settings and sync status, as small files under the data
//! directory. Both the server and the command line read them fresh on every use.
use super::*;
use crate::auth;
use std::os::unix::fs::OpenOptionsExt;

pub const DEFAULT_SYNC_HOURS: u32 = 6;
const MAX_SYNC_HOURS: u32 = 168;
const HOUR_MS: i64 = 3_600_000;
/// A failed or interrupted sync is tried again after this long.
const RETRY_MS: i64 = 1_800_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountSettings {
    /// NAV is counted from zero here; absent means from the earliest data.
    pub start_ms: Option<i64>,
    /// Hours between syncs, 0 when paused; absent means the default.
    pub sync_hours: Option<u32>,
}

impl AccountSettings {
    pub fn hours(&self) -> u32 {
        self.sync_hours.unwrap_or(DEFAULT_SYNC_HOURS)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Username to password hash.
    pub users: BTreeMap<String, String>,
    pub accounts: BTreeMap<String, AccountSettings>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncStatus {
    pub started_ms: i64,
    pub finished_ms: Option<i64>,
    pub ok: bool,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid {}", path.display()))?,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write(path: &Path, value: &impl Serialize) -> Result<()> {
    let folder = path.parent().context("no parent directory")?;
    fs::create_dir_all(folder)?;
    let next = path.with_extension("json.next");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&next)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.sync_all()?;
    fs::rename(next, path)?;
    Ok(())
}

pub fn load(data: &Path) -> Result<Settings> {
    Ok(read(&data.join("settings.json"))?.unwrap_or_default())
}

/// Apply one change under an exclusive lock shared by server and command line.
pub fn update<T>(data: &Path, change: impl FnOnce(&mut Settings) -> Result<T>) -> Result<T> {
    fs::create_dir_all(data)?;
    let lock = fs::File::create(data.join("settings.lock"))?;
    lock.lock()?;
    let mut settings = load(data)?;
    let result = change(&mut settings)?;
    write(&data.join("settings.json"), &settings)?;
    Ok(result)
}

/// This system allows shorter passwords than the online one, whose own rule
/// stays as it is; the prefix also keeps the two sets of hashes apart.
fn salted(password: &str) -> String {
    format!("offline-nav:{password}")
}

impl Settings {
    pub fn set_password(&mut self, username: &str, password: &str) -> Result<()> {
        let username = auth::validate_username(username)
            .map_err(|_| anyhow::anyhow!("账号需为 3–64 位字母、数字或 _ - . @"))?;
        ensure!(
            (6..=128).contains(&password.chars().count()),
            "密码需为 6–128 位"
        );
        self.users
            .insert(username, auth::hash_password(&salted(password))?);
        Ok(())
    }

    pub fn remove_user(&mut self, username: &str) -> Result<()> {
        ensure!(self.users.contains_key(username), "账号不存在");
        ensure!(self.users.len() > 1, "至少保留一个账号");
        self.users.remove(username);
        Ok(())
    }

    pub fn set_account(
        &mut self,
        source_id: &str,
        settings: AccountSettings,
        (first_ms, end_ms): (Option<i64>, Option<i64>),
    ) -> Result<()> {
        ensure!(settings.hours() <= MAX_SYNC_HOURS, "同步间隔最长 168 小时");
        if let Some(start) = settings.start_ms {
            ensure!(start % HOUR_MS == 0, "开始时间需为整点");
            ensure!(
                first_ms.is_some_and(|first| start >= first),
                "开始时间早于该账户最早的数据"
            );
            ensure!(
                end_ms.is_some_and(|end| start < end),
                "开始时间需早于净值截止时间"
            );
        }
        self.accounts.insert(source_id.to_string(), settings);
        Ok(())
    }
}

/// Always hashes, so an unknown username takes as long as a wrong password.
pub fn check_password(stored: Option<&String>, password: &str) -> bool {
    const NOBODY: &str =
        "pbkdf2-sha256$120000$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let matches = auth::verify_password(
        &salted(password),
        stored.map_or(NOBODY, |hash| hash.as_str()),
    );
    matches && stored.is_some()
}

fn status_path(data: &Path, source_id: &str) -> Result<PathBuf> {
    Ok(data
        .join("sync")
        .join(format!("{}.json", safe_id(source_id)?)))
}

pub fn sync_status(data: &Path, source_id: &str) -> Result<Option<SyncStatus>> {
    read(&status_path(data, source_id)?)
}

pub fn record_start(data: &Path, source_id: &str, now_ms: i64) -> Result<()> {
    let status = SyncStatus {
        started_ms: now_ms,
        finished_ms: None,
        ok: false,
    };
    write(&status_path(data, source_id)?, &status)
}

pub fn record_finish(data: &Path, source_id: &str, now_ms: i64, ok: bool) -> Result<()> {
    let mut status = sync_status(data, source_id)?.context("sync was not started")?;
    status.finished_ms = Some(now_ms);
    status.ok = ok;
    write(&status_path(data, source_id)?, &status)
}

/// When the account should be synced next; `None` while paused.
pub fn next_sync_ms(settings: &AccountSettings, status: Option<SyncStatus>) -> Option<i64> {
    let interval = i64::from(settings.hours()) * HOUR_MS;
    (interval > 0).then(|| {
        status.map_or(0, |last| {
            last.started_ms
                + if last.ok {
                    interval
                } else {
                    interval.min(RETRY_MS)
                }
        })
    })
}

/// Imported accounts whose next sync has come.
pub fn due(data: &Path, now_ms: i64) -> Result<Vec<String>> {
    let settings = load(data)?;
    let mut due = Vec::new();
    let root = accounts_dir(data);
    if !root.is_dir() {
        return Ok(due);
    }
    for entry in fs::read_dir(root)? {
        let Ok(id) = entry?.file_name().into_string() else {
            continue;
        };
        let own = settings.accounts.get(&id).cloned().unwrap_or_default();
        if next_sync_ms(&own, sync_status(data, &id)?).is_some_and(|at| at <= now_ms) {
            due.push(id);
        }
    }
    due.sort_unstable();
    Ok(due)
}
