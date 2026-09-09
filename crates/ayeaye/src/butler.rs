//! A constrained Pi session for looking after this machine.

use std::fmt;
use std::fs;
use std::path::Path;
use std::process::{Command, ExitCode};

use serde_json::json;

use ayeaye_core::model::settings::{DEFAULT_BACKEND, LLAMA_SWAP};
use ayeaye_core::{agent, json as core_json, quoting};

use crate::agent::Answered;
use crate::config::Settings as AppSettings;

const EXTENSION: &str = include_str!("butler.ts");
const DEFAULT_MODEL: &str = "qwen3.6-35b-a3b";
pub const SESSION: &str = "ayeaye-butler";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub backend: String,
    pub model: String,
    pub pi: String,
    /// The cook-managed homelab checkout; empty means no homelab tools.
    pub homelab: String,
}

impl Settings {
    /// Bare names, resolved by the caller's lookup: the environment first, then
    /// the settings file. `home` is separate because it is not an ayeaye
    /// setting and so carries no prefix.
    pub fn resolve(get: impl Fn(&str) -> Option<String>, home: &str) -> Settings {
        let value = |name: &str| get(name).filter(|value| !value.trim().is_empty());
        Settings {
            backend: value("BUTLER_BACKEND")
                .or_else(|| value(LLAMA_SWAP))
                .unwrap_or_else(|| DEFAULT_BACKEND.to_string()),
            model: value("BUTLER_MODEL").unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            pi: value("BUTLER_PI").unwrap_or_else(|| "pi".to_string()),
            homelab: value("BUTLER_HOMELAB")
                .or_else(|| (!home.is_empty()).then(|| format!("{home}/dev/nas-management")))
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug)]
pub enum Error {
    NoStateDirectory,
    Io(String),
    Pi(String),
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoStateDirectory => write!(out, "HOME and XDG_STATE_HOME are both empty"),
            Error::Io(why) => write!(out, "could not prepare the butler: {why}"),
            Error::Pi(why) => write!(out, "could not run pi: {why}"),
        }
    }
}

