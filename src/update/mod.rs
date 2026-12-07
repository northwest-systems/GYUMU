use std::cmp::Ordering;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::core::error::{GyumuError, Result};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_REPO: &str = "northwest-systems/GYUMU";
const DEFAULT_API: &str = "https://api.github.com";
const CHECKSUMS: &str = "SHA256SUMS.txt";
const CURL: &str = if cfg!(windows) { "curl.exe" } else { "curl" };
const TAR: &str = if cfg!(windows) { "tar.exe" } else { "tar" };

#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub latest_tag: String,
    pub repo: String,
    pub update_available: bool,
    pub release_url: String,
    pub published_at: Option<String>,
    pub asset_name: String,
    pub asset_available: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateInstallResult {
    pub current_version: String,
    pub target_version: String,
    pub target_tag: String,
    pub repo: String,
    pub updated: bool,
    pub already_up_to_date: bool,
    pub sha256: Option<String>,
    pub installed_path: PathBuf,
    pub ui_updated: bool,
    pub release_url: String,
    pub warnings: Vec<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    published_at: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

impl Release {
    fn asset(&self, name: &str) -> Result<&Asset> {
        self.assets
            .iter()
            .find(|asset| asset.name == name)
            .ok_or_else(|| {
                GyumuError::NotFound(format!("release asset {name} ({})", self.html_url))
            })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Semver<'a> {
    core: [u64; 3],
    prerelease: Option<&'a str>,
}

fn numeric(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn leading_zero(value: &str) -> bool {
    value.len() > 1 && value.starts_with('0')
}

fn identifiers_valid(value: &str) -> bool {
    value.split('.').all(|identifier| {
        !identifier.is_empty()
            && identifier
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

fn parse_semver(version: &str) -> Result<Semver<'_>> {
    let invalid = || GyumuError::InvalidArgument("expected a semantic version".into());
    let version = version.strip_prefix('v').unwrap_or(version);
    let version = match version.split_once('+') {
        Some((version, build)) if identifiers_valid(build) => version,
        Some(_) => return Err(invalid()),
        None => version,
    };
    let (core, prerelease) = match version.split_once('-') {
        Some((core, pre))
            if identifiers_valid(pre)
                && !pre
                    .split('.')
                    .any(|part| numeric(part) && leading_zero(part)) =>
        {
            (core, Some(pre))
        }
        Some(_) => return Err(invalid()),
        None => (version, None),
    };
    let mut parts = core.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let part = parts.next().ok_or_else(invalid)?;
        if !numeric(part) || leading_zero(part) {
            return Err(invalid());
        }
        *number = part.parse().map_err(|_| invalid())?;
    }
    if parts.next().is_some() {
        return Err(invalid());
    }
    Ok(Semver {
        core: numbers,
        prerelease,
    })
}

fn compare_versions(current: &str, latest: &str) -> Result<Ordering> {
    let current = parse_semver(current)?;
    let latest = parse_semver(latest)?;
    Ok(current.core.cmp(&latest.core).then_with(|| {
        let (current, latest) = match (current.prerelease, latest.prerelease) {
            (Some(current), Some(latest)) => (current, latest),
            (current, latest) => return latest.is_some().cmp(&current.is_some()),
        };
        let mut left = current.split('.');
        let mut right = latest.split('.');
        loop {
            let (left_part, right_part) = match (left.next(), right.next()) {
                (Some(left), Some(right)) => (left, right),
                (left, right) => return left.is_some().cmp(&right.is_some()),
            };
            let order = match (numeric(left_part), numeric(right_part)) {
                (true, true) => left_part
                    .len()
                    .cmp(&right_part.len())
                    .then(left_part.cmp(right_part)),
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                (false, false) => left_part.cmp(right_part),
            };
            if order != Ordering::Equal {
                return order;
            }
        }
    }))
}

fn is_newer(current: &str, latest: &str) -> Result<bool> {
    Ok(compare_versions(current, latest)? == Ordering::Less)
}

fn validate_repo(repo: &str) -> Result<()> {
    let valid = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    if repo
        .split_once('/')
        .is_some_and(|(owner, name)| valid(owner) && valid(name))
    {
        return Ok(());
    }
    Err(GyumuError::InvalidArgument(
        "update repository must be owner/name".into(),
    ))
}

fn validate_tag(tag: &str) -> Result<()> {
    if !tag.is_empty()
        && tag != "."
        && !tag.contains("..")
        && tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
    {
        return Ok(());
    }
    Err(GyumuError::InvalidArgument("invalid release tag".into()))
}

fn normalize_tag(tag: &str) -> Result<String> {
    validate_tag(tag)?;
    Ok(if tag.starts_with('v') {
        tag.into()
    } else {
        format!("v{tag}")
    })
}

struct UpdateUrl<'a> {
    origin: &'a str,
    loopback_host: Option<&'a str>,
    http: bool,
}

fn validate_url(url: &str) -> Result<UpdateUrl<'_>> {
    let invalid =
        || GyumuError::InvalidArgument("update URLs require HTTPS or loopback HTTP".into());
    if url
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return Err(invalid());
    }
    let (scheme, rest) = url.split_once("://").ok_or_else(invalid)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (host, port) = if authority.starts_with('[') {
        let (address, tail) = authority.split_once(']').ok_or_else(invalid)?;
        address[1..]
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| invalid())?;
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':').ok_or_else(invalid)?)
        };
        (&authority[..=address.len()], port)
    } else {
        let (host, port) = authority
            .split_once(':')
            .map_or((authority, None), |(host, port)| (host, Some(port)));
        if host.is_empty()
            || !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
        {
            return Err(invalid());
        }
        (host, port)
    };
    if port.is_some_and(|port| !numeric(port) || port.parse::<u16>().is_err()) {
        return Err(invalid());
    }
    let loopback_host = (matches!(host, "127.0.0.1" | "[::1]")
        || host.eq_ignore_ascii_case("localhost"))
    .then_some(host.trim_matches(['[', ']']));
    let http = match scheme {
        "https" => false,
        "http" if loopback_host.is_some() => true,
        _ => return Err(invalid()),
    };
    Ok(UpdateUrl {
        origin: &url[..scheme.len() + 3 + authority.len()],
        loopback_host,
        http,
    })
}

