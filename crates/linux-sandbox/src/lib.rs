//! Shared Linux execution environment. Callers decide which workspace to mount,
//! its access mode, and whether network access is authorized.
#![cfg(target_os = "linux")]

mod fd;
pub mod host_env;
pub mod instructions;
pub mod toolchains;
pub mod workspace;

pub use fd::pass_to_bwrap;
use nix::sys::memfd::{MFdFlags, memfd_create};
use nix::unistd::{Gid, Uid};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use toolchains::{
    apply_ro_blacklist_and_masks, build_sandbox_path, canonicalize_masks, usable_host_home,
};

const HOME: &str = "/tmp/home";

/// Resolve the actual namespace UID and GID locally without exposing the
/// host account database, group membership, login shell or home directory.
/// Bubblewrap consumes both descriptors before running the target program.
fn mount_identity(cmd: &mut Command) -> io::Result<()> {
    let uid = Uid::current();
    let gid = Gid::current();
    let mut files = Vec::with_capacity(2);
    for (path, entry) in [
        ("/etc/passwd", format!("pa:x:{uid}:{gid}::{HOME}:/bin/sh\n")),
        ("/etc/group", format!("pa:x:{gid}:\n")),
    ] {
        let mut file = File::from(memfd_create(c"pa-identity", MFdFlags::MFD_CLOEXEC)?);
        file.write_all(entry.as_bytes())?;
        file.rewind()?;
        cmd.arg("--ro-bind-data")
            .arg(file.as_raw_fd().to_string())
            .arg(path);
        files.push(file);
    }
    pass_to_bwrap(cmd, files);
    Ok(())
}

// Use the distribution's read-only hierarchy as a unit. Cross compilers
// also depend on target-specific sysroots outside bin, include and lib.
const USR: &str = "/usr";
const USR_ALIASES: &[(&str, &str)] = &[
    ("/bin", "usr/bin"),
    ("/sbin", "usr/sbin"),
    ("/lib", "usr/lib"),
    ("/lib64", "usr/lib64"),
    ("/lib32", "usr/lib32"),
];

/// The executable policy and PATH selection use the exact roots mounted below.
pub fn in_system_runtime(path: &Path) -> bool {
    path.starts_with(USR) || USR_ALIASES.iter().any(|(root, _)| path.starts_with(root))
}

fn mount_system(cmd: &mut Command) {
    cmd.args(["--ro-bind", USR, USR]);
    for path in [
        "/etc/alternatives",
        "/etc/ld.so.cache",
        "/etc/ld.so.conf",
        "/etc/ld.so.conf.d",
    ] {
        cmd.args(["--ro-bind-try", path, path]);
    }
    // Preserve the host's merged-/usr layout (including split-/usr distros).
    for &(path, target) in USR_ALIASES {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        if meta.is_dir() {
            cmd.args(["--ro-bind", path, path]);
        } else if meta.file_type().is_symlink() {
            cmd.args(["--symlink", target, path]);
        }
    }
}

fn mount_network(cmd: &mut Command) {
    // Resolve systemd-resolved's symlink without mounting its /run parent.
    if let Ok(canon) = std::fs::canonicalize("/etc/resolv.conf")
        && canon.is_file()
    {
        cmd.arg("--ro-bind-try").arg(canon).arg("/etc/resolv.conf");
    }
    for path in [
        "/etc/hosts",
        "/etc/nsswitch.conf",
        "/etc/ssl",
        "/etc/ca-certificates",
        "/etc/pki",
    ] {
        cmd.args(["--ro-bind-try", path, path]);
    }
}

/// Mount a private directory owned by the execution host. Keep /tmp per process.
pub fn bind_scratch(cmd: &mut Command, path: &Path) {
    cmd.arg("--bind")
        .arg(path)
        .args(["/scratch", "--setenv", "PA_SCRATCH", "/scratch"]);
}

