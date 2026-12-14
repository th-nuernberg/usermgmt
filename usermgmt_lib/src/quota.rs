//! Per-user storage quotas on the home and NFS servers, independent of account creation.
use std::net::IpAddr;

use prettytable::format::{consts::FORMAT_NO_BORDER_LINE_SEPARATOR, Alignment::RIGHT};
use prettytable::{Cell, Row, Table};

use crate::{
    cli::LoginName,
    config::MgmtConfig,
    prelude::*,
    ssh::{self, validate_argument, SshConnection, SshCredentials},
    util::ResultAccumulator,
};

/// Linux quota-tools uses KiB for unsuffixed block counts.
pub(crate) fn parse_limit(value: &str) -> AppResult<u64> {
    let (digits, factor) = match value.as_bytes().last().map(u8::to_ascii_uppercase) {
        Some(b'K') => (&value[..value.len() - 1], 1),
        Some(b'M') => (&value[..value.len() - 1], 1 << 10),
        Some(b'G') => (&value[..value.len() - 1], 1 << 20),
        Some(b'T') => (&value[..value.len() - 1], 1 << 30),
        _ => (value, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        bail!("Expected a non-negative whole number, optionally followed by K, M, G or T");
    }
    digits
        .parse::<u64>()?
        .checked_mul(factor)
        .filter(|&kib| kib <= i64::MAX as u64 / 1024)
        .context("Storage limit is too large")
}

#[derive(Debug)]
struct Target<'a> {
    name: &'a str,
    host: &'a str,
    filesystem: &'a str,
    root: &'a str,
}

fn nfs_suffix(name: &str) -> Option<&str> {
    name.strip_prefix("nfs")
        .filter(|suffix| suffix.bytes().all(|b| b.is_ascii_digit()))
}

fn targets(config: &MgmtConfig) -> AppResult<impl Iterator<Item = Target<'_>>> {
    if config.nfs_host.len() != config.nfs_filesystem.len()
        || (!config.nfs_names.is_empty() && config.nfs_names.len() != config.nfs_host.len())
    {
        bail!("nfs_host, nfs_filesystem and any supplied nfs_names must have the same length");
    }
    if config.nfs_names.iter().any(|name| name.trim().is_empty()) {
        bail!("NFS quota names cannot be empty");
    }
    let home = Target {
        name: "home",
        host: &config.home_host,
        filesystem: &config.home_filesystem,
        root: "/home",
    };
    let nfs = config
        .nfs_host
        .iter()
        .zip(&config.nfs_filesystem)
        .enumerate()
        .map(|(index, (host, filesystem))| {
            let root = config.nfs_root_dir.get(index).map_or("", String::as_str);
            // Never infer a write target from its position in a list.
            let name = match config.nfs_names.get(index) {
                Some(alias) => alias.as_str(),
                None if host.parse::<IpAddr>().is_ok() => root
                    .split('/')
                    .find(|part| nfs_suffix(part).is_some())
                    .unwrap_or(host),
                None => host
                    .split_once('.')
                    .map_or(host.as_str(), |(short, _)| short),
            };
            Target {
                name,
                host,
                filesystem,
                root,
            }
        });
    Ok(std::iter::once(home)
        .chain(nfs)
        .filter(|target| !target.filesystem.is_empty()))
}

/// Check the kernel mount table over the same SSH connection as the quota operation.
/// A directory that happens to exist on a parent filesystem is not a mountpoint.
pub(crate) fn mounted_device(
    session: &SshConnection<impl SshCredentials>,
    filesystem: &str,
    root: &str,
) -> AppResult<(u32, u32)> {
    validate_argument(filesystem)?;
    let selector = if filesystem.starts_with("/dev/") {
        "--source"
    } else {
        "--mountpoint"
    };
    let mut command = format!("findmnt -knro MAJ:MIN {selector} '{filesystem}' 2>&1");
    let check_root = !root.is_empty() && root != filesystem;
    if check_root {
        use std::fmt::Write;
        validate_argument(root)?;
        write!(command, " && findmnt -knro MAJ:MIN --target '{root}' 2>&1")?;
    }

    let (status, output) = ssh::run_remote_command(session, &command)?;
    if status != 0 {
        if output.trim().is_empty() {
            bail!("{filesystem} is not mounted on this node (findmnt exit {status})");
        }
        bail!(
            "Cannot verify mount of {filesystem} (findmnt exit {status}): {}",
            output.trim()
        );
    }
    parse_device(&output, check_root)
        .with_context(|| format!("Cannot confirm that {filesystem} backs {root} on this node"))
}

