// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! `python_execute` with `host`: the same run on another machine. Inspired by
//! Ansible (https://github.com/ansible/ansible), which pipes Python over SSH to
//! run it where it lands.
//!
//! The one SSH connection carries everything. The worker source and its launch
//! line go down stdin; `-R` forwards the run's callback socket, so results,
//! receipts, wakes and nested MCP calls are the local ones; stdout and stderr
//! come back as the run's output. One SSH master per host (`ControlPersist`)
//! is the persistent socket: after the first run, each run is a new channel.
//! A cancel kills the local `ssh`; the worker sees its stdin close and kills
//! its own process group, so nothing is left running on the remote.
//!
//! A host is a machine from Settings → Machines (`[machines.<id>]` in
//! `~/.config/bboxy/config.toml`, by its name) or an ssh destination from the
//! user's ssh config. `BBOXY450_SSH_CONFIG` names another ssh config and
//! `BBOXY450_MACHINES` another Settings file (tests use a private sshd through
//! them). The same connection serves `host("name")` inside a run: one command
//! there per call, on the same master.
use serde_json::{Value, json};
use tokio::process::Command;
use ulid::Ulid;

/// What a refused `host` is told.
pub(super) const HOST: &str = "host is \"local\", a machine name from Settings → Machines, or an ssh destination: name, user@name or an ssh config alias";
/// The oldest Python the worker runs on (`asyncio.to_thread`).
const PYTHON: (u8, u8) = (3, 9);
/// Exit codes of the checks that run before anything else on the machine.
pub(super) const PREFLIGHT: std::ops::RangeInclusive<i32> = 96..=98;
/// What a preflight line on stderr starts with.
pub(super) const PREFLIGHT_MARK: &str = "bboxy450-preflight: ";

/// The remote shell runs this; it reads the worker (a length line, then that
/// many characters) from stdin and executes it, which reads its launch line next.
fn boot() -> String {
    let (major, minor) = PYTHON;
    format!(
        "import sys\nif sys.version_info<({major},{minor}):\n    sys.stderr.write(\"{PREFLIGHT_MARK}Python {major}.{minor} or newer is needed, this machine has \"+sys.version.split()[0]+\"\\n\");sys.exit(98)\nn=int(sys.stdin.readline());exec(compile(sys.stdin.read(n),\"<bboxy450-worker>\",\"exec\"),{{\"__name__\":\"__main__\"}})"
    )
}

/// A host as ssh takes it: `name`, `user@name` or an ssh config alias. Never an
/// option (a leading `-`), never anything a shell would split, never half a
/// `user@name`.
pub(super) fn valid(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && !host.starts_with('-')
        && !host.starts_with('@')
        && !host.ends_with('@')
        && host.matches('@').count() <= 1
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@' | ':'))
}

/// A directory on the machine: absolute or under `~`, nothing a shell reads as
/// an option or a second line.
fn directory(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.starts_with('-')
        && !path.chars().any(char::is_control)
}

/// Where a `host` leads: the name the caller used, and how ssh reaches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub name: String,
    destination: String,
    port: Option<u16>,
    key: Option<String>,
    /// The machine's directory from Settings; a bare ssh destination has none
    /// and starts in the login directory.
    pub directory: Option<String>,
}

fn settings() -> Option<toml::Table> {
    let path = std::env::var_os("BBOXY450_MACHINES")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            Some(
                std::path::PathBuf::from(std::env::var_os("HOME")?)
                    .join(".config/bboxy/config.toml"),
            )
        })?;
    std::fs::read_to_string(path).ok()?.parse().ok()
}

/// A Settings id is `ssh:<name>` or `fly:<name>`; a person says the name.
fn short(id: &str) -> &str {
    id.strip_prefix("ssh:")
        .or_else(|| id.strip_prefix("fly:"))
        .unwrap_or(id)
}

/// The machines in Settings, as `host.list()` and orient show them. Never keys.
pub(super) fn machines() -> Vec<Value> {
    machines_in(settings().as_ref())
}

fn machines_in(settings: Option<&toml::Table>) -> Vec<Value> {
    let Some(table) = settings
        .and_then(|doc| doc.get("machines"))
        .and_then(toml::Value::as_table)
    else {
        return vec![];
    };
    table
        .iter()
        .map(|(id, entry)| {
            let text = |key: &str| entry.get(key).and_then(toml::Value::as_str);
            let kind = text("via").unwrap_or("ssh");
            let usable = resolve_in(Some(table), short(id));
            json!({"name":short(id),"kind":kind,"directory":text("directory").unwrap_or("~"),
                "python":usable.is_ok(),"problem":usable.err()})
        })
        .collect()
}

