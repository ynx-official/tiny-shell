use super::*;
use std::net::Ipv6Addr;
use tun::AbstractDevice;
use tun2proxy::{ArgDns, Args, CancellationToken};
use uuid::Uuid;

pub(super) async fn launch(
    protocol: Protocol,
    port: u16,
    peer: IpAddr,
    cancel: &CancellationToken,
) -> Result<Option<Control>> {
    ensure!(
        !peer.is_loopback(),
        "{}",
        rust_i18n::t!("proxy_tun_local_peer")
    );
    #[cfg(all(windows, tiny_shell_bundled_wintun))]
    tokio::task::spawn_blocking(|| {
        let exe = std::env::current_exe()?;
        prepare_portable_driver(exe.parent().context("application directory")?)
    })
    .await??;
    super::privileged::launch(
        "--ssh-proxy-tun",
        [protocol.scheme().into(), port.to_string(), peer.to_string()],
        cancel,
    )
    .await
}

pub(crate) fn helper_main() -> i32 {
    let result = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|rt| rt.block_on(helper()));
    if result.is_ok() { 0 } else { 1 }
}

async fn helper() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    #[cfg(target_os = "macos")]
    if std::env::args().nth(1).as_deref() == Some("--ssh-proxy-system") {
        return super::macos_system_helper(&args).await;
    }
    let [control, token, scheme, port, peer] = args.as_slice() else {
        bail!("invalid TUN arguments")
    };
    let control: u16 = control.parse()?;
    let token: Uuid = token.parse()?;
    let port: u16 = port.parse()?;
    let peer: IpAddr = peer.parse()?;
    ensure!(
        matches!(scheme.as_str(), "http" | "socks5") && port != 0 && !peer.is_loopback(),
        "invalid TUN endpoint"
    );
    let mut socket = super::privileged::connect_owner(control, token).await?;
    let result = run_tun(&mut socket, scheme, port, peer).await;
    let line = match &result {
        Ok(()) => "DONE\n".to_owned(),
        Err(error) => format!("{}\n", format!("{error:#}").replace(['\r', '\n'], " ")),
    };
    let _ = socket.write_all(line.as_bytes()).await;
    result
}

async fn run_tun(owner: &mut TcpStream, scheme: &str, port: u16, peer: IpAddr) -> Result<()> {
    const MTU: u16 = 1500;
    let mut config = tun::Configuration::default();
    config
        .address((192, 0, 2, 1))
        .netmask((255, 255, 255, 252))
        .mtu(MTU)
        .up();
    #[cfg(target_os = "macos")]
    config.destination((192, 0, 2, 2));
    #[cfg(not(target_os = "macos"))]
    config.tun_name(format!("ts{}", &Uuid::new_v4().simple().to_string()[..12]));
    #[cfg(windows)]
    let _driver_guard = {
        let dir = std::env::current_exe()?
            .parent()
            .context("application directory")?
            .to_owned();
        let dll = dir.join("wintun.dll");
        // The release ships the upstream signed AMD64 driver beside this binary.
        let guard = verify_driver(&dll)?;
        config.platform_config(|c| {
            c.wintun_file(dll);
            c.wait_for_interfaces(true, true, Duration::from_secs(10));
        });
        guard
    };
    let device = tun::create_as_async(&config)?;
    #[cfg(target_os = "linux")]
    configure_linux_routes(u32::try_from(device.tun_index()?)?, peer).await?;
    #[cfg(not(target_os = "linux"))]
    configure_routes(&device.tun_name()?, peer).await?;
    let url = format!("{scheme}://127.0.0.1:{port}");
    let args = Args {
        proxy: tun2proxy::ProxyParameters::try_from(url.as_str()).map_err(|e| anyhow!("{e}"))?,
        dns: ArgDns::Virtual,
        ipv6_enabled: true,
        setup: false,
        tcp_mss: Some(MTU - 60),
        ..Args::default()
    };
    let cancel = CancellationToken::new();
    let engine = tun2proxy::run(device, MTU, args, cancel.clone());
    tokio::pin!(engine);
    owner.write_all(b"READY\n").await?;
    tokio::select! {
        result = &mut engine => {
            result.map_err(|e|anyhow!("{e}"))?;
            bail!("TUN engine exited");
        }
        _ = owner.read_u8() => {
            cancel.cancel();
            engine.await.map_err(|e|anyhow!("{e}"))?;
        }
    }
    Ok(())
}

