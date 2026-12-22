use super::*;
use std::{
    mem::{size_of, zeroed},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_NO_MORE_ITEMS, HANDLE},
    System::{
        Diagnostics::ProcessSnapshotting::*,
        JobObjects::*,
        Threading::{
            CREATE_SUSPENDED, GetCurrentProcess, GetProcessIdOfThread, OpenThread, ResumeThread,
            THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
        },
    },
};

struct Snapshot(HPSS);
impl Drop for Snapshot {
    fn drop(&mut self) {
        unsafe { PssFreeSnapshot(GetCurrentProcess(), self.0) };
    }
}
struct Marker(HPSSWALK);
impl Drop for Marker {
    fn drop(&mut self) {
        unsafe { PssWalkMarkerFree(self.0) };
    }
}
fn check(status: u32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}
fn suspended_thread(child: &Child) -> io::Result<OwnedHandle> {
    let mut snapshot = null_mut();
    check(unsafe {
        PssCaptureSnapshot(child.as_raw_handle(), PSS_CAPTURE_THREADS, 0, &mut snapshot)
    })?;
    let snapshot = Snapshot(snapshot);
    let mut marker = null_mut();
    check(unsafe { PssWalkMarkerCreate(null(), &mut marker) })?;
    let marker = Marker(marker);
    let next = |entry: &mut PSS_THREAD_ENTRY| unsafe {
        PssWalkSnapshot(
            snapshot.0,
            PSS_WALK_THREADS,
            marker.0,
            (entry as *mut PSS_THREAD_ENTRY).cast(),
            size_of::<PSS_THREAD_ENTRY>() as u32,
        )
    };
    let mut entry = PSS_THREAD_ENTRY::default();
    check(next(&mut entry))?;
    if next(&mut PSS_THREAD_ENTRY::default()) != ERROR_NO_MORE_ITEMS {
        return Err(io::Error::other("expected exactly one initial thread"));
    }
    let handle = unsafe {
        OpenThread(
            THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
            0,
            entry.ThreadId,
        )
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let thread = unsafe { OwnedHandle::from_raw_handle(handle) };
    if unsafe { GetProcessIdOfThread(handle) } != child.id() {
        return Err(io::Error::other("initial thread owner mismatch"));
    }
    Ok(thread)
}
pub struct Group(HANDLE);
impl Group {
    pub fn prepare(cmd: &mut Command) -> io::Result<Self> {
        cmd.creation_flags(CREATE_SUSPENDED);
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let group = Self(handle);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(group)
    }
    pub fn attach(self, child: &Child) -> io::Result<Self> {
        if unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let thread = suspended_thread(child)?;
        match unsafe { ResumeThread(thread.as_raw_handle()) } {
            1 => Ok(self),
            u32::MAX => Err(io::Error::last_os_error()),
            _ => Err(io::Error::other("unexpected initial thread suspend count")),
        }
    }
    pub fn stop(&self) -> io::Result<()> {
        if unsafe { TerminateJobObject(self.0, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut interval = Duration::ZERO;
        loop {
            let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            if unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if accounting.ActiveProcesses == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Job Object still has active processes",
                ));
            }
            if !interval.is_zero() {
                thread::sleep(interval);
            }
            interval = (interval * 2 + Duration::from_micros(100)).min(Duration::from_millis(20));
        }
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::DuplicateHandle;

    fn suspended_command(dir: &std::path::Path) -> (Group, Child) {
        let mut cmd = Command::new("cmd.exe");
        cmd.current_dir(dir)
            .args(["/D", "/C", "echo ran>marker & cmd.exe /D /C exit 0"]);
        let group = Group::prepare(&mut cmd).unwrap();
        let child = cmd.spawn().unwrap();
        (group, child)
    }

    #[test]
    fn startup_and_first_descendant_are_contained() {
        let dir = tempfile::tempdir().unwrap();
        let (group, mut child) = suspended_command(dir.path());
        thread::sleep(Duration::from_millis(150));
        let marker = dir.path().join("marker");
        let ran_early = marker.exists();
        let group = group.attach(&child).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(!ran_early && marker.exists());
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        assert_ne!(
            unsafe {
                QueryInformationJobObject(
                    group.0,
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    null_mut(),
                )
            },
            0
        );
        assert!(info.TotalProcesses >= 2);
    }

    #[test]
    fn denied_assignment_keeps_child_suspended() {
        let dir = tempfile::tempdir().unwrap();
        let (group, mut child) = suspended_command(dir.path());
        let mut restricted = null_mut();
        let process = unsafe { GetCurrentProcess() };
        assert_ne!(
            unsafe { DuplicateHandle(process, group.0, process, &mut restricted, 0, 0, 0) },
            0
        );
        let result = Group(restricted).attach(&child);
        thread::sleep(Duration::from_millis(150));
        let denied = terminate(&mut child, |_| Err(io::ErrorKind::PermissionDenied.into()));
        terminate(&mut child, Child::kill).unwrap();
        assert_eq!(denied.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::PermissionDenied));
        assert!(!dir.path().join("marker").exists());
    }
}