/// A machine by name, else the ssh destination as given.
pub(super) fn resolve(host: &str) -> Result<Target, String> {
    let settings = settings();
    resolve_in(
        settings
            .as_ref()
            .and_then(|doc| doc.get("machines"))
            .and_then(toml::Value::as_table),
        host,
    )
}

fn resolve_in(machines: Option<&toml::Table>, host: &str) -> Result<Target, String> {
    let found = machines.and_then(|table| {
        table
            .iter()
            .find(|(id, _)| id.as_str() == host || short(id) == host)
    });
    let Some((_, entry)) = found else {
        if valid(host) && host != "local" {
            return Ok(Target {
                name: host.into(),
                destination: host.into(),
                port: None,
                key: None,
                directory: None,
            });
        }
        return Err(HOST.into());
    };
    let name = short(host);
    let text = |key: &str| entry.get(key).and_then(toml::Value::as_str);
    let via = text("via").unwrap_or("ssh");
    if via != "ssh" {
        return Err(format!(
            "machine {name} is reached through {via}; Python runs on a machine over ssh only"
        ));
    }
    let connect = text("connect").unwrap_or_default();
    if !valid(connect) {
        return Err(format!(
            "machine {name}: its address {connect:?} is not an ssh destination (name or user@name); fix it in Settings → Machines"
        ));
    }
    let port = match text("port").filter(|p| !p.is_empty()) {
        None => None,
        Some(port) => Some(port.parse::<u16>().map_err(|_| {
            format!("machine {name}: port {port:?} is not a number; fix it in Settings → Machines")
        })?),
    };
    let at = text("directory").unwrap_or("~");
    if !directory(at) {
        return Err(format!(
            "machine {name}: directory {at:?} is not a path; fix it in Settings → Machines"
        ));
    }
    Ok(Target {
        name: name.into(),
        destination: connect.into(),
        port,
        key: text("key").filter(|k| !k.is_empty()).map(str::to_owned),
        directory: Some(at.into()),
    })
}

/// One word for a POSIX shell.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// A directory for a POSIX shell: `~` is the login directory there.
fn place(path: &str) -> String {
    match path.strip_prefix('~') {
        Some("") => "\"$HOME\"".into(),
        Some(rest) if rest.starts_with('/') => format!("\"$HOME\"{}", quote(rest)),
        _ => quote(path),
    }
}

/// Enter `path` or stop with a line that names it.
fn enter(path: &str) -> String {
    format!(
        "cd {} 2>/dev/null || {{ echo {} >&2; exit 96; }}; ",
        place(path),
        quote(&format!(
            "{PREFLIGHT_MARK}directory {path} does not exist on this machine"
        ))
    )
}

fn ssh(target: Option<&Target>) -> Command {
    let mut command = Command::new("ssh");
    if let Some(config) = std::env::var_os("BBOXY450_SSH_CONFIG") {
        command.arg("-F").arg(config);
    }
    command.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ControlPath=/tmp/bboxy450-ssh-%C",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=4",
    ]);
    if let Some(target) = target {
        if let Some(port) = target.port {
            command.arg("-p").arg(port.to_string());
        }
        if let Some(key) = &target.key {
            command.arg("-i").arg(key);
        }
    }
    command
}

/// The persistent socket: start this host's SSH master unless one answers. It
/// daemonizes outside any run's process group, so it outlives the run.
pub(super) async fn connect(target: &Target) -> Result<(), String> {
    // One starter per machine: two that both find no master would each start
    // one, and the loser stays behind as a connection nobody owns. A machine
    // that is slow to answer never holds up another.
    static STARTING: std::sync::Mutex<
        std::collections::BTreeMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>,
    > = std::sync::Mutex::new(std::collections::BTreeMap::new());
    let gate = STARTING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(format!("{}:{:?}", target.destination, target.port))
        .or_default()
        .clone();
    let _starting = gate.lock().await;
    let check = ssh(Some(target))
        .args(["-O", "check", "--", &target.destination])
        .output()
        .await
        .map_err(|e| format!("cannot start ssh: {e}"))?;
    if check.status.success() {
        return Ok(());
    }
    let master = ssh(Some(target))
        .args([
            "-o",
            "ControlMaster=yes",
            "-o",
            "ControlPersist=600",
            "-o",
            "ConnectTimeout=15",
            "-f",
            "-N",
            "--",
            &target.destination,
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| format!("cannot start ssh: {e}"))?;
    if master.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&master.stderr).trim().to_owned())
    }
}

