//! Working with pseudo-terminals

use crate::{Child, CommandBuilder, MasterPty, PtyPair, PtySize, PtySystem, SlavePty};
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::{bail, Error};
use filedescriptor::FileDescriptor;
use libc::{self, winsize};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::{io, mem, ptr};

/// The `cgroup.procs` file of the cgroup that spawned processes join.
static CHILD_CGROUP_PROCS: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();

/// Makes every process spawned afterwards move itself into the cgroup
/// whose `cgroup.procs` file is `procs`, after it forks and before it
/// execs, so that none of its memory is charged to the spawner's cgroup.
pub fn set_child_cgroup(procs: &std::path::Path) {
    if let Ok(procs) = std::ffi::CString::new(procs.as_os_str().as_bytes()) {
        let _ = CHILD_CGROUP_PROCS.set(procs);
    }
}

/// Moves the calling process into the cgroup `set_child_cgroup` names, if
/// any. Meant for a forked child before it execs, so it allocates nothing
/// and only makes system calls. Failing to move is not an error: the
/// process then stays in its parent's cgroup.
pub fn join_child_cgroup() {
    let Some(procs) = CHILD_CGROUP_PROCS.get() else {
        return;
    };
    unsafe {
        let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd >= 0 {
            libc::write(fd, b"0".as_ptr().cast(), 1);
            libc::close(fd);
        }
    }
}

/// Marks every descriptor from `first` on close-on-exec, or returns false on
/// a kernel older than Linux 5.11, which cannot.
#[cfg(target_os = "linux")]
fn close_range_cloexec(first: libc::c_uint) -> bool {
    let marked = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            first,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    marked == 0
}

/// Readies a new child, whose standard descriptors are its pty, to exec its
/// program.
pub(crate) fn prepare_child(controlling_tty: bool, umask: Option<u32>) -> io::Result<()> {
    join_child_cgroup();
    unsafe {
        // Clean up a few things before we exec the program
        // Clear out any potentially problematic signal
        // dispositions that we might have inherited
        for signo in &[
            libc::SIGCHLD,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGALRM,
        ] {
            libc::signal(*signo, libc::SIG_DFL);
        }

        // Establish ourselves as a session leader.
        if libc::setsid() == -1 {
            return Err(io::Error::last_os_error());
        }

        // Clippy wants us to explicitly cast TIOCSCTTY using
        // type::from(), but the size and potentially signedness
        // are system dependent, which is why we're using `as _`.
        // Suppress this lint for this section of code.
        #[allow(clippy::cast_lossless)]
        if controlling_tty {
            // Set the pty as the controlling terminal.
            // Failure to do this means that delivery of
            // SIGWINCH won't happen when we resize the
            // terminal, among other undesirable effects.
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
        }

        close_random_fds();

        if let Some(mask) = umask {
            // Only a `mode_t` was ever stored.
            libc::umask(mask as libc::mode_t);
        }
    }
    Ok(())
}

pub use std::os::unix::io::RawFd;

#[derive(Default)]
pub struct UnixPtySystem {}

fn openpty(size: PtySize) -> anyhow::Result<(UnixMasterPty, UnixSlavePty)> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;

    let mut size = winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    };

    let result = unsafe {
        // BSDish systems may require mut pointers to some args
        #[allow(clippy::unnecessary_mut_passed)]
        libc::openpty(
            &mut master,
            &mut slave,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut size,
        )
    };

    if result != 0 {
        bail!("failed to openpty: {:?}", io::Error::last_os_error());
    }

    let tty_name = tty_name(slave);

    let master = UnixMasterPty {
        fd: PtyFd(unsafe { FileDescriptor::from_raw_fd(master) }),
        took_writer: RefCell::new(false),
        tty_name,
    };
    let slave = UnixSlavePty {
        fd: PtyFd(unsafe { FileDescriptor::from_raw_fd(slave) }),
    };

    // Ensure that these descriptors will get closed when we execute
    // the child process.  This is done after constructing the Pty
    // instances so that we ensure that the Ptys get drop()'d if
    // the cloexec() functions fail (unlikely!).
    cloexec(master.fd.as_raw_fd())?;
    cloexec(slave.fd.as_raw_fd())?;

    Ok((master, slave))
}

