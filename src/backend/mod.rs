#[cfg(tiny_shell_freerdp_backend)]
pub(crate) mod freerdp;
pub(crate) mod local;
pub(crate) mod proxy_access;
pub(crate) mod remote_desktop;
pub(crate) mod ssh;
#[cfg(target_os = "windows")]
pub(crate) mod windows_rdp;