fn tool_error(tool: &str, message: impl Into<String>) -> GyumuError {
    GyumuError::External {
        tool: tool.into(),
        message: message.into(),
    }
}

fn curl(url: &str, api: bool, token: Option<&str>, destination: Option<&Path>) -> Result<Vec<u8>> {
    let validated = validate_url(url)?;
    let mut command = Command::new(CURL);
    command
        .args([
            "--disable",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--globoff",
            "--proto",
        ])
        .arg(if validated.http {
            "=https,http"
        } else {
            "=https"
        })
        .args([
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "15",
            "--max-time",
            "120",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(host) = validated.loopback_host {
        command.args(["--noproxy", host]);
    }
    if api {
        command.args([
            "--header",
            "Accept: application/vnd.github+json",
            "--header",
            concat!("User-Agent: gyumu/", env!("CARGO_PKG_VERSION")),
            "--header",
            "X-GitHub-Api-Version: 2022-11-28",
        ]);
    }
    let config = if let Some(token) = token {
        if token.chars().any(char::is_control) {
            return Err(GyumuError::InvalidArgument("invalid GitHub token".into()));
        }
        let token = token.replace('\\', "\\\\").replace('"', "\\\"");
        command.args(["--config", "-"]).stdin(Stdio::piped());
        Some(format!("header = \"Authorization: Bearer {token}\"\n"))
    } else {
        command.stdin(Stdio::null());
        None
    };
    if let Some(destination) = destination {
        command.arg("--output").arg(destination);
    }
    let mut child = command
        .args(["--", url])
        .spawn()
        .map_err(|error| tool_error(CURL, format!("could not start curl: {error}")))?;
    let config_result =
        config.map(|config| child.stdin.take().unwrap().write_all(config.as_bytes()));
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(tool_error(
            CURL,
            format!("release request failed ({})", output.status),
        ));
    }
    if let Some(result) = config_result {
        result?;
    }
    Ok(output.stdout)
}

struct UpdateSource {
    repo: String,
    api_base: String,
    custom_api: bool,
    token: Option<String>,
}

impl UpdateSource {
    fn new(repo: Option<&str>) -> Result<Self> {
        let repo = repo
            .map(str::to_owned)
            .or_else(|| env::var("GYUMU_UPDATE_REPO").ok())
            .unwrap_or_else(|| DEFAULT_REPO.into());
        validate_repo(&repo)?;
        let custom_api = env::var_os("GYUMU_UPDATE_API_BASE").is_some();
        let api_base = if custom_api {
            env::var("GYUMU_UPDATE_API_BASE")
                .map_err(|_| GyumuError::InvalidArgument("invalid update API base URL".into()))?
        } else {
            DEFAULT_API.into()
        };
        let api_base = api_base.trim_end_matches('/').to_owned();
        validate_url(&api_base)?;
        if api_base.contains(['?', '#']) {
            return Err(GyumuError::InvalidArgument(
                "invalid update API base URL".into(),
            ));
        }
        let token = ["GITHUB_TOKEN", "GH_TOKEN"]
            .into_iter()
            .filter_map(|name| env::var(name).ok())
            .find(|value| !value.trim().is_empty());
        Ok(Self {
            repo,
            api_base,
            custom_api,
            token,
        })
    }

    fn release(&self, target_version: Option<&str>) -> Result<Release> {
        let endpoint = match target_version {
            Some(tag) => format!("tags/{}", normalize_tag(tag)?),
            None => "latest".into(),
        };
        let route = format!("repos/{}/releases/{endpoint}", self.repo);
        let bytes = match curl(
            &format!("{}/{route}", self.api_base),
            true,
            self.token.as_deref(),
            None,
        ) {
            Err(error) if self.token.is_none() && !self.custom_api => {
                match Command::new("gh")
                    .args(["api", &route])
                    .stdin(Stdio::null())
                    .output()
                {
                    Ok(output) if output.status.success() => output.stdout,
                    _ => return Err(error),
                }
            }
            response => response?,
        };
        let release: Release = serde_json::from_slice(&bytes)?;
        validate_tag(&release.tag_name)?;
        parse_semver(&release.tag_name)?;
        Ok(release)
    }

    fn download(&self, asset: &Asset, destination: &Path) -> Result<()> {
        let url = &asset.browser_download_url;
        let same_origin = validate_url(url)?.origin == validate_url(&self.api_base)?.origin;
        let token = if same_origin {
            self.token.as_deref()
        } else {
            None
        };
        curl(url, false, token, Some(destination))?;
        Ok(())
    }
}

fn asset_name(release: &Release) -> Result<String> {
    let suffix = match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => "windows-x86_64.zip",
        ("linux", "x86_64") => "linux-x86_64.tar.gz",
        _ => {
            return Err(GyumuError::Unsupported(format!(
                "no update archive for {} on {}. See {}",
                env::consts::ARCH,
                env::consts::OS,
                release.html_url
            )));
        }
    };
    Ok(format!("gyumu-{}-{suffix}", release.tag_name))
}