impl PtySystem for UnixPtySystem {
    fn openpty(&self, size: PtySize) -> anyhow::Result<PtyPair> {
        let (master, slave) = openpty(size)?;
        Ok(PtyPair {
            master: Box::new(master),
            slave: Box::new(slave),
        })
    }
}

struct PtyFd(pub FileDescriptor);
impl std::ops::Deref for PtyFd {
    type Target = FileDescriptor;
    fn deref(&self) -> &FileDescriptor {
        &self.0
    }
}
impl std::ops::DerefMut for PtyFd {
    fn deref_mut(&mut self) -> &mut FileDescriptor {
        &mut self.0
    }
}

impl Read for PtyFd {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, io::Error> {
        match self.0.read(buf) {
            Err(ref e) if e.raw_os_error() == Some(libc::EIO) => {
                // EIO indicates that the slave pty has been closed.
                // Treat this as EOF so that std::io::Read::read_to_string
                // and similar functions gracefully terminate when they
                // encounter this condition
                Ok(0)
            }
            x => x,
        }
    }
}

fn tty_name(fd: RawFd) -> Option<PathBuf> {
    let mut buf = vec![0 as std::ffi::c_char; 128];

    loop {
        let res = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) };

        if res == libc::ERANGE {
            if buf.len() > 64 * 1024 {
                // on macOS, if the buf is "too big", ttyname_r can
                // return ERANGE, even though that is supposed to
                // indicate buf is "too small".
                return None;
            }
            buf.resize(buf.len() * 2, 0 as std::ffi::c_char);
            continue;
        }

        return if res == 0 {
            let cstr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
            let osstr = OsStr::from_bytes(cstr.to_bytes());
            Some(PathBuf::from(osstr))
        } else {
            None
        };
    }
}

/// Makes every descriptor above stderr close on exec, so the program a
/// child runs inherits only stdin, stdout and stderr. They are closed by the
/// exec itself, not before it: a descriptor the child still needs until
/// then, such as the standard library's pipe that reports a failed exec to
/// the parent, stays open. Called between fork and exec; on Linux it is one
/// system call, with no allocation.
pub fn close_random_fds() {
    #[cfg(target_os = "linux")]
    {
        if close_range_cloexec(3) {
            return;
        }
    }
    // FreeBSD, macOS and presumably other BSDish systems have /dev/fd as
    // a directory listing the current fd numbers for the process; on Linux
    // it is a symlink to /proc/self/fd.
    if let Ok(dir) = std::fs::read_dir("/dev/fd") {
        let mut fds = vec![];
        for entry in dir {
            if let Some(num) = entry
                .ok()
                .map(|e| e.file_name())
                .and_then(|s| s.into_string().ok())
                .and_then(|n| n.parse::<libc::c_int>().ok())
            {
                if num > 2 {
                    fds.push(num);
                }
            }
        }
        for fd in fds {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags != -1 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
        }
    }
}

impl PtyFd {
    fn resize(&self, size: PtySize) -> Result<(), Error> {
        let ws_size = winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: size.pixel_width,
            ws_ypixel: size.pixel_height,
        };

        if unsafe {
            libc::ioctl(
                self.0.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                &ws_size as *const _,
            )
        } != 0
        {
            bail!(
                "failed to ioctl(TIOCSWINSZ): {:?}",
                io::Error::last_os_error()
            );
        }