/// What a failed connection is told: the machine, ssh's own words, and the
/// names that would have worked.
pub(super) fn unreachable(host: &str, cause: &str) -> String {
    let known: Vec<String> = machines()
        .iter()
        .filter_map(|m| m["name"].as_str().map(str::to_owned))
        .collect();
    format!(
        "cannot reach {host} over ssh: {cause}. Nothing ran there. Machines in Settings: {}",
        if known.is_empty() {
            "none".into()
        } else {
            known.join(", ")
        }
    )
}

/// The callback socket the remote worker dials; ssh forwards it to `local`.
pub(super) fn socket(execution: Ulid) -> String {
    format!("/tmp/bboxy450-py-{execution}.sock")
}

/// What the machine's login shell is handed: one POSIX script, whatever that
/// shell is.
fn script(body: &str) -> String {
    format!("exec /bin/sh -c {}", quote(body))
}

fn worker_script(target: &Target) -> String {
    script(&format!(
        "{}command -v python3 >/dev/null 2>&1 || {{ echo {} >&2; exit 97; }}; exec python3 -I -u -c {}",
        target.directory.as_deref().map(enter).unwrap_or_default(),
        quote(&format!(
            "{PREFLIGHT_MARK}python3 is not installed on this machine"
        )),
        quote(&boot())
    ))
}

/// The worker's process: ssh to the machine, forwarding the callback socket.
pub(super) fn worker(target: &Target, execution: Ulid, local: &str) -> Command {
    let mut command = ssh(Some(target));
    command
        .args(["-o", "ExitOnForwardFailure=yes", "-R"])
        .arg(format!("{}:{local}", socket(execution)))
        .arg("--")
        .arg(&target.destination)
        .arg(worker_script(target));
    command
}

fn command_script(target: &Target, cwd: Option<&str>, argv: &[String]) -> Result<String, String> {
    if cwd.is_some_and(|path| !directory(path)) {
        return Err("command cwd on a machine must be a path there".into());
    }
    let mut body = target.directory.as_deref().map(enter).unwrap_or_default();
    if let Some(path) = cwd {
        body.push_str(&enter(path));
    }
    body.push_str("exec");
    for word in argv {
        body.push(' ');
        body.push_str(&quote(word));
    }
    Ok(script(&body))
}

/// One command on the machine, in its directory (then `cwd`, when given), with
/// this process's stdin, stdout and stderr.
pub(super) fn command(
    target: &Target,
    cwd: Option<&str>,
    argv: &[String],
) -> Result<Command, String> {
    let mut command = ssh(Some(target));
    command
        .arg("--")
        .arg(&target.destination)
        .arg(command_script(target, cwd, argv)?);
    Ok(command)
}

