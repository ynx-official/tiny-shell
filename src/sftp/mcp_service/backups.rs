//! Original bytes remain readable. Only the manifest is authenticated, using a
//! private profile key outside the directory users open to inspect backups.
use super::*;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};
use tiny_shell_mcp::{
    audit::now_ms,
    storage::{atomic_bytes, private_bytes, private_directory},
};

#[cfg(test)]
mod tests;
const DAY: i64 = 86_400_000;
const MB: u64 = 1_000_000;
const MAX_MANIFEST: u64 = 16 * 1024 * 1024;
fn storage(_: impl std::fmt::Display) -> Failure {
    Failure::new("BACKUP_IO")
}
pub(super) fn capacity(required: u64, available: u64) -> Failure {
    Failure::new("BACKUP_CAPACITY")
        .with_result(json!({"required_bytes":required,"available_bytes":available}))
}
fn corrupt() -> Failure {
    Failure::new("BACKUP_INTEGRITY")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub enabled: bool,
    pub days: u32,
    pub total_mb: u64,
    pub file_mb: u64,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            days: 7,
            total_mb: 500,
            file_mb: 20,
        }
    }
}
impl Settings {
    pub fn validate(&self) -> Result<()> {
        if !(1..=3650).contains(&self.days)
            || !(1..=1_000_000).contains(&self.total_mb)
            || !(1..=self.total_mb).contains(&self.file_mb)
        {
            return Err(Failure::new("INVALID_BACKUP_SETTINGS"));
        }
        Ok(())
    }
    pub(super) fn file_limit(&self) -> u64 {
        self.file_mb * MB
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stamp {
    pub dir: bool,
    pub size: u64,
    pub hash: String,
    pub permissions: Option<u32>,
    pub modified: Option<u32>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Change {
    pub path: String,
    // Omit absent fields to preserve the signature of older remote manifests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub moved_to: Option<String>,
    pub before: Option<Stamp>,
    pub after: Option<Stamp>,
}
impl Change {
    pub(super) fn original(&self) -> Option<&Stamp> {
        self.before
            .as_ref()
            .filter(|s| !s.dir && self.moved_to.is_none())
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub task: String,
    pub group: String,
    pub client: String,
    pub target: String,
    pub binding: String,
    pub tool: String,
    pub time: i64,
    pub completed: usize,
    pub finished: bool,
    pub uncertain: bool,
    pub entries: Vec<Change>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    version: u8,
    record: Manifest,
    mac: String,
}

pub(crate) struct Inventory {
    pub settings: Settings,
    pub records: Vec<Manifest>,
    pub bytes: u64,
}
pub(crate) enum Manage {
    Inspect,
    Save(Settings),
    Clear(Vec<String>),
    Prune,
}

fn backup_folder(profile: &Path, task: Option<&str>) -> Result<PathBuf> {
    if let Some(id) = task {
        let disk = Disk::open(profile)?;
        disk.load(id)?;
        return disk.existing(id);
    }
    // Keep the root accessible if the key, settings or any manifest cannot be
    // decoded. Never pass an untrusted manifest path to the desktop opener.
    let root = profile.join("agent-backups");
    private_directory(&root).map_err(storage)?;
    Ok(root)
}
pub(crate) struct Vault {
    profile: PathBuf,
    // A recovery reads prior payloads while creating a new backup. Serialize
    // maintenance and mutation lifetimes so their storage cannot be reclaimed.
    pub(super) gate: tokio::sync::Mutex<()>,
}
impl Vault {
    pub async fn workspace(&self) -> Result<workspace::Root> {
        let _lock = self.gate.lock().await;
        let profile = self.profile.clone();
        workspace::blocking(move || workspace::load(&profile)).await
    }
    pub async fn open_workspace(&self) -> Result<()> {
        let root = self.workspace().await?;
        workspace::blocking(move || root.reveal()).await
    }
    pub async fn select_workspace(&self, path: Option<PathBuf>) -> Result<workspace::Root> {
        // A directory switch must never interleave with committing a plan.
        let _lock = self.gate.lock().await;
        let profile = self.profile.clone();
        workspace::blocking(move || workspace::select(&profile, path)).await
    }
    pub(super) fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            gate: tokio::sync::Mutex::new(()),
        }
    }
    pub(super) async fn disk(&self) -> Result<Disk> {
        let profile = self.profile.clone();
        tokio::task::spawn_blocking(move || Disk::open(&profile))
            .await
            .map_err(storage)?
    }
    pub async fn matches_target(&self, target: &Target, expected: &str) -> Result<bool> {
        let _lock = self.gate.lock().await;
        Ok(self.disk().await?.binding(target)? == expected)
    }
    pub async fn open_folder(&self, task: Option<String>) -> Result<()> {
        let _lock = self.gate.lock().await;
        let profile = self.profile.clone();
        tokio::task::spawn_blocking(move || {
            let folder = backup_folder(&profile, task.as_deref())?;
            open::that(folder).map_err(storage)
        })
        .await
        .map_err(storage)?
    }
    pub async fn manage(&self, action: Manage) -> Result<Inventory> {
        let _lock = self.gate.lock().await;
        let disk = self.disk().await?;
        tokio::task::spawn_blocking(move || disk.manage(action))
            .await
            .map_err(storage)?
    }
}

#[derive(Clone)]
pub(super) struct Disk {
    root: PathBuf,
    key: Vec<u8>,
    pub settings: Settings,
}
impl Disk {
    pub(super) fn workspace(&self) -> Result<workspace::Root> {
        workspace::load(self.root.parent().ok_or_else(corrupt)?)
    }
    fn open(profile: &Path) -> Result<Self> {
        let root = profile.join("agent-backups");
        private_directory(&root).map_err(storage)?;
        let private = profile.join("mcp");
        private_directory(&private).map_err(storage)?;
        let key_path = private.join("backup-integrity.key");
        if !key_path.try_exists().map_err(storage)? {
            if task_dirs(&root)?.next().is_some() {
                return Err(corrupt());
            }
            atomic_bytes(&key_path, &rand::random::<[u8; 32]>()).map_err(storage)?;
        }
        let key = private_bytes(&key_path, 32).map_err(storage)?;
        if key.len() != 32 {
            return Err(corrupt());
        }
        let path = root.join("settings.json");
        let settings: Settings = if path.try_exists().map_err(storage)? {
            serde_json::from_slice(&private_bytes(&path, 4096).map_err(storage)?)
                .map_err(storage)?
        } else {
            Settings::default()
        };
        settings.validate()?;
        Ok(Self {
            root,
            key,
            settings,
        })
    }

    fn mac(&self, data: &[u8]) -> Result<Hmac<Sha256>> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).map_err(storage)?;
        mac.update(data);
        Ok(mac)
    }
    pub fn binding(&self, target: &Target) -> Result<String> {
        Ok(hex::encode(
            self.mac(target.digest.as_bytes())?.finalize().into_bytes(),
        ))
    }
    pub fn dir(&self, task: &str) -> Result<PathBuf> {
        if uuid::Uuid::parse_str(task)
            .ok()
            .map(|id| id.to_string())
            .as_deref()
            != Some(task)
        {
            return Err(corrupt());
        }
        Ok(self.root.join(task))
    }
    fn existing(&self, task: &str) -> Result<PathBuf> {
        let dir = self.dir(task)?;
        if !dir.is_dir() {
            return Err(Failure::new("BACKUP_MISSING"));
        }
        private_directory(&dir).map_err(storage)?;
        Ok(dir)
    }
    pub fn payload(&self, m: &Manifest, index: usize) -> Result<PathBuf> {
        let path = &m.entries.get(index).ok_or_else(corrupt)?.path;
        let name = path.rsplit('/').next().unwrap_or_default();
        // Index prefix also avoids Windows device names and case-folding collisions.
        let safe: String = name
            .chars()
            .take(48)
            .map(|c| {
                if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Ok(self
            .existing(&m.task)?
            .join(format!("{index:04}-{}", safe.trim_end_matches('.'))))
    }
    fn signed(&self, m: &Manifest) -> Result<Vec<u8>> {
        let mac = hex::encode(
            self.mac(&serde_json::to_vec(m).map_err(storage)?)?
                .finalize()
                .into_bytes(),
        );
        let bytes = serde_json::to_vec_pretty(&Signed {
            version: 1,
            record: m.clone(),
            mac,
        })
        .map_err(storage)?;
        if bytes.len() as u64 > MAX_MANIFEST {
            return Err(Failure::new("DIRECTORY_LIMIT"));
        }
        Ok(bytes)
    }
    pub fn begin(&self, m: &Manifest, protected: &[String]) -> Result<()> {
        let dir = self.dir(&m.task)?;
        if dir.try_exists().map_err(storage)? {
            return Err(Failure::new("FILE_CONFLICT"));
        }
        self.reserve(m, protected)?;
        fs::create_dir(&dir).map_err(storage)?;
        if let Err(error) = self.save(m) {
            // Only clean up a directory just created here, and only if empty.
            let _ = fs::remove_dir(&dir);
            return Err(error);
        }
        Ok(())
    }
    pub fn save(&self, m: &Manifest) -> Result<()> {
        let dir = self.existing(&m.task)?;
        let bytes = self.signed(m)?;
        atomic_bytes(&dir.join("manifest.json"), &bytes).map_err(storage)
    }
    pub fn load(&self, task: &str) -> Result<Manifest> {
        let path = self.existing(task)?.join("manifest.json");
        let saved: Signed =
            serde_json::from_slice(&private_bytes(&path, MAX_MANIFEST).map_err(storage)?)
                .map_err(|_| corrupt())?;
        let m = saved.record;
        self.mac(&serde_json::to_vec(&m).map_err(storage)?)?
            .verify_slice(&hex::decode(saved.mac).map_err(|_| corrupt())?)
            .map_err(|_| corrupt())?;
        if saved.version != 1 || m.task != task || m.completed > m.entries.len() {
            return Err(corrupt());
        }
        Ok(m)
    }

    fn list(&self) -> Result<Vec<Manifest>> {
        let mut rows = task_dirs(&self.root)?
            .map(|task| self.load(&task))
            .collect::<Result<Vec<_>>>()?;
        rows.sort_by_key(|m| m.time);
        Ok(rows)
    }
    fn files(&self, m: &Manifest) -> Result<Vec<(PathBuf, u64)>> {
        let dir = self.existing(&m.task)?;
        let mut expected = HashSet::from([dir.join("manifest.json")]);
        for (index, entry) in m.entries.iter().enumerate() {
            if entry.original().is_some() {
                expected.insert(self.payload(m, index)?);
            }
        }
        fs::read_dir(dir)
            .map_err(storage)?
            .map(|item| {
                let path = item.map_err(storage)?.path();
                let meta = fs::symlink_metadata(&path).map_err(storage)?;
                if !expected.contains(&path) || !meta.is_file() {
                    return Err(corrupt());
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt as _;
                    if meta.file_attributes() & 0x400 != 0 {
                        return Err(corrupt());
                    }
                }
                Ok((path, meta.len()))
            })
            .collect()
    }
    pub fn remove(&self, m: &Manifest) -> Result<()> {
        let dir = self.existing(&m.task)?;
        let manifest = dir.join("manifest.json");
        for (file, _) in self.files(m)? {
            if file != manifest {
                fs::remove_file(file).map_err(storage)?;
            }
        }
        fs::remove_file(manifest).map_err(storage)?;
        fs::remove_dir(dir).map_err(storage)
    }
    fn size(&self, m: &Manifest) -> Result<u64> {
        Ok(self.files(m)?.iter().map(|(_, n)| n).sum())
    }

    fn prune(&self, protected: &[String]) -> Result<()> {
        let cutoff = now_ms().saturating_sub(i64::from(self.settings.days) * DAY);
        let rows = self.list()?;
        let keep = rows
            .iter()
            .filter(|r| r.time > cutoff || protected.contains(&r.task))
            .map(|r| r.group.as_str())
            .collect::<HashSet<_>>();
        for row in &rows {
            if !keep.contains(row.group.as_str()) {
                self.remove(row)?;
            }
        }
        Ok(())
    }
    pub fn reserve(&self, m: &Manifest, protected: &[String]) -> Result<()> {
        let mut required = self.signed(m)?.len() as u64 + 256 * m.entries.len() as u64;
        for original in m.entries.iter().filter_map(Change::original) {
            if !self.settings.enabled {
                return Err(Failure::new("BACKUP_DISABLED"));
            }
            if original.size > self.settings.file_limit() {
                return Err(Failure::new("BACKUP_FILE_LIMIT"));
            }
            required = required.checked_add(original.size).ok_or_else(corrupt)?;
        }
        let cap = self.settings.total_mb * MB;
        if required > cap {
            return Err(capacity(required, cap));
        }
        self.prune(protected)?;
        let rows = self.list()?;
        let mut groups: HashMap<&str, (i64, u64, bool)> = HashMap::new();
        let mut used = 0u64;
        for row in &rows {
            let bytes = self.size(row)?;
            used = used.checked_add(bytes).ok_or_else(corrupt)?;
            let item = groups.entry(&row.group).or_default();
            item.0 = item.0.max(row.time);
            item.1 += bytes;
            item.2 |= row.group == m.group
                || !row.finished
                || row.uncertain
                || protected.contains(&row.task);
        }
        let mut candidates = groups
            .into_iter()
            .filter(|(_, (_, _, protected))| !*protected)
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(_, (time, _, _))| *time);
        let reclaimable = candidates
            .iter()
            .map(|(_, (_, bytes, _))| *bytes)
            .sum::<u64>();
        let available = cap.saturating_sub(used - reclaimable);
        if required > available {
            return Err(capacity(required, available));
        }
        for (group, (_, size, _)) in candidates {
            if used <= cap - required {
                break;
            }
            for old in rows.iter().filter(|r| r.group == group) {
                self.remove(old)?;
            }
            used -= size;
        }
        Ok(())
    }
    fn manage(mut self, action: Manage) -> Result<Inventory> {
        match action {
            Manage::Inspect => {}
            Manage::Save(settings) => {
                settings.validate()?;
                atomic_bytes(
                    &self.root.join("settings.json"),
                    &serde_json::to_vec_pretty(&settings).map_err(storage)?,
                )
                .map_err(storage)?;
                self.settings = settings;
            }
            Manage::Clear(tasks) => {
                let rows = tasks
                    .iter()
                    .map(|id| self.load(id))
                    .collect::<Result<Vec<_>>>()?;
                for row in &rows {
                    self.files(row)?;
                }
                for row in &rows {
                    self.remove(row)?;
                }
            }
            Manage::Prune => self.prune(&[])?,
        }
        let mut records = self.list()?;
        records.reverse();
        let mut bytes = 0;
        for m in &records {
            bytes += self.size(m)?;
        }
        Ok(Inventory {
            bytes,
            records,
            settings: self.settings,
        })
    }
}

fn task_dirs(root: &Path) -> Result<impl Iterator<Item = String>> {
    let mut dirs = Vec::new();
    for item in fs::read_dir(root).map_err(storage)? {
        let name = item
            .map_err(storage)?
            .file_name()
            .to_string_lossy()
            .into_owned();
        if uuid::Uuid::parse_str(&name).is_ok() {
            dirs.push(name);
        }
    }
    Ok(dirs.into_iter())
}
