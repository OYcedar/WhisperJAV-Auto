use anyhow::{Context, Result, bail};
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::Path,
    process::{Child, Command, ExitStatus},
    time::{Duration, Instant},
};

#[cfg(windows)]
mod windows {
    use std::{
        io,
        mem::size_of,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
        path::{Component, Path, Prefix},
        process::{Child, Command},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, GetProcessIdOfThread, OpenThread, ResumeThread,
                THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME, WaitForSingleObject,
            },
            WindowsProgramming::DRIVE_REMOTE,
        },
    };

    // The caller transfers a raw handle returned by a Win32 creation API.
    unsafe fn owned(raw: HANDLE) -> io::Result<OwnedHandle> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: validated and not shared with another owner.
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    pub fn spawn(cmd: &mut Command) -> io::Result<(Child, OwnedHandle)> {
        // SAFETY: this unnamed job has a single non-inheritable handle owned here.
        let job = unsafe { owned(CreateJobObjectW(ptr::null(), ptr::null()))? };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the structure and size match the requested information class.
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // Start suspended so even a Python console launcher cannot fork outside the job.
        let mut child = cmd
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .spawn()?;
        if let Err(e) = attach_and_resume(&job, &child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok((child, job))
    }

    fn attach_and_resume(job: &OwnedHandle, child: &Child) -> io::Result<()> {
        // Stable Rust's Child exposes the process handle but not the primary thread handle.
        // The newly created process has not executed any user code. Check ownership again
        // on the opened thread handle before resuming it.
        // SAFETY: handles stay live across each call and THREADENTRY32 advertises its size.
        unsafe {
            if AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0 {
                return Err(io::Error::last_os_error());
            }
            let threads = owned(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0))?;
            let mut entry = THREADENTRY32 {
                dwSize: size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            let mut ok = Thread32First(threads.as_raw_handle(), &mut entry);
            while ok != 0 {
                if entry.th32OwnerProcessID == child.id() {
                    let thread = owned(OpenThread(
                        THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                        0,
                        entry.th32ThreadID,
                    ))?;
                    if GetProcessIdOfThread(thread.as_raw_handle()) == child.id() {
                        match ResumeThread(thread.as_raw_handle()) {
                            1 => return Ok(()),
                            u32::MAX => return Err(io::Error::last_os_error()),
                            _ => return Err(io::Error::other("子进程挂起状态异常")),
                        }
                    }
                }
                entry.dwSize = size_of::<THREADENTRY32>() as u32;
                ok = Thread32Next(threads.as_raw_handle(), &mut entry);
            }
        }
        Err(io::Error::other("找不到刚创建的子进程主线程"))
    }

    pub fn finished(child: &Child) -> io::Result<bool> {
        // SAFETY: Child owns a valid process handle throughout this wait.
        match unsafe { WaitForSingleObject(child.as_raw_handle(), 200) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
    pub fn free_space(path: &Path) -> io::Result<u64> {
        let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut free = 0u64;
        // SAFETY: NUL-terminated input and valid storage for the only requested value.
        if unsafe {
            GetDiskFreeSpaceExW(path.as_ptr(), &mut free, ptr::null_mut(), ptr::null_mut())
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(free)
    }

    pub fn network(path: &Path) -> bool {
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return false;
        };
        let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
            return true;
        };
        let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
        // SAFETY: root is a complete, NUL-terminated Windows drive root.
        unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
    }
}

#[cfg(windows)]
pub use windows::{free_space, network};

#[cfg(not(windows))]
pub fn network(path: &Path) -> bool {
    path.starts_with("//")
}
#[cfg(not(windows))]
pub fn free_space(_path: &Path) -> io::Result<u64> {
    Ok(u64::MAX)
}

pub fn reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

// The NAS may retain a zero-byte sidecar after a disconnected client exits.
// Reopen it exclusively, never delete by pathname and retry. The handle used
// to check the object must remain the owner throughout the job.
#[cfg(windows)]
pub fn video_lock(path: &Path) -> io::Result<(File, bool)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_DELETE_ON_CLOSE,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FileDispositionInfo,
        GetFileInformationByHandle, SetFileInformationByHandle,
    };
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path)
    {
        Ok(f) => return Ok((f, false)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let file = OpenOptions::new()
        .read(true)
        .access_mode(FILE_GENERIC_READ | DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || reparse(&meta) || meta.len() != 0 {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the exclusive handle is live and info is writable for this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.nNumberOfLinks > 1 {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the handle owns this exact regular file with DELETE access.
    // The fully initialized buffer and file both live through the call.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((file, true))
}

#[cfg(not(windows))]
pub fn video_lock(path: &Path) -> io::Result<(File, bool)> {
    use std::os::unix::fs::MetadataExt;
    let (file, recovered) = match File::create_new(path) {
        Ok(f) => (f, false),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_file() || meta.len() != 0 {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            (OpenOptions::new().read(true).write(true).open(path)?, true)
        }
        Err(e) => return Err(e),
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(fs::TryLockError::Error(e)) => return Err(e),
    }
    let held = file.metadata()?;
    let entry = fs::symlink_metadata(path)?;
    if !entry.is_file()
        || held.len() != 0
        || held.nlink() != 1
        || (held.dev(), held.ino()) != (entry.dev(), entry.ino())
    {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    Ok((file, recovered))
}

pub struct Process {
    pub child: Child,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
    done: bool,
}

impl Process {
    pub fn spawn(cmd: &mut Command) -> Result<Self> {
        #[cfg(windows)]
        let (child, job) = windows::spawn(cmd)
            .with_context(|| format!("无法在独立进程组中启动 {:?}", cmd.get_program()))?;
        #[cfg(not(windows))]
        let child = cmd.spawn()?;
        Ok(Self {
            child,
            #[cfg(windows)]
            job: Some(job),
            done: false,
        })
    }

    pub fn wait(
        mut self,
        timeout: Option<Duration>,
        mut tick: impl FnMut() -> Result<()>,
    ) -> Result<ExitStatus> {
        let since = Instant::now();
        loop {
            #[cfg(windows)]
            let finished = windows::finished(&self.child)?;
            #[cfg(not(windows))]
            let finished = self.child.try_wait()?.is_some();
            if finished {
                let status = self.child.wait()?;
                self.done = true;
                return Ok(status);
            }
            tick()?;
            if timeout.is_some_and(|d| since.elapsed() >= d) {
                bail!("进程超时，已用 {} 秒", since.elapsed().as_secs());
            }
            #[cfg(not(windows))]
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Closing our private job also releases pipes inherited by any surviving descendants.
        #[cfg(windows)]
        drop(self.job.take());
        if !self.done {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
