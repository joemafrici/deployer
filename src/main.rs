use anyhow::{bail, Context, Result};
use clap::Parser;
use ssh2::Session;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

/// Deploy a binary to a remote Linux server and manage it as a systemd service
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    /// Path to the binary to deploy
    #[arg(short, long)]
    binary_path: PathBuf,

    /// Name of the app (used for service name and binary name on remote)
    #[arg(short, long)]
    app_name: String,

    /// Username on the remote server
    #[arg(short = 'u', long)]
    remote_username: String,

    /// Remote server hostname or IP
    #[arg(short = 'H', long)]
    host: String,

    /// Remote server SSH port
    #[arg(short, long, default_value_t = 22)]
    port: u16,

    /// Optional path to assets directory (HTML, JS, etc.) to deploy to /opt/<app_name>/
    #[arg(short = 'A', long)]
    assets_path: Option<PathBuf>,

    /// Do not register the app with the Lighthouse dashboard. By default the
    /// service is added to lighthouse.target (WantedBy), so it appears on the
    /// dashboard automatically; pass this to opt out.
    #[arg(long)]
    no_monitor: bool,
}

/// systemd target the Lighthouse dashboard discovers its services from.
const LIGHTHOUSE_TARGET: &str = "lighthouse.target";

fn run_ssh_command(session: &Session, cmd: &str) -> Result<(String, i32)> {
    let mut channel = session.channel_session().context("Failed to open SSH channel")?;
    channel.exec(cmd).context("Failed to execute SSH command")?;

    let mut stdout = String::new();
    channel
        .read_to_string(&mut stdout)
        .context("Failed to read command stdout")?;

    let mut stderr_str = String::new();
    channel
        .stderr()
        .read_to_string(&mut stderr_str)
        .context("Failed to read command stderr")?;

    channel.wait_close().context("Failed to close SSH channel")?;
    let exit_code = channel.exit_status().context("Failed to get exit status")?;

    if !stderr_str.is_empty() {
        eprint!("{}", stderr_str);
    }

    Ok((stdout, exit_code))
}

fn upload_file(session: &Session, local_path: &Path, remote_path: &str) -> Result<u64> {
    let metadata = fs::metadata(local_path)
        .with_context(|| format!("Failed to read metadata for {}", local_path.display()))?;
    let file_size = metadata.len();

    let mut local_file =
        File::open(local_path).with_context(|| format!("Failed to open {}", local_path.display()))?;

    let mut remote_file = session
        .scp_send(Path::new(remote_path), 0o644, file_size, None)
        .with_context(|| format!("Failed to initiate SCP for {}", remote_path))?;

    let mut buf = [0u8; 16384];
    let mut total_sent: u64 = 0;
    loop {
        let n = local_file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        remote_file.write_all(&buf[..n])?;
        total_sent += n as u64;
    }

    remote_file.send_eof()?;
    remote_file.wait_eof()?;
    remote_file.close()?;
    remote_file.wait_close()?;

    Ok(total_sent)
}

