use std::io;
#[cfg(not(windows))]
use std::process::Stdio;
use std::process::{Child, Command, ExitStatus};
use std::thread;

pub struct ManagedChild {
    pub process: Child,
    detached: bool,
    #[cfg(windows)]
    job: Option<windows::Job>,
}

impl ManagedChild {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(windows)]
        let job = windows::Job::prepare(command)?;
        let child = Self {
            process: command.spawn()?,
            detached: false,
            #[cfg(windows)]
            job: Some(job),
        };
        #[cfg(windows)]
        child
            .job
            .as_ref()
            .unwrap()
            .attach_and_resume(&child.process)?;
        Ok(child)
    }

    pub fn detach(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.set_limits(0)?;
            drop(self.job.take());
        }
        self.detached = true;
        Ok(())
    }

    pub fn stop(&mut self) -> io::Result<ExitStatus> {
        let exited = self.process.try_wait().ok().flatten();
        #[cfg(windows)]
        drop(self.job.take());

        if let Some(status) = exited {
            return Ok(status);
        }

        #[cfg(unix)]
        if let Some(status) = terminate_gracefully(&mut self.process) {
            return Ok(status);
        }

        let _ = self.process.kill();
        self.process.wait()
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if !self.detached {
            let _ = self.stop();
        }
    }
}

#[cfg(unix)]
fn terminate_gracefully(child: &mut Child) -> Option<ExitStatus> {
    use std::time::{Duration, Instant};

    extern "C" {
        fn kill(pid: std::os::raw::c_int, sig: std::os::raw::c_int) -> std::os::raw::c_int;
    }

    const SIGTERM: std::os::raw::c_int = 15;
    // An unwaited child keeps its PID even if it has already exited.
    if unsafe { kill(child.id() as std::os::raw::c_int, SIGTERM) } != 0 {
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().ok()? {
            return Some(status);
        }
        thread::sleep(Duration::from_millis(25));
    }
    None
}

pub fn open_external(url: url::Url) {
    if let Err(err) = thread::Builder::new()
        .name("gyumu-browser".into())
        .spawn(move || {
            if let Err(err) = open_browser(url.as_str()) {
                eprintln!("システムブラウザーでリンクを開けませんでした。{err}");
            }
        })
    {
        eprintln!("システムブラウザーを起動できませんでした。{err}");
    }
}

#[cfg(windows)]
fn open_browser(url: &str) -> io::Result<()> {
    // ShellExecute delegates to the system URL handler without invoking a command shell.
    windows::open_browser(url)
}

