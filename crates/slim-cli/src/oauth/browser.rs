use std::sync::Arc;

use super::OAuthError;

pub trait BrowserLauncher: Send + Sync {
    fn open(&self, url: &str) -> Result<(), OAuthError>;
}

/// Validates that an OAuth/verification URL is safe to hand to an OS browser launcher
/// (`https://`, or loopback `http://` without control/whitespace characters) (`OA-1`).
pub fn validate_browser_url(url: &str) -> Result<(), OAuthError> {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(OAuthError::Browser);
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| OAuthError::Browser)?;
    match parsed.scheme() {
        "https" if parsed.host_str().is_some_and(|h| !h.is_empty()) => Ok(()),
        "http"
            if parsed.host_str().is_some_and(|h| {
                h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "[::1]" || h == "::1"
            }) =>
        {
            Ok(())
        }
        _ => Err(OAuthError::Browser),
    }
}

pub(super) async fn open_async(
    browser: Arc<dyn BrowserLauncher>,
    url: String,
) -> Result<(), OAuthError> {
    validate_browser_url(&url)?;
    tokio::task::spawn_blocking(move || browser.open(&url))
        .await
        .map_err(|_| OAuthError::Browser)?
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemBrowser;

impl BrowserLauncher for SystemBrowser {
    fn open(&self, url: &str) -> Result<(), OAuthError> {
        validate_browser_url(url)?;
        open_system_browser(url)
    }
}

#[cfg(windows)]
fn open_system_browser(url: &str) -> Result<(), OAuthError> {
    use std::iter::once;
    use std::ptr;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation = "open".encode_utf16().chain(once(0)).collect::<Vec<_>>();
    let url = url.encode_utf16().chain(once(0)).collect::<Vec<_>>();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            url.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if result <= 32 {
        Err(OAuthError::Browser)
    } else {
        Ok(())
    }
}

/// `open` (macOS) or `xdg-open` hands the URL to the default browser and
/// returns at once; the URL is an argument, never shell text.
#[cfg(not(windows))]
fn open_system_browser(url: &str) -> Result<(), OAuthError> {
    use std::process::{Command, Stdio};

    let program = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let status = Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| OAuthError::Browser)?;
    if status.success() {
        Ok(())
    } else {
        Err(OAuthError::Browser)
    }
}
