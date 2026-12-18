//! `run:` keys: launch a shell command instead of injecting keys.
//!
//! A binding whose shortcut starts with `run:` runs the rest as a `bash -lc`
//! command. `{dir}` is replaced with the shell-quoted folder of the focused
//! window, which is also exported as `$LOGIMAP_DIR` and used as the working
//! directory. The folder comes from the window caption, so for Dolphin turn on
//! "Show full path inside title bar".
//!
//! Commands start with `systemd-run --user`, in their own transient unit, so
//! they outlive daemon restarts. Inside a distrobox or toolbox container the
//! call is routed to the host with `distrobox-host-exec` or `host-spawn`.
use anyhow::{Result, ensure};
use regex::Regex;
use std::{
    ffi::OsString,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    thread,
};

fn strip<'a>(shortcut: &'a str, prefix: &str) -> Option<&'a str> {
    let s = shortcut.trim();
    s.get(..prefix.len())
        .filter(|p| p.eq_ignore_ascii_case(prefix))
        .map(|_| s[prefix.len()..].trim())
}

/// The command of a `run:` shortcut, or None for an ordinary shortcut.
pub fn command(shortcut: &str) -> Option<&str> {
    strip(shortcut, "run:")
}

/// The chord of a `toggle:` shortcut, which holds it down until the key is
/// pressed again (e.g. `toggle:w` to keep walking in a game).
pub fn toggle(shortcut: &str) -> Option<&str> {
    strip(shortcut, "toggle:")
}

/// Check a binding's shortcut: a `run:` command, a `toggle:` chord, or keys
/// to inject.
pub fn validate(shortcut: &str) -> Result<()> {
    if let Some(cmd) = command(shortcut) {
        ensure!(!cmd.is_empty(), "run: needs a command");
        ensure!(cmd.len() <= 8192, "command too long");
        return Ok(());
    }
    if let Some(chord) = toggle(shortcut) {
        return crate::inject::chord(chord).map(drop);
    }
    crate::inject::parse(shortcut).map(drop)
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from)
}

/// Best-effort folder for the focused window's caption; falls back to $HOME.
pub fn focus_dir(caption: Option<&str>) -> PathBuf {
    // "<path> — Dolphin" (an em dash, as KDE apps format captions).
    static SUFFIX: OnceLock<Option<Regex>> = OnceLock::new();
    let suffix = SUFFIX.get_or_init(|| Regex::new(r"\s+[—–-]\s+[^—–]+$").ok());
    let caption = caption.unwrap_or_default().trim();
    let stripped = suffix
        .as_ref()
        .map_or(caption.into(), |r| r.replace(caption, ""));
    for cand in [stripped.trim(), caption] {
        let path = if cand == "~" {
            home()
        } else if let Some(rest) = cand.strip_prefix("~/") {
            home().join(rest)
        } else {
            PathBuf::from(cand)
        };
        if path.is_absolute() && path.is_dir() {
            return path;
        }
    }
    home()
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn in_container() -> bool {
    Path::new("/run/.containerenv").exists() || Path::new("/.dockerenv").exists()
}

/// The full command line: `[host-exec] systemd-run ... bash -lc <command>`.
fn argv(command: &str, dir: &Path, host_exec: Option<PathBuf>) -> Vec<OsString> {
    let command = command.replace("{dir}", &quote(&dir.to_string_lossy()));
    let mut argv: Vec<OsString> = host_exec.into_iter().map(Into::into).collect();
    let mut working = OsString::from("--working-directory=");
    working.push(dir);
    let mut env = OsString::from("--setenv=LOGIMAP_DIR=");
    env.push(dir);
    argv.extend(
        ["systemd-run", "--user", "--collect", "--quiet"]
            .map(OsString::from)
            .into_iter()
            .chain([working, env])
            .chain(["--", "bash", "-lc"].map(OsString::from))
            .chain([command.into()]),
    );
    argv
}

/// Start `command` for the window with this caption without waiting for it.
/// Only the exit status is logged: commands and captions stay private.
pub fn run(command: &str, caption: Option<&str>) -> Result<()> {
    let dir = focus_dir(caption);
    let host_exec = if in_container() {
        let found = which("distrobox-host-exec").or_else(|| which("host-spawn"));
        if found.is_none() {
            diagnostic!("No distrobox-host-exec; running the command in the container");
        }
        found
    } else {
        None
    };
    let argv = argv(command, &dir, host_exec);
    let (program, args) = argv.split_first().ok_or_else(|| anyhow::anyhow!("empty"))?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    // systemd-run returns once the unit has started, so this only reaps it.
    thread::spawn(move || match child.wait() {
        Ok(status) if !status.success() => {
            diagnostic!("Command failed to start: {status}");
        }
        Err(e) => diagnostic!("Command failed to start: {e}"),
        Ok(_) => {}
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_commands() -> Result<()> {
        assert_eq!(command("  RUN: konsole "), Some("konsole"));
        assert_eq!(command("run:"), Some(""));
        assert_eq!(command("ctrl+r"), None);
        assert_eq!(command("r"), None);
        validate("run: kate {dir}")?;
        validate("ctrl+shift+t")?;
        assert_eq!(toggle(" Toggle: shift+w"), Some("shift+w"));
        assert_eq!(toggle("run: x"), None);
        validate("toggle:w")?;
        assert!(validate("toggle:w,s").is_err());
        assert!(validate("run:  ").is_err());
        assert!(validate("ctrl+nosuchkey").is_err());
        Ok(())
    }

    #[test]
    fn folders_from_captions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let d = dir.path().to_string_lossy().into_owned();
        assert_eq!(focus_dir(Some(&format!("{d} — Dolphin"))), dir.path());
        assert_eq!(focus_dir(Some(&d)), dir.path());
        assert_eq!(focus_dir(Some("Inbox — Mozilla Thunderbird")), home());
        assert_eq!(focus_dir(None), home());
        Ok(())
    }

    #[test]
    fn command_line() {
        let a = argv("code {dir}", Path::new("/tmp/it's here"), None);
        assert_eq!(a[0], "systemd-run");
        assert!(a.contains(&"--working-directory=/tmp/it's here".into()));
        assert!(a.contains(&"--setenv=LOGIMAP_DIR=/tmp/it's here".into()));
        assert_eq!(a.last(), Some(&r"code '/tmp/it'\''s here'".into()));
        let a = argv(
            "x",
            Path::new("/"),
            Some("/usr/bin/distrobox-host-exec".into()),
        );
        assert_eq!(a[0], "/usr/bin/distrobox-host-exec");
        assert_eq!(a[1], "systemd-run");
    }
}
