use crate::bridge;
use anyhow::{ensure, Context, Result};
use reqwest::Client;
use semver::Version;
use sha2::{Digest, Sha256};
use std::fs::{self, File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const RELEASES: &str = "https://github.com/undevable/context-explorer/releases";

fn target() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-musl"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-musl"),
        _ => anyhow::bail!("No prebuilt release for this platform. Build from source instead."),
    }
}

async fn latest(client: &Client) -> Result<Version> {
    let response = client
        .head(format!("{RELEASES}/latest"))
        .send()
        .await?
        .error_for_status()?;
    let version = response
        .url()
        .as_str()
        .strip_prefix(&format!("{RELEASES}/tag/v"))
        .context("Expected a GitHub release tag of the form vX.Y.Z")?;
    let version = Version::parse(version)?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "Expected a stable release tag"
    );
    Ok(version)
}

fn verify(bytes: &[u8], checksum: &str, archive: &str) -> Result<()> {
    let digest = format!("{:x}", Sha256::digest(bytes));
    ensure!(
        checksum.split_whitespace().eq([digest.as_str(), archive]),
        "Invalid SHA-256 checksum for {archive}. Do not install; retry after checking the release."
    );
    Ok(())
}

async fn stage(client: &Client, version: &Version, dir: &Path) -> Result<()> {
    let package = format!("cx-v{version}-{}", target()?);
    let archive = format!("{package}.tar.gz");
    let url = format!("{RELEASES}/download/v{version}/{archive}");
    let checksum = client
        .get(format!("{url}.sha256"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let bytes = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    verify(&bytes, &checksum, &archive)?;
    let path = dir.join(&archive);
    fs::write(&path, bytes)?;

    // Stream just the two named members, never extract paths or links from the archive.
    for bin in ["cxd", "cx"] {
        let dest = dir.join(bin);
        let status = Command::new("tar")
            .arg("-xOzf")
            .arg(&path)
            .arg(format!("{package}/{bin}"))
            .stdout(File::create_new(&dest)?)
            .status()
            .context("Install tar to unpack the release")?;
        ensure!(
            status.success(),
            "Could not unpack {bin}; check the release archive"
        );
        fs::set_permissions(&dest, Permissions::from_mode(0o755))?;
        let output = Command::new(&dest).arg("--version").output()?;
        ensure!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).trim() == format!("{bin} {version}"),
            "Unexpected {bin} version. Check the release before retrying."
        );
    }
    Ok(())
}

fn install(dir: &Path, staged: &Path) -> Result<()> {
    // Keep the old daemon available until both same-filesystem renames have succeeded.
    let daemon = dir.join("cxd");
    let backup = staged.join("previous-cxd");
    fs::hard_link(&daemon, &backup)?;
    fs::rename(staged.join("cxd"), &daemon)?;
    if let Err(err) = fs::rename(staged.join("cx"), dir.join("cx")) {
        fs::rename(backup, daemon)
            .context("Failed to roll back cxd. Reinstall the previous release.")?;
        return Err(err.into());
    }
    Ok(())
}

pub async fn run(check: bool, socket: &Path) -> Result<()> {
    let client = Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(90))
        .user_agent(concat!("cx/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let next = latest(&client).await.context(
        "Cannot check for updates. Check GitHub connectivity and retry `cx update --check`",
    )?;
    if next <= current {
        println!("cx {current} is up to date (latest stable: {next}).");
        return Ok(());
    }
    if check {
        println!("cx {current} -> {next} available. Run `cx update` to install.");
        return Ok(());
    }

    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .context("Cannot locate the cx install directory")?;
    let lock = File::open(dir)?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .context("Another update may be running. Retry later.")?;
    ensure!(
        exe == dir.join("cx")
            && dir
                .join("cxd")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file()),
        "Expected cx and cxd together. Use the original installer or package manager."
    );
    let staged = tempfile::Builder::new()
        .prefix(".cx-update-")
        .tempdir_in(dir)
        .context(
            "Install directory is not writable. Use the original installer or package manager.",
        )?;
    stage(&client, &next, staged.path())
        .await
        .context("Could not stage update. Check release assets and retry `cx update`")?;
    install(dir, staged.path())
        .context("Could not replace binaries. Check install directory permissions.")?;
    println!("Updated cx and cxd from {current} to {next}.");
    if socket.exists()
        && !matches!(
            tokio::time::timeout(
                Duration::from_secs(5),
                bridge::send_control_rpc(socket, "cx/shutdown")
            )
            .await,
            Ok(Ok(_))
        )
    {
        eprintln!(
            "Could not stop cxd. Check `cx status` and run `cx shutdown` before reconnecting."
        );
    }
    println!("Reconnect your MCP client to use the new binaries.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "downloads the public release for this platform"]
    async fn stage_published_binaries_in_isolation() {
        let client = Client::builder()
            .https_only(true)
            .timeout(Duration::from_secs(90))
            .user_agent("cx-integration-test")
            .build()
            .unwrap();
        let version = latest(&client).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        stage(&client, &version, dir.path()).await.unwrap();
    }

    #[test]
    fn checksum_must_match_content_and_asset_name() {
        let checksum = format!("{:x}  cx.tar.gz\n", Sha256::digest(b"release"));
        assert!(verify(b"release", &checksum, "cx.tar.gz").is_ok());
        assert!(verify(b"damaged", &checksum, "cx.tar.gz").is_err());
        assert!(verify(b"release", &checksum, "other.tar.gz").is_err());
        assert!(verify(b"release", "", "cx.tar.gz").is_err());
    }

    #[test]
    fn failed_bridge_install_restores_daemon() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let staged = tempfile::tempdir_in(dir).unwrap();
        for bin in ["cx", "cxd"] {
            fs::write(dir.join(bin), "old").unwrap();
        }
        fs::write(staged.path().join("cxd"), "new").unwrap();
        assert!(install(dir, staged.path()).is_err());
        for bin in ["cx", "cxd"] {
            assert_eq!(fs::read_to_string(dir.join(bin)).unwrap(), "old");
            fs::write(staged.path().join(bin), "new").unwrap();
        }
        install(dir, staged.path()).unwrap();
        for bin in ["cx", "cxd"] {
            assert_eq!(fs::read_to_string(dir.join(bin)).unwrap(), "new");
        }
    }
}
