use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use prek_consts::env_vars::EnvVars;
use rustc_hash::FxHashMap;
use tempfile::NamedTempFile;
use tracing::{debug, warn};

use crate::workspace::Project;

pub(crate) const NPM_CONFIG_USERCONFIG: &str = "npm_config_userconfig";
pub(crate) const NPM_CONFIG_USERCONFIG_UPPER: &str = "NPM_CONFIG_USERCONFIG";

/// Layer registry, auth, and TLS settings from the repository `.npmrc` on top of
/// the active user `.npmrc` in a temporary `userconfig` file.
///
/// `npm install -g` ignores project `.npmrc` files; merging only these keys into
/// a temporary `0600` `userconfig` preserves native `npm` precedence
/// (`global < user < project < env < CLI`) without leaking project workflow flags
/// (such as `ignore-scripts` or `offline`) into shared hook environments.
pub(crate) fn prepare_install_userconfig(
    project: &Project,
    install_cwd: &Path,
    hook_env: &FxHashMap<String, String>,
) -> Result<Option<NamedTempFile>> {
    let depth = project.relative_path().components().count();
    let Some(project_npmrc) = find_npmrc(project.path(), depth) else {
        return Ok(None);
    };
    let base = resolve_userconfig(install_cwd, hook_env);
    merge_userconfig(&project_npmrc, base.as_deref())
}

fn find_npmrc(start_dir: &Path, max_levels: usize) -> Option<PathBuf> {
    start_dir
        .ancestors()
        .take(max_levels + 1)
        .map(|dir| dir.join(".npmrc"))
        .find(|path| path.is_file())
}

fn merge_userconfig(
    project_npmrc: &Path,
    base_userconfig: Option<&Path>,
) -> Result<Option<NamedTempFile>> {
    if base_userconfig
        .is_some_and(|base| same_file::is_same_file(base, project_npmrc).unwrap_or(false))
    {
        return Ok(None);
    }

    let content = fs_err::read_to_string(project_npmrc)
        .with_context(|| format!("Failed to read `{}`", project_npmrc.display()))?;
    let entries: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with(['#', ';'])
                && line
                    .split_once('=')
                    .is_some_and(|(key, _)| is_forwarded_key(key))
        })
        .collect();
    if entries.is_empty() {
        return Ok(None);
    }

    // NamedTempFile defaults to 0o600 on Unix, protecting copied user auth tokens.
    let mut temp = NamedTempFile::new().context("Failed to create temporary npm userconfig")?;
    if let Some(base) = base_userconfig {
        match fs_err::read(base) {
            Ok(bytes) => {
                temp.write_all(&bytes)?;
                if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                    temp.write_all(b"\n")?;
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                warn!(path = %base.display(), %err, "Failed to read base npm userconfig");
            }
        }
    }
    for entry in entries {
        writeln!(temp, "{entry}")?;
    }
    temp.flush()?;

    debug!(
        project_npmrc = %project_npmrc.display(),
        userconfig = %temp.path().display(),
        "Merged project .npmrc registry settings into temporary npm userconfig"
    );
    Ok(Some(temp))
}

fn resolve_userconfig(install_cwd: &Path, hook_env: &FxHashMap<String, String>) -> Option<PathBuf> {
    let home = hook_env
        .get("HOME")
        .map(PathBuf::from)
        .or_else(|| EnvVars::HOME.os_str().map(PathBuf::from))
        .or_else(std::env::home_dir);

    let configured = hook_env
        .iter()
        .find_map(|(k, v)| {
            (!v.is_empty() && k.eq_ignore_ascii_case(NPM_CONFIG_USERCONFIG))
                .then(|| PathBuf::from(v))
        })
        .or_else(|| {
            std::env::vars_os().find_map(|(k, v)| {
                (!v.is_empty()
                    && k.to_str()
                        .is_some_and(|k| k.eq_ignore_ascii_case(NPM_CONFIG_USERCONFIG)))
                .then(|| PathBuf::from(v))
            })
        });

    match configured {
        Some(path) => Some(match (home.as_deref(), path.strip_prefix("~")) {
            (Some(home), Ok(rest)) => home.join(rest),
            _ if path.is_relative() => install_cwd.join(path),
            _ => path,
        }),
        None => home.map(|h| h.join(".npmrc")),
    }
}