// Only install routes belonging to the temporary adapter. The OS releases
// them with the device, including on setup failure or helper termination.
// Split around the actual SSH TCP peer, so its original route remains in use.
fn networks(peer: IpAddr) -> Vec<(IpAddr, u8)> {
    fn split(
        base: u128,
        bits: u32,
        width: u32,
        excluded: Option<u128>,
        out: &mut Vec<(IpAddr, u8)>,
    ) {
        let rem = width - bits;
        if excluded.is_some_and(|addr| addr >> rem == base >> rem) {
            if rem != 0 {
                split(base, bits + 1, width, excluded, out);
                split(base | (1u128 << (rem - 1)), bits + 1, width, excluded, out);
            }
        } else {
            let ip = if width == 32 {
                IpAddr::V4(Ipv4Addr::from(base as u32))
            } else {
                IpAddr::V6(Ipv6Addr::from(base))
            };
            out.push((ip, bits as u8));
        }
    }
    let mut ranges = Vec::new();
    let (v4, v6) = match peer {
        IpAddr::V4(addr) => (Some(u128::from(u32::from(addr))), None),
        IpAddr::V6(addr) => (None, Some(u128::from(addr))),
    };
    // Preserve the IPv4 loopback network by construction. Exclude multicast
    // and reserved addresses; IPv6 covers global unicast and unique local.
    for (first, bits) in [
        (1, 8),
        (2, 7),
        (4, 6),
        (8, 5),
        (16, 4),
        (32, 3),
        (64, 3),
        (96, 4),
        (112, 5),
        (120, 6),
        (124, 7),
        (126, 8),
        (128, 2),
        (192, 3),
    ] {
        split((first as u128) << 24, bits, 32, v4, &mut ranges);
    }
    split(0x2000u128 << 112, 3, 128, v6, &mut ranges);
    split(0xfc00u128 << 112, 7, 128, v6, &mut ranges);
    ranges
}

