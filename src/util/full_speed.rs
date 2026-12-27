//! Lets Windows run compilers on all cores.
//!
//! Windows guesses how important a process is. One without a visible window, such as Cargo in the
//! terminal of an editor, in a tab in the background, or started by an agent or a service, can be
//! treated as background work ("EcoQoS"). On processors with two kinds of cores it then only gets
//! the slow ones, at a low clock rate, while the fast ones are idle. Someone is waiting for a build,
//! so this tells Windows not to guess, for Cargo and every process that it starts, including the
//! ones that these start, like linkers.
//!
//! The setting is documented under [`SetProcessInformation`], needs no privileges, and only
//! affects these processes. It isn't inherited, so a job object has to report the new ones.
//!
//! It isn't used while the battery saver is on, for what `cargo run` runs, and if
//! `CARGO_FORK_FULL_SPEED` is `false`.
//!
//! [`SetProcessInformation`]: https://learn.microsoft.com/windows/win32/api/processthreadsapi/nf-processthreadsapi-setprocessinformation

use std::ffi::c_void;
use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use tracing::debug;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus};
use windows_sys::Win32::System::JobObjects::{
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JobObjectAssociateCompletionPortInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_MSG_NEW_PROCESS;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, INFINITE, OpenProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_SET_INFORMATION, ProcessPowerThrottling, SetProcessInformation,
};

static STOPPED: AtomicBool = AtomicBool::new(false);

/// Runs this process and all that are going to be started in `job` at full speed.
///
/// # Safety
///
/// `job` must be a valid handle of a job object.
pub unsafe fn start(job: HANDLE) {
    #[expect(
        clippy::disallowed_methods,
        reason = "runs before there is a `GlobalContext`"
    )]
    let disabled = std::env::var_os("CARGO_FORK_FULL_SPEED").is_some_and(|v| v == "false");
    if disabled || battery_saver_is_on() {
        return;
    }
    // SAFETY: These have no requirements besides valid arguments. The port is never closed.
    unsafe {
        run_at_full_speed(GetCurrentProcess());
        let port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1);
        if port.is_null() {
            return;
        }
        let association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: ptr::null_mut(),
            CompletionPort: port,
        };
        let ok = SetInformationJobObject(
            job,
            JobObjectAssociateCompletionPortInformation,
            (&raw const association).cast(),
            mem::size_of_val(&association) as u32,
        );
        if ok == 0 {
            debug!("no notifications: {}", std::io::Error::last_os_error());
            CloseHandle(port);
            return;
        }
        // Handles can be used from any thread, but aren't `Send`.
        let port = port as usize;
        thread::spawn(move || watch(port as HANDLE));
    }
}

/// Lets Windows decide again for processes started from now on.
pub fn stop() {
    STOPPED.store(true, Ordering::SeqCst);
}

fn watch(port: HANDLE) {
    loop {
        let mut message = 0;
        let mut key = 0;
        let mut process_id = ptr::null_mut();
        // SAFETY: The port stays open, and the pointers are valid.
        let ok = unsafe {
            GetQueuedCompletionStatus(port, &mut message, &mut key, &mut process_id, INFINITE)
        };
        if ok == 0 || STOPPED.load(Ordering::SeqCst) {
            return;
        }
        if message != JOB_OBJECT_MSG_NEW_PROCESS {
            continue;
        }
        // For this message it is a number and not a pointer.
        let process_id = process_id as usize as u32;
        // SAFETY: A process that doesn't exist anymore gives a null handle.
        unsafe {
            let process = OpenProcess(PROCESS_SET_INFORMATION, 0, process_id);
            if !process.is_null() {
                run_at_full_speed(process);
                CloseHandle(process);
            }
        }
    }
}

/// # Safety
///
/// `process` must be a valid handle.
unsafe fn run_at_full_speed(process: HANDLE) {
    // Being in control of the setting with it turned off is what opts out.
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: The size is the one of `state`.
    unsafe {
        SetProcessInformation(
            process,
            ProcessPowerThrottling,
            (&raw const state).cast::<c_void>(),
            mem::size_of_val(&state) as u32,
        );
    }
}

fn battery_saver_is_on() -> bool {
    // SAFETY: All zeros are valid for this type, and the pointer is, too.
    unsafe {
        let mut status: SYSTEM_POWER_STATUS = mem::zeroed();
        GetSystemPowerStatus(&mut status) != 0 && status.SystemStatusFlag == 1
    }
}