fn parse_device(output: &str, check_root: bool) -> AppResult<(u32, u32)> {
    let mut devices = output.split_whitespace();
    let first = devices
        .next()
        .context("findmnt returned no mounted device")?;
    if check_root && devices.clone().next().is_none() {
        bail!("findmnt returned no device for the storage directory");
    }
    if devices.any(|other| other != first) {
        bail!("Mount and storage directory are on different devices");
    }
    let (major, minor) = first
        .split_once(':')
        .context("Invalid findmnt device number")?;
    Ok((major.parse()?, minor.parse()?))
}

/// Read each selected target, or update the block limits (in KiB) on exactly one target.
pub fn user_quota(
    user: &LoginName,
    target: Option<&str>,
    limits: Option<(u64, u64)>,
    config: &MgmtConfig,
    credentials: &impl SshCredentials,
) -> AppResult {
    if let Some((soft, hard)) = limits {
        if target.is_none() {
            bail!("Specify one quota target to change limits");
        }
        if hard != 0 && soft > hard {
            bail!("Soft limit cannot exceed the hard limit");
        }
    }

    if target.is_some_and(|name| name.eq_ignore_ascii_case("home"))
        && config.home_filesystem.is_empty()
    {
        bail!("No home_filesystem configured for home quotas");
    }
    let mut selected = targets(config)?.filter(|t| {
        target.map_or(true, |name| {
            t.name.eq_ignore_ascii_case(name) || (t.host == name && name.parse::<IpAddr>().is_ok())
        })
    });
    let first = selected.next().with_context(|| match target {
        Some(name) => format!("Quota target '{name}' is not configured"),
        None => "No home or NFS filesystems configured for quotas".to_owned(),
    })?;
    if target.is_some() && selected.next().is_some() {
        bail!(
            "Ambiguous quota target '{}'; set unique nfs_names",
            first.name
        );
    }

    let mut table = Table::new();
    table.set_format(*FORMAT_NO_BORDER_LINE_SEPARATOR);
    table.set_titles(Row::new(vec![
        Cell::new("Storage"),
        Cell::new_align("Used", RIGHT),
        Cell::new_align("Soft limit", RIGHT),
        Cell::new_align("Hard limit", RIGHT),
        Cell::new_align("Used / soft", RIGHT),
    ]));
    let mut errors = ResultAccumulator::new(format!("Quota operation failed for {user}"));
    for t in std::iter::once(first).chain(selected) {
        let session = SshConnection::new(t.host, config, credentials.clone());
        let mut initial_device = None;
        let result = manage(user, t.filesystem, limits, |request| {
            let device = mounted_device(&session, t.filesystem, t.root)?;
            if *initial_device.get_or_insert(device) != device {
                bail!("Mounted device changed during quota operation");
            }
            match request {
                Request::Read(cmd) if session.username()? == user.as_ref() => {
                    ssh::run_remote_command(&session, &format!("{cmd} 2>&1"))
                }
                Request::Read(cmd) | Request::Write(cmd) => session.exec_sudo(cmd),
            }
        });
        match result {
            Ok(quota) => {
                table.add_row(quota.row(t.name));
            }
            Err(error) => errors.add_err(format!(
                "{} ({}:{}): {error:#}",
                t.name, t.host, t.filesystem
            )),
        }
    }
    if !table.is_empty() {
        println!("Storage quotas for {user}:");
        if std::env::var_os("NO_COLOR").is_some() {
            table.print(&mut std::io::stdout().lock())?;
        } else {
            table.print_tty(false)?;
        }
    }
    errors.into()
}

#[derive(Debug, PartialEq)]
struct Quota {
    used: u64,
    blocks: (u64, u64),
    inodes: (u64, u64),
}

