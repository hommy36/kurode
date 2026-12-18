//! Command resolution for AI CLI presets, shells and Windows shims.

use std::env;
#[cfg(windows)]
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::error::TermError;

#[cfg(windows)]
pub(crate) const CMD_ENV_SPACE: &str = "KURODE_CMD_SPACE";
#[cfg(windows)]
pub(crate) const CMD_ENV_TAB: &str = "KURODE_CMD_TAB";
#[cfg(windows)]
pub(crate) const CMD_ENV_LF: &str = "KURODE_CMD_LF";
#[cfg(windows)]
pub(crate) const CMD_ENV_CR: &str = "KURODE_CMD_CR";
#[cfg(windows)]
pub(crate) const CMD_ENV_QUOTE: &str = "KURODE_CMD_QUOTE";
#[cfg(windows)]
pub(crate) const CMD_ENV_PERCENT: &str = "KURODE_CMD_PERCENT";

/// Fully resolved command ready to be spawned inside a PTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl ResolvedCommand {
    pub fn display_name(&self) -> String {
        self.program
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.program.display().to_string())
    }
}

/// Return whether the command (or the `auto` shell selector) can be spawned.
pub fn command_available(cmd: &str) -> bool {
    resolve_command(cmd, &[]).is_ok()
}

/// Resolve a preset command string and arguments into a spawnable executable.
pub fn resolve_command(cmd: &str, args: &[String]) -> Result<ResolvedCommand, TermError> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err(TermError::CommandNotFound(cmd.to_owned()));
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        let shell = default_shell().ok_or_else(|| TermError::CommandNotFound("auto".to_owned()))?;
        return Ok(resolved_or_wrapped(shell, args.to_vec()));
    }
    let program =
        find_executable(trimmed).ok_or_else(|| TermError::CommandNotFound(trimmed.to_owned()))?;
    Ok(resolved_or_wrapped(program, args.to_vec()))
}

fn resolved_or_wrapped(program: PathBuf, args: Vec<String>) -> ResolvedCommand {
    #[cfg(windows)]
    {
        let extension = program
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if (extension == "cmd" || extension == "bat")
            && let Some(cmd_exe) = find_executable("cmd").or_else(comspec)
        {
            // `@` suppresses echo without `call`'s second parse pass; the
            // wrapped tokens are quoted/escaped for cmd.exe by `cmd_wrap_arg`.
            let mut wrapped_args = vec![
                "/D".to_owned(),
                "/S".to_owned(),
                "/C".to_owned(),
                "@".to_owned(),
                cmd_wrap_arg(&program.to_string_lossy()),
            ];
            wrapped_args.extend(args.iter().map(|arg| cmd_wrap_arg(arg)));
            return ResolvedCommand {
                program: cmd_exe,
                args: wrapped_args,
            };
        }
    }
    ResolvedCommand { program, args }
}

/// Quote one argument for a `cmd.exe /C` command line.
///
/// `portable-pty` quotes each argv token with MSVC rules, which cmd.exe does
/// not unescape, so this emits tokens that contain no spaces or literal quotes
/// and uses environment placeholders (installed by the PTY session) for spaces,
/// quotes, percent signs and control whitespace. cmd.exe expands the
/// placeholders back into a properly double-quoted argument, preventing
/// metacharacter and `%VAR%` expansion. Embedded quotes are represented as
/// doubled quotes, the conventional cmd.exe representation inside quotes.
#[cfg(windows)]
fn cmd_wrap_arg(arg: &str) -> String {
    let mut output = String::with_capacity(arg.len() + 32);
    push_cmd_env(&mut output, CMD_ENV_QUOTE);
    for ch in arg.chars() {
        match ch {
            ' ' => push_cmd_env(&mut output, CMD_ENV_SPACE),
            '\t' => push_cmd_env(&mut output, CMD_ENV_TAB),
            '\n' => push_cmd_env(&mut output, CMD_ENV_LF),
            '\r' => push_cmd_env(&mut output, CMD_ENV_CR),
            '"' => {
                push_cmd_env(&mut output, CMD_ENV_QUOTE);
                push_cmd_env(&mut output, CMD_ENV_QUOTE);
            }
            '%' => push_cmd_env(&mut output, CMD_ENV_PERCENT),
            _ => output.push(ch),
        }
    }
    push_cmd_env(&mut output, CMD_ENV_QUOTE);
    output
}

