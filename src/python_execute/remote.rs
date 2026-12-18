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
//! Hosts come from the user's ssh config; `BBOXY450_SSH_CONFIG` names another
//! config file (tests use a private sshd through it).
use tokio::process::Command;
use ulid::Ulid;

/// The remote shell runs this; it reads the worker (a length line, then that
/// many characters) from stdin and executes it, which reads its launch line next.
const BOOT: &str = r#"python3 -I -u -c 'import sys;n=int(sys.stdin.readline());exec(compile(sys.stdin.read(n),"<bboxy450-worker>","exec"),{"__name__":"__main__"})'"#;

/// A host as ssh takes it: `name`, `user@name` or an ssh config alias. Never an
/// option (a leading `-`), never anything a shell would split.
pub(super) fn valid(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@' | ':'))
}

fn ssh() -> Command {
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
    command
}

/// The persistent socket: start this host's SSH master unless one answers. It
/// daemonizes outside any run's process group, so it outlives the run.
pub(super) async fn connect(host: &str) -> Result<(), String> {
    let check = ssh()
        .args(["-O", "check", "--", host])
        .output()
        .await
        .map_err(|e| format!("cannot start ssh: {e}"))?;
    if check.status.success() {
        return Ok(());
    }
    let master = ssh()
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
            host,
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

/// The callback socket the remote worker dials; ssh forwards it to `local`.
pub(super) fn socket(execution: Ulid) -> String {
    format!("/tmp/bboxy450-py-{execution}.sock")
}

/// The worker's process: ssh to `host`, forwarding the callback socket.
pub(super) fn worker(host: &str, execution: Ulid, local: &str) -> Command {
    let mut command = ssh();
    command
        .args(["-o", "ExitOnForwardFailure=yes", "-R"])
        .arg(format!("{}:{local}", socket(execution)))
        .args(["--", host, BOOT]);
    command
}

/// What goes down stdin before the launch line: the worker, length-prefixed.
pub(super) fn payload(worker: &str, launch: &[u8]) -> Vec<u8> {
    let mut bytes = format!("{}\n{worker}", worker.chars().count()).into_bytes();
    bytes.extend_from_slice(launch);
    bytes
}
