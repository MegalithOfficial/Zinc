mod http;
mod installer;
mod minisign;
mod zig_versions;
mod zls_select;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use regex::Regex;
use semver::Version;
use serde_json::{Map, Value};
use zed_extension_api::{self as zed, settings::LspSettings, LanguageServerId, Result};

const INSTALL_ROOT: &str = "toolchains";
const MAX_INSTALLS: usize = 5;

const ZIG_MINISIGN_KEY: &str = "RWSGOq2NVecA2UPNdBUZykf1CCb147pkmdtYxgb3Ti+JO/wCYvhbAb/U";
const ZLS_MINISIGN_KEY: &str = "RWR+9B91GBZ0zOjh6Lr17+zKf5BoSuFvrx2xSeDE57uIYvnKBGmMjOex";

const ZIG_TEST_EXE_BASENAME: &str = "zig_test";

fn log_info(message: &str) {
    eprintln!("[Zinc (Zig)] {message}");
}

struct ZigExtension {
    cache: Mutex<ExtensionCache>,
}

#[derive(Default)]
struct ExtensionCache {
    cached_zig_path: Option<String>,
    cached_zig_version: Option<Version>,
    cached_zls_path: Option<String>,
    cached_zls_version: Option<Version>,
    cached_zls_for_zig_version: Option<Version>,
    cached_versions: Option<Vec<zig_versions::ZigVersion>>,
}

#[derive(Clone)]
struct ZlsBinary {
    path: String,
    args: Option<Vec<String>>,
    environment: Option<Vec<(String, String)>>,
}

#[derive(Default, Debug)]
struct ExtensionSettings {
    zig_path: Option<String>,
    zig_version: Option<String>,
    zls_path: Option<String>,
    zls_enabled: Option<String>,
}

#[derive(Clone, Debug)]
enum DesiredZigVersion {
    Exact(Version),
    Minimum(Version),
}

impl ZigExtension {
    fn check_refresh_marker(&self, worktree: &zed::Worktree) -> Result<(), String> {
        let marker_path = Path::new(&worktree.root_path()).join(".zinc-refresh");
        if fs::metadata(&marker_path).map_or(false, |stat| stat.is_file()) {
            self.clear_cache()?;
            let _ = fs::remove_file(&marker_path);
            log_info("Refresh marker found; cleared cached Zig/ZLS state.");
        }
        Ok(())
    }

