use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use host_windows::config::DEFAULT_IPC_ADDR;
use host_windows::display::Win32DisplayManager;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Parser)]
#[command(name = "host-cli", about = "CLI control client for host-daemon")]
struct Cli {
    /// Host daemon HTTP/IPC base URL (defaults to http://127.0.0.1:19850)
    #[arg(long)]
    ipc_url: Option<String>,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Query host-daemon status (or local display metrics if daemon is not running)
    Status,
    /// Create a one-time pairing code & rp-pair:// URI
    Pair {
        #[arg(long, default_value_t = 300.0)]
        ttl: f64,
    },
    /// List paired/trusted client devices
    Devices,
    /// Revoke a paired device by device_id (immediately kicks active session)
    Revoke { device_id: String },
    /// Update display resolution/FPS/privacy screen settings
    Display {
        #[arg(long)]
        width: Option<u16>,
        #[arg(long)]
        height: Option<u16>,
        #[arg(long)]
        fps: Option<u8>,
        #[arg(long)]
        privacy: Option<bool>,
        #[arg(long)]
        virtual_display: Option<bool>,
    },
    /// Detach/kill UI shell without interrupting active stream
    KillUi,
}

async fn http_call(
    base_url: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, Value)> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let host_port = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let mut stream = TcpStream::connect(host_port)
        .await
        .with_context(|| format!("failed to connect to {host_port}"))?;

    let body_bytes = match body {
        Some(v) => serde_json::to_vec(v)?,
        None => Vec::new(),
    };
    let req = if body.is_some() {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body_bytes.len()
        )
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n")
    };

    stream.write_all(req.as_bytes()).await?;
    if !body_bytes.is_empty() {
        stream.write_all(&body_bytes).await?;
    }
    stream.flush().await?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("malformed HTTP response")?
        + 4;
    let mut hdrs = [httparse::EMPTY_HEADER; 32];
    let mut resp = httparse::Response::new(&mut hdrs);
    resp.parse(&raw[..hdr_end])?;
    let code = resp.code.context("missing HTTP status code")?;
    let parsed: Value = serde_json::from_slice(&raw[hdr_end..])
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&raw[hdr_end..])}));
    Ok((code, parsed))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let explicit_url = cli.ipc_url.is_some();
    let base_url = cli
        .ipc_url
        .unwrap_or_else(|| format!("http://{DEFAULT_IPC_ADDR}"));

    match cli.cmd {
        Command::Status => match http_call(&base_url, "GET", "/host/state", None).await {
            Ok((200, state)) => {
                println!("{}", serde_json::to_string_pretty(&state)?);
                Ok(())
            }
            Ok((code, body)) => {
                anyhow::bail!("host-daemon returned HTTP {code}: {body}");
            }
            Err(err) if !explicit_url => {
                // T1-F23-05: when invoked without explicit --ipc-url and no daemon is running,
                // report local display status cleanly and exit 0.
                let (w, h, fps) = Win32DisplayManager::query_system_display();
                let out = json!({
                    "daemon_running": false,
                    "ipc_url": base_url,
                    "display_config": {
                        "target_width": w,
                        "target_height": h,
                        "fps": fps,
                        "privacy_screen": false,
                        "virtual_display": false,
                    }
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
                let _ = err;
                Ok(())
            }
            Err(err) => Err(err),
        },
        Command::Pair { ttl } => {
            let (code, body) =
                http_call(&base_url, "POST", "/host/pairing/create", Some(&json!({ "ttl_s": ttl })))
                    .await?;
            if code != 200 {
                anyhow::bail!("pair failed (HTTP {code}): {body}");
            }
            println!("{}", serde_json::to_string_pretty(&body)?);
            Ok(())
        }
        Command::Devices => {
            let (code, body) = http_call(&base_url, "GET", "/host/devices", None).await?;
            if code != 200 {
                anyhow::bail!("devices failed (HTTP {code}): {body}");
            }
            println!("{}", serde_json::to_string_pretty(&body)?);
            Ok(())
        }
        Command::Revoke { device_id } => {
            let (code, body) = http_call(
                &base_url,
                "POST",
                "/host/devices/revoke",
                Some(&json!({ "device_id": device_id })),
            )
            .await?;
            if code != 200 {
                anyhow::bail!("revoke failed (HTTP {code}): {body}");
            }
            println!("{}", serde_json::to_string_pretty(&body)?);
            Ok(())
        }
        Command::Display {
            width,
            height,
            fps,
            privacy,
            virtual_display,
        } => {
            let payload = json!({
                "target_width": width,
                "target_height": height,
                "fps": fps,
                "privacy_screen": privacy,
                "virtual_display": virtual_display,
            });
            let (code, body) =
                http_call(&base_url, "POST", "/host/display", Some(&payload)).await?;
            if code != 200 {
                anyhow::bail!("display update failed (HTTP {code}): {body}");
            }
            println!("{}", serde_json::to_string_pretty(&body)?);
            Ok(())
        }
        Command::KillUi => {
            let (code, body) =
                http_call(&base_url, "POST", "/host/ui/kill", Some(&json!({}))).await?;
            if code != 200 {
                anyhow::bail!("kill-ui failed (HTTP {code}): {body}");
            }
            println!("{}", serde_json::to_string_pretty(&body)?);
            Ok(())
        }
    }
}
