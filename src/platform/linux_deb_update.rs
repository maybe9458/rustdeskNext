use hbb_common::{anyhow::anyhow, bail, libc, log, rand, ResultType};
use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
};

const STAGING_DIR_ATTEMPTS: usize = 16;
const DEB_INSTALL_SCRIPT: &str = "\
#!/bin/sh
set -eu
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export DEBIAN_FRONTEND=noninteractive
DEB_PATH=\"$1\"
if ! dpkg -i \"$DEB_PATH\"; then
    apt-get -o DPkg::Lock::Timeout=30 install -f -y --no-remove
    dpkg -i \"$DEB_PATH\"
fi
";

pub fn is_deb_installed() -> bool {
    static IS_DEB: OnceLock<bool> = OnceLock::new();
    *IS_DEB.get_or_init(detect_deb_installed)
}

fn detect_deb_installed() -> bool {
    if !crate::platform::linux::is_installed()
        || std::env::var_os("APPIMAGE").is_some()
        || Path::new("/.flatpak-info").exists()
    {
        return false;
    }
    if let Ok(exe) = std::env::current_exe() {
        if exe.to_string_lossy().starts_with("/nix/store") {
            return false;
        }
    }
    Command::new("dpkg-query")
        .args(["-W", "-f=${Status}", "rustdesk"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("install ok installed")
        })
        .unwrap_or(false)
}

struct DebStagingDir(PathBuf);

impl Drop for DebStagingDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            if err.kind() != io::ErrorKind::NotFound {
                log::warn!(
                    "Failed to remove Linux update staging directory {}: {}",
                    self.0.display(),
                    err
                );
            }
        }
    }
}

fn create_private_staging_dir(base_dir: &Path) -> ResultType<DebStagingDir> {
    for _ in 0..STAGING_DIR_ATTEMPTS {
        let dir = base_dir.join(format!(
            "rustdesk-deb-update-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(DebStagingDir(dir)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    }
    bail!("Failed to create private update staging directory")
}

fn open_source_deb(file: &str, expected_size: Option<u64>) -> ResultType<File> {
    let path_meta = std::fs::symlink_metadata(file)?;
    if path_meta.file_type().is_symlink() || !path_meta.is_file() {
        bail!("Update deb path is not a regular file: {}", file);
    }
    if expected_size.is_some_and(|size| size != path_meta.len()) {
        bail!("Deb size mismatch for {}", file);
    }
    let deb_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)?;
    let opened_meta = deb_file.metadata()?;
    if !opened_meta.is_file() || expected_size.is_some_and(|size| size != opened_meta.len()) {
        bail!("Deb changed while opening {}", file);
    }
    Ok(deb_file)
}

fn verify_deb_contents(
    deb_file: &mut File,
    expected_sha256: &str,
    file: &str,
) -> ResultType<()> {
    use crate::update_hash::{verify_sha256_reader, Sha256VerificationError};

    match verify_sha256_reader(deb_file, expected_sha256) {
        Ok(()) => Ok(()),
        Err(Sha256VerificationError::InvalidExpected) => {
            bail!("Expected deb SHA256 is malformed for {}", file)
        }
        Err(Sha256VerificationError::Mismatch { .. }) => {
            bail!("SHA256 mismatch for {}", file)
        }
        Err(Sha256VerificationError::Io(err)) => Err(err.into()),
    }
}

fn stage_verified_deb(
    base_dir: &Path,
    file: &str,
    expected_sha256: &str,
    expected_size: Option<u64>,
) -> ResultType<(DebStagingDir, PathBuf, PathBuf)> {
    let mut source = open_source_deb(file, expected_size)?;
    let staging_dir = create_private_staging_dir(base_dir)?;
    let deb_path = staging_dir.0.join("rustdesk-update.deb");
    let mut dst = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&deb_path)?;
    let copied = io::copy(&mut source, &mut dst)?;
    if expected_size.is_some_and(|size| size != copied) {
        bail!("Deb size mismatch for {}", file);
    }
    dst.flush()?;
    verify_deb_contents(&mut dst, expected_sha256, file)?;
    drop(dst);

    let script_path = staging_dir.0.join("install.sh");
    let mut script_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&script_path)?;
    script_file.write_all(DEB_INSTALL_SCRIPT.as_bytes())?;
    script_file.flush()?;
    drop(script_file);

    Ok((staging_dir, deb_path, script_path))
}

