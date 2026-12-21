//! The only local authority is the native folder picker. A persisted binding
//! ties a relative name to a directory identity, not merely its spelling.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use tiny_shell_mcp::{
    contracts::workspace_path,
    storage::{atomic_bytes, private_bytes, private_directory},
};
mod dir;
#[cfg(test)]
mod tests;
use dir::Dir;

fn unavailable(_: impl std::fmt::Display) -> Failure {
    Failure::new("WORKSPACE_UNAVAILABLE")
}
fn changed() -> Failure {
    Failure::new("WORKSPACE_CHANGED")
}
fn invalid() -> Failure {
    Failure::new("INVALID_WORKSPACE_PATH")
}
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(unavailable)?
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Root {
    path: PathBuf,
    pub(super) id: String,
    pub(super) generation: String,
    pub(crate) custom: bool,
}
fn key(path: &Path, dir: &Dir) -> Result<String> {
    let path = path.to_str().ok_or_else(invalid)?;
    Ok(hex::encode(Sha256::digest(
        format!("{}:{}", dir.identity().map_err(unavailable)?, path).as_bytes(),
    )))
}
fn canonical(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    let meta = fs::symlink_metadata(path).map_err(unavailable)?;
    if !meta.is_dir() {
        return Err(invalid());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(invalid());
        }
    }
    let path = fs::canonicalize(path).map_err(unavailable)?;
    #[cfg(windows)]
    if !matches!(path.components().next(),Some(std::path::Component::Prefix(p))
        if matches!(p.kind(),std::path::Prefix::VerbatimDisk(_)|std::path::Prefix::Disk(_)))
    {
        return Err(invalid());
    }
    Ok(path)
}
fn comparable(path: &Path) -> PathBuf {
    if cfg!(windows) || cfg!(target_os = "macos") {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_owned()
    }
}
fn checked(profile: &Path, path: &Path, custom: bool) -> Result<Root> {
    let path = canonical(path)?;
    let folder = comparable(&path);
    let profile = comparable(&fs::canonicalize(profile).map_err(unavailable)?);
    if path.parent().is_none()
        || folder.starts_with(&profile)
        || profile.starts_with(&folder)
        || std::env::current_exe()
            .ok()
            .and_then(|p| fs::canonicalize(p).ok())
            .is_some_and(|p| comparable(&p).starts_with(&folder))
    {
        return Err(invalid());
    }
    let dir = Dir::open(&path).map_err(unavailable)?;
    let id = key(&path, &dir)?;
    Ok(Root {
        path,
        id,
        custom,
        generation: uuid::Uuid::new_v4().to_string(),
    })
}
fn default_root(profile: &Path) -> Result<Root> {
    let create = |base: &Path| -> Result<Root> {
        let path = base.join("aiData");
        if !path.try_exists().map_err(unavailable)? {
            private_directory(&path).map_err(unavailable)?;
        }
        let root = checked(profile, &path, false)?;
        let probe = format!(".tiny-shell-{}.tmp", uuid::Uuid::new_v4());
        let dir = root.directory("")?;
        drop(dir.create(&probe).map_err(unavailable)?);
        dir.remove(&probe).map_err(unavailable)?;
        Ok(root)
    };
    // macOS app bundles and Linux package locations are not writable data
    // directories. The Windows per-user installer normally permits a sibling.
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe()
        && let Some(base) = exe.parent()
        && let Ok(root) = create(base)
    {
        return Ok(root);
    }
    let dirs = directories::BaseDirs::new().ok_or_else(|| unavailable("home"))?;
    create(&dirs.data_local_dir().join("TinyShell"))
}
fn config(profile: &Path) -> Result<PathBuf> {
    let dir = profile.join("mcp");
    private_directory(&dir).map_err(unavailable)?;
    Ok(dir.join("agent-workspace.json"))
}
pub(super) fn select(profile: &Path, path: Option<PathBuf>) -> Result<Root> {
    let location = config(profile)?;
    let root = match path {
        Some(path) => checked(profile, &path, true)?,
        None => default_root(profile)?,
    };
    atomic_bytes(&location, &serde_json::to_vec(&root).map_err(unavailable)?)
        .map_err(unavailable)?;
    Ok(root)
}
pub(super) fn load(profile: &Path) -> Result<Root> {
    let location = config(profile)?;
    if !location.try_exists().map_err(unavailable)? {
        return select(profile, None);
    }
    let root: Root = serde_json::from_slice(&private_bytes(&location, 65536).map_err(unavailable)?)
        .map_err(unavailable)?;
    let current = checked(profile, &root.path, root.custom)?;
    if current.id != root.id {
        return Err(changed());
    }
    Ok(root)
}