    fn zls_binary(
        &self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<ZlsBinary> {
        self.check_refresh_marker(worktree)?;
        let mut args: Option<Vec<String>> = None;

        let (platform, _) = zed::current_platform();
        let environment = match platform {
            zed::Os::Mac | zed::Os::Linux => Some(worktree.shell_env()),
            zed::Os::Windows => None,
        };

        let settings = extension_settings(worktree);

        if let Ok(lsp_settings) = LspSettings::for_worktree("zls", worktree) {
            if let Some(binary) = lsp_settings.binary {
                args = binary.arguments;
                if let Some(path) = binary.path {
                    return Ok(ZlsBinary {
                        path: path.clone(),
                        args,
                        environment,
                    });
                }
            }
        }

        if let Some(path) = settings.zls_path.as_ref() {
            let resolved = resolve_executable(worktree, path, "--version")
                .map_err(|e| format!("invalid zls path: {e}"))?;
            return Ok(ZlsBinary {
                path: resolved.0,
                args,
                environment,
            });
        }

        if let Some(path) = worktree.which("zls") {
            return Ok(ZlsBinary {
                path,
                args,
                environment,
            });
        }

        let (cached_zls_path, cached_zls_for_zig_version) = {
            let cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
            (
                cache.cached_zls_path.clone(),
                cache.cached_zls_for_zig_version.clone(),
            )
        };

        if let Some(path) = cached_zls_path {
            if fs::metadata(&path).map_or(false, |stat| stat.is_file()) {
                let zig_version = self.resolve_zig(worktree)?;
                let zig_version = zig_version.as_ref().map(|(_, v)| v);
                let cache_matches = match (&cached_zls_for_zig_version, zig_version) {
                    (Some(cached), Some(current)) => cached == current,
                    _ => true,
                };

                if cache_matches {
                    return Ok(ZlsBinary {
                        path,
                        args,
                        environment,
                    });
                }
            }

            let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
            cache.cached_zls_path = None;
            cache.cached_zls_version = None;
            cache.cached_zls_for_zig_version = None;
        }

        if settings.zls_enabled.as_deref() == Some("off") {
            return Err("zls is disabled".into());
        }

        log_info("Checking for ZLS update");
        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );

        let zig = self.resolve_zig(worktree)?;
        let zig_version = zig.as_ref().map(|(_, v)| v.clone());
        let Some(zig_version) = zig_version else {
            return Err("zig not available; cannot select zls".into());
        };

        let zls_artifact = zls_select::select_zls_version(&zig_version)
            .map_err(|e| format!("failed to select zls version: {e}"))?;

        let exe_name = match platform {
            zed::Os::Windows => "zls.exe",
            _ => "zls",
        };

        let install_dir = install_dir("zls", &zls_artifact.version)?;
        let exe_path = install_dir.join(exe_name);

        if !exe_path.exists() {
            log_info(&format!(
                "Downloading ZLS {} for Zig {}",
                zls_artifact.version, zig_version
            ));
            zed::set_language_server_installation_status(
                language_server_id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );

            let key = minisign::parse_key_b64(ZLS_MINISIGN_KEY)
                .map_err(|e| format!("invalid zls minisign key: {e}"))?;

            let artifact_url = with_source(&zls_artifact.tarball, "zinc-zig");
            let archive_kind = archive_kind_from_url(&artifact_url);
            let signature_url = signature_url_for(&artifact_url);

            installer::download_verify_and_extract(
                &artifact_url,
                &signature_url,
                &key,
                &install_dir,
                archive_kind,
                0,
            )?;

            let resolved = find_executable_in_dir(&install_dir, exe_name)
                .ok_or_else(|| format!("zls binary not found after extraction"))?;
            zed::make_file_executable(resolved.to_string_lossy().as_ref())?;
        }

        let resolved = find_executable_in_dir(&install_dir, exe_name)
            .ok_or_else(|| format!("zls binary not found"))?;

        touch_access(&install_dir)?;
        cleanup_old_installs("zls")?;

        let resolved_path = resolved.to_string_lossy().into_owned();
        {
            let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
            cache.cached_zls_path = Some(resolved_path.clone());
            cache.cached_zls_version = Some(zls_artifact.version.clone());
            cache.cached_zls_for_zig_version = Some(zig_version.clone());
        }

        Ok(ZlsBinary {
            path: resolved_path,
            args,
            environment,
        })
    }