fn format_command_failure(prefix: &str, output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    if detail.is_empty() {
        format!("{prefix}: {}", output.status)
    } else {
        format!("{prefix}: {detail}")
    }
}

fn run_privileged_deb_install(script_path: &Path, deb_path: &Path) -> ResultType<()> {
    let Some(script_str) = script_path.to_str() else {
        bail!("Invalid UTF-8 path for install script");
    };
    let Some(deb_str) = deb_path.to_str() else {
        bail!("Invalid UTF-8 path for staged deb");
    };

    if unsafe { libc::geteuid() } == 0 {
        let output = Command::new("/bin/sh")
            .args([script_str, deb_str])
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            return Ok(());
        }
        bail!("{}", format_command_failure("Failed to install deb", &output));
    }

    match Command::new("pkexec")
        .args(["/bin/sh", script_str, deb_str])
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(output) if output.status.code() == Some(126) => {
            return Err(anyhow!("Authentication canceled"));
        }
        Ok(output) if output.status.code() == Some(127) => {
            log::warn!("pkexec unavailable or no auth agent; falling back to gtk_sudo");
        }
        Ok(output) => {
            bail!("{}", format_command_failure("Failed to install deb", &output));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            log::warn!("pkexec not found; falling back to gtk_sudo");
        }
        Err(err) => {
            log::warn!("pkexec failed to launch ({err}); falling back to gtk_sudo");
        }
    }

    crate::platform::gtk_sudo::run(vec!["/bin/sh", script_str, deb_str])
}

fn spawn_relaunch_after_exit(old_pid: u32) {
    let script = format!(
        "i=0; while kill -0 {old_pid} 2>/dev/null && [ $i -lt 50 ]; do sleep 0.2; i=$((i + 1)); done; \
         if [ -x /usr/bin/rustdesk ]; then exec /usr/bin/rustdesk >/dev/null 2>&1; \
         elif [ -x /usr/share/rustdesk/rustdesk ]; then exec /usr/share/rustdesk/rustdesk >/dev/null 2>&1; fi"
    );
    if let Err(err) = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        log::warn!("Failed to spawn post-update relaunch helper: {}", err);
    }
}

pub fn update_to_verified_deb(
    file: &str,
    expected_sha256: &str,
    expected_size: Option<u64>,
) -> ResultType<()> {
    let (staging_dir, deb_path, script_path) =
        stage_verified_deb(&std::env::temp_dir(), file, expected_sha256, expected_size)?;
    run_privileged_deb_install(&script_path, &deb_path)?;
    drop(staging_dir);
    crate::updater::remove_update_file(Path::new(file));
    spawn_relaunch_after_exit(std::process::id());
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_verified_deb_validates_hash_size_and_rejects_symlinks() {
        let root = std::env::temp_dir().join(format!(
            "rustdesk-deb-test-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&root).unwrap();

        let src = root.join("sample.deb");
        let payload = b"fake deb payload for sha256 test";
        std::fs::write(&src, payload).unwrap();
        let mut src_file = File::open(&src).unwrap();
        let sha = crate::update_hash::sha256_reader_hex(&mut src_file).unwrap();

        let (staging, staged_deb, staged_script) = stage_verified_deb(
            &root,
            src.to_str().unwrap(),
            &sha,
            Some(payload.len() as u64),
        )
        .unwrap();
        assert_eq!(std::fs::read(&staged_deb).unwrap(), payload);
        assert!(staged_script.is_file());
        let staging_path = staging.0.clone();
        drop(staging);
        assert!(!staging_path.exists());

        // Wrong hash must fail and clean up staging dir.
        let bad_sha = "0".repeat(64);
        assert!(stage_verified_deb(
            &root,
            src.to_str().unwrap(),
            &bad_sha,
            Some(payload.len() as u64),
        )
        .is_err());

        // Symlink source must be rejected.
        let link = root.join("link.deb");
        std::os::unix::fs::symlink(&src, &link).unwrap();
        assert!(stage_verified_deb(
            &root,
            link.to_str().unwrap(),
            &sha,
            Some(payload.len() as u64),
        )
        .is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
