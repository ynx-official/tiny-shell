//! Resolve one checked component at a time. Never follow a link when opening
//! a file, and never write through an existing inode (it could be shared).
use std::{
    fs::File,
    io::{Error, ErrorKind, Result},
    path::Path,
};

fn invalid() -> Error {
    Error::from(ErrorKind::InvalidInput)
}
pub(super) struct Dir {
    handle: File,
    #[cfg(windows)]
    path: std::path::PathBuf,
    #[cfg(windows)]
    ancestors: Vec<File>,
}

#[cfg(unix)]
mod unix {
    use super::*;
    use rustix::fs::{self, AtFlags, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    fn flags() -> OFlags {
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK
    }

    impl Dir {
        pub fn open(path: &Path) -> Result<Self> {
            Ok(Self {
                handle: fs::open(path, flags() | OFlags::DIRECTORY, Mode::empty())?.into(),
            })
        }
        pub fn identity(&self) -> Result<String> {
            let meta = self.handle.metadata()?;
            Ok(format!("{}-{}", meta.dev(), meta.ino()))
        }
        pub fn enter(self, part: &str) -> Result<Self> {
            let handle: File = fs::openat(
                &self.handle,
                part,
                flags() | OFlags::DIRECTORY,
                Mode::empty(),
            )?
            .into();
            if handle.metadata()?.dev() != self.handle.metadata()?.dev() {
                return Err(invalid());
            }
            Ok(Self { handle })
        }
        pub fn input(&self, name: &str) -> Result<File> {
            let meta = fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if fs::FileType::from_raw_mode(meta.st_mode) != fs::FileType::RegularFile
                || meta.st_nlink != 1
            {
                return Err(invalid());
            }
            let file: File = fs::openat(&self.handle, name, flags(), Mode::empty())?.into();
            let current = file.metadata()?;
            if !current.is_file()
                || current.nlink() != 1
                || current.dev() != self.handle.metadata()?.dev()
            {
                return Err(invalid());
            }
            Ok(file)
        }
        pub fn create(&self, name: &str) -> Result<File> {
            Ok(fs::openat(
                &self.handle,
                name,
                OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL,
                Mode::RUSR | Mode::WUSR,
            )?
            .into())
        }
        pub fn remove(&self, name: &str) -> Result<()> {
            Ok(fs::unlinkat(&self.handle, name, AtFlags::empty())?)
        }
        pub fn publish(&self, temp: &str, name: &str, replace: bool) -> Result<()> {
            if replace {
                fs::renameat(&self.handle, temp, &self.handle, name)?;
            } else {
                fs::renameat_with(
                    &self.handle,
                    temp,
                    &self.handle,
                    name,
                    fs::RenameFlags::NOREPLACE,
                )?;
            }
            Ok(())
        }
        pub fn list(&self, mut visit: impl FnMut(String, bool) -> Result<()>) -> Result<()> {
            for entry in fs::Dir::read_from(&self.handle)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().to_str() else {
                    continue;
                };
                if matches!(name, "." | "..") {
                    continue;
                }
                let meta = fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW)?;
                let ty = fs::FileType::from_raw_mode(meta.st_mode);
                if ty == fs::FileType::Directory
                    || (ty == fs::FileType::RegularFile && meta.st_nlink == 1)
                {
                    visit(name.into(), ty == fs::FileType::Directory)?;
                }
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    fn info(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: File owns the live handle and info is an initialized output buffer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(info)
    }
    fn checked(path: &Path, directory: bool) -> Result<File> {
        // Exclude FILE_SHARE_DELETE so a traversed directory cannot be swapped
        // for a junction while a child file is being read or staged.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (directory && !meta.is_dir())
            || (!directory && (!meta.is_file() || info(&file)?.nNumberOfLinks != 1))
        {
            return Err(invalid());
        }
        Ok(file)
    }
    impl Dir {
        pub fn open(path: &Path) -> Result<Self> {
            let mut prefix = std::path::PathBuf::new();
            let mut ancestors = Vec::new();
            for component in path.components() {
                prefix.push(component);
                if matches!(component, std::path::Component::Normal(_)) {
                    ancestors.push(checked(&prefix, true)?);
                }
            }
            let handle = ancestors.pop().ok_or_else(invalid)?;
            Ok(Self {
                handle,
                path: prefix,
                ancestors,
            })
        }
        pub fn enter(mut self, part: &str) -> Result<Self> {
            self.path.push(part);
            self.ancestors.push(self.handle);
            self.handle = checked(&self.path, true)?;
            Ok(self)
        }
        pub fn identity(&self) -> Result<String> {
            let info = info(&self.handle)?;
            Ok(format!(
                "{}-{}-{}",
                info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
            ))
        }
        pub fn input(&self, name: &str) -> Result<File> {
            checked(&self.path.join(name), false)
        }
        pub fn create(&self, name: &str) -> Result<File> {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.path.join(name))
        }
        pub fn remove(&self, name: &str) -> Result<()> {
            std::fs::remove_file(self.path.join(name))
        }
        pub fn publish(&self, temp: &str, name: &str, replace: bool) -> Result<()> {
            let wide = |name: &str| {
                self.path
                    .join(name)
                    .as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>()
            };
            let from = wide(temp);
            let to = wide(name);
            let flags = MOVEFILE_WRITE_THROUGH
                | if replace {
                    MOVEFILE_REPLACE_EXISTING
                } else {
                    0
                };
            // SAFETY: both NUL-terminated buffers live for this call and the
            // parent handles prevent reparse-point substitution.
            if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
                return Err(Error::last_os_error());
            }
            Ok(())
        }
        pub fn list(&self, mut visit: impl FnMut(String, bool) -> Result<()>) -> Result<()> {
            for entry in std::fs::read_dir(&self.path)? {
                let entry = entry?;
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let meta = entry.metadata()?;
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    continue;
                }
                if meta.is_dir() || (meta.is_file() && self.input(&name).is_ok()) {
                    visit(name, meta.is_dir())?;
                }
            }
            Ok(())
        }
    }
}
