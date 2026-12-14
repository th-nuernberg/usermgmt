//! Personal LDAP password. Never export it or search the working directory.
use std::path::PathBuf;

use usermgmt_lib::{config, prelude::*};

pub fn load_config(path: Option<PathBuf>) -> AppResult<(config::MgmtConfig, Option<String>)> {
    #[cfg(unix)]
    let personal_profile = path.as_deref().map_or(true, |p| {
        p.ends_with(constants::NAME_CONFIG_FILE) || p.is_dir()
    });
    let loaded = config::load_config(path)?;
    #[cfg(unix)]
    if personal_profile
        && dirs::config_dir()
            .is_some_and(|dir| dir.is_absolute() && loaded.path == dir.join("usermgmt"))
    {
        return Ok((loaded.config, read_ldap_password(&loaded.path)?));
    }
    Ok((loaded.config, None))
}

#[cfg(unix)]
fn read_ldap_password(dir: &std::path::Path) -> AppResult<Option<String>> {
    use rustix::fs::{open, Mode, OFlags};
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::MetadataExt;

    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = match open(dir.join(".env"), flags, Mode::empty()) {
        Ok(fd) => std::fs::File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e).context("Cannot open personal .env"),
    };
    let uid = rustix::process::geteuid().as_raw();
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        bail!(".env must be a private regular file owned by you (chmod 600)");
    }
    // Someone who can redirect the profile can redirect an automatic LDAP bind.
    for entry in [dir, &dir.join(constants::NAME_CONFIG_FILE)] {
        let meta = entry.symlink_metadata()?;
        if meta.is_symlink() || (meta.uid() != uid && meta.uid() != 0) || meta.mode() & 0o022 != 0 {
            bail!("Untrusted LDAP profile: {}", entry.display());
        }
    }

    let mut password = None;
    for (i, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Errors must never include a key, value, or the original input line.
        let invalid = || anyhow!("Invalid .env entry at line {}", i + 1);
        let (key, raw) = line.split_once('=').ok_or_else(invalid)?;
        if key.trim() != "LDAP_PASSWORD" {
            continue;
        }
        let value = raw.trim();
        let value = match value.chars().next() {
            Some(quote @ ('\'' | '"')) => value[1..].strip_suffix(quote).ok_or_else(invalid)?,
            _ => value,
        };
        if password.is_some() || value.contains(['\r', '\0']) {
            return Err(invalid());
        }
        password = Some(value.to_owned());
    }
    Ok(password.filter(|p| !p.is_empty()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
    };

    fn profile(contents: &str) -> AppResult<(tempfile::TempDir, PathBuf)> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let path = dir.path().join(".env");
        for (file, text) in [(&path, contents), (&dir.path().join("conf.toml"), "")] {
            fs::write(file, text)?;
            fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
        }
        Ok((dir, path))
    }

    #[test]
    fn reads_literal_passwords_and_treats_empty_values_as_missing() -> AppResult {
        let (dir, path) = profile("# personal\nLDAP_PASSWORD=' #$a=b! '\nOTHER=ignored\n")?;
        assert_eq!(read_ldap_password(dir.path())?.as_deref(), Some(" #$a=b! "));
        fs::write(path, "LDAP_PASSWORD=\n")?;
        assert!(read_ldap_password(dir.path())?.is_none());
        Ok(())
    }

    #[test]
    fn rejects_shared_files_and_symlinks() -> AppResult {
        let (dir, path) = profile("LDAP_PASSWORD=private-value")?;
        let config = dir.path().join("conf.toml");
        for (file, mode) in [(&path, 0o640), (&config, 0o660)] {
            fs::set_permissions(file, fs::Permissions::from_mode(mode))?;
            assert!(read_ldap_password(dir.path()).is_err());
            fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
        }
        let target = dir.path().join("target");
        fs::rename(&path, &target)?;
        symlink(target, path)?;
        assert!(read_ldap_password(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn rejects_bad_entries_without_echoing_secrets() -> AppResult {
        let (dir, path) = profile("")?;
        for bad in [
            "private-value",
            "LDAP_PASSWORD='private-value",
            "LDAP_PASSWORD=private-value\nLDAP_PASSWORD=another",
        ] {
            fs::write(&path, bad)?;
            let error = read_ldap_password(dir.path())
                .err()
                .context("Accepted an invalid .env")?;
            assert!(!format!("{error:#}").contains("private-value"));
        }
        Ok(())
    }
}
