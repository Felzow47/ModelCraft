//! Auto-update from GitHub releases (Windows). At startup a background check asks GitHub for the
//! latest release; when it is newer the app offers it, and on accept downloads the matching asset
//! (installer when installed, portable exe otherwise), swaps it in and relaunches.
//! Uses the curl.exe shipped with Windows 10+ so no HTTP/TLS crate is needed.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const API: &str = "https://api.github.com/repos/Felzow47/ModelCraft/releases/latest";
/// Commit this exe was built from: set by GitHub Actions, absent in local builds. CI republishes a
/// release under the same version for every push to main, so the commit tells a rebuild apart.
const BUILD: Option<&str> = option_env!("GITHUB_SHA");

#[derive(Clone)]
pub struct Release {
    pub version: String,
    url: String,
    size: u64,
}

#[derive(Clone, Default)]
pub enum State {
    #[default]
    Idle,
    Available(Release),
    Downloading(String),
    Failed(String),
    Dismissed,
}

pub type Shared = Arc<Mutex<State>>;

/// Starts the background check (Windows release builds only); `ctx` is repainted when it answers.
pub fn spawn_check(ctx: &egui::Context) -> Shared {
    let st: Shared = Default::default();
    if cfg!(windows) && !cfg!(debug_assertions) {
        let (st2, ctx) = (st.clone(), ctx.clone());
        std::thread::spawn(move || {
            cleanup_old();
            match check() {
                Ok(Some(r)) => *st2.lock().unwrap() = State::Available(r),
                Ok(None) => {}
                Err(e) => log::info!("vérification de mise à jour : {e}"),
            }
            ctx.request_repaint();
        });
    }
    st
}

/// Downloads and installs `r` in the background; on success the app relaunches and this process exits.
pub fn apply(st: &Shared, r: Release, ctx: &egui::Context) {
    *st.lock().unwrap() = State::Downloading(r.version.clone());
    let (st, ctx) = (st.clone(), ctx.clone());
    std::thread::spawn(move || {
        if let Err(e) = install(&r) {
            *st.lock().unwrap() = State::Failed(e);
            ctx.request_repaint();
        }
    });
}

fn curl() -> Command {
    let mut c = Command::new("curl.exe");
    c.args(["-sSfL", "--retry", "2", "-H", "User-Agent: ModelCraft"]);
    no_window(&mut c);
    c
}

fn no_window(_c: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        _c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
}

fn exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| e.to_string())
}

/// The Inno Setup uninstaller sits next to an installed exe, never next to the portable one.
fn installed(exe: &Path) -> bool {
    exe.with_file_name("unins000.exe").exists()
}

fn check() -> Result<Option<Release>, String> {
    let out = curl().arg(API).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let mut version = j["tag_name"].as_str().unwrap_or_default().trim_start_matches('v').to_string();
    let commit = j["target_commitish"].as_str().unwrap_or_default();
    if rebuilt(&version, commit, crate::branding::VERSION, BUILD) {
        version = format!("{version}+{}", &commit[..7]);
    } else if !newer(&version, crate::branding::VERSION) {
        return Ok(None);
    }
    let setup = installed(&exe()?);
    let asset = j["assets"].as_array().into_iter().flatten().find(|a| {
        let n = a["name"].as_str().unwrap_or_default();
        if setup { n.starts_with("ModelCraft-Setup-") && n.ends_with(".exe") } else { n.ends_with("-portable.exe") }
    });
    Ok(asset.and_then(|a| Some(Release { version, url: a["browser_download_url"].as_str()?.to_string(), size: a["size"].as_u64().unwrap_or(0) })))
}

fn newer(remote: &str, local: &str) -> bool {
    let parse = |s: &str| s.split('.').map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    !remote.is_empty() && parse(remote) > parse(local)
}

/// Same version as ours but built from another commit (only known for CI builds).
fn rebuilt(remote: &str, commit: &str, local: &str, build: Option<&str>) -> bool {
    let full = |c: &str| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit());
    remote == local && full(commit) && build.is_some_and(|b| full(b) && !b.eq_ignore_ascii_case(commit))
}

fn download(r: &Release, to: &Path) -> Result<(), String> {
    let out = curl().arg("-o").arg(to).arg(&r.url).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    // the file must be a full Windows executable before it replaces anything
    let mut head = [0u8; 2];
    let ok = std::fs::File::open(to).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head)).is_ok() && head == *b"MZ";
    let len = std::fs::metadata(to).map(|m| m.len()).unwrap_or(0);
    if !ok || (r.size > 0 && len != r.size) {
        let _ = std::fs::remove_file(to);
        return Err("fichier téléchargé invalide".into());
    }
    Ok(())
}

fn install(r: &Release) -> Result<(), String> {
    let exe = exe()?;
    if installed(&exe) {
        let setup = std::env::temp_dir().join(format!("ModelCraft-Setup-{}.exe", r.version));
        download(r, &setup)?;
        // the installer waits for this process to go (Restart Manager), then cmd relaunches the app
        let mut c = Command::new("cmd.exe");
        let line = format!(r#"/S /C "start "" /wait "{}" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART & start "" "{}"""#, setup.display(), exe.display());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::raw_arg(&mut c, line);
        #[cfg(not(windows))]
        c.arg(line);
        no_window(&mut c);
        c.spawn().map_err(|e| e.to_string())?;
    } else {
        // Windows lets a running exe be renamed: park it as .old, put the new one in its place
        let new = exe.with_extension("exe.new");
        download(r, &new)?;
        let old = exe.with_extension("exe.old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&exe, &old).map_err(|e| e.to_string())?;
        if let Err(e) = std::fs::rename(&new, &exe) {
            let _ = std::fs::rename(&old, &exe);
            return Err(e.to_string());
        }
        Command::new(&exe).spawn().map_err(|e| e.to_string())?;
    }
    std::process::exit(0)
}

/// Removes the exe a portable update left behind; retried because the old process may still be closing.
fn cleanup_old() {
    let Ok(old) = exe().map(|e| e.with_extension("exe.old")) else { return };
    for _ in 0..20 {
        if !old.exists() || std::fs::remove_file(&old).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_order() {
        assert!(super::newer("0.4.32", "0.4.31"));
        assert!(super::newer("0.10.0", "0.9.9"));
        assert!(super::newer("1.0", "0.9.9"));
        assert!(!super::newer("0.4.31", "0.4.31"));
        assert!(!super::newer("0.4.30", "0.4.31"));
        assert!(!super::newer("", "0.4.31"));
    }

    #[test]
    fn same_version_rebuild() {
        let (a, b) = ("70908b98b12681cdc47f8b2aa336d81049b256f2", "9ffacea0000000000000000000000000000000ab");
        assert!(super::rebuilt("0.4.32", a, "0.4.32", Some(b)));
        assert!(!super::rebuilt("0.4.32", a, "0.4.32", Some(a)));
        assert!(!super::rebuilt("0.4.32", a, "0.4.32", None));
        assert!(!super::rebuilt("0.4.32", "main", "0.4.32", Some(b)));
        assert!(!super::rebuilt("0.4.33", a, "0.4.32", Some(b)));
    }
}
