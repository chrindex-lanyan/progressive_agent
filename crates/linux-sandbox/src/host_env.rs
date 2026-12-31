//! Launch environment for a single explicitly approved Linux host command.
//! Read it on the executing machine at spawn time, never from a tool request.
use nix::unistd::Uid;
use std::ffi::{OsStr, OsString};
use std::process::Command;

pub fn effective_uid() -> u32 {
    Uid::effective().as_raw()
}

/// Keep the executing account's development tools and agent sockets usable
/// without copying the PA process environment into a child or a persisted plan.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    configure(&mut command, |key| std::env::var_os(key));
    command
}

fn configure(command: &mut Command, lookup: impl Fn(&str) -> Option<OsString>) {
    command.env_clear().env(
        "PATH",
        lookup("PATH")
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()),
    );
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "XDG_CONFIG_HOME",
        "XDG_RUNTIME_DIR",
        "SSH_AUTH_SOCK",
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
        "DOCKER_CONFIG",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CERT_PATH",
    ] {
        if let Some(value) = lookup(key) {
            command.env(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_once_inherits_only_host_development_settings() {
        let mut cmd = Command::new("/usr/bin/env");
        cmd.env("PA_INTERNAL", "fixture");
        configure(&mut cmd, |key| {
            Some(match key {
                "HOME" => "/home/dev".into(),
                "SSH_AUTH_SOCK" => "/run/user/1000/agent".into(),
                "DOCKER_HOST" => "unix:///run/user/1000/docker.sock".into(),
                "BASH_ENV" | "LD_PRELOAD" | "PA_TOKEN" | "API_KEY" => "private".into(),
                _ => return None,
            })
        });
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        let env = std::str::from_utf8(&output.stdout).unwrap();
        assert_eq!(env.lines().count(), 4);
        for expected in [
            "HOME=/home/dev",
            "PATH=/usr/local/bin:/usr/bin:/bin",
            "SSH_AUTH_SOCK=/run/user/1000/agent",
            "DOCKER_HOST=unix:///run/user/1000/docker.sock",
        ] {
            assert!(env.lines().any(|line| line == expected));
        }
    }
}