    fn resolve_zig(&self, worktree: &zed::Worktree) -> Result<Option<(String, Version)>> {
        self.check_refresh_marker(worktree)?;
        let settings = extension_settings(worktree);

        if let Some(zig_path) = settings.zig_path.as_ref() {
            let (path, version) = resolve_executable(worktree, zig_path, "version")
                .map_err(|e| format!("invalid zig path: {e}"))?;
            {
                let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                cache.cached_zig_path = Some(path.clone());
                cache.cached_zig_version = Some(version.clone());
            }
            log_info(&format!("Using Zig from settings: {path} (v{version})"));
            return Ok(Some((path, version)));
        }

        let desired = self.desired_zig_version(worktree, &settings)?;

        let (cached_zig_path, cached_zig_version) = {
            let cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
            (
                cache.cached_zig_path.clone(),
                cache.cached_zig_version.clone(),
            )
        };

        if let (Some(path), Some(version)) = (cached_zig_path, cached_zig_version) {
            if fs::metadata(&path).map_or(false, |stat| stat.is_file()) {
                let cache_ok = match desired.as_ref() {
                    None => true,
                    Some(DesiredZigVersion::Exact(wanted)) => &version == wanted,
                    Some(DesiredZigVersion::Minimum(min)) => &version >= min,
                };

                if cache_ok {
                    return Ok(Some((path, version)));
                }
            }

            let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
            cache.cached_zig_path = None;
            cache.cached_zig_version = None;
        }

        if let Some((resolved_path, version)) = find_zig_on_path(worktree) {
            match desired.as_ref() {
                None => {
                    {
                        let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                        cache.cached_zig_path = Some(resolved_path.clone());
                        cache.cached_zig_version = Some(version.clone());
                    }
                    log_info(&format!(
                        "Using Zig from PATH: {resolved_path} (v{version})"
                    ));
                    return Ok(Some((resolved_path, version)));
                }
                Some(DesiredZigVersion::Exact(wanted)) => {
                    if &version == wanted {
                        {
                            let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                            cache.cached_zig_path = Some(resolved_path.clone());
                            cache.cached_zig_version = Some(version.clone());
                        }
                        log_info(&format!(
                            "Using Zig from PATH: {resolved_path} (v{version})"
                        ));
                        return Ok(Some((resolved_path, version)));
                    }
                }
                Some(DesiredZigVersion::Minimum(min)) => {
                    if &version >= min {
                        {
                            let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                            cache.cached_zig_path = Some(resolved_path.clone());
                            cache.cached_zig_version = Some(version.clone());
                        }
                        log_info(&format!(
                            "Using Zig from PATH: {resolved_path} (v{version}) meets minimum {min}"
                        ));
                        return Ok(Some((resolved_path, version)));
                    }
                }
            }
        }
        log_info("Zig not found on PATH available to Zed; will download if needed");

        let desired = if let Some(desired) = desired {
            match &desired {
                DesiredZigVersion::Exact(v) => v.clone(),
                DesiredZigVersion::Minimum(min) => {
                    log_info(&format!(
                        "Local Zig not found or does not satisfy minimum {min}; downloading compatible Zig"
                    ));
                    let versions = {
                        let cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                        cache.cached_versions.clone().unwrap_or_else(|| vec![])
                    };
                    let list = if versions.is_empty() {
                        let list = zig_versions::fetch_versions()
                            .map_err(|e| format!("zig version list: {e}"))?;
                        let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                        cache.cached_versions = Some(list.clone());
                        list
                    } else {
                        versions
                    };
                    zig_versions::closest_satisfying(&list, min)
                }
            }
        } else {
            let versions = {
                let cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                cache.cached_versions.clone().unwrap_or_else(|| vec![])
            };
            let list = if versions.is_empty() {
                let list =
                    zig_versions::fetch_versions().map_err(|e| format!("zig version list: {e}"))?;
                let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                cache.cached_versions = Some(list.clone());
                list
            } else {
                versions
            };

            zig_versions::latest_tagged(&list)
                .ok_or_else(|| "no zig versions available".to_string())?
        };

        let install_dir = install_dir("zig", &desired)?;
        let exe_name = if zed::current_platform().0 == zed::Os::Windows {
            "zig.exe"
        } else {
            "zig"
        };
        let exe_path = install_dir.join(exe_name);

        if !exe_path.exists() {
            let versions = {
                let cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                cache.cached_versions.clone().unwrap_or_else(|| vec![])
            };
            let version_list = if versions.is_empty() {
                let list =
                    zig_versions::fetch_versions().map_err(|e| format!("zig version list: {e}"))?;
                let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
                cache.cached_versions = Some(list.clone());
                list
            } else {
                versions
            };

            let selected = version_list
                .iter()
                .find(|v| v.version == desired)
                .ok_or_else(|| format!("zig version {} not found in index", desired))?;

            log_info(&format!("Downloading Zig {}", desired));
            let key = minisign::parse_key_b64(ZIG_MINISIGN_KEY)
                .map_err(|e| format!("invalid zig minisign key: {e}"))?;

            let artifact_url = with_source(&selected.url, "zinc-zig");
            let archive_kind = archive_kind_from_url(&artifact_url);
            let signature_url = signature_url_for(&artifact_url);

            installer::download_verify_and_extract(
                &artifact_url,
                &signature_url,
                &key,
                &install_dir,
                archive_kind,
                1,
            )?;

            zed::make_file_executable(exe_path.to_string_lossy().as_ref())?;
        }

        touch_access(&install_dir)?;
        cleanup_old_installs("zig")?;

        let exe_path = exe_path.to_string_lossy().into_owned();
        {
            let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
            cache.cached_zig_path = Some(exe_path.clone());
            cache.cached_zig_version = Some(desired.clone());
        }

        Ok(Some((exe_path, desired)))
    }

