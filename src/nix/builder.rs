use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use console::strip_ansi_codes;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget};
use rootcause::Result;
use serde::Deserialize;
use whoami::username;

use crate::nix::cachix;
use crate::package::{Package, UpdateStatus};

pub fn build_package(package: &mut Package, pb: &ProgressBar, build_path: &Path, cache: bool) -> Result<()> {
    fs::create_dir_all(build_path)?;

    let log_file = build_path.join(format!("{}.log", package.name));

    pb.set_message(format!("{}: Building ...", package.name()));

    let (status, log) = nix_build(package, "Building", Some(pb))?;

    fs::write(&log_file, log)?;

    if status.success() {
        package.result.status.insert(UpdateStatus::Built);

        if cache {
            push_to_cachix(package, pb)?;
        }
    }

    Ok(())
}

/// Returns the exit status and the ANSI-free build log.
pub fn nix_build(package: &Package, action: &str, pb: Option<&ProgressBar>) -> Result<(ExitStatus, String)> {
    let mut child = Command::new("nix")
        .args(["build", &format!(".#{}", package.name), "--no-link", "--log-format", "internal-json", "-L"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut log = BuildLog::default();

    for line in BufReader::new(child.stderr.take().expect("stderr is piped")).split(b'\n') {
        if log.push(&String::from_utf8_lossy(&line?))
            && let Some(pb) = pb
        {
            pb.set_message(format!("{}: {action} {}", package.name(), log.progress()));
        }
    }

    Ok((child.wait()?, log.text))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum Event {
    Msg {
        msg: String,
    },
    Result {
        #[serde(rename = "type")]
        kind: u32,
        #[serde(default)]
        fields: Vec<serde_json::Value>,
    },
    #[serde(other)]
    Other,
}

// Result types from nix's `--log-format internal-json`.
const BUILD_LOG_LINE: u32 = 101;
const SET_PHASE: u32 = 104;

#[derive(Default)]
struct BuildLog {
    text: String,
    phase: Option<String>,
    step: Option<String>,
    crates: usize,
}

impl BuildLog {
    /// Records one stderr line; returns true when the progress message changed.
    fn push(&mut self, line: &str) -> bool {
        let Some(event) = line.strip_prefix("@nix ").and_then(|json| serde_json::from_str(json).ok()) else {
            self.append(line);
            return false;
        };

        match event {
            Event::Msg { msg } => self.append(&msg),
            Event::Result { kind, fields } => {
                let Some(field) = fields.first().and_then(serde_json::Value::as_str) else {
                    return false;
                };
                match kind {
                    BUILD_LOG_LINE => return self.log_line(field),
                    SET_PHASE => {
                        self.phase = Some(field.to_owned());
                        return true;
                    }
                    _ => {}
                }
            }
            Event::Other => {}
        }
        false
    }

    fn log_line(&mut self, line: &str) -> bool {
        self.append(line);
        let line = strip_ansi_codes(line);
        let line = line.trim();

        if line.starts_with("Compiling ") {
            self.crates += 1;
        } else if !line.starts_with("Building subPackage ") {
            return false;
        }
        self.step = Some(line.to_owned());
        true
    }

    fn append(&mut self, text: &str) {
        self.text.push_str(&strip_ansi_codes(text));
        self.text.push('\n');
    }

    fn progress(&self) -> String {
        let phase = self.phase.as_deref().unwrap_or("...");
        match (&self.step, self.crates) {
            (None, _) => phase.to_owned(),
            (Some(step), 0) => format!("{phase}: {step}"),
            (Some(step), n) => format!("{phase}: {step} ({n} crates)"),
        }
    }
}

pub fn push_to_cachix(package: &mut Package, pb: &ProgressBar) -> Result<()> {
    pb.set_message(format!("{}: Pushing to cachix ...", package.name()));

    // The package spinner already reports this step; per-path bars would fight main's MultiProgress for stderr.
    let hidden = MultiProgress::with_draw_target(ProgressDrawTarget::hidden());

    cachix::push(&username()?, &[format!(".#{}", package.name)], &hidden)?;

    package.result.status.insert(UpdateStatus::Cached);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::BuildLog;

    #[test]
    fn build_log_tracks_phase_and_crates() {
        let mut log = BuildLog::default();

        assert!(log.push(r#"@nix {"action":"result","fields":["buildPhase"],"id":1,"type":104}"#));
        assert_eq!(log.progress(), "buildPhase");

        assert!(log.push(r#"@nix {"action":"result","fields":["   Compiling serde v1.0.210"],"id":1,"type":101}"#));
        assert!(log.push(r#"@nix {"action":"result","fields":["   Compiling libc v0.2.150"],"id":1,"type":101}"#));
        assert!(!log.push(r#"@nix {"action":"result","fields":["warning: unused"],"id":1,"type":101}"#));
        assert_eq!(log.progress(), "buildPhase: Compiling libc v0.2.150 (2 crates)");

        assert!(log.push(r#"@nix {"action":"result","fields":["Building subPackage ./cmd/foo"],"id":1,"type":101}"#));
        assert_eq!(log.progress(), "buildPhase: Building subPackage ./cmd/foo (2 crates)");

        assert!(!log.push(r#"@nix {"action":"start","id":2,"level":4,"text":"downloading","type":101}"#));
        assert!(!log.push(r#"@nix {"action":"result","fields":[3,3,0,0],"id":2,"type":105}"#));
    }

    #[test]
    fn build_log_text_strips_ansi_from_hash_mismatch() {
        let mut log = BuildLog::default();
        log.push(r#"@nix {"action":"msg","level":0,"msg":"\u001b[31;1merror:\u001b[0m hash mismatch:\n            specified: \u001b[35;1msha256-AAAA=\u001b[0m\n                  got: \u001b[35;1msha256-EFUd=\u001b[0m"}"#);
        log.push("plain stderr line");

        assert!(log.text.contains("error: hash mismatch"));
        assert!(log.text.lines().any(|l| l.trim() == "got: sha256-EFUd="));
        assert!(log.text.ends_with("plain stderr line\n"));
    }
}
