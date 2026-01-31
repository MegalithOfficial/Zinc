use semver::Version;
use serde_json::Value;
use zed_extension_api as zed;

use crate::http::fetch_json;

#[derive(Clone, Debug)]
pub struct ZigVersion {
    pub name: String,
    pub version: Version,
    pub url: String,
    pub sha: String,
    pub notes: Option<String>,
    pub is_mach: bool,
}


pub fn fetch_versions() -> Result<Vec<ZigVersion>, String> {
    let zig_index: Value = fetch_json("https://ziglang.org/download/index.json")?;
    let mach_index: Value = fetch_json("https://pkg.machengine.org/zig/index.json")?;

    let mut merged = mach_index;
    if let Value::Object(map) = zig_index {
        if let Value::Object(target) = &mut merged {
            for (k, v) in map {
                target.insert(k, v);
            }
        }
    }

    let mut result: Vec<ZigVersion> = Vec::new();
    let obj = merged
        .as_object()
        .ok_or("zig index json is not an object")?;
    for (key, value) in obj {
        let name = if key == "master" {
            "nightly".to_string()
        } else {
            key.to_string()
        };
        let version_str = value.get("version").and_then(|v| v.as_str()).unwrap_or(key);
        let version = Version::parse(version_str)
            .map_err(|e| format!("invalid zig version {version_str}: {e}"))?;

        let target_name = format!("{}-{}", zig_arch_name_for_version(&version), zig_os_name());
        let release = value.get(&target_name);
        let Some(release) = release else {
            continue;
        };

        let url = release
            .get("tarball")
            .and_then(|v| v.as_str())
            .ok_or("missing tarball url")?
            .to_string();
        let sha = release
            .get("shasum")
            .and_then(|v| v.as_str())
            .ok_or("missing shasum")?
            .to_string();
        let notes = value
            .get("notes")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        result.push(ZigVersion {
            name: name.clone(),
            version,
            url,
            sha,
            notes,
            is_mach: name.contains("mach"),
        });
    }

    if result.is_empty() {
        return Err(format!(
            "no pre-built Zig is available for your system '{}-{}'",
            zig_arch_name_for_version(&Version::new(0, 0, 0)),
            zig_os_name(),
        ));
    }

    sort_versions(&mut result);
    Ok(result)
}

pub fn latest_tagged(versions: &[ZigVersion]) -> Option<Version> {
    versions
        .iter()
        .find(|v| v.version.pre.is_empty())
        .map(|v| v.version.clone())
}

pub fn closest_satisfying(versions: &[ZigVersion], min_version: &Version) -> Version {
    if !min_version.pre.is_empty() {
        return min_version.clone();
    }

    let mut candidates: Vec<Version> = versions
        .iter()
        .map(|v| v.version.clone())
        .filter(|v| v.major == min_version.major && v.minor == min_version.minor)
        .collect();

    candidates.sort();
    candidates.pop().unwrap_or_else(|| min_version.clone())
}

pub fn zig_os_name() -> &'static str {
    match zed::current_platform().0 {
        zed::Os::Mac => "macos",
        zed::Os::Linux => "linux",
        zed::Os::Windows => "windows",
    }
}

pub fn zig_arch_name_for_version(version: &Version) -> &'static str {
    // Mirrors vscode-zig logic for arm target naming change
    let cutoff = Version::parse("0.15.0-dev.836+080ee25ec").unwrap();
    if version <= &cutoff {
        zig_arch_name("armv7a")
    } else {
        zig_arch_name("arm")
    }
}

pub fn zig_arch_name(_arm_name: &'static str) -> &'static str {
    match zed::current_platform().1 {
        zed::Architecture::X86 => "x86",
        zed::Architecture::X8664 => "x86_64",
        zed::Architecture::Aarch64 => "aarch64",
    }
}

fn sort_versions(versions: &mut [ZigVersion]) {
    versions.sort_by(|a, b| {
        let rank = |v: &ZigVersion| match (v.is_mach, v.name.as_str() == "mach-latest") {
            (false, _) => 0,       // official ziglang builds first
            (true, false) => 1,    // mach builds
            (true, true) => 2,     // mach-latest last
        };

        let ra = rank(a);
        let rb = rank(b);
        if ra != rb {
            return ra.cmp(&rb);
        }

        let ver = b.version.cmp(&a.version);
        if ver != std::cmp::Ordering::Equal {
            return ver;
        }

        a.name.cmp(&b.name)
    });
}