fn upload_directory(
    session: &Session,
    local_dir: &Path,
    remote_dir: &str,
    app_name: &str,
) -> Result<u64> {
    let tmp_base = format!("/tmp/{}-assets", app_name);

    // Create temp directory structure on remote
    run_ssh_command(session, &format!("rm -rf {}", tmp_base))?;
    run_ssh_command(session, &format!("mkdir -p {}", tmp_base))?;

    let mut total_bytes: u64 = 0;

    // Walk local directory and upload files
    fn walk_and_upload(
        session: &Session,
        local_base: &Path,
        local_current: &Path,
        remote_base: &str,
        total: &mut u64,
    ) -> Result<()> {
        for entry in fs::read_dir(local_current)
            .with_context(|| format!("Failed to read directory {}", local_current.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(local_base)
                .expect("path should be under local_base");
            let remote_path = format!("{}/{}", remote_base, relative.display());

            if path.is_dir() {
                run_ssh_command(session, &format!("mkdir -p {}", remote_path))?;
                walk_and_upload(session, local_base, &path, remote_base, total)?;
            } else if path.is_file() {
                let bytes = upload_file(session, &path, &remote_path)?;
                *total += bytes;
                println!("  Uploaded {} ({} bytes)", relative.display(), bytes);
            }
        }
        Ok(())
    }

    walk_and_upload(session, local_dir, local_dir, &tmp_base, &mut total_bytes)?;

    // Move from temp to final location
    run_ssh_command(session, &format!("sudo rm -rf {}", remote_dir))?;
    run_ssh_command(session, &format!("sudo mv {} {}", tmp_base, remote_dir))?;

    Ok(total_bytes)
}

fn main() -> Result<()> {
    let args = Args::parse();

    let metadata =
        fs::metadata(&args.binary_path).context("Binary file not found at the given path")?;
    if !metadata.is_file() {
        bail!("{} is not a file", args.binary_path.display());
    }
    let file_size = metadata.len();

    println!(
        "Deploying {} ({} bytes) as '{}'",
        args.binary_path.display(),
        file_size,
        args.app_name
    );

    println!("Connecting to {}:{}...", args.host, args.port);
    let tcp = TcpStream::connect((&*args.host, args.port))
        .context(format!("Failed to connect to {}:{}", args.host, args.port))?;
    let mut session = Session::new().context("Failed to create SSH session")?;
    session.set_tcp_stream(tcp);
    session.handshake().context("SSH handshake failed")?;
    session
        .userauth_agent(&args.remote_username)
        .context("SSH agent authentication failed")?;

    println!("Connected as {}", args.remote_username);

    println!("Checking for existing service...");
    let (status, _) = run_ssh_command(&session, &format!("systemctl is-active {}", args.app_name))?;
    let status = status.trim();
    if status == "active" {
        println!("Stopping existing {} service...", args.app_name);
        let (_, code) = run_ssh_command(
            &session,
            &format!("sudo systemctl stop {}", args.app_name),
        )?;
        if code != 0 {
            bail!("Failed to stop existing service");
        }
        println!("Stopped.");
    } else {
        println!("No active service found (status: {}).", status);
    }

    println!("Uploading binary...");
    let remote_tmp_path = format!("/tmp/{}", args.app_name);
    let mut local_file =
        File::open(&args.binary_path).context("Failed to open local binary for reading")?;
    let mut remote_file = session
        .scp_send(
            std::path::Path::new(&remote_tmp_path),
            0o755,
            file_size,
            None,
        )
        .context("Failed to initiate SCP transfer")?;

    let mut buf = [0u8; 16384];
    let mut total_sent: u64 = 0;
    loop {
        let n = local_file
            .read(&mut buf)
            .context("Failed to read local binary")?;
        if n == 0 {
            break;
        }
        remote_file
            .write_all(&buf[..n])
            .context("Failed to write to remote file")?;
        total_sent += n as u64;
    }

    remote_file.send_eof()?;
    remote_file.wait_eof()?;
    remote_file.close()?;
    remote_file.wait_close()?;

    println!("Uploaded {} bytes.", total_sent);

    println!("Installing binary to /usr/local/bin/{}...", args.app_name);
    let (_, code) = run_ssh_command(
        &session,
        &format!(
            "sudo mv {} /usr/local/bin/{} && sudo chmod 755 /usr/local/bin/{}",
            remote_tmp_path, args.app_name, args.app_name
        ),
    )?;
    if code != 0 {
        bail!("Failed to install binary to /usr/local/bin");
    }

    // Upload assets if provided
    let assets_base = format!("/opt/{}", args.app_name);
    if let Some(assets_path) = &args.assets_path {
        if !assets_path.is_dir() {
            bail!("{} is not a directory", assets_path.display());
        }
        let dir_name = assets_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "assets".to_string());
        let assets_dir = format!("{}/{}", assets_base, dir_name);
        println!("Uploading assets to {}...", assets_dir);
        let bytes = upload_directory(&session, assets_path, &assets_dir, &args.app_name)?;
        println!("Uploaded {} total bytes of assets.", bytes);

        // Set ownership so the service user can read them
        let (_, code) = run_ssh_command(
            &session,
            &format!("sudo chown -R {}:{} {}", args.remote_username, args.remote_username, assets_base),
        )?;
        if code != 0 {
            bail!("Failed to set ownership on assets directory");
        }
    }

    println!("Writing systemd service file...");
    let working_dir_line = if args.assets_path.is_some() {
        format!("WorkingDirectory={}\n", assets_base)
    } else {
        String::new()
    };
    // Default: also wanted by lighthouse.target, so `systemctl enable` registers
    // the app with the Lighthouse dashboard. `--no-monitor` skips that.
    let wanted_by = if args.no_monitor {
        "multi-user.target".to_string()
    } else {
        format!("multi-user.target {}", LIGHTHOUSE_TARGET)
    };
    let unit_contents = format!(
        "[Unit]\n\
         Description={app_name}\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         User={user}\n\
         {working_dir}\
         ExecStart=/usr/local/bin/{app_name}\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy={wanted_by}\n",
        app_name = args.app_name,
        user = args.remote_username,
        working_dir = working_dir_line,
        wanted_by = wanted_by,
    );

    let unit_path = format!("/etc/systemd/system/{}.service", args.app_name);
    let (_, code) = run_ssh_command(
        &session,
        &format!(
            "echo '{}' | sudo tee {} > /dev/null",
            unit_contents, unit_path
        ),
    )?;
    if code != 0 {
        bail!("Failed to write systemd unit file");
    }

    println!("Starting service...");
    let (_, code) = run_ssh_command(
        &session,
        &format!(
            "sudo systemctl daemon-reload && sudo systemctl enable {} && sudo systemctl start {}",
            args.app_name, args.app_name
        ),
    )?;
    if code != 0 {
        bail!("Failed to start service");
    }

    let (status, _) = run_ssh_command(&session, &format!("systemctl is-active {}", args.app_name))?;
    let status = status.trim();
    if status == "active" {
        println!("Service '{}' is running!", args.app_name);
    } else {
        println!(
            "Warning: service '{}' status is '{}' — check logs with: journalctl -u {}",
            args.app_name, status, args.app_name
        );
    }

    println!("Deployment complete.");
    Ok(())
}