/// Start Pi with only ayeaye's fixed machine tools.
pub fn run(args: &[String]) -> Result<ExitCode, Error> {
    // Everything configurable lives in the settings file (or the environment),
    // so the butler agrees with `ayeaye check` no matter how it was started:
    // the systemd unit injects the file with `EnvironmentFile=`, a terminal
    // and the voice app inject nothing.
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let config_home = env("XDG_CONFIG_HOME")
        .unwrap_or_else(|| format!("{}/.config", env("HOME").unwrap_or_default()));
    let config_file = Path::new(&config_home).join("ayeaye/env");
    let lookup = crate::config::env_then_file(&config_file);
    let settings = Settings::resolve(&lookup, &env("HOME").unwrap_or_default());
    let root = crate::config::state_dir()
        .ok_or(Error::NoStateDirectory)?
        .join("butler");
    prepare(&root, &settings)?;
    let executable = std::env::current_exe().map_err(|why| Error::Io(why.to_string()))?;
    let mut prompt = String::from(
        "You are a careful Unix butler. Inspect before changing anything. Use only the provided tools, state exactly what changed, and never claim success without a successful tool result. \
The bash tool runs one command at a time, each confirmed by the user; other homelab machines are reachable through the ssh aliases in ~/.ssh/config.",
    );
    if let Some(context) = homelab_context(Path::new(&settings.homelab)) {
        prompt.push_str(&context);
    }
    // Everything personal (who the user is, device names, house conventions)
    // lives in this file, not in the published source.
    if let Ok(personal) = fs::read_to_string(root.join("prompt.md")) {
        let personal = personal.trim();
        if !personal.is_empty() {
            prompt.push('\n');
            prompt.push_str(personal);
        }
    }
    let mut command = Command::new(&settings.pi);
    command
        .args([
            "--provider",
            "ayeaye",
            "--model",
            &settings.model,
            "--no-builtin-tools",
            "--no-extensions",
            "--no-skills",
            "--no-context-files",
            "--extension",
        ])
        .arg(root.join("butler.ts"));
    // Interactive chats share and resume one session; a headless run gets its
    // own auto-saved session file, which is the flight recorder a scheduled
    // job leaves behind.
    let headless = args.iter().any(|arg| arg == "-p" || arg == "--print");
    if !headless {
        command.arg("--session").arg(root.join("session.jsonl"));
    }
    command
        .arg("--append-system-prompt")
        .arg(prompt)
        .args(args)
        .env("PI_CODING_AGENT_DIR", root.join("pi"))
        .env("AYEAYE_BUTLER_EXE", executable)
        .env("AYEAYE_BUTLER_BACKEND", &settings.backend)
        .env("AYEAYE_HOMELAB", &settings.homelab);
    // The ntfy URL is personal, so it lives in the settings file (or the
    // environment), never in the source.
    if let Some(ntfy) = lookup("BUTLER_NTFY") {
        command.env("AYEAYE_BUTLER_NTFY", ntfy);
    }
    let status = command
        .status()
        .map_err(|why| Error::Pi(format!("{}: {why}", settings.pi)))?;
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Return the one Butler pane, creating it when it does not exist yet.
pub async fn start(settings: &AppSettings) -> Answered {
    let here = settings.peers.here().name();
    match settings.tmux.panes(here).await {
        Ok(panes) => {
            if let Some(pane) = panes.iter().find(|pane| pane.session == SESSION) {
                return Answered {
                    status: 200,
                    body: pane_body(&pane.id.qualified()),
                };
            }
        }
        Err(why) => return refused(why.to_string()),
    }

    let Some(home) = std::env::var("HOME").ok().filter(|home| !home.is_empty()) else {
        return refused("HOME is empty");
    };
    let made = agent::create(SESSION, &home, None);
    let printed = match settings
        .tmux
        .ask(&made.argv().iter().map(String::as_str).collect::<Vec<_>>())
        .await
    {
        Ok(printed) => printed,
        Err(why) => return refused(why.to_string()),
    };
    let Ok(pane) = ayeaye_core::peer::PaneId::new(here.clone(), printed.trim()) else {
        return refused("tmux created no Butler pane");
    };
    let executable = match std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
        .and_then(|path| quoting::quote(&path).ok())
    {
        Some(executable) => executable,
        None => return refused("could not name the ayeaye executable"),
    };
    let command = format!("{executable} butler");
    if let Err(why) = settings
        .tmux
        .ask(&["send-keys", "-t", pane.pane(), "-l", &command])
        .await
    {
        return refused(format!("Butler pane started, but command failed: {why}"));
    }
    if let Err(why) = settings
        .tmux
        .ask(&["send-keys", "-t", pane.pane(), "Enter"])
        .await
    {
        return refused(format!("Butler pane started, but command failed: {why}"));
    }
    Answered {
        status: 200,
        body: pane_body(&pane.qualified()),
    }
}

/// Archive Pi's conversation and replace the singleton pane with a fresh one.
pub async fn reset(settings: &AppSettings) -> Answered {
    let sessions = match settings.tmux.sessions().await {
        Ok(sessions) => sessions,
        Err(why) => return refused(why.to_string()),
    };
    if let Some(session) = sessions.iter().find(|session| session.name == SESSION) {
        if let Err(why) = settings
            .tmux
            .ask(&["kill-session", "-t", &session.id])
            .await
        {
            return refused(why.to_string());
        }
    }
    if let Err(why) = archive_context() {
        return refused(why.to_string());
    }
    start(settings).await
}

fn archive_context() -> Result<(), Error> {
    let root = crate::config::state_dir()
        .ok_or(Error::NoStateDirectory)?
        .join("butler");
    let session = root.join("session.jsonl");
    if !session.exists() {
        return Ok(());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|why| Error::Io(why.to_string()))?
        .as_secs();
    fs::rename(session, root.join(format!("session-{stamp}.jsonl"))).map_err(io)
}

fn pane_body(pane: &str) -> String {
    format!(
        r#"{{"pane":{},"session":{}}}"#,
        core_json::string(pane),
        core_json::string(SESSION)
    )
}

fn refused(why: impl AsRef<str>) -> Answered {
    Answered {
        status: 400,
        body: core_json::error(why.as_ref()),
    }
}

fn prepare(root: &Path, settings: &Settings) -> Result<(), Error> {
    let pi = root.join("pi");
    fs::create_dir_all(&pi).map_err(io)?;
    private(root)?;
    private(&pi)?;
    let models = json!({
        "providers": {
            "ayeaye": {
                "baseUrl": format!("{}/v1", settings.backend.trim_end_matches('/')),
                "api": "openai-completions",
                "apiKey": "local",
                "compat": {
                    "supportsDeveloperRole": false,
                    "supportsReasoningEffort": false,
                    "maxTokensField": "max_tokens"
                },
                "models": [{
                    "id": settings.model,
                    "name": format!("{} via llama-swap", settings.model),
                    "reasoning": false,
                    "input": ["text"],
                    "contextWindow": 65536,
                    "maxTokens": 8192,
                    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
                }]
            }
        }
    });
    write_private(&pi.join("models.json"), &models.to_string())?;
    write_private(&root.join("butler.ts"), EXTENSION)
}

/// The part of the system prompt only this machine knows: which services cook
/// manages and which runbooks exist. None when the homelab checkout is absent,
/// so the butler still works on machines without one.
fn homelab_context(root: &Path) -> Option<String> {
    let mut services: Vec<String> = std::fs::read_dir(root.join("services"))
        .ok()?
        .flatten()
        .filter(|entry| entry.path().join("ctl.sh").is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    services.sort();
    if services.is_empty() {
        return None;
    }
    let mut runbooks: Vec<String> = std::fs::read_dir(root.join("docs"))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| Some(name.strip_prefix("runbook-")?.strip_suffix(".md")?.to_string()))
        .collect();
    runbooks.sort();
    Some(format!(
        " This machine also runs the homelab, driven by cook. Services: {}. \
Inspect freely with homelab_status (no service = the whole fleet) and \
homelab_logs; homelab_action changes state and always confirms the exact \
command with the user first. Read the matching runbook before any \
non-trivial change; topics: {}.",
        services.join(", "),
        runbooks.join(", ")
    ))
}

fn io(why: std::io::Error) -> Error {
    Error::Io(why.to_string())
}

fn private(path: &Path) -> Result<(), Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(io)?;
    }
    Ok(())
}