pub fn check_for_update(
    repo: Option<&str>,
    target_version: Option<&str>,
) -> Result<UpdateCheckResult> {
    let source = UpdateSource::new(repo)?;
    let release = source.release(target_version)?;
    let asset_name = asset_name(&release)?;
    let update_available = is_newer(VERSION, &release.tag_name)?;
    Ok(UpdateCheckResult {
        current_version: VERSION.into(),
        latest_version: release.tag_name.trim_start_matches('v').into(),
        latest_tag: release.tag_name,
        repo: source.repo,
        update_available,
        release_url: release.html_url,
        published_at: release.published_at,
        asset_available: release.assets.iter().any(|asset| asset.name == asset_name),
        asset_name,
    })
}

pub fn perform_update(
    repo: Option<&str>,
    target_version: Option<&str>,
    force: bool,
) -> Result<UpdateInstallResult> {
    perform_update_at(repo, target_version, force, &env::current_exe()?)
}

pub fn perform_update_at(
    repo: Option<&str>,
    target_version: Option<&str>,
    force: bool,
    target_exe: &Path,
) -> Result<UpdateInstallResult> {
    let source = UpdateSource::new(repo)?;
    let release = source.release(target_version)?;
    let name = asset_name(&release)?;
    let order = compare_versions(VERSION, &release.tag_name)?;
    let already_up_to_date = !force
        && (order == Ordering::Equal || (order == Ordering::Greater && target_version.is_none()));
    let mut result = UpdateInstallResult {
        current_version: VERSION.into(),
        target_version: release.tag_name.trim_start_matches('v').into(),
        target_tag: release.tag_name.clone(),
        repo: source.repo.clone(),
        updated: false,
        already_up_to_date,
        sha256: None,
        installed_path: target_exe.to_path_buf(),
        ui_updated: false,
        release_url: release.html_url.clone(),
        warnings: Vec::new(),
    };
    if already_up_to_date {
        return Ok(result);
    }
    let archive_asset = release.asset(&name)?;
    let checksums_asset = release.asset(CHECKSUMS)?;
    let temp = UpdateTemp::new()?;
    let archive = temp.0.join(&name);
    let checksums = temp.0.join(CHECKSUMS);
    source.download(archive_asset, &archive)?;
    source.download(checksums_asset, &checksums)?;
    result.sha256 = Some(verify_archive(&archive, &checksums, &name)?);

    let extracted = temp.0.join("extracted");
    extract_archive(&archive, &extracted)?;
    let stem = name
        .strip_suffix(if cfg!(windows) { ".zip" } else { ".tar.gz" })
        .unwrap();
    let binary_name = if cfg!(windows) { "gyumu.exe" } else { "gyumu" };
    let binary = find_binary(&extracted, stem, binary_name)?
        .ok_or_else(|| GyumuError::NotFound(format!("{binary_name} in update archive")))?;
    replace_binaries(target_exe, &binary, &extracted, stem, &mut result)?;
    result.updated = true;
    Ok(result)
}