/// What goes down stdin before the launch line: the worker, length-prefixed.
pub(super) fn payload(worker: &str, launch: &[u8]) -> Vec<u8> {
    let mut bytes = format!("{}\n{worker}", worker.chars().count()).into_bytes();
    bytes.extend_from_slice(launch);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        text.parse::<toml::Table>().unwrap()["machines"]
            .as_table()
            .unwrap()
            .clone()
    }

    #[test]
    fn a_name_is_a_machine_before_it_is_an_ssh_destination() {
        let machines = table(
            r#"machines = { "ssh:box" = { via = "ssh", connect = "me@box.example", port = "2222", key = "~/.ssh/box", directory = "~/work" }, "fly:app" = { via = "fly", connect = "app" }, "ssh:half" = { connect = "me@" }, "ssh:port" = { connect = "p", port = "ssh" }, "ssh:dir" = { connect = "d", directory = "-rf" } }"#,
        );
        let box_ = resolve_in(Some(&machines), "box").unwrap();
        assert_eq!(
            (box_.name.as_str(), box_.destination.as_str(), box_.port),
            ("box", "me@box.example", Some(2222))
        );
        assert_eq!(box_.key.as_deref(), Some("~/.ssh/box"));
        assert_eq!(box_.directory.as_deref(), Some("~/work"));
        // The full Settings id names the same machine.
        assert_eq!(resolve_in(Some(&machines), "ssh:box").unwrap(), box_);
        // Anything else is an ssh destination as given, with no directory.
        let plain = resolve_in(Some(&machines), "me@elsewhere").unwrap();
        assert_eq!(
            (plain.destination.as_str(), plain.directory),
            ("me@elsewhere", None)
        );
        assert_eq!(resolve_in(None, "alias").unwrap().destination, "alias");
        // A machine Python cannot reach says why, by name, and is never
        // retried as a bare destination.
        for (name, word) in [
            ("app", "fly"),
            ("half", "not an ssh destination"),
            ("port", "not a number"),
            ("dir", "not a path"),
        ] {
            let error = resolve_in(Some(&machines), name).unwrap_err();
            assert!(error.contains(name) && error.contains(word), "{error}");
        }
        for bad in [
            "",
            "local",
            "-oProxyCommand=x",
            "a b",
            "me@",
            "@box",
            "a@b@c",
            "x;y",
        ] {
            assert_eq!(resolve_in(Some(&machines), bad).unwrap_err(), HOST, "{bad}");
        }
        let listed = machines_in(Some(
            &r#"machines = { "ssh:box" = { connect = "box", key = "secret-path" }, "ssh:half" = { connect = "me@" } }"#
                .parse()
                .unwrap(),
        ));
        assert_eq!(listed[0]["name"], "box");
        assert_eq!(listed[0]["python"], true);
        assert_eq!(listed[1]["python"], false);
        assert!(!listed.iter().any(|m| m.to_string().contains("secret-path")));
        assert!(machines_in(None).is_empty());
    }

    #[test]
    fn a_remote_script_survives_quotes_and_enters_the_directory_first() {
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(place("~"), "\"$HOME\"");
        assert_eq!(place("~/a b"), "\"$HOME\"'/a b'");
        assert_eq!(place("/srv/x"), "'/srv/x'");
        assert_eq!(place("~user"), "'~user'");
        let target = Target {
            name: "box".into(),
            destination: "box".into(),
            port: None,
            key: None,
            directory: Some("~/work".into()),
        };
        let argv = [
            "printf".to_owned(),
            "%s".to_owned(),
            "a'b; rm -rf $HOME".to_owned(),
        ];
        let line = command_script(&target, Some("sub dir"), &argv).unwrap();
        // Run the line as the remote login shell would, with a private HOME.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("work/sub dir")).unwrap();
        let run = |line: &str| {
            std::process::Command::new("/bin/sh")
                .args(["-c", line])
                .env("HOME", home.path())
                .output()
                .unwrap()
        };
        let done = run(&line);
        assert_eq!(String::from_utf8_lossy(&done.stdout), "a'b; rm -rf $HOME");
        assert!(home.path().join("work").exists());
        // A missing directory stops before the command, and says which.
        let gone = run(&command_script(&target, Some("absent"), &argv).unwrap());
        assert_eq!(gone.status.code(), Some(96));
        assert!(gone.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&gone.stderr)
                .contains("bboxy450-preflight: directory absent does not exist"),
            "{gone:?}"
        );
        assert!(command_script(&target, Some("-x"), &argv).is_err());
        assert!(command_script(&target, Some("a\nb"), &argv).is_err());
    }

    #[test]
    fn preflight_names_a_missing_or_old_python() {
        let target = Target {
            name: "box".into(),
            destination: "box".into(),
            port: None,
            key: None,
            directory: None,
        };
        let empty = tempfile::tempdir().unwrap();
        let none = std::process::Command::new("/bin/sh")
            .args(["-c", &worker_script(&target)])
            .env("PATH", empty.path())
            .output()
            .unwrap();
        assert_eq!(none.status.code(), Some(97), "{none:?}");
        assert!(
            String::from_utf8_lossy(&none.stderr)
                .contains("bboxy450-preflight: python3 is not installed"),
            "{none:?}"
        );
        // The version gate itself: the same boot text with an impossible floor.
        let old = boot().replace(&format!("<({},{})", PYTHON.0, PYTHON.1), "<(99,0)");
        let Ok(old) = std::process::Command::new("python3")
            .args(["-I", "-c", &old])
            .stdin(std::process::Stdio::null())
            .output()
        else {
            return;
        };
        assert_eq!(old.status.code(), Some(98), "{old:?}");
        assert!(
            String::from_utf8_lossy(&old.stderr)
                .contains("bboxy450-preflight: Python 3.9 or newer"),
            "{old:?}"
        );
        assert!(PREFLIGHT.contains(&96) && PREFLIGHT.contains(&98));
    }
}
