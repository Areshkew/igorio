//! Updates from the GitHub releases. Once a day a worker asks GitHub for the latest release
//! and compares its tag with this build's version. When it is newer the tray menu offers it.
//! On that pick a worker downloads the installer and its SHA-256 checksum (two assets of the
//! release), checks the installer against the checksum and runs it silently. The installer
//! closes Igorio, updates it and starts it again (`/UPDATE=1`, see `installer/Igorio.iss`).

use std::fs;
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};

/// GitHub's answer for the newest release that is not a draft or a prerelease.
const LATEST: &str = "https://api.github.com/repos/Areshkew/igorio/releases/latest";
/// Assets are taken only from this repository's releases, over HTTPS. GitHub redirects them
/// to its download host, also over HTTPS.
const DOWNLOADS: &str = "https://github.com/Areshkew/igorio/releases/download/";
pub const SETUP_ASSET: &str = "Igorio-Setup.exe";
/// The installer's SHA-256 as hex, as `Get-FileHash` or `sha256sum` writes it.
pub const SUM_ASSET: &str = "Igorio-Setup.exe.sha256";
/// What Setup is run with: no windows, no questions, then Igorio starts again.
const SETUP_ARGS: &str = "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /UPDATE=1";
/// The first check comes a little after start, so it does not slow it down.
const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// The most read from one answer: the release data is a few kB, the installer a few MB.
const MAX_RELEASE: usize = 1 << 20;
const MAX_SUM: usize = 4096;
const MAX_SETUP: usize = 256 << 20;

/// A release newer than this build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// The tag without its `v`, such as `0.2.0`.
    pub version: String,
    setup: String,
    sum: String,
}

/// What the tray should tell the user.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// A newer version, the first time it is seen.
    Found(String),
    /// The update did not install. The sentence says why.
    Failed(String),
}

enum Job {
    Check(JoinHandle<Result<Option<Release>, String>>),
    Install(JoinHandle<Result<(), String>>),
}

pub struct Updater {
    job: Option<Job>,
    next_check: Instant,
    release: Option<Release>,
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

impl Updater {
    pub fn new() -> Self {
        Self {
            job: None,
            next_check: Instant::now() + FIRST_CHECK,
            release: None,
        }
    }

    /// Collects a finished check or install and starts the daily check when it is due.
    pub fn poll(&mut self) -> Option<Event> {
        let mut event = None;
        if self.job.as_ref().is_some_and(Job::is_finished) {
            match self.job.take() {
                Some(Job::Check(worker)) => match worker.join() {
                    Ok(Ok(Some(release))) => {
                        if self.release.as_ref() != Some(&release) {
                            event = Some(Event::Found(release.version.clone()));
                        }
                        self.release = Some(release);
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(error)) => eprintln!("update check: {error}"),
                    Err(_) => eprintln!("update check: the worker stopped"),
                },
                Some(Job::Install(worker)) => {
                    let error = worker
                        .join()
                        .unwrap_or_else(|_| Err("the worker stopped".into()));
                    event = error.err().map(Event::Failed);
                }
                None => {}
            }
        }
        if self.job.is_none() && Instant::now() >= self.next_check {
            self.next_check = Instant::now() + CHECK_EVERY;
            self.job = Some(Job::Check(thread::spawn(|| {
                check(env!("CARGO_PKG_VERSION"))
            })));
        }
        event
    }

    /// The tray menu line, and whether it can be picked (not while an update installs).
    pub fn menu(&self) -> Option<(String, bool)> {
        let release = self.release.as_ref()?;
        Some(if self.installing() {
            (format!("Updating to {}…", release.version), false)
        } else {
            (format!("Update to {}…", release.version), true)
        })
    }

    /// Downloads the newer release and runs its installer, in a worker.
    pub fn install(&mut self) {
        let Some(release) = self.release.clone() else {
            return;
        };
        if !self.installing() {
            self.job = Some(Job::Install(thread::spawn(move || install(&release))));
        }
    }