struct UpdateTemp(PathBuf);

impl UpdateTemp {
    fn new() -> Result<Self> {
        let path = env::temp_dir().join(format!("gyumu-update-{}", Uuid::new_v4()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for UpdateTemp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn expected_hash<'a>(checksums: &'a str, name: &str) -> Result<&'a str> {
    let mut hashes = checksums.lines().filter_map(|line| {
        let hash = line.get(..64)?;
        if !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let filename = line[64..]
            .strip_prefix("  ")
            .or_else(|| line[64..].strip_prefix(" *"))?;
        (filename.strip_prefix("./").unwrap_or(filename) == name).then_some(hash)
    });
    let hash = hashes.next().ok_or_else(|| {
        GyumuError::NotFound(format!("valid SHA-256 entry for {name} in {CHECKSUMS}"))
    })?;
    if hashes.any(|entry| !hash.eq_ignore_ascii_case(entry)) {
        return Err(GyumuError::Conflict(format!(
            "conflicting SHA-256 entries for {name}"
        )));
    }
    Ok(hash)
}

fn verify_archive(archive: &Path, checksums: &Path, name: &str) -> Result<String> {
    let manifest = fs::read_to_string(checksums)?;
    let expected = expected_hash(&manifest, name)?;
    let mut digest = Sha256::new();
    io::copy(&mut File::open(archive)?, &mut digest)?;
    let actual = hex::encode(digest.finalize());
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(GyumuError::Conflict(format!("SHA-256 mismatch for {name}")));
    }
    Ok(actual)
}

fn archive_path_valid(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| part == "." || (!part.ends_with(['.', ' ']) && part != ".."))
}

fn run_tar(args: &[&std::ffi::OsStr]) -> Result<Vec<u8>> {
    let output = Command::new(TAR)
        .args(args)
        .env_remove("TAR_OPTIONS")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| tool_error(TAR, format!("could not start tar: {error}")))?;
    if !output.status.success() {
        return Err(tool_error(
            TAR,
            format!("archive operation failed ({})", output.status),
        ));
    }
    Ok(output.stdout)
}

