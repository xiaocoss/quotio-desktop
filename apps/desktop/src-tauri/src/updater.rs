use std::time::Duration;

use serde::Serialize;
use tauri::{Manager, ResourceId, Url, Webview};
use tauri_plugin_updater::{Config, UpdaterExt};

const RELEASES: &str = "https://github.com/xiaocoss/quotio-desktop/releases/";
const MANIFEST: &str = "latest/download/latest.json";

#[derive(Serialize)]
struct Source {
    host: String,
    rid: ResourceId,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateInfo {
    current_version: String,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    raw_json: serde_json::Value,
    sources: Vec<Source>,
}

// Older manifests wrap the GitHub URL in a proxy prefix. Only re-route public
// assets of this repository. Never forward query strings or private URLs.
fn download_urls(announced: &Url, preferred: &Url, endpoints: &[Url]) -> Vec<Url> {
    let original = || vec![announced.clone()];
    let Some((prefix, path)) = announced.as_str().split_once(RELEASES) else {
        return original();
    };
    if announced.scheme() != "https"
        || !announced.username().is_empty()
        || announced.password().is_some()
        || announced.query().is_some()
        || announced.fragment().is_some()
        || (!prefix.is_empty() && !prefix.ends_with('/'))
        || !path.starts_with("download/")
    {
        return original();
    }

    let from_endpoint = |endpoint: &Url| {
        let base = endpoint.as_str().strip_suffix(MANIFEST)?;
        if endpoint.scheme() != "https" || !base.ends_with(RELEASES) {
            return None;
        }
        format!("{base}{path}").parse::<Url>().ok()
    };
    let mut urls = Vec::new();
    // Try the route that actually served the manifest, then GitHub itself.
    for url in from_endpoint(preferred)
        .into_iter()
        .chain(format!("{RELEASES}{path}").parse::<Url>().ok())
        .chain([announced.clone()])
        .chain(endpoints.iter().filter_map(from_endpoint))
    {
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

#[tauri::command]
pub(crate) async fn check_app_update<R: tauri::Runtime>(
    webview: Webview<R>,
) -> tauri_plugin_updater::Result<Option<UpdateInfo>> {
    let settings = webview
        .config()
        .plugins
        .0
        .get("updater")
        .ok_or(tauri_plugin_updater::Error::EmptyEndpoints)?;
    let config: Config = serde_json::from_value(settings.clone())?;
    let mut last_error = tauri_plugin_updater::Error::EmptyEndpoints;
    for endpoint in &config.endpoints {
        // One endpoint per check also handles mirrors returning an HTML error
        // page with HTTP 200, which would otherwise abort the whole check.
        let updater = webview
            .updater_builder()
            .endpoints(vec![endpoint.clone()])?
            .timeout(Duration::from_secs(15))
            .configure_client(|client| {
                client
                    .connect_timeout(Duration::from_secs(8))
                    .read_timeout(Duration::from_secs(30))
            })
            .build()?;
        let update = match updater.check().await {
            Ok(Some(update)) => update,
            Ok(None) => return Ok(None),
            Err(error) => {
                last_error = error;
                continue;
            }
        };

        // Keep the plugin's version, platform, signature and public key on each
        // native handle. The webview can select a handle, never supply a URL.
        let sources = download_urls(&update.download_url, endpoint, &config.endpoints)
            .into_iter()
            .map(|url| {
                let mut candidate = update.clone();
                let host = url.host_str().unwrap_or_default().to_owned();
                candidate.download_url = url;
                let rid = webview.resources_table().add(candidate);
                Source { host, rid }
            })
            .collect();
        return Ok(Some(UpdateInfo {
            current_version: update.current_version,
            version: update.version,
            body: update.body,
            raw_json: update.raw_json,
            sources,
        }));
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoints() -> Vec<Url> {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        serde_json::from_value::<Config>(config["plugins"]["updater"].clone())
            .unwrap()
            .endpoints
    }

    #[test]
    fn old_mirrored_msi_uses_working_direct_route_without_double_prefix() {
        let endpoints = endpoints();
        let direct = format!("{RELEASES}download/v0.7.15/Quotio_0.7.15_x64_en-US.msi");
        let old = format!("https://ghfast.top/{direct}").parse().unwrap();
        let urls = download_urls(&old, &endpoints[2], &endpoints);
        assert_eq!(urls.len(), 3);
        assert_eq!(urls[0].as_str(), direct);
        assert_eq!(urls[1], old);
        assert_eq!(urls[2].as_str(), format!("https://gh.ddlc.top/{direct}"));
    }

    #[test]
    fn direct_manifest_prefers_working_mirror_then_github_and_remaining_mirror() {
        let endpoints = endpoints();
        let direct = format!("{RELEASES}download/v1.0.0/Quotio_universal.app.tar.gz");
        let urls = download_urls(&direct.parse().unwrap(), &endpoints[1], &endpoints);
        assert_eq!(urls.len(), 3);
        assert_eq!(urls[0].as_str(), format!("https://gh.ddlc.top/{direct}"));
        assert_eq!(urls[1].as_str(), direct);
        assert_eq!(urls[2].as_str(), format!("https://ghfast.top/{direct}"));
    }

    #[test]
    fn unrelated_or_private_urls_are_not_copied_to_mirrors() {
        let endpoints = endpoints();
        for url in [
            "https://github.com/other/repo/releases/download/v1/app.msi".to_owned(),
            format!("{RELEASES}download/v1/app.msi?token=private"),
            format!("https://example.org/?next={RELEASES}download/v1/app.msi"),
        ] {
            let url = url.parse().unwrap();
            assert_eq!(download_urls(&url, &endpoints[0], &endpoints), vec![url]);
        }
    }
}
