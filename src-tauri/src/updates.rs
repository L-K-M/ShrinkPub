//! Lightweight "is there a newer release on GitHub?" check.
//!
//! Mirrors the in-app update notice used by the sibling apps: it only *tells* the user
//! a newer version exists and links them to the GitHub release page — it never
//! downloads or installs anything (no Tauri updater plugin). The check runs in Rust so
//! it needs no CSP/`connect-src` changes and no extra dependency (reuses `reqwest`).
//!
//! To reuse in another app, copy this file, set `OWNER`/`REPO`, register
//! `updates::check_self_update` in the Tauri `invoke_handler`, and add the frontend
//! `updateChecker.ts` + `UpdateNotice.svelte`.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The GitHub repository whose releases are checked.
const OWNER: &str = "L-K-M";
const REPO: &str = "ShrinkPub";

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    body: Option<String>,
    #[serde(default)]
    draft: bool,
}

/// What the frontend needs to show the notice. `None` from the command means "no newer
/// release" (or the check couldn't run); the UI then shows nothing.
#[derive(Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
    pub notes: Option<String>,
}

/// Asks GitHub for the latest published release and returns it only when it's
/// newer than the running app (`CARGO_PKG_VERSION`, kept in step with the release
/// tag by `scripts/release.sh`). A missing release is `None`; any network or parse
/// failure is reported as an error string, which the frontend treats as "nothing to
/// show".
#[tauri::command]
pub async fn check_self_update() -> Result<Option<UpdateInfo>, String> {
    check(&http_client(CHECK_TIMEOUT)?, &latest_release_url()).await
}

/// How long one check may take, connection included. Without a limit a connection
/// that is accepted and never answered holds the request until the operating system
/// gives up on it, minutes later.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

fn latest_release_url() -> String {
    format!("https://api.github.com/repos/{OWNER}/{REPO}/releases/latest")
}

/// A client for the check. GitHub's API requires a User-Agent.
fn http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!(
            env!("CARGO_PKG_NAME"),
            "/",
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())
}

/// The newer release at `endpoint`, or `None` when there is none.
async fn check(client: &reqwest::Client, endpoint: &str) -> Result<Option<UpdateInfo>, String> {
    let response = client
        .get(endpoint)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None); // the repo has no published release yet
    }
    if !response.status().is_success() {
        return Err(format!(
            "GitHub returned HTTP {}",
            response.status().as_u16()
        ));
    }

    let release: GitHubRelease = response.json().await.map_err(|e| e.to_string())?;
    if release.draft {
        return Ok(None);
    }

    if is_newer(&release.tag_name, env!("CARGO_PKG_VERSION")) {
        Ok(Some(UpdateInfo {
            version: normalize(&release.tag_name),
            url: release.html_url,
            notes: release.body.filter(|b| !b.trim().is_empty()),
        }))
    } else {
        Ok(None)
    }
}

/// Opens a release page in the user's default browser. Restricted to http(s) so the
/// frontend can only ever hand it a web link. Bundled here so this update feature is a
/// self-contained drop-in (no dependency on the app's own URL-opener command).
#[tauri::command]
pub fn open_release_url(url: String) -> Result<(), String> {
    let lower = url.to_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err("Only http(s) URLs may be opened".to_string());
    }
    open::that(&url).map_err(|e| e.to_string())
}

/// Drops a leading `v`/`V` (Git tags) leaving the bare version.
fn normalize(version: &str) -> String {
    version.trim_start_matches(['v', 'V']).to_string()
}

/// Numeric, component-wise "is `latest` a higher version than `current`?" — so `1.10`
/// beats `1.9` and `1.2` equals `1.2.0`. A `+build` suffix is ignored. A pre-release
/// suffix (`-rc.1`) only matters when both numbers are the same: the release is then
/// newer than its pre-release, so somebody who installed `2.1.0-rc.1` is told about
/// `2.1.0`.
fn is_newer(latest: &str, current: &str) -> bool {
    fn parts(number: &str) -> Vec<u64> {
        number
            .split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    }

    let (latest_number, latest_pre_release) = split_version(latest);
    let (current_number, current_pre_release) = split_version(current);
    let (a, b) = (parts(latest_number), parts(current_number));
    for i in 0..a.len().max(b.len()) {
        let (l, r) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if l != r {
            return l > r;
        }
    }

    latest_pre_release.is_none() && current_pre_release.is_some()
}

/// Splits a version into its number and its pre-release part, if it has one.
/// Build metadata after a `+` is dropped.
fn split_version(version: &str) -> (&str, Option<&str>) {
    let version = version.trim_start_matches(['v', 'V']);
    match version.find(['-', '+']) {
        Some(at) => {
            let pre_release = version.as_bytes()[at] == b'-';
            (&version[..at], pre_release.then_some(&version[at + 1..]))
        }
        None => (version, None),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::{check, http_client, is_newer};

    #[test]
    fn a_check_against_a_server_that_never_answers_ends() {
        // Accepts the connection and holds it open without a word.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (held, _) = listener.accept().unwrap();
            // The connection stays open until the process ends.
            let _held = held;
            loop {
                std::thread::park();
            }
        });
        let client = http_client(Duration::from_millis(300)).unwrap();
        let endpoint = format!("http://{address}/releases/latest");

        let (sent, received) = mpsc::channel();
        tauri::async_runtime::spawn(async move {
            let result = check(&client, &endpoint).await;
            let _ = sent.send(result.map(|_| ()).unwrap_err());
        });

        // Five seconds is far longer than the check may take, and short enough
        // to notice a check that never ends.
        assert!(
            received.recv_timeout(Duration::from_secs(5)).is_ok(),
            "the check is still waiting five seconds after it began"
        );
    }

    #[test]
    fn the_release_after_a_pre_release_is_newer() {
        assert!(is_newer("v2.1.0", "2.1.0-rc.1"));
        assert!(is_newer("v2.1.0", "2.1.0-beta.2+build.5"));
        // A pre-release is not newer than the release of the same number, and
        // one pre-release does not count as newer than another.
        assert!(!is_newer("v2.1.0-rc.2", "2.1.0-rc.1"));
        assert!(!is_newer("v2.1.0-rc.1", "2.1.0"));
    }

    #[test]
    fn compares_versions_numerically() {
        assert!(is_newer("v1.10.0", "1.9.0"));
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("1.0.1", "1.0.0"));
        assert!(!is_newer("1.2", "1.2.0")); // equal
        assert!(!is_newer("1.0.0", "1.0.0"));
        assert!(!is_newer("0.9.0", "1.0.0"));
    }
}