    fn installing(&self) -> bool {
        matches!(self.job, Some(Job::Install(_)))
    }
}

impl Job {
    fn is_finished(&self) -> bool {
        match self {
            Job::Check(worker) => worker.is_finished(),
            Job::Install(worker) => worker.is_finished(),
        }
    }
}

/// The latest release when it is newer than `current`.
fn check(current: &str) -> Result<Option<Release>, String> {
    let release = parse_release(&get(LATEST, MAX_RELEASE)?)?;
    Ok(newer(&release.version, current).then_some(release))
}

/// The release in GitHub's JSON. Both assets must be there.
pub fn parse_release(json: &[u8]) -> Result<Release, String> {
    let value: serde_json::Value =
        serde_json::from_slice(json).map_err(|e| format!("the release data is not JSON: {e}"))?;
    let tag = value["tag_name"].as_str().ok_or("the release has no tag")?;
    let asset = |name: &str| {
        value["assets"]
            .as_array()?
            .iter()
            .find(|asset| asset["name"] == name)?["browser_download_url"]
            .as_str()
            .filter(|url| url.starts_with(DOWNLOADS))
            .map(str::to_string)
    };
    Ok(Release {
        version: tag.trim_start_matches('v').to_string(),
        setup: asset(SETUP_ASSET).ok_or(format!("the release has no {SETUP_ASSET}"))?,
        sum: asset(SUM_ASSET).ok_or(format!("the release has no {SUM_ASSET}"))?,
    })
}

/// Whether version `found` is newer than `current`. Both are numbers with dots, `found` may
/// start with `v`; anything else is never newer.
pub fn newer(found: &str, current: &str) -> bool {
    let parts = |version: &str| -> Option<Vec<u64>> {
        version
            .trim_start_matches('v')
            .split('.')
            .map(|part| part.parse().ok())
            .collect()
    };
    matches!((parts(found), parts(current)), (Some(found), Some(current)) if found > current)
}

/// The SHA-256 at the start of a checksum file (64 hex digits; a file name may follow).
pub fn parse_sum(text: &str) -> Option<[u8; 32]> {
    let hex = text.split_whitespace().next()?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut sum = [0; 32];
    for (i, byte) in sum.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(sum)
}

pub fn sha256(data: &[u8]) -> Result<[u8; 32], String> {
    let mut sum = [0; 32];
    // SAFETY: the SHA-256 pseudo-handle needs no setup; both slices are valid for the call.
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut sum) }
        .ok()
        .map_err(|e| format!("could not hash the installer: {e}"))?;
    Ok(sum)
}

/// Downloads and checks the installer, then runs it and waits for it. On success the
/// installer has closed this process before the wait ends.
fn install(release: &Release) -> Result<(), String> {
    let sum = get(&release.sum, MAX_SUM)?;
    let sum = parse_sum(&String::from_utf8_lossy(&sum))
        .ok_or("its checksum file holds no SHA-256 checksum")?;
    let setup = get(&release.setup, MAX_SETUP)?;
    if sha256(&setup)? != sum {
        return Err("the download does not match its checksum".into());
    }
    let folder = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or("LOCALAPPDATA is not set")?
        .join("Igorio")
        .join("updates");
    let path = folder.join(SETUP_ASSET);
    fs::create_dir_all(&folder)
        .and_then(|()| fs::write(&path, &setup))
        .map_err(|e| format!("could not save the installer: {e}"))?;
    run(&path)
}

/// Runs Setup and waits for it. Setup asks Windows for administrator rights itself.
fn run(setup: &Path) -> Result<(), String> {
    let file = HSTRING::from(setup.as_os_str());
    let args = HSTRING::from(SETUP_ARGS);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: ShellExecuteEx wants COM on its thread; this worker has nothing else on it. The
    // strings outlive the call, and the process handle it returns is closed below.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        ShellExecuteExW(&mut info).map_err(|e| format!("could not start the installer: {e}"))?;
        if info.hProcess.is_invalid() {
            return Ok(());
        }
        let waited = WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 0;
        let read = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        if waited != WAIT_OBJECT_0 || read.is_err() {
            return Ok(());
        }
        match code {
            0 => Ok(()),
            // Also when the administrator prompt was turned down.
            2 => Err("it was cancelled".into()),
            code => Err(format!(
                "Setup stopped with code {code}; its log is in %TEMP%"
            )),
        }
    }
}

/// A WinHTTP handle, closed on drop.
struct Handle(*mut core::ffi::c_void);