/// Build the common workspace base before applying project-specific mounts.
/// No raw parent environment is inherited. Any trusted caller overrides are
/// appended separately after this baseline.
pub fn workspace_command(
    bwrap: &Path,
    raw_home: Option<&Path>,
    host_path: Option<&OsStr>,
    extra_masks: &[PathBuf],
    allow_network: bool,
    disable_userns: bool,
) -> io::Result<Command> {
    let masks = canonicalize_masks(extra_masks);
    let host_home =
        usable_host_home(raw_home).filter(|home| !masks.iter().any(|m| home.canon.starts_with(m)));
    let roots = toolchains::toolchain_roots(&masks);
    let path = build_sandbox_path(host_home.as_ref(), host_path, &masks, &roots);

    let mut cmd = Command::new(bwrap);
    cmd.env_clear().current_dir("/").arg("--unshare-user");
    if disable_userns {
        cmd.arg("--disable-userns");
    }
    if !allow_network {
        cmd.arg("--unshare-net");
    }
    cmd.args([
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--cap-drop",
        "ALL",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
    ]);
    mount_system(&mut cmd);
    cmd.args([
        "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--dir", HOME,
    ]);
    mount_identity(&mut cmd)?;
    if allow_network {
        mount_network(&mut cmd);
    }
    apply_ro_blacklist_and_masks(&mut cmd, host_home.as_ref(), &masks, &roots, allow_network);

    for (key, value) in [
        ("PATH", path.as_str()),
        ("HOME", HOME),
        ("TMPDIR", "/tmp"),
        ("LANG", "C.UTF-8"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ] {
        cmd.args(["--setenv", key, value]);
    }
    if let Some(home) = host_home.as_ref() {
        for (key, relative) in [
            ("RUSTUP_HOME", ".rustup"),
            ("CARGO_HOME", ".cargo"),
            ("GOPATH", "go"),
            ("PYENV_ROOT", ".pyenv"),
        ] {
            if let Ok(dir) = std::fs::canonicalize(home.canon.join(relative))
                && dir.is_dir()
                && dir.starts_with(&home.canon)
                && !masks.iter().any(|m| dir.starts_with(m))
            {
                cmd.arg("--setenv").arg(key).arg(dir);
            }
        }
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_view_keeps_identity_private_with_or_without_network() {
        let bwrap = Path::new("/usr/bin/bwrap");
        for network in [false, true] {
            let cmd = workspace_command(bwrap, None, None, &[], network, false).unwrap();
            let args: Vec<_> = cmd.get_args().collect();
            assert!(
                args.windows(3)
                    .any(|a| a[0] == "--ro-bind" && a[1] == "/usr" && a[2] == "/usr")
            );
            assert_eq!(args.contains(&OsStr::new("--unshare-net")), !network);
            assert_eq!(args.contains(&OsStr::new("/etc/hosts")), network);
            for p in ["/", "/run", "/var/run", "/etc", "/home"] {
                assert!(!args.contains(&OsStr::new(p)));
            }
            for p in ["/etc/passwd", "/etc/group"] {
                assert!(
                    args.windows(3)
                        .any(|group| group[0] == "--ro-bind-data" && group[2] == p)
                );
            }
        }
    }

    #[test]
    fn identity_resolves_in_a_live_namespace() {
        let bwrap = Path::new("/usr/bin/bwrap");
        // Check the host independently of the launcher under test. A container
        // can have Bubblewrap installed while denying namespace creation.
        if !Command::new(bwrap)
            .args([
                "--unshare-user",
                "--unshare-net",
                "--ro-bind",
                "/",
                "/",
                "--",
                "/bin/true",
            ])
            .output()
            .is_ok_and(|out| out.status.success())
        {
            eprintln!("Bubblewrap namespaces unavailable");
            return;
        }
        for network in [false, true] {
            let mut cmd = workspace_command(bwrap, None, None, &[], network, false).unwrap();
            // Test the real libc name lookup as well as the numeric identity.
            let output = cmd
                .args([
                    "--",
                    "/bin/sh",
                    "-ec",
                    r#"
                test "$(id -un)" = pa
                test "$(id -gn)" = pa
                test "$(cat /etc/passwd)" = "pa:x:$(id -u):$(id -g)::$HOME:/bin/sh"
                test "$(cat /etc/group)" = "pa:x:$(id -g):"
                test ! -e /etc/shadow
                test ! -e /var/run/docker.sock
                test ! -e /run/docker.sock
                test "$HOME" = /tmp/home
                test -w "$HOME"
                test -e /proc/self/exe
                printf '%s:%s' "$(id -u)" "$(id -g)"
            "#,
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("{}:{}", Uid::current(), Gid::current())
            );
        }
    }
}
