//! What terminals run, where, and with which environment. The server builds the environment
//! instead of passing its own: programs in terminals see neither its configuration nor its
//! secrets.

use std::{
    fmt::Display,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use collections::HashMap;
use task::Shell;

use crate::web_server::is_inherited_env_var;

/// Prefixes of the variables that configure the servers themselves.
const SERVER_ENV_PREFIXES: &[&str] = &["ZED_REMOTE_SERVER_", "ZED_WEB_"];
/// Variables that describe the shell that captured the environment, not the terminal.
const CAPTURE_ENV_VARS: &[&str] = &["SHLVL", "OLDPWD", "_"];
/// The variables that decide the character encoding, the first one set winning.
const LOCALE_ENV_VARS: &[&str] = &["LC_ALL", "LC_CTYPE", "LANG"];
/// Built into the C library of most distributions, unlike `en_US.UTF-8`.
const FALLBACK_CTYPE: &str = "C.UTF-8";
pub(crate) const TERMINAL_ID_ENV_VAR: &str = "ZED_TERM_ID";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TerminalProgram {
    pub program: String,
    pub args: Vec<String>,
    /// The name the program sees itself as, `-bash` for a login shell.
    pub arg0: Option<String>,
}

/// The program a terminal runs: the requested one, or else the terminal shell of the settings.
/// The shell of the system runs as a login shell, as `login(1)` starts it: with a name starting
/// with a dash, which every shell understands.
pub(crate) fn terminal_program(
    program: Option<String>,
    args: Vec<String>,
    shell: &Shell,
    system_shell: impl FnOnce() -> String,
) -> Result<TerminalProgram> {
    if let Some(program) = program {
        return Ok(TerminalProgram {
            program,
            args,
            arg0: None,
        });
    }
    anyhow::ensure!(args.is_empty(), "arguments without a program");
    Ok(match shell {
        Shell::System => {
            let program = system_shell();
            let name = Path::new(&program)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| program.clone());
            TerminalProgram {
                arg0: Some(format!("-{name}")),
                program,
                args: Vec::new(),
            }
        }
        Shell::Program(program) => TerminalProgram {
            program: program.clone(),
            args: Vec::new(),
            arg0: None,
        },
        Shell::WithArguments { program, args, .. } => TerminalProgram {
            program: program.clone(),
            args: args.clone(),
            arg0: None,
        },
    })
}

/// The working directory of a terminal: the requested one, with `~` expanded, or else the root
/// of the first worktree, or else the home directory.
pub(crate) fn terminal_cwd(
    requested: Option<&str>,
    worktree_root: Option<&Path>,
    home: &Path,
) -> Result<PathBuf> {
    let cwd = match requested {
        Some(requested) => PathBuf::from(shellexpand::tilde(requested).as_ref()),
        None => worktree_root.unwrap_or(home).to_path_buf(),
    };
    anyhow::ensure!(
        cwd.is_absolute(),
        "the working directory {cwd:?} is not absolute"
    );
    let metadata =
        std::fs::metadata(&cwd).with_context(|| format!("the working directory {cwd:?}"))?;
    anyhow::ensure!(
        metadata.is_dir(),
        "the working directory {cwd:?} is not a directory"
    );
    Ok(cwd)
}

/// The environment of a terminal, each step overriding the previous one:
/// 1. `base`, the environment of a login shell in `cwd`, as language servers get it, or else
///    the allowlisted variables of the server's own environment;
/// 2. minus the configuration of the servers and the leftovers of the capturing shell;
/// 3. plus the variables sent by the client;
/// 4. plus the variables Zed sets in every terminal;
/// 5. plus a UTF-8 character type, when the locale has none and none is set explicitly.
pub(crate) fn terminal_environment(
    base: Option<HashMap<String, String>>,
    inherited: impl IntoIterator<Item = (String, String)>,
    client: impl IntoIterator<Item = (String, String)>,
    cwd: &Path,
    terminal_id: &str,
    version: &impl Display,
) -> HashMap<String, String> {
    let mut environment = base.unwrap_or_else(|| {
        inherited
            .into_iter()
            .filter(|(name, _)| is_inherited_env_var(name))
            .collect()
    });
    environment.retain(|name, _| {
        !CAPTURE_ENV_VARS.contains(&name.as_str())
            && !SERVER_ENV_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
    });
    environment.insert("PWD".to_string(), cwd.to_string_lossy().into_owned());
    environment.extend(client);
    terminal::insert_zed_terminal_env(&mut environment, version);
    environment.insert(TERMINAL_ID_ENV_VAR.to_string(), terminal_id.to_string());
    let is_set = |name: &str| environment.get(name).is_some_and(|value| !value.is_empty());
    if !has_utf8_locale(&environment) && !is_set("LC_ALL") && !is_set("LC_CTYPE") {
        environment.insert("LC_CTYPE".to_string(), FALLBACK_CTYPE.to_string());
    }
    environment
}

