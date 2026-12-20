//! A controlled external process. On Windows the child starts suspended, joins a
//! private Job Object, and is resumed only after containment. This also covers
//! the ForumClone extension subprocess and any descendants.
use std::process::{Child, Command};

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{ffi::c_void, io, mem, os::windows::{io::AsRawHandle, process::CommandExt}, ptr};
    type Handle = *mut c_void;
    const CREATE_SUSPENDED: u32 = 0x00000004;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    const TH32CS_SNAPTHREAD: u32 = 0x00000004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x00002000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    #[repr(C)]
    struct ThreadEntry { size: u32, usage: u32, thread_id: u32, owner: u32, base_priority: i32, delta_priority: i32, flags: u32 }
    #[repr(C)]
    struct BasicLimits { per_process_time: i64, per_job_time: i64, flags: u32, min_working_set: usize, max_working_set: usize, active_process_limit: u32, affinity: usize, priority_class: u32, scheduling_class: u32 }
    #[repr(C)]
    struct IoCounters { read_ops: u64, write_ops: u64, other_ops: u64, read_bytes: u64, write_bytes: u64, other_bytes: u64 }
    #[repr(C)]
    struct ExtendedLimits { basic: BasicLimits, io: IoCounters, process_memory_limit: usize, job_memory_limit: usize, peak_process_memory: usize, peak_job_memory: usize }
    #[link(name="kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
        fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
        fn OpenThread(access: u32, inherit: i32, thread_id: u32) -> Handle;
        fn ResumeThread(thread: Handle) -> u32;
    }
    struct OwnedHandle(Handle);
    impl Drop for OwnedHandle { fn drop(&mut self) { unsafe { CloseHandle(self.0); } } }
    pub struct Tree(OwnedHandle);
    impl Tree {
        pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Self)> {
            unsafe {
                let raw = CreateJobObjectW(ptr::null(), ptr::null());
                if raw.is_null() { return Err(io::Error::last_os_error()); }
                let job = OwnedHandle(raw);
                let mut limits: ExtendedLimits = mem::zeroed();
                limits.basic.flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(job.0, JOB_OBJECT_EXTENDED_LIMIT_INFORMATION, &limits as *const _ as *const c_void, mem::size_of::<ExtendedLimits>() as u32) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut child = cmd.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW).spawn()?;
                let setup = (|| {
                    if AssignProcessToJobObject(job.0, child.as_raw_handle() as Handle) == 0 { return Err(io::Error::last_os_error()); }
                    let raw = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
                    if raw as isize == -1 { return Err(io::Error::last_os_error()); }
                    let snapshot = OwnedHandle(raw);
                    let mut entry: ThreadEntry = mem::zeroed();
                    entry.size = mem::size_of::<ThreadEntry>() as u32;
                    let mut ok = Thread32First(snapshot.0, &mut entry);
                    while ok != 0 {
                        if entry.owner == child.id() {
                            let raw = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.thread_id);
                            if raw.is_null() { return Err(io::Error::last_os_error()); }
                            let thread = OwnedHandle(raw);
                            if ResumeThread(thread.0) == u32::MAX { return Err(io::Error::last_os_error()); }
                            return Ok(());
                        }
                        entry.size = mem::size_of::<ThreadEntry>() as u32;
                        ok = Thread32Next(snapshot.0, &mut entry);
                    }
                    Err(io::Error::new(io::ErrorKind::NotFound, "Suspended child thread not found"))
                })();
                if let Err(e) = setup {
                    let _ = child.kill(); let _ = child.wait();
                    return Err(e);
                }
                Ok((child, Tree(job)))
            }
        }
        pub fn stop(&self, _child: &mut Child) -> io::Result<()> {
            if unsafe { TerminateJobObject(self.0.0, 1) } == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::{io, os::unix::process::CommandExt};
    extern "C" { fn kill(pid: i32, signal: i32) -> i32; }
    pub struct Tree;
    impl Tree {
        pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Self)> { Ok((cmd.process_group(0).spawn()?, Tree)) }
        pub fn stop(&self, child: &mut Child) -> io::Result<()> {
            if unsafe { kill(-(child.id() as i32), 9) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        }
    }
}
#[cfg(not(any(windows, unix)))]
mod platform {
    use super::*;
    use std::io;
    pub struct Tree;
    impl Tree {
        pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Self)> { Ok((cmd.spawn()?, Tree)) }
        pub fn stop(&self, child: &mut Child) -> io::Result<()> { child.kill() }
    }
}
pub use platform::Tree;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    fn command(script: &str) -> Command {
        let mut c = Command::new("cmd.exe"); c.args(["/d", "/c", script]); c
    }
    #[cfg(unix)]
    fn command(script: &str) -> Command {
        let mut c = Command::new("sh"); c.args(["-c", script]); c
    }
    #[cfg(any(windows, unix))]
    #[test]
    fn controlled_process_starts_and_exits() {
        let (mut child, _tree) = Tree::spawn(&mut command("exit 0")).unwrap();
        assert!(child.wait().unwrap().success());
    }
    #[cfg(any(windows, unix))]
    #[test]
    fn controlled_process_can_be_stopped() {
        #[cfg(windows)] let script = "ping -n 30 127.0.0.1 >nul";
        #[cfg(unix)] let script = "sleep 30";
        let (mut child, tree) = Tree::spawn(&mut command(script)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        tree.stop(&mut child).unwrap();
        assert!(!child.wait().unwrap().success());
    }
}
