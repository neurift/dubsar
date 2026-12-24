//! New versions. Nobody is asked and nothing is fetched unless a person wants it: `dubsar update`, the button in the
//! window, or `auto_update = true` in the config, which looks once a day.
//!
//! A release is one program per system and a list of their SHA-256 sums. The sums come from the same place as the
//! programs, so they catch a broken download, not a stolen account.
use crate::config::Config;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

const FROM: &str = "https://github.com/neurift/dubsar/releases/latest/download";
const LIST: &str = "release.txt";
const DAY: Duration = Duration::from_secs(86_400);

/// What this system's program is called in a release; `None` where none is built.
fn asset() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "dubsar-windows-x64.exe",
        ("linux", "x86_64") => "dubsar-linux-x64",
        ("macos", "aarch64") => "dubsar-macos-arm64",
        ("macos", "x86_64") => "dubsar-macos-x64",
        _ => return None,
    })
}

struct Release {
    version: String,
    sum: String,
}

/// `version 0.2.0`, then lines of `sum  name`.
fn read_list(text: &str, name: &str) -> Result<Release> {
    let mut lines = text.lines();
    let version = lines
        .next()
        .and_then(|l| l.strip_prefix("version "))
        .map(str::trim)
        .filter(|v| number(v).is_some())
        .context("the list of the release cannot be read")?;
    let sum = lines
        .filter_map(|l| l.split_once("  "))
        .find(|(_, n)| n.trim() == name)
        .map(|(s, _)| s.trim().to_lowercase())
        .filter(|s| s.len() == 64)
        .with_context(|| format!("release {version} has no program for this system"))?;
    Ok(Release {
        version: version.to_string(),
        sum,
    })
}

fn number(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.').map(|p| p.parse().ok());
    let all = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(all)
}

/// With the system's own curl: every Windows since 2018, macOS and nearly every Linux has it.
fn fetch(name: &str, to: Option<&Path>) -> Result<Vec<u8>> {
    let other = std::env::var("DUBSAR_UPDATE_FROM").ok(); // a mirror, or a directory in the tests
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--retry", "2", "--max-time", "300"]);
    if other.is_none() {
        cmd.args(["--proto", "=https", "--tlsv1.2"]);
    }
    if let Some(to) = to {
        cmd.arg("-o").arg(to);
    }
    cmd.arg(format!("{}/{name}", other.as_deref().unwrap_or(FROM)))
        .stdin(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // no console window
    let out = cmd.output().context("curl is needed to look for updates")?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        bail!("no release could be fetched: {}", why.trim());
    }
    Ok(out.stdout)
}

fn beside(exe: &Path, ending: &str) -> PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(ending);
    name.into()
}

/// Installs the newest release over this program. The version, if there was a newer one.
pub fn update() -> Result<Option<String>> {
    let name = asset().context("no program is built for this system; build it from the source")?;
    let list =
        String::from_utf8(fetch(LIST, None)?).context("the list of the release is no text")?;
    let release = read_list(&list, name)?;
    if number(&release.version) <= number(env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let exe = std::env::current_exe()?.canonicalize()?;
    let new = beside(&exe, &format!(".new-{}", std::process::id()));
    let done = fetch(name, Some(&new)).and_then(|_| {
        check(&new, &release)?;
        replace(&exe, &new)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    done?;
    Ok(Some(release.version))
}

/// It has to be the promised file, and it has to run here.
fn check(new: &Path, release: &Release) -> Result<()> {
    let sum = Sha256::digest(std::fs::read(new)?);
    let sum: String = sum.iter().map(|b| format!("{b:02x}")).collect();
    if sum != release.sum {
        bail!("the download is damaged; nothing was changed");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(new, std::fs::Permissions::from_mode(0o755))?;
    }
    let mut cmd = Command::new(new);
    cmd.arg("--version").stdin(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let out = cmd.output();
    let says = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if says.as_deref().ok() != Some(&format!("dubsar {}", release.version)) {
        bail!("the new version does not run on this computer; nothing was changed");
    }
    Ok(())
}

/// A running program cannot be overwritten on Windows, but it can be renamed.
fn replace(exe: &Path, new: &Path) -> Result<()> {
    clean(exe);
    let old = beside(exe, &format!(".old-{}", std::process::id()));
    std::fs::rename(exe, &old).with_context(|| format!("{} cannot be replaced", exe.display()))?;
    if let Err(e) = std::fs::rename(new, exe) {
        std::fs::rename(&old, exe)?;
        return Err(e.into());
    }
    let _ = std::fs::remove_file(&old); // on Windows only the next update can do this
    Ok(())
}

/// Removes what earlier updates left behind; what still runs stays.
fn clean(exe: &Path) {
    let (Some(dir), Some(name)) = (exe.parent(), exe.file_name()) else {
        return;
    };
    let start = format!("{}.old-", name.to_string_lossy());
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if f.file_name().to_string_lossy().starts_with(&start) {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

/// For the long running parts: looks once a day if the config allows it, and never disturbs anybody.
pub fn now_and_then(config: &Config) {
    if !config.auto_update {
        return;
    }
    let mark = config.database.with_extension("updated");
    let last = mark.metadata().and_then(|m| m.modified());
    if last.is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d < DAY)) {
        return;
    }
    let _ = std::fs::write(&mark, "");
    std::thread::spawn(move || {
        if let Err(e) = update() {
            let _ = std::fs::write(&mark, format!("{e:#}\n"));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists() {
        let sum = "A".repeat(64);
        let text = format!("version 1.10.0\n{sum}  dubsar-x\nshort  dubsar-y\n");
        let r = read_list(&text, "dubsar-x").ok().unwrap();
        assert_eq!((r.version.as_str(), r.sum), ("1.10.0", "a".repeat(64)));
        assert!(read_list(&text, "dubsar-y").is_err());
        assert!(read_list(&text, "dubsar-z").is_err());
        assert!(read_list("<html>", "dubsar-x").is_err());
        assert!(number("1.10.0") > number("1.9.9"));
        assert!(
            number("1.0").is_none() && number("1.0.0.0").is_none() && number("1.0.x").is_none()
        );
    }
}
