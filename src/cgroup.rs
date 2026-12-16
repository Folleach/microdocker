//! man: https://man7.org/linux/man-pages/man7/cgroups.7.html

use std::{fs::{self, File}, io::{Read, Write}, os::fd::OwnedFd, path::Path};

use crate::{common::WithErrExt, libc_wrappers::{fd_name, openat}};

const PROC_SELF_CGROUP_FILE: &str = "/proc/self/cgroup";
const SYS_FS_CGROUP_PREFIX: &str = "/sys/fs/cgroup";

pub fn get_current() -> Result<OwnedFd, String> {
    let content = fs::read_to_string(PROC_SELF_CGROUP_FILE).with_err(&format!("failed to read '{PROC_SELF_CGROUP_FILE}'"))?;

    let lines = content.lines().collect::<Vec<&str>>();

    let [line] = lines.as_slice() else {
        return Err("only supports cgroup v2 without hybrid with v1".into());
    };
    let Some(path) = line.strip_prefix("0::") else {
        return Err(format!("content from '{PROC_SELF_CGROUP_FILE}' does not start with '0::'"));
    };

    if path.starts_with("/..") {
        return Err(format!("points to a group in the external cgroup namespace: '{path}'"));
    }

    let path = Path::new(SYS_FS_CGROUP_PREFIX).join(path.trim_start_matches('/'));
    let file = File::open(&path).with_err(&format!("failed to open control group: {}", &path.display()))?;

    return Ok(file.into());
}

pub fn get_procs_in_group(cgroup: &OwnedFd) -> Result<Vec<i32>, String> {
    let fd = openat(&cgroup, Path::new("cgroup.procs"), libc::O_RDONLY).with_err("failed to open cgroup.procs")?;

    let mut content = String::new();
    File::from(fd)
        .read_to_string(&mut content)
        .with_err("failed to read cgroup.procs")?;

    content
        .lines()
        .map(|l| l.parse::<i32>().map_err(|e| format!("invalid pid '{l}': {e}")))
        .collect()
}

pub fn move_self_into(cgroup: &OwnedFd) -> Result<(), String> {
    let mut procs_file = File::from(openat(&cgroup, "cgroup.procs", libc::O_WRONLY)?);
    procs_file.write_all(b"0").with_err(&format!("failed to move self to group: {}", fd_name(cgroup)))?;
    return Ok(());
}