fn extract_archive(archive: &Path, destination: &Path) -> Result<()> {
    let (list, verbose, extract) = if cfg!(windows) {
        ("-tf", "-tvf", "-xf")
    } else {
        ("-tzf", "-tvzf", "-xzf")
    };
    let entries = run_tar(&[list.as_ref(), archive.as_os_str()])?;
    let types = run_tar(&[verbose.as_ref(), archive.as_os_str()])?;
    let invalid = || GyumuError::InvalidArgument("update archive contains an unsafe entry".into());
    let entries = std::str::from_utf8(&entries).map_err(|_| invalid())?;
    let types = types.strip_suffix(b"\n").unwrap_or(&types);
    let types = types.split(|byte| *byte == b'\n');
    // Links and special files can make otherwise safe paths escape the extraction directory.
    if entries.is_empty()
        || entries.lines().any(|path| !archive_path_valid(path))
        || entries.lines().count() != types.clone().count()
        || types
            .into_iter()
            .any(|line| !matches!(line.first(), Some(b'-' | b'd')))
    {
        return Err(invalid());
    }
    fs::create_dir(destination)?;
    run_tar(&[
        extract.as_ref(),
        archive.as_os_str(),
        "-C".as_ref(),
        destination.as_os_str(),
    ])?;
    Ok(())
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn find_binary(root: &Path, stem: &str, name: &str) -> Result<Option<PathBuf>> {
    let nested = root.join(stem);
    let mut directories = vec![root.to_path_buf()];
    if metadata(&nested)?.is_some_and(|info| info.is_dir()) {
        directories.push(nested);
    }
    for directory in directories {
        let path = directory.join(name);
        if metadata(&path)?.is_some_and(|info| info.is_file()) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

struct StagedBinary(Option<PathBuf>);

impl StagedBinary {
    fn copy(source: &Path, path: PathBuf) -> Result<Self> {
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let staged = Self(Some(path));
        let copied = (|| -> io::Result<()> {
            io::copy(&mut File::open(source)?, &mut output)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                output.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
            output.sync_all()
        })();
        drop(output);
        copied?;
        Ok(staged)
    }

    fn install(mut self, target: &Path) -> io::Result<()> {
        fs::rename(self.0.as_ref().unwrap(), target)?;
        self.0 = None;
        Ok(())
    }
}

impl Drop for StagedBinary {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn replace_binaries(
    target: &Path,
    binary: &Path,
    _extracted: &Path,
    _stem: &str,
    _result: &mut UpdateInstallResult,
) -> Result<()> {
    if !metadata(target)?.is_some_and(|info| info.is_file()) {
        return Err(GyumuError::InvalidArgument(
            "update target must be a regular file".into(),
        ));
    }
    let old = with_suffix(target, ".old");
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        let _lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(with_suffix(target, ".update.lock"))?;
        replace_windows_binary(target, &old, binary)?;
        let ui = target.with_file_name("gyumu-ui.exe");
        let ui_old = with_suffix(&ui, ".old");
        let _ = fs::remove_file(&ui_old);
        let replace_ui = || -> Result<bool> {
            if !metadata(&ui)?.is_some_and(|info| info.is_file()) {
                return Ok(false);
            }
            let Some(binary) = find_binary(_extracted, _stem, "gyumu-ui.exe")? else {
                return Ok(false);
            };
            replace_windows_binary(&ui, &ui_old, &binary)?;
            Ok(true)
        };
        match replace_ui() {
            Ok(updated) => _result.ui_updated = updated,
            Err(error) => _result.warnings.push(format!(
                "Could not update gyumu-ui.exe ({error}). Close GYUMU-UI and re-run gyumu update --force."
            )),
        }
    }
    #[cfg(unix)]
    {
        let _ = fs::remove_file(old);
        let staged = StagedBinary::copy(
            binary,
            target.with_file_name(format!(".gyumu.update.{}.tmp", std::process::id())),
        )?;
        staged.install(target)?;
    }
    #[cfg(not(any(unix, windows)))]
    return Err(GyumuError::Unsupported(
        "binary replacement on this OS".into(),
    ));
    #[cfg(any(unix, windows))]
    Ok(())
}

#[cfg(windows)]
fn replace_windows_binary(target: &Path, old: &Path, binary: &Path) -> Result<()> {
    let _ = fs::remove_file(old);
    let staged = StagedBinary::copy(
        binary,
        with_suffix(target, &format!(".update.{}.tmp", std::process::id())),
    )?;
    fs::rename(target, old)?;
    if let Err(error) = staged.install(target) {
        if let Err(rollback) = fs::rename(old, target) {
            return Err(GyumuError::Conflict(format!(
                "could not place {} ({error}) or restore it ({rollback}). Backup is at {}",
                target.display(),
                old.display(),
            )));
        }
        return Err(error.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_versions_follow_precedence() {
        for (current, latest) in [
            ("0.1.1", "0.1.2"),
            ("0.1.2-rc.1", "0.1.2"),
            ("0.9.9", "v1.0.0"),
            ("1.0.0-rc.2", "1.0.0-rc.10"),
            ("1.0.0-1", "1.0.0-alpha"),
            ("1.0.0-rc", "1.0.0-rc.1"),
        ] {
            assert!(is_newer(current, latest).unwrap());
            assert!(!is_newer(latest, current).unwrap());
        }
        assert!(!is_newer("v1.0.0+first", "1.0.0+second").unwrap());
        for invalid in [
            "",
            "1.0",
            "01.0.0",
            "1.0.0.0",
            "1.0.0+",
            "1.0.0-rc.01",
            "1.0.0+bad!",
        ] {
            assert!(parse_semver(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn validates_repository_tags_and_urls() {
        assert!(validate_repo("northwest-systems/GYUMU").is_ok());
        assert!(validate_repo("a.b-c_d/GYUMU").is_ok());
        for repo in [
            "", "owner/", "/name", "../GYUMU", "owner/.", "a/b/c", "a/b?x", "a/%2e", "a/b\n",
            "a/bé",
        ] {
            assert!(validate_repo(repo).is_err(), "{repo:?}");
        }
        assert_eq!(normalize_tag("0.1.2").unwrap(), "v0.1.2");
        assert_eq!(
            normalize_tag("v0.1.2-rc.1+build").unwrap(),
            "v0.1.2-rc.1+build"
        );
        for tag in [
            "",
            ".",
            "..",
            "v1..2",
            "release/main",
            "v1 2",
            "v1\r",
            "v1?x",
            "%2f",
        ] {
            assert!(normalize_tag(tag).is_err(), "{tag:?}");
        }
        for url in [
            DEFAULT_API,
            "https://github.com/owner/repo/releases/download/v1.0.0/gyumu.zip",
            "http://127.0.0.1:8080",
            "http://localhost/",
            "http://[::1]:8080/",
        ] {
            assert!(validate_url(url).is_ok(), "{url}");
        }
        for url in [
            "file:///etc/passwd",
            "http://github.com/",
            "http://127.0.0.1.evil/",
            "http://127.0.0.1@evil.invalid/",
            "http://localhost\\@evil.invalid/",
            "http://[::1]evil.invalid/",
            "http://127.0.0.1:42@evil.invalid/",
            "https://github.com\n/",
        ] {
            assert!(validate_url(url).is_err(), "{url:?}");
        }
    }

    #[test]
    fn verifies_checksum_manifest_formats_and_rejects_missing_or_wrong_hash() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("archive");
        let manifest = temp.path().join(CHECKSUMS);
        fs::write(&archive, b"gyumu").unwrap();
        let hash = hex::encode(Sha256::digest(b"gyumu"));
        for entry in [
            format!("{hash}  archive"),
            format!("{} *archive", hash.to_ascii_uppercase()),
            format!("{hash}  ./archive"),
            format!("{hash} *./archive"),
        ] {
            fs::write(&manifest, format!("unrelated line\r\n{entry}\r\n")).unwrap();
            assert_eq!(
                verify_archive(&archive, &manifest, "archive").unwrap(),
                hash
            );
        }
        for entry in [
            format!("{hash}  other"),
            format!("{hash} archive"),
            format!("{}  archive", "z".repeat(64)),
        ] {
            assert!(matches!(
                expected_hash(&entry, "archive"),
                Err(GyumuError::NotFound(_))
            ));
        }
        fs::write(&manifest, format!("{}  archive\n", "0".repeat(64))).unwrap();
        assert!(
            verify_archive(&archive, &manifest, "archive")
                .unwrap_err()
                .to_string()
                .contains("SHA-256 mismatch")
        );
        fs::remove_file(&manifest).unwrap();
        assert!(
            matches!(verify_archive(&archive, &manifest, "archive"), Err(GyumuError::Io(error)) if error.kind() == io::ErrorKind::NotFound)
        );
    }

    #[test]
    fn validates_archive_entry_paths() {
        for path in [
            "",
            "../evil",
            "/etc/passwd",
            "\\evil",
            r"C:\evil",
            "C:evil",
            "safe/../evil",
            "safe/.. /evil",
        ] {
            assert!(!archive_path_valid(path), "{path:?}");
        }
        for path in [
            "gyumu.exe",
            "./gyumu",
            "gyumu-v0.1.2-linux-x86_64/",
            "gyumu-v0.1.2-linux-x86_64/gyumu",
        ] {
            assert!(archive_path_valid(path), "{path}");
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "linux", target_os = "windows")
    ))]
    mod offline {
        use super::*;
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        use std::thread;
        use std::time::{Duration, Instant};

        const TARGET_ENV: &str = "GYUMU_TEST_UPDATE_TARGET";
        const MOCK_TOKEN: &str = "fixture-update-token";
        const MOCK_REPO: &str = "example-org/gyumu-fixture";

        #[test]
        fn installs_verified_release_and_rejects_tampering() {
            let temp = tempfile::tempdir().unwrap();
            let (platform, extension, binary) = if cfg!(windows) {
                ("windows", ".zip", "gyumu.exe")
            } else {
                ("linux", ".tar.gz", "gyumu")
            };
            let stem = format!("gyumu-v99.0.0-{platform}-x86_64");
            let name = format!("{stem}{extension}");
            let package = temp.path().join(&stem);
            fs::create_dir(&package).unwrap();
            fs::write(package.join(binary), b"updated executable").unwrap();
            #[cfg(windows)]
            fs::write(package.join("gyumu-ui.exe"), b"updated UI").unwrap();
            let archive = temp.path().join(&name);
            let status = Command::new(TAR)
                .current_dir(temp.path())
                .args(if cfg!(windows) {
                    ["-a", "-cf"]
                } else {
                    ["-z", "-cf"]
                })
                .arg(&archive)
                .arg(&stem)
                .status()
                .unwrap();
            assert!(status.success());
            let archive = fs::read(archive).unwrap();
            let hash = hex::encode(Sha256::digest(&archive));
            let install = temp.path().join("install");
            fs::create_dir(&install).unwrap();
            let target = install.join(binary);
            fs::write(&target, b"original executable").unwrap();

            for mode in ["tampered", "missing", "locked-ui", "valid"] {
                if mode == "locked-ui" && !cfg!(windows) {
                    continue;
                }
                #[cfg(windows)]
                let _ui_lock = {
                    use std::os::windows::fs::OpenOptionsExt;
                    let ui = install.join("gyumu-ui.exe");
                    fs::write(&ui, b"original UI").unwrap();
                    (mode == "locked-ui").then(|| {
                        OpenOptions::new()
                            .read(true)
                            .share_mode(1)
                            .open(ui)
                            .unwrap()
                    })
                };

                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                listener.set_nonblocking(true).unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let mut assets = vec![serde_json::json!({
                    "name": name, "browser_download_url": format!("{base}/archive"),
                })];
                if mode != "missing" {
                    assets.push(serde_json::json!({
                        "name": CHECKSUMS, "browser_download_url": format!("{base}/sums"),
                    }));
                }
                let release = serde_json::json!({
                    "tag_name": "v99.0.0",
                    "html_url": "https://example.com/releases/v99.0.0",
                    "assets": assets,
                })
                .to_string()
                .into_bytes();
                let contents = if mode == "tampered" {
                    b"tampered payload".to_vec()
                } else {
                    archive.clone()
                };
                let sums = format!("{hash}  {name}\n").into_bytes();
                let mut responses =
                    vec![(format!("/repos/{MOCK_REPO}/releases/tags/v99.0.0"), release)];
                if mode != "missing" {
                    responses.extend([("/archive".into(), contents), ("/sums".into(), sums)]);
                }
                let worker = thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(15);
                    for (route, body) in responses {
                        let mut stream = loop {
                            match listener.accept() {
                                Ok((stream, _)) => break stream,
                                Err(error)
                                    if error.kind() == io::ErrorKind::WouldBlock
                                        && Instant::now() < deadline =>
                                {
                                    thread::sleep(Duration::from_millis(10));
                                }
                                Err(error) => panic!("waiting for request {route}: {error}"),
                            }
                        };
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let mut reader = BufReader::new(&mut stream);
                        let mut request = String::new();
                        loop {
                            let mut line = String::new();
                            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                            if line == "\r\n" {
                                break;
                            }
                            request.push_str(&line);
                        }
                        assert!(request.starts_with(&format!("GET {route} HTTP/")));
                        assert!(request.contains(&format!("Authorization: Bearer {MOCK_TOKEN}")));
                        if route.starts_with("/repos/") {
                            assert!(request.contains("Accept: application/vnd.github+json"));
                            assert!(request.contains(&format!("User-Agent: gyumu/{VERSION}")));
                            assert!(request.contains("X-GitHub-Api-Version: 2022-11-28"));
                        }
                        write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .unwrap();
                        stream.write_all(&body).unwrap();
                    }
                });
                // Exercise the environment overrides without mutating the parallel test runner's environment.
                let output = Command::new(env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "update::tests::offline::install_in_child",
                        "--nocapture",
                    ])
                    .env(TARGET_ENV, &target)
                    .env("GYUMU_TEST_UPDATE_MODE", mode)
                    .env("GYUMU_UPDATE_API_BASE", base)
                    .env("GYUMU_UPDATE_REPO", MOCK_REPO)
                    .env_remove("GITHUB_TOKEN")
                    .env("GH_TOKEN", MOCK_TOKEN)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stdout).to_string()
                        + &String::from_utf8_lossy(&output.stderr)
                );
                worker.join().unwrap();
                let installed = matches!(mode, "valid" | "locked-ui");
                let expected: &[u8] = if installed {
                    b"updated executable"
                } else {
                    b"original executable"
                };
                assert_eq!(fs::read(&target).unwrap(), expected);
                #[cfg(windows)]
                {
                    let expected: &[u8] = if mode == "valid" {
                        b"updated UI"
                    } else {
                        b"original UI"
                    };
                    assert_eq!(fs::read(install.join("gyumu-ui.exe")).unwrap(), expected);
                }
                #[cfg(unix)]
                if installed {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                        0o755
                    );
                }
            }
        }

        #[test]
        fn install_in_child() {
            let Some(target) = env::var_os(TARGET_ENV) else {
                return;
            };
            let result = perform_update_at(None, Some("99.0.0"), false, Path::new(&target));
            match env::var("GYUMU_TEST_UPDATE_MODE").unwrap().as_str() {
                "tampered" => assert!(result.unwrap_err().to_string().contains("SHA-256 mismatch")),
                "missing" => assert!(result.unwrap_err().to_string().contains(CHECKSUMS)),
                mode => {
                    let result = result.unwrap();
                    assert!(result.updated);
                    assert!(!result.already_up_to_date);
                    assert_eq!(result.repo, MOCK_REPO);
                    assert_eq!(result.target_tag, "v99.0.0");
                    assert_eq!(result.installed_path, PathBuf::from(target));
                    assert_eq!(result.sha256.unwrap().len(), 64);
                    assert_eq!(result.ui_updated, cfg!(windows) && mode == "valid");
                    if mode == "locked-ui" {
                        assert!(
                            result.warnings[0]
                                .contains("Close GYUMU-UI and re-run gyumu update --force")
                        );
                    } else {
                        assert!(result.warnings.is_empty());
                    }
                }
            }
        }
    }
}