fn size_cell(kib: u64) -> Cell {
    let gib = kib as f64 / (1 << 20) as f64;
    if gib >= 1024.0 {
        Cell::new_align(&format!("{:.2} TiB", gib / 1024.0), RIGHT)
    } else if kib != 0 && gib < 0.01 {
        Cell::new_align("<0.01 GiB", RIGHT)
    } else {
        Cell::new_align(&format!("{gib:.2} GiB"), RIGHT)
    }
}

fn limit_cell(kib: u64) -> Cell {
    if kib == 0 {
        Cell::new_align("unlimited", RIGHT)
    } else {
        size_cell(kib)
    }
}

impl Quota {
    fn row(&self, name: &str) -> Row {
        let storage = match (name, nfs_suffix(name)) {
            ("home", _) => Cell::new("Home"),
            (_, Some(suffix)) => Cell::new(&format!("NFS{suffix}")),
            _ => Cell::new(name),
        };
        let (soft, hard) = self.blocks;
        let usage = if soft == 0 {
            Cell::new_align("-", RIGHT)
        } else {
            let percent = 100.0 * self.used as f64 / soft as f64;
            let style = if self.used >= soft {
                "rFr"
            } else if percent >= 80.0 {
                "rFy"
            } else {
                "rFg"
            };
            Cell::new(&format!("{percent:.1}%")).style_spec(style)
        };
        Row::new(vec![
            storage,
            size_cell(self.used),
            limit_cell(soft),
            limit_cell(hard),
            usage,
        ])
    }
}

fn parse_quota(status: i32, output: &str) -> AppResult<Quota> {
    // Headers and quota-tools diagnostics can precede the single --filesystem row.
    let mut rows = output.lines().filter_map(|line| {
        if line.trim_start().starts_with("quota:") {
            log::warn!("{line}");
            return None;
        }
        parse_row(line)
    });
    let (quota, over) = rows.next().with_context(|| {
        format!(
            "quota returned no filesystem data (exit {status}): {}",
            output.trim()
        )
    })?;
    // quota exits with 1 for an over-limit user, precisely when a raise may be needed.
    if rows.next().is_some() || !(status == 0 || (status == 1 && over)) {
        bail!("Unexpected quota result (exit {status}): {}", output.trim());
    }
    Ok(quota)
}

// --no-wrap and --raw-grace: device, used*, soft, hard, grace, files*, inode limits, grace.
fn parse_row(row: &str) -> Option<(Quota, bool)> {
    let mut fields = row.split_whitespace().skip(1);
    let mut numbers = [0; 8];
    let mut over = false;
    for (index, number) in numbers.iter_mut().enumerate() {
        let mut field = fields.next()?;
        if index == 0 || index == 4 {
            if let Some(usage) = field.strip_suffix('*') {
                over = true;
                field = usage;
            }
        }
        *number = field.parse().ok()?;
    }
    if fields.next().is_some() {
        return None;
    }
    let [used, soft, hard, _, _, inode_soft, inode_hard, _] = numbers;
    let quota = Quota {
        used,
        blocks: (soft, hard),
        inodes: (inode_soft, inode_hard),
    };
    Some((quota, over))
}

pub(crate) fn set_command(
    user: &str,
    (soft, hard): (u64, u64),
    (inode_soft, inode_hard): (u64, u64),
    filesystem: &str,
) -> AppResult<String> {
    validate_argument(user)?;
    validate_argument(filesystem)?;
    Ok(format!(
        "setquota -u --always-resolve -- '{user}' {soft} {hard} {inode_soft} {inode_hard} '{filesystem}'"
    ))
}

