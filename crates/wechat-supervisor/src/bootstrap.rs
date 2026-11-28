use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::config::BootstrapConfig;
use crate::manifest::{
    debian_arch_from_rust, load_manifest, resolve_package, verify_digest, ResolvedPackage,
};

const INSTALLED_MARKER: &str = "installed.sha256";
const INSTALLED_VERSION_MARKER: &str = "installed.version";
const MACHINE_ID_FILE: &str = "machine-id";
const MAX_DEB_BYTES: u64 = 1024 * 1024 * 1024;

struct PinnedDir {
    fd: RawFd,
}

impl PinnedDir {
    fn open(path: &Path) -> Result<Self> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .with_context(|| format!("invalid directory path {}", path.display()))?;
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to open directory {}", path.display()));
        }
        Ok(Self { fd })
    }

    fn open_or_create_walk(path: &Path, leaf_mode: u32, require_root_owned: bool) -> Result<Self> {
        if !path.is_absolute() {
            bail!("directory path must be absolute: {}", path.display());
        }
        let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
        for comp in path.components() {
            match comp {
                Component::RootDir => {}
                Component::Normal(p) => parts.push(p),
                Component::CurDir => continue,
                Component::ParentDir | Component::Prefix(_) => {
                    bail!("invalid path component in directory: {}", path.display());
                }
            }
        }
        let root_c = CString::new("/")?;
        let root_fd = unsafe {
            libc::open(
                root_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if root_fd < 0 {
            return Err(std::io::Error::last_os_error()).context("failed to open /");
        }
        let mut cur = Self { fd: root_fd };
        if require_root_owned {
            cur.verify_root_owned_unwritable(Path::new("/"))?;
        }
        let last_idx = parts.len().saturating_sub(1);
        for (idx, part) in parts.iter().enumerate() {
            let c_part = CString::new(part.as_bytes())?;
            let mode = if idx == last_idx { leaf_mode } else { 0o755 };
            let rc = unsafe { libc::mkdirat(cur.fd, c_part.as_ptr(), mode) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(err).with_context(|| {
                        format!(
                            "failed to create component {} in {}",
                            part.to_string_lossy(),
                            path.display()
                        )
                    });
                }
            }
            let next_fd = unsafe {
                libc::openat(
                    cur.fd,
                    c_part.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_fd < 0 {
                return Err(std::io::Error::last_os_error()).with_context(|| {
                    format!(
                        "refusing symlink or non-directory component {} in {}",
                        part.to_string_lossy(),
                        path.display()
                    )
                });
            }
            cur = Self { fd: next_fd };
            if require_root_owned {
                cur.verify_root_owned_unwritable(path)?;
            }
        }
        Ok(cur)
    }

    fn open_regular_read(&self, name: &str) -> Result<File> {
        let c_name = CString::new(name)?;
        let fd = unsafe {
            libc::openat(
                self.fd,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to open {name}"));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        if !file.metadata()?.file_type().is_file() {
            bail!("{name} is not a regular file");
        }
        Ok(file)
    }

    fn create_exclusive_file(&self, name: &str, mode: u32) -> Result<File> {
        let c_name = CString::new(name)?;
        let fd = unsafe {
            libc::openat(
                self.fd,
                c_name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to create {name}"));
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn unlink(&self, name: &str) {
        if let Ok(c_name) = CString::new(name) {
            unsafe {
                libc::unlinkat(self.fd, c_name.as_ptr(), 0);
            }
        }
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        let c_from = CString::new(from)?;
        let c_to = CString::new(to)?;
        let rc = unsafe { libc::renameat(self.fd, c_from.as_ptr(), self.fd, c_to.as_ptr()) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to rename {from} to {to}"));
        }
        Ok(())
    }

    fn write_atomic_file(&self, name: &str, content: &[u8], mode: u32) -> Result<()> {
        let tmp_name = format!(".{name}.{}.tmp", std::process::id());
        self.unlink(&tmp_name);
        let mut out = self.create_exclusive_file(&tmp_name, mode)?;
        out.write_all(content)?;
        out.flush()?;
        out.set_permissions(fs::Permissions::from_mode(mode))?;
        drop(out);
        self.rename(&tmp_name, name)
    }

    fn ensure_regular_mode(&self, name: &str, mode: u32) {
        if let Ok(file) = self.open_regular_read(name) {
            let _ = file.set_permissions(fs::Permissions::from_mode(mode));
        }
    }

    fn read_regular_string(&self, name: &str, limit: u64) -> Option<String> {
        let file = self.open_regular_read(name).ok()?;
        let mut out = String::new();
        file.take(limit).read_to_string(&mut out).ok()?;
        Some(out)
    }

    fn verify_root_owned_unwritable(&self, label: &Path) -> Result<()> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(self.fd, &mut st) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to stat {}", label.display()));
        }
        if st.st_uid != 0 || (st.st_mode & 0o022) != 0 {
            bail!(
                "refusing untrusted state directory {} (uid={}, mode={:o})",
                label.display(),
                st.st_uid,
                st.st_mode & 0o7777
            );
        }
        Ok(())
    }

    fn list_names(&self) -> Vec<String> {
        let dup_fd = unsafe { libc::fcntl(self.fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return Vec::new();
        }
        let dir = unsafe { libc::fdopendir(dup_fd) };
        if dir.is_null() {
            unsafe {
                libc::close(dup_fd);
            }
            return Vec::new();
        }
        let mut names = Vec::new();
        loop {
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                break;
            }
            let cstr = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
            if let Ok(name) = cstr.to_str() {
                if name != "." && name != ".." {
                    names.push(name.to_string());
                }
            }
        }
        unsafe {
            libc::closedir(dir);
        }
        names
    }
}

impl Drop for PinnedDir {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

pub fn run_bootstrap(cfg: &BootstrapConfig) -> Result<()> {
    let manifest = load_manifest(&cfg.manifest_path)?;
    let deb_arch = debian_arch_from_rust(std::env::consts::ARCH)?;
    let pkg = resolve_package(
        &manifest,
        deb_arch,
        cfg.url_override.as_deref(),
        cfg.sha256_override.as_deref(),
        cfg.allow_unverified_latest,
    )?;

    let is_root = unsafe { libc::geteuid() } == 0;
    let cache_dir = PinnedDir::open_or_create_walk(&cfg.cache_dir, 0o700, false)?;
    if is_root {
        cache_dir.verify_root_owned_unwritable(&cfg.cache_dir)?;
    }
    let state_dir = PinnedDir::open_or_create_walk(&cfg.state_dir, 0o755, is_root)?;

    if let Err(err) = ensure_persistent_machine_id_in_dir(
        &cache_dir,
        MACHINE_ID_FILE,
        &[
            Path::new("/etc/machine-id"),
            Path::new("/var/lib/dbus/machine-id"),
        ],
    ) {
        eprintln!("[wechat-bootstrap] Warning: could not sync persistent machine-id: {err}");
    }

    if let Some(expected) = pkg.expected_sha256.as_deref() {
        if is_already_installed(&state_dir, expected) {
            eprintln!(
                "[wechat-bootstrap] WeChat {} ({}) already installed (sha256 {}...)",
                pkg.version,
                pkg.arch,
                &expected[..12]
            );
            state_dir.ensure_regular_mode(INSTALLED_VERSION_MARKER, 0o644);
            sync_runtime_icons();
            return Ok(());
        }
    }

    let (staged_deb, actual_sha256) = ensure_and_stage_deb(&cache_dir, &cfg.state_dir, &pkg)?;
    let install_res = install_deb(&staged_deb);
    let installed_version = if install_res.is_ok() {
        query_dpkg_version(&staged_deb).unwrap_or_else(|| pkg.version.clone())
    } else {
        pkg.version.clone()
    };
    let _ = fs::remove_file(&staged_deb);
    install_res?;

    state_dir.write_atomic_file(
        INSTALLED_MARKER,
        format!("{actual_sha256}\n").as_bytes(),
        0o644,
    )?;
    state_dir.write_atomic_file(
        INSTALLED_VERSION_MARKER,
        format!("{installed_version}\n").as_bytes(),
        0o644,
    )?;
    sync_runtime_icons();

    eprintln!(
        "[wechat-bootstrap] Installed WeChat {} ({}, sha256 {}...)",
        installed_version,
        pkg.arch,
        &actual_sha256[..12]
    );
    Ok(())
}

#[cfg(test)]
pub fn ensure_persistent_machine_id(persisted_path: &Path, targets: &[&Path]) -> Result<String> {
    let parent = persisted_path
        .parent()
        .context("persisted machine-id path must have a parent directory")?;
    let name = persisted_path
        .file_name()
        .and_then(|n| n.to_str())
        .context("persisted machine-id path must have a valid filename")?;
    fs::create_dir_all(parent)?;
    let dir = PinnedDir::open(parent)?;
    ensure_persistent_machine_id_in_dir(&dir, name, targets)
}

fn ensure_persistent_machine_id_in_dir(
    dir: &PinnedDir,
    name: &str,
    targets: &[&Path],
) -> Result<String> {
    let machine_id = match read_valid_machine_id_from_dir(dir, name) {
        Some(existing) => existing,
        None => {
            let candidate = targets
                .iter()
                .find_map(|p| read_valid_machine_id(p))
                .unwrap_or(generate_machine_id()?);
            let tmp_name = format!(".{name}.{}.tmp", std::process::id());
            dir.unlink(&tmp_name);
            let mut out = dir.create_exclusive_file(&tmp_name, 0o600)?;
            out.write_all(format!("{candidate}\n").as_bytes())?;
            out.flush()?;
            drop(out);
            dir.rename(&tmp_name, name)?;
            candidate
        }
    };

    let content = format!("{machine_id}\n");
    for target in targets {
        if read_valid_machine_id(target).as_deref() == Some(machine_id.as_str()) {
            continue;
        }
        let Some(parent) = target.parent() else {
            continue;
        };
        let Some(target_name) = target.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !parent.exists() {
            if let Err(err) = fs::create_dir_all(parent) {
                eprintln!(
                    "[wechat-bootstrap] Warning: failed to create {}: {err}",
                    parent.display()
                );
                continue;
            }
        }
        match PinnedDir::open(parent)
            .and_then(|d| d.write_atomic_file(target_name, content.as_bytes(), 0o644))
        {
            Ok(()) => {}
            Err(err) => {
                eprintln!(
                    "[wechat-bootstrap] Warning: failed to sync machine-id to {}: {err}",
                    target.display()
                );
            }
        }
    }

    Ok(machine_id)
}

fn read_valid_machine_id_from_dir(dir: &PinnedDir, name: &str) -> Option<String> {
    let file = dir.open_regular_read(name).ok()?;
    parse_machine_id_from_file(file)
}

fn read_valid_machine_id(path: &Path) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    parse_machine_id_from_file(file)
}

fn parse_machine_id_from_file(file: File) -> Option<String> {
    let mut raw = String::new();
    file.take(64).read_to_string(&mut raw).ok()?;
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed)
    } else {
        None
    }
}

fn generate_machine_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    let mut urandom = File::open("/dev/urandom").context("failed to open /dev/urandom")?;
    urandom
        .read_exact(&mut bytes)
        .context("failed to read random bytes for machine-id")?;
    Ok(hex::encode(bytes))
}

pub fn read_installed_version(state_dir: &Path) -> Option<String> {
    let dir = PinnedDir::open(state_dir).ok()?;
    dir.read_regular_string(INSTALLED_VERSION_MARKER, 128)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_already_installed(state_dir: &PinnedDir, expected_sha256: &str) -> bool {
    if !Path::new("/usr/bin/wechat").exists() {
        return false;
    }
    state_dir
        .read_regular_string(INSTALLED_MARKER, 128)
        .map(|s| s.trim().eq_ignore_ascii_case(expected_sha256))
        .unwrap_or(false)
}

fn ensure_and_stage_deb(
    cache_dir: &PinnedDir,
    state_dir: &Path,
    pkg: &ResolvedPackage,
) -> Result<(PathBuf, String)> {
    if let Some(expected) = pkg.expected_sha256.as_deref() {
        let cached_name = format!("wechat-{}-{}.deb", pkg.arch, &expected[..16]);
        if let Ok(mut cached_file) = cache_dir.open_regular_read(&cached_name) {
            match stage_reader_to_verified_deb(
                &mut cached_file,
                state_dir,
                Some(expected),
                unsafe { libc::geteuid() } == 0,
            ) {
                Ok((staged, actual)) => {
                    eprintln!("[wechat-bootstrap] Using verified cached package {cached_name}");
                    return Ok((staged, actual));
                }
                Err(err) => {
                    eprintln!(
                        "[wechat-bootstrap] Cached package {cached_name} unusable ({err}), re-downloading"
                    );
                    cache_dir.unlink(&cached_name);
                }
            }
        }
    }

    let tmp_name = format!(".wechat-{}-{}.part", pkg.arch, std::process::id());
    cache_dir.unlink(&tmp_name);
    let actual_sha256 = download_and_hash_in_dir(&pkg.url, cache_dir, &tmp_name)?;

    if let Some(expected) = pkg.expected_sha256.as_deref() {
        if let Err(err) = verify_digest(&actual_sha256, expected) {
            cache_dir.unlink(&tmp_name);
            return Err(err);
        }
    }

    let final_name = format!("wechat-{}-{}.deb", pkg.arch, &actual_sha256[..16]);
    cache_dir.rename(&tmp_name, &final_name)?;
    prune_old_cached_debs(cache_dir, &pkg.arch, &final_name);

    let mut verified_file = cache_dir.open_regular_read(&final_name)?;
    stage_reader_to_verified_deb(
        &mut verified_file,
        state_dir,
        Some(&actual_sha256),
        unsafe { libc::geteuid() } == 0,
    )
}

fn stage_reader_to_verified_deb(
    src: &mut File,
    state_dir: &Path,
    expected_sha256: Option<&str>,
    enforce_root_trust: bool,
) -> Result<(PathBuf, String)> {
    let staging_dir = state_dir.join("staging");
    let staging_pinned = PinnedDir::open_or_create_walk(&staging_dir, 0o700, enforce_root_trust)?;
    if unsafe { libc::fchmod(staging_pinned.fd, 0o700) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to chmod {}", staging_dir.display()));
    }
    let staged_name = format!("install-{}.deb", std::process::id());
    staging_pinned.unlink(&staged_name);
    let mut dst = staging_pinned.create_exclusive_file(&staged_name, 0o600)?;
    let staged = staging_dir.join(&staged_name);
    let copy_and_verify = (|| -> Result<String> {
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 128 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > MAX_DEB_BYTES {
                bail!("cached package exceeds maximum allowed size ({MAX_DEB_BYTES} bytes)");
            }
            hasher.update(&buf[..n]);
            dst.write_all(&buf[..n])?;
        }
        dst.flush()?;
        let actual = hex::encode(hasher.finalize());
        if let Some(expected) = expected_sha256 {
            verify_digest(&actual, expected)?;
        }
        Ok(actual)
    })();
    match copy_and_verify {
        Ok(actual) => Ok((staged, actual)),
        Err(err) => {
            drop(dst);
            staging_pinned.unlink(&staged_name);
            Err(err)
        }
    }
}

enum StreamOutcome {
    Ok(String),
    Oversized(String),
    Retryable(anyhow::Error),
}

fn download_and_hash_in_dir(url: &str, dir: &PinnedDir, tmp_name: &str) -> Result<String> {
    eprintln!("[wechat-bootstrap] Downloading official WeChat package from {url}");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(300)))
        .proxy(None)
        .build()
        .into();

    let mut last_err = None;
    for attempt in 1..=3 {
        dir.unlink(tmp_name);
        let outcome = match agent
            .get(url)
            .header("User-Agent", "wechat-selkies-rev/0.1")
            .call()
        {
            Ok(resp) => stream_response_to_dir(resp, dir, tmp_name),
            Err(err) => StreamOutcome::Retryable(anyhow::Error::from(err)),
        };

        match outcome {
            StreamOutcome::Ok(digest) => return Ok(digest),
            StreamOutcome::Oversized(msg) => {
                dir.unlink(tmp_name);
                bail!("{msg}");
            }
            StreamOutcome::Retryable(err) => {
                eprintln!("[wechat-bootstrap] Download attempt {attempt}/3 failed: {err}");
                dir.unlink(tmp_name);
                last_err = Some(err.to_string());
                std::thread::sleep(Duration::from_secs(3 * attempt as u64));
            }
        }
    }
    bail!(
        "failed to download {url} after 3 attempts: {}",
        last_err.unwrap_or_default()
    )
}

