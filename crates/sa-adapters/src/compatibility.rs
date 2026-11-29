//! Compatibility evidence used by the catalog. Unknown versions stay usable.
use crate::{cache_policy, deepseek, proc::capture, sys::Sys};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compatibility {
    Verified,
    Unverified,
    Broken,
}

const BROKEN: &[(&str, &str)] = &[];

pub fn classify(agent: &str, version: &str) -> Compatibility {
    if BROKEN.contains(&(agent, version)) {
        Compatibility::Broken
    } else if (agent == "claude" && cache_policy::supported(version))
        || (agent == "deepseek" && deepseek::SUPPORTED_VERSIONS.contains(&version))
    {
        Compatibility::Verified
    } else {
        Compatibility::Unverified
    }
}

fn stable_version(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.split('.');
    let triple = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    parts.next().is_none().then_some(triple)
}

pub(crate) fn info(agent: &str, version: Option<String>) -> Value {
    let version_str = version.as_deref().unwrap_or("");
    let mut value = json!({"compatibility":classify(agent, version_str), "version":version});
    if agent == "codex" {
        // Verified together against the stable 0.172.0 app-server JSON schema.
        // Unknown and prerelease versions keep the legacy handshake.
        let supported = stable_version(version_str).is_some_and(|v| v >= (0, 172, 0));
        value["features"] =
            json!({"granularApproval":supported,"optOutNotificationMethods":supported});
    }
    value
}

pub(crate) fn detect(
    agent: &'static str,
    sys: Sys,
    exe: Option<PathBuf>,
) -> BoxFuture<'static, Value> {
    Box::pin(async move {
        detect_with_cancel(agent, &sys, exe.as_deref(), &CancellationToken::new()).await
    })
}

pub(crate) async fn detect_with_cancel(
    agent: &str,
    sys: &Sys,
    exe: Option<&std::path::Path>,
    cancel: &CancellationToken,
) -> Value {
    let mut version = None;
    if let Some(exe) = exe
        && let Ok(output) = capture(
            exe,
            &["--version".into()],
            &sys.home,
            sys,
            "",
            Duration::from_secs(8),
            cancel,
        )
        .await
    {
        let output = if agent == "codex" {
            output.trim().strip_prefix("codex-cli ").unwrap_or("")
        } else {
            output.trim()
        };
        version = output
            .split_whitespace()
            .map(|s| s.trim_start_matches('v'))
            .find(|s| {
                s.len() <= 80
                    && s.starts_with(|c: char| c.is_ascii_digit())
                    && s.contains('.')
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c))
            })
            .map(str::to_owned);
    }
    info(agent, version)
}

/// One locally configured model; effort capability must come from discovery.
pub(crate) fn local(route: Value, available: bool) -> Value {
    json!({"providers":[{"id": route["provider"], "models":[{"id":route["model"]}]}],
        "modes":[{"id":"cli","available":available}], "default":route})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codex_wire_features_require_a_verified_stable_version() {
        for (version, enabled) in [
            (None, false), (Some("0.171.9"), false), (Some("0.172.0-alpha.1"), false),
            (Some("0.172.0"), true), (Some("0.173.1"), true), (Some("bad.version"), false),
        ] {
            let features = &info("codex", version.map(str::to_owned))["features"];
            assert_eq!(features["granularApproval"], enabled);
            assert_eq!(features["optOutNotificationMethods"], enabled);
        }
    }

    #[test]
    fn version_evidence() {
        assert_eq!(classify("claude", "2.1.241"), Compatibility::Unverified);
        assert_eq!(classify("claude", "2.1.242"), Compatibility::Verified);
        assert_eq!(
            classify("deepseek", deepseek::VERSION),
            Compatibility::Verified
        );
        assert_eq!(classify("codex", "2.1.242"), Compatibility::Unverified);
        assert_eq!(classify("antigravity", ""), Compatibility::Unverified);
    }
}