        Ok(())
    }

    fn get_size(&self) -> Result<PtySize, Error> {
        let mut size: winsize = unsafe { mem::zeroed() };
        if unsafe {
            libc::ioctl(
                self.0.as_raw_fd(),
                libc::TIOCGWINSZ as _,
                &mut size as *mut _,
            )
        } != 0
        {
            bail!(
                "failed to ioctl(TIOCGWINSZ): {:?}",
                io::Error::last_os_error()
            );
        }
        Ok(PtySize {
            rows: size.ws_row,
            cols: size.ws_col,
            pixel_width: size.ws_xpixel,
            pixel_height: size.ws_ypixel,
        })
    }

    fn spawn_command(
        &self,
        builder: CommandBuilder,
    ) -> anyhow::Result<Box<dyn Child + Send + Sync>> {
        // An older kernel's descriptors are closed by allocating code, which
        // a child in this process's memory must not run.
        #[cfg(target_os = "linux")]
        if close_range_cloexec(libc::c_uint::MAX) {
            let parts = builder.exec_parts()?;
            // Above the standard descriptors, which it is copied onto.
            let tty = unsafe { libc::fcntl(self.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
            if tty == -1 {
                return Err(io::Error::last_os_error()).context("duplicating the pty");
            }
            let tty = unsafe { std::os::fd::OwnedFd::from_raw_fd(tty) };
            return Ok(Box::new(crate::vfork::spawn(
                &parts,
                tty.as_raw_fd(),
                builder.get_controlling_tty(),
                builder.umask,
            )?));
        }

        let umask = builder.umask;
        let mut cmd = builder.as_command()?;
        let controlling_tty = builder.get_controlling_tty();

        unsafe {
            cmd.stdin(self.as_stdio()?)
                .stdout(self.as_stdio()?)
                .stderr(self.as_stdio()?)
                .pre_exec(move || {
                    let empty_set: libc::sigset_t = std::mem::zeroed();
                    libc::sigprocmask(libc::SIG_SETMASK, &empty_set, std::ptr::null_mut());
                    prepare_child(controlling_tty, umask)
                })
        };

        let mut child = cmd.spawn()?;

        // Ensure that we close out the slave fds that Child retains;
        // they are not what we need (we need the master side to reference
        // them) and won't work in the usual way anyway.
        // In practice these are None, but it seems best to be move them
        // out in case the behavior of Command changes in the future.
        child.stdin.take();
        child.stdout.take();
        child.stderr.take();

        Ok(Box::new(child))
    }
}

/// Represents the master end of a pty.
/// The file descriptor will be closed when the Pty is dropped.
struct UnixMasterPty {
    fd: PtyFd,
    took_writer: RefCell<bool>,
    tty_name: Option<PathBuf>,
}

/// Represents the slave end of a pty.
/// The file descriptor will be closed when the Pty is dropped.
struct UnixSlavePty {
    fd: PtyFd,
}

/// Helper function to set the close-on-exec flag for a raw descriptor
fn cloexec(fd: RawFd) -> Result<(), Error> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        bail!(
            "fcntl to read flags failed: {:?}",
            io::Error::last_os_error()
        );
    }
    let result = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if result == -1 {
        bail!(
            "fcntl to set CLOEXEC failed: {:?}",
            io::Error::last_os_error()
        );
    }
    Ok(())
}

impl SlavePty for UnixSlavePty {
    fn spawn_command(
        &self,
        builder: CommandBuilder,
    ) -> Result<Box<dyn Child + Send + Sync>, Error> {
        Ok(self.fd.spawn_command(builder)?)
    }
}

impl MasterPty for UnixMasterPty {
    fn resize(&self, size: PtySize) -> Result<(), Error> {
        self.fd.resize(size)
    }

    fn get_size(&self) -> Result<PtySize, Error> {
        self.fd.get_size()
    }

    fn try_clone_reader(&self) -> Result<Box<dyn Read + Send>, Error> {
        let fd = PtyFd(self.fd.try_clone()?);
        Ok(Box::new(fd))
    }