    fn desired_zig_version(
        &self,
        worktree: &zed::Worktree,
        settings: &ExtensionSettings,
    ) -> Result<Option<DesiredZigVersion>> {
        if let Some(version) = settings.zig_version.as_ref() {
            let parsed =
                Version::parse(version).map_err(|e| format!("invalid zig_version: {e}"))?;
            return Ok(Some(DesiredZigVersion::Exact(parsed)));
        }

        if let Some(version) = read_zig_version_file(worktree)? {
            return Ok(Some(DesiredZigVersion::Exact(version)));
        }

        if let Some(version) = read_build_zig_zon(worktree)? {
            return Ok(Some(DesiredZigVersion::Minimum(version)));
        }

        Ok(None)
    }

    fn clear_cache(&self) -> Result<(), String> {
        let mut cache = self.cache.lock().map_err(|_| "cache lock poisoned")?;
        cache.cached_zig_path = None;
        cache.cached_zig_version = None;
        cache.cached_zls_path = None;
        cache.cached_zls_version = None;
        cache.cached_zls_for_zig_version = None;
        cache.cached_versions = None;
        Ok(())
    }
}

impl zed::Extension for ZigExtension {
    fn new() -> Self {
        Self {
            cache: Mutex::new(ExtensionCache::default()),
        }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let zls_binary = self.zls_binary(language_server_id, worktree)?;
        Ok(zed::Command {
            command: zls_binary.path,
            args: zls_binary.args.unwrap_or_default(),
            env: zls_binary.environment.unwrap_or_default(),
        })
    }

    fn language_server_workspace_configuration(
        &mut self,
        _language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let lsp_settings = LspSettings::for_worktree("zls", worktree).ok();
        let mut settings = lsp_settings
            .as_ref()
            .and_then(|lsp| lsp.settings.clone())
            .unwrap_or_else(|| Value::Object(Map::new()));

        if !matches!(settings, Value::Object(_)) {
            settings = Value::Object(Map::new());
        }

        // Merge zig_exe_path from resolved zig, unless user already set one.
        if let Some((zig_path, _)) = self.resolve_zig(worktree)? {
            if let Value::Object(map) = &mut settings {
                if !map.contains_key("zig_exe_path") {
                    map.insert("zig_exe_path".into(), Value::String(zig_path));
                }
                map.remove("vscode_zig");
                map.remove("zinc_zig");
            }
        }

        Ok(Some(settings))
    }

    fn language_server_initialization_options(
        &mut self,
        _language_server_id: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let lsp_settings = LspSettings::for_worktree("zls", worktree).ok();
        Ok(lsp_settings.and_then(|lsp| lsp.initialization_options))
    }