impl Root {
    pub fn display(&self) -> String {
        let path = self.path.to_string_lossy();
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    }
    pub(super) fn reveal(&self) -> Result<()> {
        self.directory("")?;
        open::that(&self.path).map_err(unavailable)
    }
    fn directory(&self, relative: &str) -> Result<Dir> {
        workspace_path(relative, true)?;
        let mut dir = Dir::open(&self.path).map_err(unavailable)?;
        if key(&self.path, &dir)? != self.id {
            return Err(changed());
        }
        for component in relative.split('/').filter(|p| !p.is_empty()) {
            dir = dir.enter(component).map_err(|_| invalid())?;
        }
        Ok(dir)
    }
    fn parent<'a>(&self, path: &'a str) -> Result<(Dir, &'a str)> {
        workspace_path(path, false)?;
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        Ok((self.directory(parent)?, name))
    }
    fn input(&self, path: &str) -> Result<Option<fs::File>> {
        let (dir, name) = self.parent(path)?;
        match dir.input(name) {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(invalid()),
        }
    }
    pub(super) async fn optional(&self, path: &str) -> Result<Option<tokio::fs::File>> {
        let root = self.clone();
        let path = path.to_owned();
        blocking(move || root.input(&path))
            .await
            .map(|f| f.map(tokio::fs::File::from_std))
    }
    pub(super) async fn reader(&self, path: &str) -> Result<tokio::fs::File> {
        self.optional(path)
            .await?
            .ok_or_else(|| Failure::new("FILE_NOT_FOUND"))
    }
    pub(super) fn stage(&self, path: &str) -> Result<(Staged, fs::File)> {
        let (dir, name) = self.parent(path)?;
        let temp = format!(".tiny-shell-{}.tmp", uuid::Uuid::new_v4());
        let file = dir.create(&temp).map_err(unavailable)?;
        Ok((
            Staged {
                dir,
                temp,
                name: name.to_owned(),
                published: false,
            },
            file,
        ))
    }
    pub(super) fn remove(&self, path: &str) -> Result<()> {
        let (dir, name) = self.parent(path)?;
        dir.remove(name)
            .map_err(|_| Failure::new("OUTCOME_UNKNOWN"))
    }
    pub(super) fn list(&self, p: &tiny_shell_mcp::contracts::ListLocalDirectory) -> Result<Value> {
        let mut names = Vec::new();
        self.directory(&p.path)?
            .list(|name, dir| {
                if names.len() >= 10000 {
                    return Err(std::io::Error::from(ErrorKind::FileTooLarge));
                }
                if !name.starts_with(".tiny-shell-") && workspace_path(&name, false).is_ok() {
                    names.push((name, dir));
                }
                Ok(())
            })
            .map_err(|e| {
                if e.kind() == ErrorKind::FileTooLarge {
                    Failure::new("DIRECTORY_LIMIT")
                } else {
                    unavailable(e)
                }
            })?;
        names.sort_unstable();
        let len = names.len();
        let entries = names
            .into_iter()
            .skip(p.offset)
            .take(p.limit)
            .map(|(name, dir)| json!({"name":name,"type":if dir{"directory"}else{"file"}}))
            .collect::<Vec<_>>();
        let next = p.offset.saturating_add(entries.len());
        Ok(json!({"entries":entries,"next_offset":(next<len).then_some(next)}))
    }
}

pub(super) struct Staged {
    dir: Dir,
    temp: String,
    name: String,
    published: bool,
}
impl Staged {
    pub(super) fn reader(&self) -> Result<fs::File> {
        self.dir.input(&self.temp).map_err(unavailable)
    }
    pub(super) fn publish(mut self, replace: bool) -> Result<()> {
        self.dir
            .publish(&self.temp, &self.name, replace)
            .map_err(|e| {
                if e.kind() == ErrorKind::AlreadyExists {
                    Failure::new("FILE_CONFLICT")
                } else {
                    Failure::new("OUTCOME_UNKNOWN")
                }
            })?;
        self.published = true;
        Ok(())
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.dir.remove(&self.temp);
        }
    }
}
