//! Pi-style configuration value resolution for MCP `env`, `headers` and
//! `oauth.client_secret` values.
//!
//! - `$NAME` and `${NAME}` insert an environment variable. Unset or empty
//!   variables are errors, so a missing secret never becomes an empty header.
//! - `$$` is a literal `$` and `$!` a literal `!` (only meaningful in
//!   templates).
//! - A value that starts with `!` is a command: the rest runs in a shell with
//!   a 10 second timeout and its trimmed stdout is the value. It must make up
//!   the whole value; nothing is interpolated inside it.
//!
//! Error text names the failing variable or the failure kind, never a value
//! and never the command line (it may contain a credential).

use std::path::Path;
use std::time::Duration;

use slim_core::process::{ExecutableResolver, ProcessOutputBudget, ProcessRequest, ProcessRunner};

pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const COMMAND_OUTPUT_LIMIT: usize = 64 * 1024;

/// Where interpolation reads its inputs. Production uses [`SystemSource`];
/// tests inject fixed values.
pub(crate) trait ValueSource {
    fn env_var(&self, name: &str) -> Option<String>;
    /// Runs `command` (the text after the leading `!`) with `cwd` as the
    /// working directory and returns its raw stdout.
    fn run_command(&self, command: &str, cwd: &Path) -> Result<String, String>;
}

pub(crate) struct SystemSource;

impl ValueSource for SystemSource {
    fn env_var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn run_command(&self, command: &str, cwd: &Path) -> Result<String, String> {
        let runner = ProcessRunner::new(ExecutableResolver::default());
        let (program, args) = shell_invocation(&runner, command)?;
        let output = runner
            .run(ProcessRequest {
                cwd: cwd.to_path_buf(),
                program,
                args,
                timeout: COMMAND_TIMEOUT,
                cancellation: None,
                output_budget: ProcessOutputBudget::per_stream(COMMAND_OUTPUT_LIMIT),
            })
            .map_err(|error| format!("shell command could not be started ({})", error.kind()))?;
        if output.timed_out {
            return Err(format!(
                "shell command timed out after {} s",
                COMMAND_TIMEOUT.as_secs()
            ));
        }
        if !output.output.status.success() {
            return Err(match output.output.status.code() {
                Some(code) => format!("shell command exited with status {code}"),
                None => "shell command was terminated".to_owned(),
            });
        }
        if output.stdout_discarded_bytes > 0 {
            return Err(format!(
                "shell command output exceeded {COMMAND_OUTPUT_LIMIT} bytes"
            ));
        }
        Ok(String::from_utf8_lossy(&output.output.stdout).into_owned())
    }
}

#[cfg(windows)]
fn shell_invocation(
    runner: &ProcessRunner,
    command: &str,
) -> Result<(std::path::PathBuf, Vec<std::ffi::OsString>), String> {
    let program = runner
        .resolve_powershell()
        .map_err(|error| format!("shell command could not be started ({})", error.kind()))?
        .ok_or_else(|| "neither pwsh nor powershell was found on PATH".to_owned())?;
    // Same shell, UTF-8 setup and exit status rules as the native shell tool.
    let script = format!(
        "$utf8 = [System.Text.UTF8Encoding]::new($false)\n\
         $OutputEncoding = $utf8\n\
         [Console]::InputEncoding = $utf8\n\
         [Console]::OutputEncoding = $utf8\n\
         {command}\n\
         if (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; \
         if ($LASTEXITCODE -eq 0 -and $Error.Count -and \
         $Error[0].FullyQualifiedErrorId -eq 'NativeCommandError') {{ exit 0 }}; exit 1 }}"
    );
    Ok((
        program,
        [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect(),
    ))
}

#[cfg(not(windows))]
fn shell_invocation(
    runner: &ProcessRunner,
    command: &str,
) -> Result<(std::path::PathBuf, Vec<std::ffi::OsString>), String> {
    let program = runner
        .resolver()
        .resolve("sh")
        .map_err(|error| format!("shell command could not be started ({})", error.kind()))?
        .ok_or_else(|| "sh was not found on PATH".to_owned())?;
    Ok((
        program,
        vec!["-c".into(), std::ffi::OsString::from(command)],
    ))
}

enum Part {
    Literal(String),
    Env(String),
}

pub(crate) fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn push_literal(parts: &mut Vec<Part>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(Part::Literal(last)) = parts.last_mut() {
        last.push_str(text);
    } else {
        parts.push(Part::Literal(text.to_owned()));
    }
}

fn parse_template(config: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut rest = config;
    while let Some(dollar) = rest.find('$') {
        push_literal(&mut parts, &rest[..dollar]);
        let after = &rest[dollar + 1..];
        let mut chars = after.chars();
        match chars.next() {
            Some(escaped @ ('$' | '!')) => {
                push_literal(&mut parts, &escaped.to_string());
                rest = &after[1..];
            }
            Some('{') => match after[1..].split_once('}') {
                Some((name, tail)) => {
                    if valid_env_name(name) {
                        parts.push(Part::Env(name.to_owned()));
                    } else {
                        push_literal(&mut parts, &format!("${{{name}}}"));
                    }
                    rest = tail;
                }
                None => {
                    push_literal(&mut parts, "$");
                    rest = after;
                }
            },
            _ => {
                let name_len = after
                    .char_indices()
                    .take_while(|(index, ch)| {
                        if *index == 0 {
                            ch.is_ascii_alphabetic() || *ch == '_'
                        } else {
                            ch.is_ascii_alphanumeric() || *ch == '_'
                        }
                    })
                    .count();
                if name_len == 0 {
                    push_literal(&mut parts, "$");
                    rest = after;
                } else {
                    parts.push(Part::Env(after[..name_len].to_owned()));
                    rest = &after[name_len..];
                }
            }
        }
    }
    push_literal(&mut parts, rest);
    parts
}

/// Resolves one configuration value. `cwd` is where a `!command` runs.
pub(crate) fn resolve_value(
    raw: &str,
    cwd: &Path,
    source: &dyn ValueSource,
) -> Result<String, String> {
    if let Some(command) = raw.strip_prefix('!') {
        if command.trim().is_empty() {
            return Err("shell command is empty".to_owned());
        }
        let output = source.run_command(command, cwd)?;
        let value = output.trim();
        if value.is_empty() {
            return Err("shell command produced no output".to_owned());
        }
        return Ok(value.to_owned());
    }
    let parts = parse_template(raw);
    let mut missing: Vec<&str> = Vec::new();
    let mut resolved = String::new();
    for part in &parts {
        match part {
            Part::Literal(text) => resolved.push_str(text),
            Part::Env(name) => match source.env_var(name).filter(|value| !value.is_empty()) {
                Some(value) => resolved.push_str(&value),
                None => {
                    if !missing.contains(&name.as_str()) {
                        missing.push(name);
                    }
                }
            },
        }
    }
    match missing.as_slice() {
        [] => Ok(resolved),
        [one] => Err(format!("environment variable {one} is not set")),
        many => Err(format!(
            "environment variables {} are not set",
            many.join(", ")
        )),
    }
}