enum Request<'a> {
    Read(&'a str),
    Write(&'a str),
}

fn manage(
    user: &LoginName,
    filesystem: &str,
    limits: Option<(u64, u64)>,
    mut run: impl FnMut(Request<'_>) -> AppResult<(i32, String)>,
) -> AppResult<Quota> {
    validate_argument(filesystem)?;
    let query = format!("quota -uvwp --always-resolve --filesystem='{filesystem}' -- '{user}'");
    let (status, output) = run(Request::Read(&query))?;
    let current = parse_quota(status, &output)?;
    let Some((soft, hard)) = limits else {
        return Ok(current);
    };
    if current.blocks == (soft, hard) {
        return Ok(current);
    }

    let command = set_command(user.as_ref(), (soft, hard), current.inodes, filesystem)?;
    let (status, output) = run(Request::Write(&command))?;
    if status != 0 {
        bail!("setquota failed (exit {status}): {}", output.trim());
    }
    let (status, output) =
        run(Request::Read(&query)).context("setquota succeeded but verification failed")?;
    let actual = parse_quota(status, &output).context("Cannot verify limits after setquota")?;
    if actual.blocks != (soft, hard) || actual.inodes != current.inodes {
        bail!(
            "Limits differ after setquota: soft={} KiB, hard={} KiB, inode limits={:?}",
            actual.blocks.0,
            actual.blocks.1,
            actual.inodes
        );
    }
    Ok(actual)
}

#[cfg(test)]
mod testing {
    use super::*;
    use crate::ssh::SshGivenCredential;

    #[test]
    fn limits_are_exact_binary_units_without_overflow() -> AppResult {
        assert_eq!(parse_limit("0")?, 0);
        assert_eq!(parse_limit("1024K")?, parse_limit("1M")?);
        assert_eq!(parse_limit("1024m")?, parse_limit("1G")?);
        assert_eq!(parse_limit("1T")?, 1 << 30);
        for bad in ["", "-1", "10G;id", "2GB", "1.5T", "18446744073709551615T"] {
            assert!(parse_limit(bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn home_and_nfs_use_the_configured_pairs_not_the_numeric_suffix() -> AppResult {
        let config = MgmtConfig {
            home_host: "homes".into(),
            home_filesystem: "/home".into(),
            nfs_host: vec!["nfs2.example".into(), "nfs.example".into(), "nfs1".into()],
            nfs_filesystem: vec!["/dev/a".into(), "/dev/b".into(), "/dev/c".into()],
            nfs_root_dir: vec!["/data2".into(), "/data".into(), "/data1".into()],
            ..Default::default()
        };
        let pairs = targets(&config)?.map(|t| (t.name, t.host, t.filesystem, t.root));
        assert!(pairs.eq([
            ("home", "homes", "/home", "/home"),
            ("nfs2", "nfs2.example", "/dev/a", "/data2"),
            ("nfs", "nfs.example", "/dev/b", "/data"),
            ("nfs1", "nfs1", "/dev/c", "/data1"),
        ]));
        Ok(())
    }

    #[test]
    fn ip_targets_follow_mount_names_when_nfs2_comes_online() -> AppResult {
        let mut config = MgmtConfig {
            nfs_host: vec!["192.0.2.1".into(), "192.0.2.2".into()],
            nfs_filesystem: vec!["/dev/a".into(), "/dev/b".into()],
            nfs_root_dir: vec!["/nfs1/scratch".into(), "/nfs/scratch".into()],
            ..Default::default()
        };
        assert!(targets(&config)?.map(|t| t.name).eq(["nfs1", "nfs"]));
        config.nfs_host.push("192.0.2.3".into());
        config.nfs_root_dir.push("/nfs2/scratch".into());
        config.nfs_filesystem.push("/dev/c".into());
        assert!(targets(&config)?
            .map(|t| t.name)
            .eq(["nfs1", "nfs", "nfs2"]));
        config.nfs_root_dir[2] = "/data".into();
        assert!(!targets(&config)?.any(|t| t.name == "nfs2"));
        config.nfs_names = vec!["one".into(), "two".into(), "three".into()];
        assert!(targets(&config)?
            .map(|t| t.name)
            .eq(["one", "two", "three"]));
        Ok(())
    }

    #[test]
    fn usage_handles_disabled_limits_and_storage_above_the_soft_limit() {
        let mut quota = Quota {
            used: 1,
            blocks: (0, 0),
            inodes: (0, 0),
        };
        let row = quota.row("home");
        assert_eq!(row[1].get_content(), "<0.01 GiB");
        assert_eq!(row[2].get_content(), "unlimited");
        assert_eq!(row[4].get_content(), "-");
        quota.used = 2560 << 20;
        quota.blocks = (2 << 30, 3 << 30);
        let row = quota.row("nfs2");
        assert_eq!(row[1].get_content(), "2.50 TiB");
        assert_eq!(row[4].get_content(), "125.0%");
    }

    #[test]
    fn refuse_unknown_ambiguous_or_incomplete_target_before_connecting() -> AppResult {
        let mut config = MgmtConfig {
            nfs_host: vec!["192.0.2.1".into(), "192.0.2.2".into()],
            nfs_filesystem: vec!["/data".into(), "/data".into()],
            nfs_names: vec!["nfs".into(), "nfs".into()],
            ..Default::default()
        };
        let user = "alice".parse()?;
        let credentials = SshGivenCredential::default();
        for (name, reason) in [("nfs2", "not configured"), ("nfs", "Ambiguous")] {
            let err = user_quota(&user, Some(name), Some((1, 2)), &config, &credentials)
                .expect_err("Invalid target must not be used");
            assert!(err.to_string().contains(reason));
        }
        config.nfs_names.pop();
        assert!(targets(&config).is_err());
        config.nfs_names.clear();
        config.nfs_filesystem.pop();
        assert!(targets(&config).is_err());
        Ok(())
    }

    const OVER: &str = "Disk quotas for user alice (uid 1001):\nFilesystem blocks quota limit grace files quota limit grace\n/dev/data 110* 100 120 1750000000 20 80 90 0\n";

    #[test]
    fn refuse_missing_or_mismatched_storage_mounts() -> AppResult {
        assert!(parse_device("", false).is_err());
        assert!(parse_device("253:1\n", true).is_err());
        assert!(parse_device("253:1\n8:2\n", true).is_err());
        assert_eq!(parse_device("253:1\n253:1\n", true)?, (253, 1));
        assert_eq!(parse_device("8:1\n", false)?, (8, 1));
        Ok(())
    }

    #[test]
    fn filesystem_warnings_do_not_hide_large_quotas() -> AppResult {
        let output = "quota: Cannot stat() mounted device tmpfs: No such file or directory\n\
                      quota: Cannot stat() mounted device tmpfs: No such file or directory\n\
                      Disk quotas for user alice (uid 2066):\n\
                      Filesystem blocks quota limit grace files quota limit grace\n\
                      /dev/sda1 17433248548 21474836480 23622320128 0 3598480 0 0 0";
        let actual = parse_quota(0, output)?;
        assert_eq!(actual.used, 17433248548);
        assert_eq!(actual.blocks, (21474836480, 23622320128));
        assert!(parse_quota(1, output).is_err());
        Ok(())
    }

    #[test]
    fn raising_an_exceeded_quota_keeps_inode_limits_and_reports_live_usage() -> AppResult {
        let user = "alice".parse()?;
        let updated = OVER.replace("110* 100 120 1750000000", "111 200 300 0");
        let mut server = OVER;
        let actual = manage(&user, "/data", Some((200, 300)), |cmd| {
            if let Request::Write(cmd) = cmd {
                assert!(cmd.contains("'alice' 200 300 80 90 '/data'"));
                server = &updated;
                Ok((0, String::new()))
            } else {
                Ok((i32::from(server == OVER), server.to_owned()))
            }
        })?;
        assert_eq!(actual.used, 111);
        assert_eq!(actual.blocks, (200, 300));
        assert_eq!(actual.inodes, (80, 90));
        Ok(())
    }

    #[test]
    fn unreadable_or_ambiguous_quota_must_not_be_overwritten() -> AppResult {
        let user = "alice".parse()?;
        for output in [
            "sudo: permission denied",
            "user\nheader\n/dev/data 0 1 2 3",
            "user\nheader\n/dev/a 0 1 2 0 0 0 0 0\n/dev/b 0 3 4 0 0 0 0 0",
        ] {
            let result = manage(&user, "/data", Some((1, 2)), |cmd| {
                assert!(matches!(cmd, Request::Read(_)));
                Ok((0, output.to_owned()))
            });
            assert!(result.is_err());
        }
        Ok(())
    }

    #[test]
    fn a_successful_exit_without_updated_limits_is_an_error() -> AppResult {
        let user = "alice".parse()?;
        let err = manage(&user, "/data", Some((200, 300)), |cmd| {
            if let Request::Write(_) = cmd {
                Ok((0, String::new()))
            } else {
                Ok((1, OVER.to_owned()))
            }
        })
        .expect_err("The storage server still reports the old limits");
        assert!(err.to_string().contains("Limits differ"));
        Ok(())
    }
}