#[cfg(windows)]
fn push_cmd_env(output: &mut String, name: &str) {
    output.push('%');
    output.push_str(name);
    output.push('%');
}

/// Resolve the platform's default shell for the `auto` preset.
pub fn default_shell() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        for candidate in ["pwsh", "powershell", "cmd"] {
            if let Some(path) = find_executable(candidate) {
                return Some(path);
            }
        }
        None
    }
    #[cfg(unix)]
    {
        if let Some(shell) = env::var_os("SHELL") {
            let shell = PathBuf::from(shell);
            if is_executable(&shell) {
                return Some(shell);
            }
        }
        for candidate in ["bash", "zsh", "sh"] {
            if let Some(path) = find_executable(candidate) {
                return Some(path);
            }
        }
        None
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// Locate an executable in `PATH`, respecting PATHEXT on Windows.
pub fn find_executable(name: &str) -> Option<PathBuf> {
    let name = name.trim().trim_matches('"');
    if name.is_empty() {
        return None;
    }
    let path = Path::new(name);
    let has_separator = name.contains('/') || name.contains('\\');
    if path.is_absolute() || has_separator {
        let base = if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir().ok()?.join(path)
        };
        return first_executable_candidate(&base);
    }

    let path_var = env::var_os("PATH")?;
    for directory in env::split_paths(&path_var) {
        // Windows PATH entries are sometimes quoted.
        let directory_text = directory.to_string_lossy();
        let directory = PathBuf::from(directory_text.trim_matches('"'));
        if directory.as_os_str().is_empty() {
            continue;
        }
        if let Some(found) = first_executable_candidate(&directory.join(name)) {
            return Some(found);
        }
    }
    None
}

fn first_executable_candidate(base: &Path) -> Option<PathBuf> {
    executable_candidates(base)
        .into_iter()
        .find(|candidate| is_executable(candidate))
}

#[cfg(windows)]
fn executable_candidates(base: &Path) -> Vec<PathBuf> {
    if base.extension().is_some() {
        return vec![base.to_path_buf()];
    }
    let pathext = env::var_os("PATHEXT").unwrap_or_else(|| OsString::from(".COM;.EXE;.BAT;.CMD"));
    let mut candidates = Vec::new();
    for extension in pathext.to_string_lossy().split(';') {
        let extension = extension.trim();
        if extension.is_empty() {
            continue;
        }
        let suffix = if extension.starts_with('.') {
            extension.to_owned()
        } else {
            format!(".{extension}")
        };
        let mut path = base.as_os_str().to_os_string();
        path.push(&suffix);
        candidates.push(PathBuf::from(path));
    }
    // Exact path last, mainly for unusual extensions supplied directly.
    candidates.push(base.to_path_buf());
    candidates
}

#[cfg(not(windows))]
fn executable_candidates(base: &Path) -> Vec<PathBuf> {
    vec![base.to_path_buf()]
}