fn stream_response_to_dir(
    resp: ureq::http::Response<ureq::Body>,
    dir: &PinnedDir,
    tmp_name: &str,
) -> StreamOutcome {
    if let Some(len) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        if len > MAX_DEB_BYTES {
            return StreamOutcome::Oversized(format!(
                "download exceeds maximum allowed package size ({len} > {MAX_DEB_BYTES} bytes)"
            ));
        }
    }
    let mut reader = resp.into_body().into_reader();
    let mut out = match dir.create_exclusive_file(tmp_name, 0o600) {
        Ok(f) => f,
        Err(err) => return StreamOutcome::Retryable(err),
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 128 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(err) => return StreamOutcome::Retryable(anyhow::Error::from(err)),
        };
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_DEB_BYTES {
            return StreamOutcome::Oversized(format!(
                "download exceeds maximum allowed package size ({MAX_DEB_BYTES} bytes)"
            ));
        }
        hasher.update(&buf[..n]);
        if let Err(err) = out.write_all(&buf[..n]) {
            return StreamOutcome::Retryable(anyhow::Error::from(err));
        }
    }
    if let Err(err) = out.flush() {
        return StreamOutcome::Retryable(anyhow::Error::from(err));
    }
    StreamOutcome::Ok(hex::encode(hasher.finalize()))
}

