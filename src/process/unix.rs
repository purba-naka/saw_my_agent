use super::*;
use std::os::unix::process::CommandExt;
pub struct Group(i32);
impl Group {
    pub fn prepare(cmd: &mut Command) -> io::Result<Self> {
        cmd.process_group(0);
        Ok(Self(0))
    }
    pub fn attach(self, child: &Child) -> io::Result<Self> {
        Ok(Self(child.id() as i32))
    }
    pub fn empty(&self) -> io::Result<bool> {
        if unsafe { libc::kill(-self.0, 0) } == 0 {
            return Ok(only_zombies(self.0));
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ESRCH) {
            Ok(true)
        } else {
            Err(e)
        }
    }
    pub fn stop(&self) -> io::Result<()> {
        if unsafe { libc::kill(-self.0, libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(e)
        }
    }
}

/// Orphaned descendants are reparented to PID 1; when that is not a
/// reaping init (e.g. Docker without `--init`) they stay zombies forever
/// and keep `kill(-pgid, 0)` succeeding. Zombies cannot run or write, so
/// they do not count as live. Any doubt (no /proc) means "still live".
#[cfg(target_os = "linux")]
fn only_zombies(pgid: i32) -> bool {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // Fields after the parenthesised comm: state ppid pgrp ...
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return false;
        };
        let mut f = rest.split_whitespace();
        let (Some(state), _, Some(pgrp)) = (f.next(), f.next(), f.next()) else {
            return false;
        };
        if pgrp.parse() == Ok(pgid) && !matches!(state, "Z" | "X") {
            return false;
        }
    }
    true
}
#[cfg(not(target_os = "linux"))]
fn only_zombies(_pgid: i32) -> bool {
    false
}