fn is_forwarded_key(raw_key: &str) -> bool {
    let key = raw_key.trim();
    let key = key.strip_suffix("[]").unwrap_or(key);
    key == "registry"
        || (key.starts_with('@') && key.ends_with(":registry"))
        || (key.starts_with("//") && key.contains(':'))
        || matches!(
            key,
            "ca" | "cafile"
                | "cert"
                | "key"
                | "fetch-retries"
                | "fetch-retry-factor"
                | "fetch-retry-mintimeout"
                | "fetch-retry-maxtimeout"
                | "fetch-timeout"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_forwarded_keys() {
        for allowed in [
            "registry",
            "@myorg:registry",
            "//internal.example.com/npm/:_authToken",
            "//internal.example.com/npm/:always-auth",
            "cafile",
            "ca[]",
            "fetch-retries",
        ] {
            assert!(is_forwarded_key(allowed), "expected `{allowed}` forwarded");
        }
        for blocked in [
            "",
            "strict-ssl",
            "proxy",
            "https-proxy",
            "ignore-scripts",
            "engine-strict",
            "omit",
            "offline",
            "prefix",
            "cache",
            "save-exact",
        ] {
            assert!(!is_forwarded_key(blocked), "expected `{blocked}` blocked");
        }
    }

    #[test]
    fn merges_project_entries_with_base_userconfig() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("user.npmrc");
        let project = dir.path().join(".npmrc");
        fs_err::write(
            &base,
            "registry=https://user.example/\n//mirror.example/:_authToken=secret",
        )?;
        fs_err::write(
            &project,
            "# comment\n; comment\nregistry=https://mirror.example/\nignore-scripts=true\n",
        )?;

        // Layers filtered project entries after base userconfig.
        let merged = merge_userconfig(&project, Some(&base))?.expect("expected merged file");
        assert_eq!(
            fs_err::read_to_string(merged.path())?,
            "registry=https://user.example/\n//mirror.example/:_authToken=secret\nregistry=https://mirror.example/\n"
        );

        // Works when base userconfig is absent or missing on disk.
        let missing = dir.path().join("missing.npmrc");
        for base_opt in [None, Some(missing.as_path())] {
            let merged = merge_userconfig(&project, base_opt)?.expect("expected merged file");
            assert_eq!(
                fs_err::read_to_string(merged.path())?,
                "registry=https://mirror.example/\n"
            );
        }

        // Skips merge when project `.npmrc` is the base file or has no forwarded entries.
        assert!(merge_userconfig(&project, Some(&project))?.is_none());
        fs_err::write(&project, "ignore-scripts=true\nsave-exact=true\n")?;
        assert!(merge_userconfig(&project, None)?.is_none());
        Ok(())
    }

    #[test]
    fn resolves_userconfig_from_hook_env() {
        let install_cwd = Path::new("/work/install");
        let mut env = FxHashMap::default();
        env.insert("HOME".to_string(), "/home/alice".to_string());

        env.insert(
            "NPM_CONFIG_USERCONFIG".to_string(),
            "~/custom.npmrc".to_string(),
        );
        assert_eq!(
            resolve_userconfig(install_cwd, &env),
            Some(PathBuf::from("/home/alice/custom.npmrc"))
        );

        env.insert(
            "NPM_CONFIG_USERCONFIG".to_string(),
            "rel/user.npmrc".to_string(),
        );
        assert_eq!(
            resolve_userconfig(install_cwd, &env),
            Some(PathBuf::from("/work/install/rel/user.npmrc"))
        );
    }

    #[test]
    fn finds_npmrc_within_workspace() -> Result<()> {
        let outer = tempfile::tempdir()?;
        fs_err::write(
            outer.path().join(".npmrc"),
            "registry=https://outer.example/",
        )?;
        let workspace = outer.path().join("workspace");
        let subproject = workspace.join("packages").join("app");
        fs_err::create_dir_all(&subproject)?;

        assert!(find_npmrc(&subproject, 2).is_none());

        let workspace_npmrc = workspace.join(".npmrc");
        fs_err::write(&workspace_npmrc, "registry=https://workspace.example/")?;
        assert_eq!(find_npmrc(&subproject, 2), Some(workspace_npmrc));

        let subproject_npmrc = subproject.join(".npmrc");
        fs_err::write(&subproject_npmrc, "registry=https://app.example/")?;
        assert_eq!(find_npmrc(&subproject, 2), Some(subproject_npmrc));
        Ok(())
    }
}