#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(any(windows, unix)))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(windows)]
fn comspec() -> Option<PathBuf> {
    env::var_os("ComSpec")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_resolves_to_installed_shell() {
        let resolved = resolve_command("auto", &[]).unwrap();
        assert!(resolved.program.is_file(), "{:?}", resolved.program);
        assert!(!resolved.program.as_os_str().is_empty());
    }

    #[test]
    fn missing_and_empty_commands_are_errors() {
        assert!(matches!(
            resolve_command("kurode-definitely-missing-command", &[]),
            Err(TermError::CommandNotFound(_))
        ));
        assert!(matches!(
            resolve_command("   ", &[]),
            Err(TermError::CommandNotFound(_))
        ));
        assert!(!command_available("kurode-definitely-missing-command"));
        assert!(command_available("auto"));
    }

    #[test]
    fn resolves_explicit_path_with_arguments() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let script = {
            let path = temp.path().join("fake.cmd");
            std::fs::write(&path, "@echo off\r\n").unwrap();
            path
        };
        #[cfg(unix)]
        let script = {
            use std::os::unix::fs::PermissionsExt;
            let path = temp.path().join("fake.sh");
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let resolved = resolve_command(
            &script.to_string_lossy(),
            &["--flag".to_owned(), "a b".to_owned()],
        )
        .unwrap();
        #[cfg(windows)]
        {
            assert_eq!(
                resolved
                    .program
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_ascii_lowercase(),
                "cmd.exe"
            );
            assert_eq!(resolved.args[0..4], ["/D", "/S", "/C", "@"]);
            assert_eq!(resolved.args[4], cmd_wrap_arg(&script.to_string_lossy()));
            assert_eq!(resolved.args[5], cmd_wrap_arg("--flag"));
            assert_eq!(resolved.args[6], cmd_wrap_arg("a b"));
        }
        #[cfg(unix)]
        {
            assert_eq!(resolved.program, script);
            assert_eq!(resolved.args, ["--flag", "a b"]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn cmd_wrapper_quotes_and_escapes_program_and_arguments() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("dir with space").join("fake.cmd");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "@echo off\r\n").unwrap();

        let resolved = resolve_command(
            &script.to_string_lossy(),
            &[
                "plain".to_owned(),
                "a b".to_owned(),
                "a&b|c<d>e^f".to_owned(),
                "a%PATH%b".to_owned(),
                "a\"b".to_owned(),
                "a,b;c=d".to_owned(),
            ],
        )
        .unwrap();

        assert_eq!(resolved.args[0..4], ["/D", "/S", "/C", "@"]);
        let expected_program = format!(
            "%KURODE_CMD_QUOTE%{}%KURODE_CMD_QUOTE%",
            script.to_string_lossy().replace(' ', "%KURODE_CMD_SPACE%")
        );
        assert_eq!(resolved.args[4], expected_program);
        assert_eq!(
            resolved.args[5],
            "%KURODE_CMD_QUOTE%plain%KURODE_CMD_QUOTE%"
        );
        assert_eq!(
            resolved.args[6],
            "%KURODE_CMD_QUOTE%a%KURODE_CMD_SPACE%b%KURODE_CMD_QUOTE%"
        );
        assert_eq!(
            resolved.args[7],
            "%KURODE_CMD_QUOTE%a&b|c<d>e^f%KURODE_CMD_QUOTE%"
        );
        assert_eq!(
            resolved.args[8],
            "%KURODE_CMD_QUOTE%a%KURODE_CMD_PERCENT%PATH%KURODE_CMD_PERCENT%b%KURODE_CMD_QUOTE%"
        );
        assert_eq!(
            resolved.args[9],
            "%KURODE_CMD_QUOTE%a%KURODE_CMD_QUOTE%%KURODE_CMD_QUOTE%b%KURODE_CMD_QUOTE%"
        );
        assert_eq!(
            resolved.args[10],
            "%KURODE_CMD_QUOTE%a,b;c=d%KURODE_CMD_QUOTE%"
        );
        // No wrapped token may contain a literal quote or space, because
        // portable-pty would re-quote/escape it before cmd.exe sees it.
        for arg in &resolved.args[4..] {
            assert!(!arg.contains('"'), "literal quote in {arg:?}");
            assert!(
                !arg.chars().any(char::is_whitespace),
                "whitespace in {arg:?}"
            );
        }
    }
}