fn prune_old_cached_debs(dir: &PinnedDir, arch: &str, keep: &str) {
    let prefix = format!("wechat-{arch}-");
    for name in dir.list_names() {
        if name == keep {
            continue;
        }
        if name.starts_with(&prefix) && name.ends_with(".deb") {
            dir.unlink(&name);
        }
    }
}

fn install_deb(deb_path: &Path) -> Result<()> {
    let status = Command::new("dpkg")
        .env("HOME", "/root")
        .arg("-i")
        .arg(deb_path)
        .status()
        .context("failed to execute dpkg -i")?;
    if status.success() {
        return Ok(());
    }

    eprintln!("[wechat-bootstrap] dpkg reported missing dependencies, running apt-get -f install");
    let fix = Command::new("apt-get")
        .env("HOME", "/root")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .args(["install", "-f", "-y", "--no-install-recommends"])
        .status()
        .context("failed to execute apt-get install -f")?;
    if !fix.success() {
        bail!("apt-get install -f failed with status {fix}");
    }
    Ok(())
}

fn query_dpkg_version(deb_path: &Path) -> Option<String> {
    let out = Command::new("dpkg-deb")
        .env("HOME", "/root")
        .args(["-f"])
        .arg(deb_path)
        .arg("Version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if version.is_empty() {
        None
    } else {
        Some(version)
    }
}