    fn dap_locator_create_scenario(
        &mut self,
        locator_name: String,
        build_task: zed::TaskTemplate,
        resolved_label: String,
        debug_adapter_name: String,
    ) -> Option<zed::DebugScenario> {
        if build_task.command != "zig" {
            return None;
        }

        let cwd = build_task.cwd.clone();
        let env = build_task.env.clone().into_iter().collect();

        let mut args_it = build_task.args.iter();
        let template = match args_it.next() {
            Some(arg) if arg == "build" => match args_it.next() {
                Some(arg) if arg == "run" => zed::BuildTaskTemplate {
                    label: "zig build".into(),
                    command: "zig".into(),
                    args: vec!["build".into()],
                    env,
                    cwd,
                },
                _ => return None,
            },
            Some(arg) if arg == "test" => {
                let test_exe_path = get_test_exe_path().unwrap();
                let mut args: Vec<String> = build_task
                    .args
                    .into_iter()
                    .map(|s| s.replace('"', "'"))
                    .collect();
                args.push("--test-no-exec".into());
                args.push(format!("-femit-bin={test_exe_path}"));

                zed::BuildTaskTemplate {
                    label: "zig test --test-no-exec".into(),
                    command: "zig".into(),
                    args,
                    env,
                    cwd,
                }
            }
            _ => return None,
        };

        let config = serde_json::Value::Null;
        let Ok(config) = serde_json::to_string(&config) else {
            return None;
        };

        Some(zed::DebugScenario {
            adapter: debug_adapter_name,
            label: resolved_label.clone(),
            config,
            tcp_connection: None,
            build: Some(zed::BuildTaskDefinition::Template(
                zed::BuildTaskDefinitionTemplatePayload {
                    template,
                    locator_name: Some(locator_name.into()),
                },
            )),
        })
    }

    fn run_dap_locator(
        &mut self,
        _locator_name: String,
        build_task: zed::TaskTemplate,
    ) -> Result<zed::DebugRequest, String> {
        let mut args_it = build_task.args.iter();
        match args_it.next() {
            Some(arg) if arg == "build" => {
                let exec = get_project_name(&build_task).ok_or("Failed to get project name")?;

                let request = zed::LaunchRequest {
                    program: format!("zig-out/bin/{exec}"),
                    cwd: build_task.cwd,
                    args: vec![],
                    envs: build_task.env.into_iter().collect(),
                };

                Ok(zed::DebugRequest::Launch(request))
            }
            Some(arg) if arg == "test" => {
                let program = build_task
                    .args
                    .iter()
                    .find_map(|arg| {
                        arg.strip_prefix("-femit-bin=").map(|arg| {
                            arg.split('=')
                                .nth(1)
                                .ok_or("Expected binary path in -femit-bin=")
                                .map(|path| path.trim_end_matches(".exe"))
                        })
                    })
                    .ok_or("Failed to extract binary path from command args")
                    .flatten()?
                    .to_string();
                let request = zed::LaunchRequest {
                    program,
                    cwd: build_task.cwd,
                    args: vec![],
                    envs: build_task.env.into_iter().collect(),
                };
                Ok(zed::DebugRequest::Launch(request))
            }
            _ => Err("Unsupported build task".into()),
        }
    }
}

fn extension_settings(worktree: &zed::Worktree) -> ExtensionSettings {
    let mut settings = ExtensionSettings::default();
    let Ok(lsp) = LspSettings::for_worktree("zls", worktree) else {
        return settings;
    };

    if let Some(raw) = lsp.settings {
        if let Value::Object(map) = raw {
            let source = map.get("zinc_zig").or_else(|| map.get("vscode_zig"));
            if let Some(Value::Object(cfg)) = source {
                settings.zig_path = cfg
                    .get("zig_path")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                settings.zig_version = cfg
                    .get("zig_version")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                settings.zls_path = cfg
                    .get("zls_path")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                settings.zls_enabled = cfg
                    .get("zls_enabled")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
            }
        }
    }

    settings
}

fn resolve_executable(
    worktree: &zed::Worktree,
    input: &str,
    version_arg: &str,
) -> Result<(String, Version), String> {
    let mut path = input.to_string();
    if path.starts_with("~") {
        if let Ok(home) = std::env::var("HOME") {
            path = format!("{}{}", home, &path[1..]);
        }
    }

    if path.contains("${workspaceFolder}") {
        path = path.replace("${workspaceFolder}", &worktree.root_path());
    }

    let path = if Path::new(&path).is_absolute() {
        path
    } else if path.contains(std::path::MAIN_SEPARATOR) || path.contains('/') || path.contains('\\')
    {
        Path::new(&worktree.root_path())
            .join(path)
            .to_string_lossy()
            .into_owned()
    } else {
        worktree.which(&path).unwrap_or(path)
    };

    let mut cmd = zed::process::Command::new(path.clone()).args([version_arg]);
    if zed::current_platform().0 != zed::Os::Windows {
        cmd = cmd.envs(worktree.shell_env());
    }

    let output = cmd
        .output()
        .map_err(|e| format!("failed to run {path}: {e}"))?;
    let version_str =
        String::from_utf8(output.stdout).map_err(|e| format!("invalid version output: {e}"))?;
    let trimmed = version_str.trim();
    let trimmed = if trimmed == "0.2.0.83a2a36a" {
        "0.2.0"
    } else {
        trimmed
    };
    let version = Version::parse(trimmed).map_err(|e| format!("invalid version: {e}"))?;
    Ok((path, version))
}

