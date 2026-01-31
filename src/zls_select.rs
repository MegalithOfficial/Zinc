use semver::Version;
use serde_json::Value;

use crate::http::fetch_json;
use crate::zig_versions::{zig_arch_name, zig_os_name};

#[derive(Clone, Debug)]
pub struct ZlsArtifact {
    pub version: Version,
    pub tarball: String,
    pub shasum: String,
}

pub fn select_zls_version(zig_version: &Version) -> Result<ZlsArtifact, String> {
    let zig_version = encode_query_component(&zig_version.to_string());
    let url = format!(
        "https://releases.zigtools.org/v1/zls/select-version?zig_version={}&compatibility=only-runtime",
        zig_version
    );

    let response: Value = fetch_json(&url)?;

    if response.get("message").is_some() {
        let message = response
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        return Err(format!("Unable to fetch ZLS: {message}"));
    }

    let version_str = response
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or("missing zls version")?;
    let version = Version::parse(version_str)
        .map_err(|e| format!("invalid zls version {version_str}: {e}"))?;

    let arm_name = if version >= Version::parse("0.15.0").unwrap() {
        "arm"
    } else {
        "armv7a"
    };
    let target_name = format!("{}-{}", zig_arch_name(arm_name), zig_os_name());

    let artifact = response
        .get(&target_name)
        .ok_or_else(|| format!("no prebuilt ZLS for target {target_name}"))?;

    let tarball = artifact
        .get("tarball")
        .and_then(|v| v.as_str())
        .ok_or("missing zls tarball")?
        .to_string();
    let shasum = artifact
        .get("shasum")
        .and_then(|v| v.as_str())
        .ok_or("missing zls shasum")?
        .to_string();

    Ok(ZlsArtifact {
        version,
        tarball,
        shasum,
    })
}

fn encode_query_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}