fn sync_runtime_icons() {
    let src = Path::new("/usr/share/icons/hicolor/128x128/apps/wechat.png");
    if !src.exists() {
        return;
    }
    for dst in [
        "/usr/share/selkies/www/icon.png",
        "/usr/share/selkies/web/icon.png",
        "/usr/share/selkies/web/favicon.ico",
    ] {
        let dst_path = Path::new(dst);
        if dst_path.parent().map(Path::exists).unwrap_or(false) {
            let _ = fs::copy(src, dst_path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::sha256_file;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "wechat-supervisor-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn generates_and_syncs_persistent_machine_id() {
        let dir = unique_temp_dir("gen");
        let persisted = dir.join("cache/machine-id");
        let etc_id = dir.join("etc/machine-id");
        let dbus_id = dir.join("dbus/machine-id");

        let first = ensure_persistent_machine_id(&persisted, &[&etc_id, &dbus_id]).unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(fs::read_to_string(&etc_id).unwrap().trim(), first);
        assert_eq!(fs::read_to_string(&dbus_id).unwrap().trim(), first);

        fs::write(&etc_id, "00000000000000000000000000000000\n").unwrap();
        let second = ensure_persistent_machine_id(&persisted, &[&etc_id, &dbus_id]).unwrap();
        assert_eq!(second, first);
        assert_eq!(fs::read_to_string(&etc_id).unwrap().trim(), first);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replaces_corrupt_persisted_machine_id() {
        let dir = unique_temp_dir("corrupt");
        let persisted = dir.join("machine-id");
        let target = dir.join("target-machine-id");
        fs::write(&persisted, "not-a-valid-id\n").unwrap();

        let id = ensure_persistent_machine_id(&persisted, &[&target]).unwrap();
        assert_eq!(id.len(), 32);
        assert_eq!(fs::read_to_string(&persisted).unwrap().trim(), id);
        assert_eq!(fs::read_to_string(&target).unwrap().trim(), id);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stages_and_verifies_deb_through_pinned_dir() {
        let dir = unique_temp_dir("stage");
        let cache = dir.join("cache");
        let state_dir = dir.join("state");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        let src = cache.join("cached.deb");
        fs::write(&src, b"fake-deb-payload").unwrap();
        let expected = sha256_file(&src).unwrap();

        let pinned = PinnedDir::open(&cache).unwrap();
        let mut reader = pinned.open_regular_read("cached.deb").unwrap();
        let (staged, actual) =
            stage_reader_to_verified_deb(&mut reader, &state_dir, Some(&expected), false).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(staged.parent(), Some(state_dir.join("staging").as_path()));
        assert_eq!(fs::read(&staged).unwrap(), b"fake-deb-payload");

        let mut reader2 = pinned.open_regular_read("cached.deb").unwrap();
        let bad = "0".repeat(64);
        assert!(stage_reader_to_verified_deb(&mut reader2, &state_dir, Some(&bad), false).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_non_regular_files_in_pinned_dir_and_machine_id() {
        let dir = unique_temp_dir("nonreg");
        let fifo = dir.join("machine-id");
        let c_path = CString::new(fifo.to_str().unwrap()).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0);

        let pinned = PinnedDir::open(&dir).unwrap();
        assert!(pinned.open_regular_read("machine-id").is_err());
        assert!(read_valid_machine_id(&fifo).is_none());

        let target = dir.join("target");
        let id = ensure_persistent_machine_id(&fifo, &[&target]).unwrap();
        assert_eq!(id.len(), 32);
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_version_marker_with_world_readable_mode() {
        let dir = unique_temp_dir("mode");
        let pinned = PinnedDir::open(&dir).unwrap();
        pinned
            .write_atomic_file(INSTALLED_VERSION_MARKER, b"4.1.13.29\n", 0o644)
            .unwrap();
        let marker = dir.join(INSTALLED_VERSION_MARKER);
        let mode = fs::metadata(&marker).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        assert_eq!(read_installed_version(&dir).as_deref(), Some("4.1.13.29"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_untrusted_state_dir_paths() {
        assert!(PinnedDir::open_or_create_walk(Path::new("relative/path"), 0o755, true).is_err());
        assert!(PinnedDir::open_or_create_walk(Path::new("/var/lib/../tmp"), 0o755, true).is_err());

        let dir = unique_temp_dir("untrusted");
        assert!(PinnedDir::open_or_create_walk(&dir, 0o755, true).is_err());

        let real_sub = dir.join("real");
        fs::create_dir_all(&real_sub).unwrap();
        let sym_sub = dir.join("sym");
        std::os::unix::fs::symlink(&real_sub, &sym_sub).unwrap();
        assert!(PinnedDir::open_or_create_walk(&sym_sub.join("child"), 0o700, false).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
