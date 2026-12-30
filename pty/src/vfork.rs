//! Starts a program without copying the memory map of the process that
//! starts it.
//!
//! `fork` copies the page tables of the whole process, which holds up a
//! large one, such as a multiplexer with many panes, for tens of
//! milliseconds per program. A child that shares its parent's memory until
//! it execs, as `posix_spawn` makes it, starts in under a millisecond
//! whatever the parent's size. `posix_spawn` itself cannot set a umask or
//! run the steps a pty's child needs, so this makes such a child directly.

use crate::cmdbuilder::ExecParts;
use crate::{Child, ChildKiller, ExitStatus, ProcessSignaller};
use anyhow::Context;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;

/// The child's stack beyond what its argument list needs: `execvpe` copies
/// that list onto it for a script without an interpreter line.
const STACK_BYTES: usize = 256 * 1024;

/// A stack for the child, with a page below it that cannot be written, so
/// that a child needing more dies instead of writing over this process's
/// memory.
struct Stack {
    base: *mut libc::c_void,
    len: usize,
}

impl Stack {
    fn new(len: usize) -> io::Result<Self> {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let len = len.next_multiple_of(page) + page;
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let stack = Self { base, len };
        if unsafe { libc::mprotect(base, page, libc::PROT_NONE) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(stack)
    }

    /// Where the stack starts, growing down.
    fn top(&self) -> *mut libc::c_void {
        unsafe { self.base.byte_add(self.len) }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base, self.len) };
    }
}

/// Sets the calling thread's signal mask, whose former value is returned.
/// glibc's own functions leave out the two signals it uses between threads,
/// whose handlers must not run in the child either.
fn set_signal_mask(mask: u64) -> u64 {
    let mut former = 0u64;
    unsafe {
        libc::syscall(
            libc::SYS_rt_sigprocmask,
            libc::SIG_SETMASK,
            &mask as *const u64,
            &mut former as *mut u64,
            std::mem::size_of::<u64>(),
        );
    }
    former
}

/// What the child uses, all of it made before the child is.
struct Plan {
    program: CString,
    argv: Vec<*const libc::c_char>,
    env: Vec<*const libc::c_char>,
    dir: CString,
    tty: RawFd,
    controlling_tty: bool,
    umask: Option<u32>,
    /// The error that kept the child from running the program.
    error: i32,
}

fn c_string(text: &OsStr) -> anyhow::Result<CString> {
    CString::new(text.as_bytes()).with_context(|| format!("{text:?} holds a NUL byte"))
}

/// Runs in the child, on a stack of its own but in the parent's memory,
/// while the thread that made it is suspended.
extern "C" fn child_main(plan: *mut libc::c_void) -> libc::c_int {
    unsafe {
        let plan = &mut *(plan as *mut Plan);
        plan.error = run(plan).raw_os_error().unwrap_or(libc::EINVAL);
        libc::_exit(127)
    }
}

/// Becomes the planned program, or returns why it could not. Nothing here
/// may allocate, panic or take a lock: the suspended thread's state is this
/// one's too.
unsafe fn run(plan: &Plan) -> io::Error {
    // Handlers would run in the parent's memory, so none may be left once
    // signals are unblocked. glibc's own two, for signals only a process's own
    // threads send it, cannot be reset this way.
    for signo in 1..=libc::SIGRTMAX() {
        let mut action: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(signo, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction != libc::SIG_IGN
            && action.sa_sigaction != libc::SIG_DFL
        {
            libc::signal(signo, libc::SIG_DFL);
        }
    }
    // Rust programs ignore it, which the program would inherit.
    libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    for fd in 0..3 {
        if libc::dup2(plan.tty, fd) == -1 {
            return io::Error::last_os_error();
        }
    }
    if libc::chdir(plan.dir.as_ptr()) == -1 {
        return io::Error::last_os_error();
    }
    if let Err(err) = crate::unix::prepare_child(plan.controlling_tty, plan.umask) {
        return err;
    }
    // Only now: a signal before this could end the child, which would pass
    // for the program ending.
    set_signal_mask(0);
    libc::execvpe(plan.program.as_ptr(), plan.argv.as_ptr(), plan.env.as_ptr());
    io::Error::last_os_error()
}

/// Starts the program `parts` describe with `tty` as its standard input,
/// output and error.
pub fn spawn(
    parts: &ExecParts,
    tty: RawFd,
    controlling_tty: bool,
    umask: Option<u32>,
) -> anyhow::Result<VforkChild> {
    let args = parts
        .argv
        .iter()
        .map(|arg| c_string(arg))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let env = parts
        .env
        .iter()
        .map(|(name, value)| {
            let mut variable = name.to_os_string();
            variable.push("=");
            variable.push(value);
            c_string(&variable)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let pointers = |strings: &[CString]| {
        strings
            .iter()
            .map(|string| string.as_ptr())
            .chain(Some(std::ptr::null()))
            .collect::<Vec<_>>()
    };
    let mut plan = Plan {
        program: c_string(&parts.program)?,
        argv: pointers(&args),
        env: pointers(&env),
        dir: c_string(&parts.dir)?,
        tty,
        controlling_tty,
        umask,
        error: 0,
    };
    let stack = Stack::new(STACK_BYTES + std::mem::size_of_val(&plan.argv[..]))
        .context("making a stack for a child process")?;

    let pid = unsafe {
        // A signal must not run one of this process's handlers in the child.
        let former_mask = set_signal_mask(u64::MAX);
        // Returns once the child has execed or exited.
        let pid = libc::clone(
            child_main,
            stack.top(),
            libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
            (&mut plan as *mut Plan).cast(),
        );
        let clone_error = io::Error::last_os_error();
        set_signal_mask(former_mask);
        if pid == -1 {
            return Err(clone_error).context("making a child process");
        }
        pid
    };
    let mut child = VforkChild { pid, status: None };
    // Written by the child, behind the compiler's back.
    let error = unsafe { std::ptr::read_volatile(&plan.error) };
    if error != 0 {
        let _ = child.wait();
        return Err(io::Error::from_raw_os_error(error))
            .with_context(|| format!("running {}", parts.program.to_string_lossy()));
    }
    Ok(child)
}

/// A program `spawn` started.
#[derive(Debug)]
pub struct VforkChild {
    pid: libc::pid_t,
    /// Its exit status, once it was waited for; its process ID may name
    /// another process from then on.
    status: Option<std::process::ExitStatus>,
}

impl VforkChild {
    fn wait_with(&mut self, flags: libc::c_int) -> io::Result<Option<ExitStatus>> {
        while self.status.is_none() {
            let mut status = 0;
            match unsafe { libc::waitpid(self.pid, &mut status, flags) } {
                0 => return Ok(None),
                -1 => {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
                _ => self.status = Some(std::process::ExitStatus::from_raw(status)),
            }
        }
        Ok(self.status.map(Into::into))
    }
}

impl Child for VforkChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.wait_with(libc::WNOHANG)
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        Ok(self
            .wait_with(0)?
            .expect("a blocking wait ends in a status"))
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.pid as u32)
    }
}

impl ChildKiller for VforkChild {
    fn kill(&mut self) -> io::Result<()> {
        crate::hang_up_then(self, |child| {
            match unsafe { libc::kill(child.pid, libc::SIGKILL) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        })
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(ProcessSignaller {
            pid: self.process_id(),
        })
    }
}