fn write_private(path: &Path, text: &str) -> Result<(), Error> {
    fs::write(path, text).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(io)?;
    }
    Ok(())
}

/// A systemd unit name, kept deliberately narrower than systemd's full escape
/// grammar because this arrives from a model at a root boundary.
pub fn service_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"@_.:-".contains(&byte))
}

/// The root-only half called by the Pi extension through sudo.
pub fn restart_service(name: &str) -> Result<ExitCode, String> {
    if !service_name(name) {
        return Err(format!("invalid service name {name:?}"));
    }
    if unsafe { libc::geteuid() } != 0 {
        return Err("admin commands must run as root (use sudo)".to_string());
    }
    #[cfg(target_os = "linux")]
    let status = Command::new("/usr/bin/systemctl")
        .args(["restart", "--", name])
        .status()
        .map_err(|why| format!("systemctl: {why}"))?;
    #[cfg(not(target_os = "linux"))]
    return Err("service restart is currently supported on Linux only".to_string());
    #[cfg(target_os = "linux")]
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_MODEL, Settings, service_name};
    use ayeaye_core::model::settings::DEFAULT_BACKEND;

    #[test]
    fn configuration_is_small_and_environment_driven() {
        let defaults = Settings::resolve(|_| None, "");
        assert_eq!(defaults.backend, DEFAULT_BACKEND);
        assert_eq!(defaults.model, DEFAULT_MODEL);
        assert_eq!(defaults.pi, "pi");
        assert_eq!(defaults.homelab, "");

        let configured = Settings::resolve(
            |name| match name {
                "BUTLER_BACKEND" => Some("https://llama.example".to_string()),
                "BUTLER_MODEL" => Some("local-model".to_string()),
                "BUTLER_PI" => Some("/opt/pi".to_string()),
                "BUTLER_HOMELAB" => Some("/srv/lab".to_string()),
                _ => None,
            },
            "/home/alex",
        );
        assert_eq!(configured.backend, "https://llama.example");
        assert_eq!(configured.model, "local-model");
        assert_eq!(configured.pi, "/opt/pi");
        assert_eq!(configured.homelab, "/srv/lab");

        let home_derived = Settings::resolve(|_| None, "/home/alex");
        assert_eq!(home_derived.homelab, "/home/alex/dev/nas-management");
    }

    // The regression: the butler dialled the 127.0.0.1:8080 default and
    // reported "Connection error" because it read only the process
    // environment, so an `AYEAYE_LLAMA_SWAP=` line in the settings file --
    // which every other path honours -- was invisible to it.
    #[test]
    fn the_settings_file_supplies_the_backend() {
        let file = "AYEAYE_LLAMA_SWAP=http://100.107.204.86:8913\n";
        let settings = Settings::resolve(
            |name| crate::config::layered(name, |_| None, file),
            "/home/alex",
        );
        assert_eq!(settings.backend, "http://100.107.204.86:8913");
    }

    // The prompt tells the model only what this machine can actually do:
    // services with a ctl.sh and runbook topics, or nothing at all.
    #[test]
    fn homelab_context_reflects_the_checkout() {
        let root = std::env::temp_dir().join(format!("ayeaye-butler-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("services/immich")).unwrap();
        std::fs::write(root.join("services/immich/ctl.sh"), "#!/bin/sh\n").unwrap();
        std::fs::create_dir_all(root.join("services/caddy-no-ctl")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/runbook-backups.md"), "# b\n").unwrap();
        std::fs::write(root.join("docs/notes.md"), "# n\n").unwrap();

        let context = super::homelab_context(&root).unwrap();
        assert!(context.contains("Services: immich."), "{context}");
        assert!(context.contains("topics: backups."), "{context}");
        assert!(!context.contains("caddy-no-ctl"), "{context}");

        assert_eq!(super::homelab_context(&root.join("missing")), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_plain_systemd_unit_names_cross_the_root_boundary() {
        for valid in [
            "nginx",
            "ssh.service",
            "getty@tty1.service",
            "dbus-org.example",
        ] {
            assert!(service_name(valid), "{valid:?}");
        }
        for invalid in [
            "",
            "../nginx",
            "nginx;reboot",
            "two services",
            "/tmp/x",
            "💣",
        ] {
            assert!(!service_name(invalid), "{invalid:?}");
        }
        assert!(!service_name(&"a".repeat(129)));
    }
}
