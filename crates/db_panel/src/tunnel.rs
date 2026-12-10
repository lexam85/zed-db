//! SSH port forwarding through the system `ssh` client, so `~/.ssh/config`,
//! keys and the agent work exactly as in a terminal.

use anyhow::{Result, anyhow, bail};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};

pub struct Tunnel {
    /// Killed on drop (`kill_on_drop`), which closes the tunnel.
    _child: Child,
    pub local_port: u16,
}

impl Tunnel {
    pub async fn open(ssh: &str, remote_host: &str, remote_port: u16) -> Result<Self> {
        let local_port = free_port()?;
        let mut args: Vec<String> = vec![
            "-N".into(),
            "-T".into(),
            "-o".into(),
            "ExitOnForwardFailure=yes".into(),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ConnectTimeout=15".into(),
            "-o".into(),
            "ServerAliveInterval=30".into(),
            "-L".into(),
            format!("127.0.0.1:{local_port}:{remote_host}:{remote_port}"),
        ];
        args.extend(ssh.split_whitespace().map(str::to_string));
        let mut child = Command::new("ssh")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| anyhow!("failed to start ssh: {error}"))?;

        for _ in 0..100 {
            if let Some(status) = child.try_wait()? {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    pipe.read_to_string(&mut stderr).await.ok();
                }
                bail!(
                    "ssh {ssh} exited ({status}): {}",
                    stderr.trim().lines().last().unwrap_or("no output")
                );
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", local_port))
                .await
                .is_ok()
            {
                return Ok(Self { _child: child, local_port });
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        child.kill().await.ok();
        bail!("ssh {ssh}: tunnel not ready after 15 s")
    }
}

fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}