impl Handle {
    fn new(handle: *mut core::ffi::c_void, what: &str) -> Result<Self, String> {
        if handle.is_null() {
            Err(format!("{what}: {}", windows::core::Error::from_thread()))
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle came from WinHTTP and is closed once.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// The body of an HTTPS GET, following redirects. Fails on a status other than 200 and on a
/// body longer than `limit`.
fn get(url: &str, limit: usize) -> Result<Vec<u8>, String> {
    let rest = url.strip_prefix("https://").ok_or("not an HTTPS address")?;
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, path) = (
        HSTRING::from(host),
        HSTRING::from(if path.is_empty() { "/" } else { path }),
    );
    let fail = |what: &'static str| move |e: windows::core::Error| format!("{what}: {e}");
    // SAFETY: every handle is checked before use and closed by `Handle`; the buffers outlive
    // the calls that fill them.
    unsafe {
        let session = Handle::new(
            WinHttpOpen(
                w!("Igorio"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ),
            "could not open WinHTTP",
        )?;
        WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 30_000).map_err(fail("timeouts"))?;
        let connection = Handle::new(
            WinHttpConnect(session.0, &host, INTERNET_DEFAULT_HTTPS_PORT, 0),
            "could not connect",
        )?;
        let request = Handle::new(
            WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &path,
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ),
            "could not make the request",
        )?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)
            .map_err(fail("could not reach GitHub"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(fail("no answer from GitHub"))?;
        let (mut status, mut size) = (0u32, 4u32);
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut size,
            std::ptr::null_mut(),
        )
        .map_err(fail("no status from GitHub"))?;
        if status != 200 {
            return Err(format!("GitHub answered {status}"));
        }
        let mut body = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0;
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut read,
            )
            .map_err(fail("the download stopped"))?;
            if read == 0 {
                return Ok(body);
            }
            body.extend_from_slice(&chunk[..read as usize]);
            if body.len() > limit {
                return Err("the download is too large".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_higher_version_is_newer() {
        assert!(newer("v0.2.0", "0.1.0"));
        assert!(newer("0.1.1", "0.1.0"));
        assert!(newer("v1.0.0", "0.9.9"));
        assert!(newer("v0.10.0", "0.9.0"));
        assert!(!newer("v0.1.0", "0.1.0"));
        assert!(!newer("v0.0.9", "0.1.0"));
        assert!(!newer("v0.2.0-beta", "0.1.0"));
        assert!(!newer("latest", "0.1.0"));
    }

    #[test]
    fn checksum_files_are_read() {
        let hex = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
        let sum = parse_sum(&format!("{hex}  Igorio-Setup.exe\n")).unwrap();
        assert_eq!(sum[0], 0xba);
        assert_eq!(sum[31], 0xad);
        assert_eq!(parse_sum(&hex.to_lowercase()), Some(sum));
        assert_eq!(parse_sum(&hex[..62]), None);
        assert_eq!(parse_sum(&hex.replace('B', "g")), None);
        assert_eq!(parse_sum(""), None);
    }

    #[test]
    fn sha256_matches_the_standard() {
        let sum =
            parse_sum("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").unwrap();
        assert_eq!(sha256(b"abc").unwrap(), sum);
    }

    #[test]
    fn releases_need_both_assets_from_this_repository() {
        let release = |assets: &str| format!(r#"{{"tag_name": "v0.2.0", "assets": [{assets}]}}"#);
        let asset = |name: &str, url: &str| {
            format!(r#"{{"name": "{name}", "browser_download_url": "{url}"}}"#)
        };
        let setup = asset(SETUP_ASSET, &format!("{DOWNLOADS}v0.2.0/{SETUP_ASSET}"));
        let sum = asset(SUM_ASSET, &format!("{DOWNLOADS}v0.2.0/{SUM_ASSET}"));
        let found = parse_release(release(&format!("{setup}, {sum}")).as_bytes()).unwrap();
        assert_eq!(found.version, "0.2.0");
        assert_eq!(found.setup, format!("{DOWNLOADS}v0.2.0/{SETUP_ASSET}"));
        assert!(parse_release(release(&setup).as_bytes()).is_err());
        let elsewhere = asset(SETUP_ASSET, "https://example.com/Igorio-Setup.exe");
        assert!(parse_release(release(&format!("{elsewhere}, {sum}")).as_bytes()).is_err());
        assert!(parse_release(b"not json").is_err());
    }
}