#[cfg(not(windows))]
fn open_browser(url: &str) -> io::Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let status = Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(status.to_string()))
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::io;
    use std::mem::{size_of, size_of_val};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};
    use std::ptr;

    const DEBUG_PROCESS: u32 = 0x0000_0001;
    const DEBUG_ONLY_THIS_PROCESS: u32 = 0x0000_0002;
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const ERROR_NO_MORE_FILES: i32 = 18;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_counters: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ThreadEntry {
        size: u32,
        usage: u32,
        thread_id: u32,
        owner_process_id: u32,
        base_priority: i32,
        delta_priority: i32,
        flags: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> RawHandle;
        fn SetInformationJobObject(
            job: RawHandle,
            class: i32,
            data: *const c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
        fn DebugActiveProcessStop(process_id: u32) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> RawHandle;
        fn Thread32First(snapshot: RawHandle, entry: *mut ThreadEntry) -> i32;
        fn Thread32Next(snapshot: RawHandle, entry: *mut ThreadEntry) -> i32;
        fn OpenThread(access: u32, inherit: i32, thread_id: u32) -> RawHandle;
        fn ResumeThread(thread: RawHandle) -> u32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            window: RawHandle,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_command: i32,
        ) -> isize;
    }

    pub struct Job(OwnedHandle);

    impl Job {
        pub fn prepare(command: &mut Command) -> io::Result<Self> {
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return Err(win32_error("CreateJobObjectW"));
            }
            let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
            job.set_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;

            // A debuggee is killed when its debugger exits. This covers the interval
            // from process creation to job assignment while the CLI remains suspended.
            command.creation_flags(
                CREATE_NO_WINDOW | CREATE_SUSPENDED | DEBUG_PROCESS | DEBUG_ONLY_THIS_PROCESS,
            );
            Ok(job)
        }

        pub fn set_limits(&self, limit_flags: u32) -> io::Result<()> {
            let limits = ExtendedLimitInformation {
                basic_limit_information: BasicLimitInformation {
                    limit_flags,
                    ..Default::default()
                },
                ..Default::default()
            };
            if unsafe {
                SetInformationJobObject(
                    self.0.as_raw_handle(),
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    ptr::from_ref(&limits).cast(),
                    size_of_val(&limits) as u32,
                )
            } == 0
            {
                return Err(win32_error("SetInformationJobObject"));
            }

            Ok(())
        }

        pub fn attach_and_resume(&self, child: &Child) -> io::Result<()> {
            if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), child.as_raw_handle()) }
                == 0
            {
                return Err(win32_error("AssignProcessToJobObject"));
            }
            let process_id = child.id();
            if unsafe { DebugActiveProcessStop(process_id) } == 0 {
                return Err(win32_error("DebugActiveProcessStop"));
            }
            resume_primary_thread(process_id)
        }
    }

    fn resume_primary_thread(process_id: u32) -> io::Result<()> {
        // Command::spawn retains the process handle but closes the primary thread handle.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot as isize == -1 {
            return Err(win32_error("CreateToolhelp32Snapshot"));
        }
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = ThreadEntry {
            size: size_of::<ThreadEntry>() as u32,
            ..Default::default()
        };
        let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
        while found != 0 {
            if entry.size >= 16 && entry.owner_process_id == process_id {
                let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.thread_id) };
                if handle.is_null() {
                    return Err(win32_error("OpenThread"));
                }
                let thread = unsafe { OwnedHandle::from_raw_handle(handle) };
                return match unsafe { ResumeThread(thread.as_raw_handle()) } {
                    1 => Ok(()),
                    u32::MAX => Err(win32_error("ResumeThread")),
                    _ => Err(io::Error::other(
                        "gyumu CLI の起動スレッドの停止状態が予期せず変化しました。",
                    )),
                };
            }
            entry.size = size_of::<ThreadEntry>() as u32;
            found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_NO_MORE_FILES) {
            Err(io::Error::other(
                "gyumu CLI の起動スレッドが見つかりません。",
            ))
        } else {
            Err(io::Error::other(format!(
                "Thread32First/Thread32Next: {err}"
            )))
        }
    }

    pub fn open_browser(url: &str) -> io::Result<()> {
        let url: Vec<_> = url.encode_utf16().chain([0]).collect();
        let result = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                ptr::null(),
                url.as_ptr(),
                ptr::null(),
                ptr::null(),
                1,
            )
        };
        if result > 32 {
            Ok(())
        } else {
            Err(io::Error::other(format!("ShellExecuteW: {result}")))
        }
    }

    fn win32_error(operation: &str) -> io::Error {
        io::Error::other(format!("{operation}: {}", io::Error::last_os_error()))
    }

    #[cfg(test)]
    #[test]
    fn debugger_exit_covers_the_interval_before_job_assignment() {
        use std::thread;
        use std::time::{Duration, Instant};

        let mut child = thread::spawn(|| {
            let mut command = Command::new(std::env::var_os("ComSpec").unwrap());
            command.args(["/d", "/c", "exit /b 0"]);
            let job = Job::prepare(&mut command).unwrap();
            super::ManagedChild {
                process: command.spawn().unwrap(),
                job: Some(job),
                detached: false,
            }
        })
        .join()
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.process.try_wait().unwrap() {
                assert!(!status.success());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "suspended child survived the debugger thread"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
}
