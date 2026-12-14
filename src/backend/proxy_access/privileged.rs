use super::*;
use tun2proxy::CancellationToken;
use uuid::Uuid;

pub(super) async fn launch(
    flag: &str,
    params: impl IntoIterator<Item = String>,
    cancel: &CancellationToken,
) -> Result<Option<Control>> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let token = Uuid::new_v4();
    let mut args = vec![
        flag.to_owned(),
        listener.local_addr()?.port().to_string(),
        token.to_string(),
    ];
    args.extend(params);
    let mut cmd = elevated_command(&std::env::current_exe()?, &args)?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let accept = async {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut nonce = [0u8; 16];
            if matches!(
                timeout(Duration::from_secs(2), socket.read_exact(&mut nonce)).await,
                Ok(Ok(_))
            ) && nonce == *token.as_bytes()
            {
                return Ok::<_, anyhow::Error>(socket);
            }
        }
    };
    let mut socket = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        result = timeout(Duration::from_secs(90), accept) => {
            result.context(rust_i18n::t!("proxy_setup_timeout").to_string())??
        }
        status = child.wait() => bail!("{} ({})", rust_i18n::t!("proxy_permission_denied"), status?),
    };
    socket.write_all(b"G").await?;
    let (reader, writer) = socket.into_split();
    Ok(Some(Control {
        input: Box::new(writer),
        output: BufReader::new(Box::new(reader)),
        child,
    }))
}

fn elevated_command(exe: &std::path::Path, args: &[String]) -> Result<Command> {
    #[cfg(windows)]
    {
        let mut cmd = powershell(
            "$ErrorActionPreference='Stop'; $p=Start-Process -Verb RunAs -FilePath $env:TINYSHELL_EXE -ArgumentList $env:TINYSHELL_ARGS -WorkingDirectory (Get-Location).Path -WindowStyle Hidden -Wait -PassThru; exit $p.ExitCode",
        )?;
        cmd.env("TINYSHELL_EXE", exe)
            .env("TINYSHELL_ARGS", args.join(" "));
        Ok(cmd)
    }
    #[cfg(target_os = "linux")]
    {
        let mut cmd = if rustix::process::geteuid().is_root() {
            Command::new(exe)
        } else {
            let mut cmd = Command::new("/usr/bin/pkexec");
            cmd.arg(exe);
            cmd
        };
        cmd.args(args);
        Ok(cmd)
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/osascript");
        cmd.args([
            "-e",
            "on run argv",
            "-e",
            "set cmd to quoted form of (item 1 of argv)",
            "-e",
            "repeat with arg in rest of argv",
            "-e",
            "set cmd to cmd & \" \" & quoted form of (contents of arg)",
            "-e",
            "end repeat",
            "-e",
            "do shell script cmd with administrator privileges",
            "-e",
            "end run",
        ])
        .arg(exe)
        .args(args);
        Ok(cmd)
    }
}

pub(super) async fn connect_owner(control: u16, token: Uuid) -> Result<TcpStream> {
    let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, control)).await?;
    socket.write_all(token.as_bytes()).await?;
    ensure!(
        timeout(Duration::from_secs(5), socket.read_u8()).await?? == b'G',
        "owner disconnected"
    );
    Ok(socket)
}