fn has_utf8_locale(environment: &HashMap<String, String>) -> bool {
    LOCALE_ENV_VARS
        .iter()
        .find_map(|name| environment.get(*name).filter(|value| !value.is_empty()))
        .is_some_and(|locale| {
            let locale = locale.to_ascii_lowercase();
            locale.contains("utf-8") || locale.contains("utf8")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variables(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn programs_default_to_a_login_shell() {
        let system_shell = || "/usr/bin/zsh".to_string();
        assert_eq!(
            terminal_program(None, Vec::new(), &Shell::System, system_shell).unwrap(),
            TerminalProgram {
                program: "/usr/bin/zsh".to_string(),
                args: Vec::new(),
                arg0: Some("-zsh".to_string()),
            }
        );
        assert_eq!(
            terminal_program(
                None,
                Vec::new(),
                &Shell::WithArguments {
                    program: "fish".to_string(),
                    args: vec!["--private".to_string()],
                    title_override: None,
                },
                system_shell,
            )
            .unwrap(),
            TerminalProgram {
                program: "fish".to_string(),
                args: vec!["--private".to_string()],
                arg0: None,
            }
        );
        assert_eq!(
            terminal_program(
                Some("cargo".to_string()),
                vec!["test".to_string()],
                &Shell::System,
                system_shell,
            )
            .unwrap(),
            TerminalProgram {
                program: "cargo".to_string(),
                args: vec!["test".to_string()],
                arg0: None,
            }
        );
        assert!(
            terminal_program(None, vec!["-c".to_string()], &Shell::System, system_shell).is_err()
        );
    }

    #[test]
    fn working_directories_must_exist() {
        let directory = tempfile::tempdir().unwrap();
        let worktree = directory.path().join("worktree");
        std::fs::create_dir(&worktree).unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, "").unwrap();

        assert_eq!(
            terminal_cwd(None, Some(&worktree), directory.path()).unwrap(),
            worktree
        );
        assert_eq!(
            terminal_cwd(None, None, directory.path()).unwrap(),
            directory.path()
        );
        assert_eq!(
            terminal_cwd(worktree.to_str(), None, directory.path()).unwrap(),
            worktree
        );
        for invalid in [
            directory.path().join("missing"),
            file,
            PathBuf::from("relative"),
        ] {
            assert!(
                terminal_cwd(invalid.to_str(), None, directory.path()).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn environments_are_built_in_order() {
        let base = variables(&[
            ("PATH", "/home/dev/.cargo/bin:/usr/bin"),
            ("HOME", "/home/dev"),
            ("SHLVL", "2"),
            ("OLDPWD", "/"),
            ("_", "/usr/bin/env"),
            ("PWD", "/somewhere/else"),
            ("TERM", "dumb"),
            ("LANG", "en_US.UTF-8"),
            ("ZED_REMOTE_SERVER_IDLE_TIMEOUT_SECS", "0"),
            ("ZED_WEB_TOKEN", "secret"),
        ]);
        let environment = terminal_environment(
            Some(base.into_iter().collect()),
            variables(&[("SERVER_ONLY", "unused")]),
            variables(&[("PATH", "/client/bin"), ("EDITOR", "zed --wait")]),
            Path::new("/workspace/repo"),
            "4b4e7a52-0c1f-4c9e-9f37-1f6f7c8f6a10",
            &"1.2.3",
        );
        let mut environment = environment.into_iter().collect::<Vec<_>>();
        environment.sort();
        assert_eq!(
            environment,
            variables(&[
                ("COLORTERM", "truecolor"),
                ("EDITOR", "zed --wait"),
                ("HOME", "/home/dev"),
                ("LANG", "en_US.UTF-8"),
                ("PATH", "/client/bin"),
                ("PWD", "/workspace/repo"),
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", "zed"),
                ("TERM_PROGRAM_VERSION", "1.2.3"),
                ("ZED_TERM", "true"),
                ("ZED_TERM_ID", "4b4e7a52-0c1f-4c9e-9f37-1f6f7c8f6a10"),
            ])
        );
    }

    #[test]
    fn environments_fall_back_to_allowlisted_server_variables() {
        let environment = terminal_environment(
            None,
            variables(&[
                ("HOME", "/home/dev"),
                ("PATH", "/usr/bin"),
                ("LC_ALL", "C.UTF-8"),
                ("AWS_SECRET_ACCESS_KEY", "secret"),
                ("ZED_WEB_AUTH", "token-file:-"),
                ("ZED_REMOTE_SERVER_IDLE_TIMEOUT_SECS", "0"),
            ]),
            Vec::new(),
            Path::new("/home/dev"),
            "id",
            &"1.2.3",
        );
        assert_eq!(
            environment.get("HOME").map(String::as_str),
            Some("/home/dev")
        );
        assert_eq!(
            environment.get("LC_ALL").map(String::as_str),
            Some("C.UTF-8")
        );
        assert!(!environment.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(
            !environment
                .keys()
                .any(|name| name.starts_with("ZED_WEB_") || name.starts_with("ZED_REMOTE_SERVER_"))
        );
        assert!(!environment.contains_key("LC_CTYPE"), "the locale is UTF-8");
    }

    #[test]
    fn a_utf8_character_type_is_added_when_missing() {
        let ctype = |pairs: &[(&str, &str)]| {
            terminal_environment(
                Some(variables(pairs).into_iter().collect()),
                Vec::new(),
                Vec::new(),
                Path::new("/"),
                "id",
                &"1.2.3",
            )
            .get("LC_CTYPE")
            .cloned()
        };
        assert_eq!(ctype(&[]), Some(FALLBACK_CTYPE.to_string()));
        assert_eq!(ctype(&[("LANG", "C")]), Some(FALLBACK_CTYPE.to_string()));
        assert_eq!(ctype(&[("LANG", "")]), Some(FALLBACK_CTYPE.to_string()));
        assert_eq!(ctype(&[("LANG", "fr_FR.utf8")]), None);
        assert_eq!(
            ctype(&[("LANG", "C"), ("LC_CTYPE", "en_US.UTF-8")]),
            Some("en_US.UTF-8".to_string())
        );
        assert_eq!(
            ctype(&[("LANG", "de_DE.UTF-8"), ("LC_CTYPE", "POSIX")]),
            Some("POSIX".to_string()),
            "an explicit character type is kept"
        );
        assert_eq!(ctype(&[("LC_ALL", "C")]), None);
    }
}