fn read_zig_version_file(worktree: &zed::Worktree) -> Result<Option<Version>, String> {
    let content = worktree.read_text_file(".zigversion");
    let Ok(content) = content else {
        return Ok(None);
    };
    let version =
        Version::parse(content.trim()).map_err(|e| format!("invalid .zigversion: {e}"))?;
    Ok(Some(version))
}

fn read_build_zig_zon(worktree: &zed::Worktree) -> Result<Option<Version>, String> {
    let content = worktree.read_text_file("build.zig.zon");
    let Ok(content) = content else {
        return Ok(None);
    };

    let regex = Regex::new(r#"(?m)^\s*\.minimum_zig_version\s*=\s*"(.*)""#)
        .map_err(|e| format!("regex error: {e}"))?;
    let Some(captures) = regex.captures(&content) else {
        return Ok(None);
    };
    let version_str = captures.get(1).unwrap().as_str();
    let version =
        Version::parse(version_str).map_err(|e| format!("invalid minimum_zig_version: {e}"))?;
    Ok(Some(version))
}

fn install_root() -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("failed to get cwd: {e}"))?;
    let root = cwd.join(INSTALL_ROOT);
    fs::create_dir_all(&root).map_err(|e| format!("failed to create install root: {e}"))?;
    Ok(root)
}

fn install_dir(tool: &str, version: &Version) -> Result<PathBuf, String> {
    let root = install_root()?;
    Ok(root
        .join(tool)
        .join(format!("{}-{}", target_name_for_version(version), version)))
}

fn target_name_for_version(version: &Version) -> String {
    let (platform, arch) = zed::current_platform();
    let os = match platform {
        zed::Os::Mac => "macos",
        zed::Os::Linux => "linux",
        zed::Os::Windows => "windows",
    };

    let arch = match arch {
        zed::Architecture::Aarch64 => "aarch64",
        zed::Architecture::X86 => "x86",
        zed::Architecture::X8664 => "x86_64",
    };

    let cutoff = Version::parse("0.15.0-dev.836+080ee25ec").unwrap();
    let arch = if arch == "arm" && version <= &cutoff {
        "armv7a"
    } else {
        arch
    };

    format!("{}-{}", arch, os)
}

fn with_source(url: &str, source: &str) -> String {
    if url.contains('?') {
        format!("{url}&source={source}")
    } else {
        format!("{url}?source={source}")
    }
}

fn signature_url_for(artifact_url: &str) -> String {
    if let Some((base, query)) = artifact_url.split_once('?') {
        format!("{base}.minisig?{query}")
    } else {
        format!("{artifact_url}.minisig")
    }
}