    fn take_writer(&self) -> Result<Box<dyn Write + Send>, Error> {
        if *self.took_writer.borrow() {
            anyhow::bail!("cannot take writer more than once");
        }
        *self.took_writer.borrow_mut() = true;
        let fd = PtyFd(self.fd.try_clone()?);
        Ok(Box::new(UnixMasterWriter { fd }))
    }

    fn as_raw_fd(&self) -> Option<RawFd> {
        Some(self.fd.0.as_raw_fd())
    }

    fn tty_name(&self) -> Option<PathBuf> {
        self.tty_name.clone()
    }

    fn process_group_leader(&self) -> Option<libc::pid_t> {
        match unsafe { libc::tcgetpgrp(self.fd.0.as_raw_fd()) } {
            pid if pid > 0 => Some(pid),
            _ => None,
        }
    }

    fn get_termios(&self) -> Option<nix::sys::termios::Termios> {
        nix::sys::termios::tcgetattr(self.fd.0.as_fd()).ok()
    }
}

/// Represents the master end of a pty.
/// EOT will be sent, and then the file descriptor will be closed when
/// the Pty is dropped.
struct UnixMasterWriter {
    fd: PtyFd,
}

impl Drop for UnixMasterWriter {
    fn drop(&mut self) {
        let mut t: libc::termios = unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
        if unsafe { libc::tcgetattr(self.fd.0.as_raw_fd(), &mut t) } == 0 {
            // EOF is only interpreted after a newline, so if it is set,
            // we send a newline followed by EOF.
            let eot = t.c_cc[libc::VEOF];
            if eot != 0 {
                let _ = self.fd.0.write_all(&[b'\n', eot]);
            }
        }
    }
}

impl Write for UnixMasterWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize, io::Error> {
        self.fd.write(buf)
    }
    fn flush(&mut self) -> Result<(), io::Error> {
        self.fd.flush()
    }
}

#[cfg(test)]
mod test {
    use crate::{native_pty_system, CommandBuilder, PtySize};

