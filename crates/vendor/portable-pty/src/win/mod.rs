use crate::{Child, ChildKiller, ExitStatus};
use anyhow::Context as _;
use std::io::{Error as IoError, Result as IoResult};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use winapi::shared::minwindef::DWORD;
use winapi::um::jobapi2::*;
use winapi::um::minwinbase::STILL_ACTIVE;
use winapi::um::processthreadsapi::*;
use winapi::um::synchapi::WaitForSingleObject;
use winapi::um::winbase::{INFINITE, WAIT_OBJECT_0};
use winapi::um::winnt::{
    JobObjectExtendedLimitInformation, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

pub mod conpty;
mod procthreadattr;
mod psuedocon;

use filedescriptor::OwnedHandle;

/// A job object that holds a child and everything it starts. Windows ends them all when the last
/// handle of the job closes, which also happens when this process dies.
#[derive(Debug)]
pub(crate) struct Job(OwnedHandle);

impl Job {
    pub(crate) fn new() -> IoResult<Self> {
        // SAFETY: both arguments may be null: default security, no name.
        let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if handle.is_null() {
            return Err(IoError::last_os_error());
        }
        // SAFETY: `handle` was just created and has no other owner.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(handle as _) });
        job.set_limits(JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        Ok(job)
    }

    fn set_limits(&self, limits: DWORD) -> IoResult<()> {
        // SAFETY: the struct holds only integers, for which all zeroes is a valid value.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = limits;
        // SAFETY: the job handle is open and `info` is the struct this information class names.
        let res = unsafe {
            SetInformationJobObject(
                self.as_raw_handle() as _,
                JobObjectExtendedLimitInformation,
                &mut info as *mut _ as *mut _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
            )
        };
        if res == 0 {
            return Err(IoError::last_os_error());
        }
        Ok(())
    }

    fn terminate(&self) -> IoResult<()> {
        // SAFETY: the job handle is open.
        if unsafe { TerminateJobObject(self.as_raw_handle() as _, 1) } == 0 {
            return Err(IoError::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn as_raw_handle(&self) -> RawHandle {
        self.0.as_raw_handle()
    }
}

#[derive(Debug)]
pub struct WinChild {
    proc: Mutex<OwnedHandle>,
    job: Option<Arc<Job>>,
}

impl WinChild {
    fn is_complete(&mut self) -> IoResult<Option<ExitStatus>> {
        let mut status: DWORD = 0;
        let proc = self.proc.lock().unwrap().try_clone().unwrap();
        let res = unsafe { GetExitCodeProcess(proc.as_raw_handle() as _, &mut status) };
        if res != 0 {
            if status == STILL_ACTIVE {
                Ok(None)
            } else {
                Ok(Some(ExitStatus::with_exit_code(status)))
            }
        } else {
            Ok(None)
        }
    }

    fn do_kill(&mut self) -> IoResult<()> {
        let proc = self.proc.lock().unwrap().try_clone().unwrap();
        terminate_verified(proc.as_raw_handle() as _, self.job.as_deref())
    }
}

/// `TerminateProcess` returns non-zero on success. A process that already exited reports
/// `ERROR_ACCESS_DENIED` (5), the same code as one that must not be terminated.
const ERROR_ACCESS_DENIED: i32 = 5;

/// End the whole job, or only the process when it has none.
fn terminate_verified(handle: *mut winapi::ctypes::c_void, job: Option<&Job>) -> IoResult<()> {
    if let Some(job) = job {
        return job.terminate();
    }
    let res = unsafe { TerminateProcess(handle, 1) };
    if res != 0 {
        return Ok(());
    }
    let err = IoError::last_os_error();
    // SAFETY: the caller owns the open process handle; the call does not wait.
    let exited = unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
    if exited && err.raw_os_error() == Some(ERROR_ACCESS_DENIED) {
        return Ok(());
    }
    Err(err)
}

impl ChildKiller for WinChild {
    fn kill(&mut self) -> IoResult<()> {
        self.do_kill()
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        let proc = self.proc.lock().unwrap().try_clone().unwrap();
        Box::new(WinChildKiller {
            proc,
            job: self.job.clone(),
        })
    }
}

#[derive(Debug)]
pub struct WinChildKiller {
    proc: OwnedHandle,
    job: Option<Arc<Job>>,
}

impl WinChildKiller {
    /// Whether `kill` ends the whole process tree. Without a job it ends only the child itself.
    pub fn has_job(&self) -> bool {
        self.job.is_some()
    }

    /// Let the processes the child left behind live on after the job is closed.
    pub fn keep_leftovers(&self) -> IoResult<()> {
        match &self.job {
            Some(job) => job.set_limits(JOB_OBJECT_LIMIT_BREAKAWAY_OK),
            None => Ok(()),
        }
    }
}

impl ChildKiller for WinChildKiller {
    fn kill(&mut self) -> IoResult<()> {
        terminate_verified(self.proc.as_raw_handle() as _, self.job.as_deref())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        let proc = self.proc.try_clone().unwrap();
        Box::new(WinChildKiller {
            proc,
            job: self.job.clone(),
        })
    }
}

impl Child for WinChild {
    fn try_wait(&mut self) -> IoResult<Option<ExitStatus>> {
        self.is_complete()
    }

    fn wait(&mut self) -> IoResult<ExitStatus> {
        if let Ok(Some(status)) = self.try_wait() {
            return Ok(status);
        }
        let proc = self.proc.lock().unwrap().try_clone().unwrap();
        unsafe {
            WaitForSingleObject(proc.as_raw_handle() as _, INFINITE);
        }
        let mut status: DWORD = 0;
        let res = unsafe { GetExitCodeProcess(proc.as_raw_handle() as _, &mut status) };
        if res != 0 {
            Ok(ExitStatus::with_exit_code(status))
        } else {
            Err(IoError::last_os_error())
        }
    }

    fn process_id(&self) -> Option<u32> {
        let res = unsafe { GetProcessId(self.proc.lock().unwrap().as_raw_handle() as _) };
        if res == 0 {
            None
        } else {
            Some(res)
        }
    }

    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        let proc = self.proc.lock().unwrap();
        Some(proc.as_raw_handle())
    }
}

impl std::future::Future for WinChild {
    type Output = anyhow::Result<ExitStatus>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<anyhow::Result<ExitStatus>> {
        match self.is_complete() {
            Ok(Some(status)) => Poll::Ready(Ok(status)),
            Err(err) => Poll::Ready(Err(err).context("Failed to retrieve process exit status")),
            Ok(None) => {
                // Keep the handle alive inside the waiter thread: dropping it here would close the
                // process handle while the wait is in flight, and `WaitForSingleObject` would then
                // fail immediately and wake us into a thread-spawning busy loop.
                let proc = self.proc.lock().unwrap().try_clone()?;
                let waker = cx.waker().clone();
                std::thread::spawn(move || {
                    // SAFETY: `proc` owns a valid process handle for the whole call, and
                    // `WaitForSingleObject` only reads it.
                    unsafe {
                        WaitForSingleObject(proc.as_raw_handle() as _, INFINITE);
                    }
                    waker.wake();
                });
                Poll::Pending
            }
        }
    }
}