fn env_from_worktree(worktree: &zed::Worktree, key: &str) -> Option<String> {
    worktree
        .shell_env()
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

fn find_zig_on_path(worktree: &zed::Worktree) -> Option<(String, Version)> {
    let (platform, _) = zed::current_platform();
    let mut candidates: Vec<String> = Vec::new();

    if let Some(path) = worktree.which("zig") {
        candidates.push(path);
    }

    if let Some(path_var) = env_from_worktree(worktree, "PATH") {
        let sep = if platform == zed::Os::Windows {
            ';'
        } else {
            ':'
        };
        for dir in path_var.split(sep) {
            if dir.is_empty() {
                continue;
            }
            let base = Path::new(dir).join("zig");
            candidates.push(base.to_string_lossy().into_owned());
            if platform == zed::Os::Windows {
                candidates.push(format!("{}.exe", base.to_string_lossy()));
            }
        }
    }

    if platform != zed::Os::Windows {
        let mut fallback = vec!["/usr/bin", "/usr/local/bin", "/bin", "/snap/bin"];
        if let Some(home) =
            env_from_worktree(worktree, "HOME").or_else(|| infer_home_from_root(worktree))
        {
            fallback.push(Box::leak(format!("{home}/.local/bin").into_boxed_str()));
            fallback.push(Box::leak(format!("{home}/bin").into_boxed_str()));
        }
        for dir in fallback {
            let base = Path::new(dir).join("zig");
            candidates.push(base.to_string_lossy().into_owned());
        }
    }

    for candidate in candidates {
        if let Ok((path, version)) = resolve_executable(worktree, &candidate, "version") {
            return Some((path, version));
        }
    }

    None
}

fn infer_home_from_root(worktree: &zed::Worktree) -> Option<String> {
    let root = worktree.root_path();
    if root.starts_with("/home/") {
        let mut parts = root.split('/').filter(|p| !p.is_empty());
        let _home = parts.next()?;
        let user = parts.next()?;
        return Some(format!("/home/{user}"));
    }
    if root.starts_with("/Users/") {
        let mut parts = root.split('/').filter(|p| !p.is_empty());
        let _users = parts.next()?;
        let user = parts.next()?;
        return Some(format!("/Users/{user}"));
    }
    None
}

fn archive_kind_from_url(url: &str) -> installer::ArchiveKind {
    if url.ends_with(".zip") {
        installer::ArchiveKind::Zip
    } else if url.ends_with(".tar.gz") {
        installer::ArchiveKind::TarGz
    } else {
        installer::ArchiveKind::TarXz
    }
}

fn find_executable_in_dir(dir: &Path, exe_name: &str) -> Option<PathBuf> {
    let direct = dir.join(exe_name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_executable_in_dir(&path, exe_name) {
                return Some(found);
            }
        } else if path.file_name().and_then(|n| n.to_str()) == Some(exe_name) {
            return Some(path);
        }
    }
    None
}

fn touch_access(dir: &Path) -> Result<(), String> {
    let stamp = dir.join(".last_access");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| format!("time error: {e}"))?
        .as_secs();
    fs::write(stamp, now.to_string()).map_err(|e| format!("failed to write access stamp: {e}"))?;
    Ok(())
}

fn cleanup_old_installs(tool: &str) -> Result<(), String> {
    let root = install_root()?.join(tool);
    if !root.exists() {
        return Ok(());
    }

    let mut entries: Vec<(PathBuf, u64)> = Vec::new();
    for entry in fs::read_dir(&root).map_err(|e| format!("read_dir failed: {e}"))? {
        let entry = entry.map_err(|e| format!("read_dir entry failed: {e}"))?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let stamp = path.join(".last_access");
        let last_access = fs::read_to_string(&stamp)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        entries.push((path, last_access));
    }

    entries.sort_by(|a, b| b.1.cmp(&a.1));
    for (path, _) in entries.into_iter().skip(MAX_INSTALLS) {
        let _ = fs::remove_dir_all(&path);
    }
    Ok(())
}

fn get_project_name(task: &zed::TaskTemplate) -> Option<String> {
    task.cwd
        .as_ref()
        .and_then(|cwd| Some(Path::new(&cwd).file_name()?.to_string_lossy().into_owned()))
}

fn get_test_exe_path() -> Option<String> {
    let test_exe_dir = std::env::current_dir().ok()?;
    let mut name = format!(
        "{}_{}",
        ZIG_TEST_EXE_BASENAME,
        uuid::Uuid::new_v4().to_string()
    );
    if zed::current_platform().0 == zed::Os::Windows {
        name.push_str(".exe");
    }
    Some(test_exe_dir.join(name).to_string_lossy().into_owned())
}

zed::register_extension!(ZigExtension);