    #[test]
    fn spawning_a_program_that_cannot_run_fails() {
        use std::os::unix::fs::PermissionsExt;
        // A script whose interpreter does not exist, so exec itself fails;
        // glibc would retry a file in no known format as a shell script.
        let program =
            std::env::temp_dir().join(format!("wakterm-pty-not-a-program-{}", std::process::id()));
        std::fs::write(&program, "#!/nonexistent/wakterm-test-interpreter\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let spawned = pair.slave.spawn_command(CommandBuilder::new(&program));
        std::fs::remove_file(&program).unwrap();
        assert!(
            spawned.is_err(),
            "spawning a program exec cannot run succeeded"
        );
    }

    /// Runs `script` in `sh`, in a folder that exists: a build sandbox can
    /// have no home folder, where a command starts by default.
    fn sh(script: &str) -> CommandBuilder {
        let mut command = CommandBuilder::new("sh");
        command.args(["-c", script]);
        command.cwd("/");
        command
    }

    /// What `script` prints when `sh` runs it in a pty, as `setup` has it.
    fn output_of(script: &str, setup: impl FnOnce(&mut CommandBuilder)) -> String {
        let mut command = sh(script);
        setup(&mut command);
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let mut output = vec![];
        // Reading a pty whose last program exited fails on Linux.
        let _ = std::io::Read::read_to_end(&mut reader, &mut output);
        assert!(child.wait().unwrap().success());
        String::from_utf8(output).unwrap().replace('\r', "")
    }

    #[test]
    fn a_program_starts_with_its_folder_environment_umask_and_terminal() {
        let output = output_of(
            "pwd; echo \"$MARK\"; umask; echo hi > /dev/tty; test -t 0 && test -t 2 && echo tty",
            |command| {
                command.cwd("/dev");
                command.env("MARK", "a b=c");
                command.umask(Some(0o027));
            },
        );
        assert_eq!(output, "/dev\na b=c\n0027\nhi\ntty\n");
    }

    #[test]
    fn a_script_without_an_interpreter_line_runs_in_sh() {
        use std::os::unix::fs::PermissionsExt;
        let script =
            std::env::temp_dir().join(format!("wakterm-pty-plain-script-{}", std::process::id()));
        std::fs::write(&script, "echo \"plain $1\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = output_of("exec \"$0\" one", |command| {
            *command.get_argv_mut() = vec![script.clone().into(), "one".into()];
        });
        std::fs::remove_file(&script).unwrap();
        assert_eq!(output, "plain one\n");
    }

    #[test]
    fn a_program_that_ignores_hangup_is_killed() {
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let command = sh("trap '' HUP; echo ready; while :; do sleep 1; done");
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        std::io::Read::read_exact(&mut reader, &mut [0; 5]).unwrap();
        // macOS does not finish ending a program while its terminal holds
        // output nobody has read.
        std::thread::spawn(move || std::io::copy(&mut reader, &mut std::io::sink()));
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        // Its process ID can belong to another process by now.
        child.kill().unwrap();
    }

    #[test]
    fn programs_start_from_many_threads_while_signals_arrive() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        static HANDLED: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn handler(_: libc::c_int) {
            HANDLED.fetch_add(1, Ordering::Relaxed);
        }
        unsafe {
            libc::signal(
                libc::SIGUSR1,
                handler as extern "C" fn(_) as libc::sighandler_t,
            )
        };
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    unsafe { libc::kill(libc::getpid(), libc::SIGUSR1) };
                    std::thread::sleep(std::time::Duration::from_micros(50));
                }
            });
            let starters = (0..8)
                .map(|thread| {
                    scope.spawn(move || {
                        for n in 0..25 {
                            let mark = format!("{thread}-{n}");
                            let output =
                                output_of("echo $MARK", |command| command.env("MARK", &mark));
                            assert_eq!(output, format!("{mark}\n"));
                        }
                    })
                })
                .collect::<Vec<_>>();
            let failed = starters.into_iter().any(|starter| starter.join().is_err());
            done.store(true, Ordering::Relaxed);
            assert!(!failed);
        });
        unsafe { libc::signal(libc::SIGUSR1, libc::SIG_DFL) };
        assert!(HANDLED.load(Ordering::Relaxed) > 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_starts_with_default_signals_and_no_other_descriptors() {
        extern "C" fn handler(_: libc::c_int) {}
        // Open in every child, unless it is closed for it.
        let leak = unsafe { libc::dup(0) };
        unsafe {
            libc::signal(
                libc::SIGUSR2,
                handler as extern "C" fn(_) as libc::sighandler_t,
            )
        };
        let output = output_of(
            "cat /proc/self/status | grep -E 'Sig(Blk|Ign|Cgt)'; ls /proc/self/fd | tr '\\n' ' '",
            |_| {},
        );
        unsafe {
            libc::signal(libc::SIGUSR2, libc::SIG_DFL);
            libc::close(leak);
        }
        let zeros = "0000000000000000";
        // A signal this process was started with ignored stays ignored, as
        // some build containers leave signal 32, except for the ones a
        // program gets with their default action.
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let ignored = status
            .lines()
            .find_map(|line| line.strip_prefix("SigIgn:\t"))
            .unwrap();
        let reset = [
            libc::SIGCHLD,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGALRM,
            libc::SIGPIPE,
        ]
        .iter()
        .fold(0u64, |mask, signo| mask | 1 << (signo - 1));
        let ignored = u64::from_str_radix(ignored, 16).unwrap() & !reset;
        // `ls` itself has the folder it lists open as its fourth.
        assert_eq!(
            output,
            format!("SigBlk:\t{zeros}\nSigIgn:\t{ignored:016x}\nSigCgt:\t{zeros}\n0 1 2 3 ")
        );
    }
}