#[cfg(target_os = "linux")]
async fn configure_linux_routes(index: u32, peer: IpAddr) -> Result<()> {
    use rtnetlink::{RouteMessageBuilder, new_connection};
    let (connection, handle, _) = new_connection()?;
    tokio::spawn(connection);
    handle
        .address()
        .add(index, "fd00:7469:6e79::1".parse()?, 128)
        .execute()
        .await?;
    for (addr, prefix) in networks(peer) {
        let route = RouteMessageBuilder::<IpAddr>::new()
            .destination_prefix(addr, prefix)?
            .output_interface(index)
            .build();
        handle.route().add(route).execute().await?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn configure_routes(name: &str, peer: IpAddr) -> Result<()> {
    let prefixes = networks(peer)
        .into_iter()
        .map(|(addr, bits)| format!("{addr}/{bits}"))
        .collect::<Vec<_>>()
        .join(" ");
    #[cfg(windows)]
    let mut cmd = powershell(
        r#"$ErrorActionPreference='Stop'; $env:PSModulePath = Join-Path $PSHOME 'Modules'; $nic=Get-NetAdapter -Name $env:TINYSHELL_IF; New-NetIPAddress -InterfaceIndex $nic.ifIndex -IPAddress 'fd00:7469:6e79::1' -PrefixLength 128 -PolicyStore ActiveStore | Out-Null; foreach($prefix in $env:TINYSHELL_ROUTES.Split(' ')){ New-NetRoute -DestinationPrefix $prefix -InterfaceIndex $nic.ifIndex -RouteMetric 5 -PolicyStore ActiveStore | Out-Null }"#,
    )?;
    #[cfg(unix)]
    let mut cmd = {
        let mut c = Command::new("/bin/sh");
        c.env_clear().env("PATH", "/usr/sbin:/sbin:/usr/bin:/bin");
        c.args(["-ec",r#"/sbin/ifconfig "$TINYSHELL_IF" inet6 fd00:7469:6e79::1 prefixlen 128 alias
for prefix in $TINYSHELL_ROUTES; do case "$prefix" in *:*) af=-inet6;; *) af=-inet;; esac; /sbin/route -n add "$af" -net "$prefix" -interface "$TINYSHELL_IF"; done"#]);
        c
    };
    let res = cmd
        .env("TINYSHELL_IF", name)
        .env("TINYSHELL_ROUTES", prefixes)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let res = timeout(Duration::from_secs(60), res).await??;
    ensure!(
        res.status.success(),
        "TUN routes: {}",
        String::from_utf8_lossy(&res.stderr).trim()
    );
    Ok(())
}

#[cfg(windows)]
fn verify_driver(path: &std::path::Path) -> Result<std::fs::File> {
    use sha2::{Digest, Sha256};
    use std::{io::Read, os::windows::fs::OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .context("wintun.dll")?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let hash = hex::encode(Sha256::digest(bytes));
    ensure!(
        hash == "e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce",
        "unexpected Wintun driver"
    );
    Ok(file)
}

#[cfg(all(windows, tiny_shell_bundled_wintun))]
fn prepare_portable_driver(directory: &std::path::Path) -> Result<()> {
    use std::io::Write;

    // Older portable updaters only replace tiny-shell.exe. Restore companion
    // files as the current user, never in the elevated network helper. Publish
    // complete files atomically and do not replace anything already present.
    let dll = directory.join("wintun.dll");
    if !dll.try_exists()? {
        const DLL: &[u8] = include_bytes!(concat!(env!("TINY_SHELL_WINTUN_DIR"), "/wintun.dll"));
        const LICENSE: &[u8] = include_bytes!(concat!(
            env!("TINY_SHELL_WINTUN_DIR"),
            "/wintun-license.txt"
        ));
        for (name, bytes) in [("wintun-license.txt", LICENSE), ("wintun.dll", DLL)] {
            let path = directory.join(name);
            if path.try_exists()? {
                continue;
            }
            let mut file = tempfile::NamedTempFile::new_in(directory)?;
            file.write_all(bytes)?;
            file.as_file().sync_all()?;
            if let Err(error) = file.persist_noclobber(path)
                && error.error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(error.error).context(name);
            }
        }
    }
    verify_driver(&dll).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(windows, tiny_shell_bundled_wintun))]
    #[test]
    fn windows_portable_exe_only_upgrade_recovers_the_verified_driver() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path();
        std::fs::write(directory.join("tiny-shell.exe"), b"updated executable")?;
        prepare_portable_driver(directory)?;
        let dll = directory.join("wintun.dll");
        let _guard = verify_driver(&dll)?;
        let license = std::fs::read(directory.join("wintun-license.txt"))?;
        assert_eq!(
            license,
            include_bytes!(concat!(
                env!("TINY_SHELL_WINTUN_DIR"),
                "/wintun-license.txt"
            ))
        );
        prepare_portable_driver(directory)?;
        Ok(())
    }

    #[cfg(all(windows, tiny_shell_bundled_wintun))]
    #[test]
    fn windows_portable_does_not_overwrite_an_unrecognized_driver() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dll = temp.path().join("wintun.dll");
        std::fs::write(&dll, b"unexpected")?;
        assert!(prepare_portable_driver(temp.path()).is_err());
        assert_eq!(std::fs::read(&dll)?, b"unexpected");
        Ok(())
    }

    #[test]
    fn tunnel_routes_exclude_transport_and_localhost() {
        for peer in ["203.0.113.12", "2001:db8::42"] {
            let peer: IpAddr = peer.parse().unwrap();
            let ranges = networks(peer)
                .into_iter()
                .map(|(addr, bits)| cidr::IpCidr::new(addr, bits).unwrap())
                .collect::<Vec<_>>();
            for skip in [
                peer,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ] {
                assert!(!ranges.iter().any(|cidr| cidr.contains(&skip)));
            }
            assert!(
                ranges
                    .iter()
                    .any(|cidr| cidr.contains(&"203.0.113.13".parse().unwrap()))
            );
        }
    }
}
