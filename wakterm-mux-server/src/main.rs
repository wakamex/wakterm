use clap::*;
use config::configuration;
use mux::activity::Activity;
use mux::domain::{Domain, LocalDomain};
use mux::Mux;
use portable_pty::cmdbuilder::CommandBuilder;
#[cfg(unix)]
use signal_hook::iterator::Signals;
use std::ffi::OsString;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;
use wakterm_gui_subcommands::*;
use wakterm_mux_server_impl::update_mux_domains_for_server;

#[cfg(all(feature = "jemalloc", not(windows)))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// jemalloc's heap: bytes the program holds, bytes in active pages, bytes
/// in resident pages, and bytes of address space kept mapped for reuse but
/// returned to the system.
#[cfg(all(feature = "jemalloc", not(windows)))]
fn jemalloc_report() -> Option<String> {
    use tikv_jemalloc_ctl::{epoch, stats};
    epoch::advance().ok()?;
    let size = mux::memory_report::format_bytes;
    Some(format!(
        "jemalloc {} allocated, {} active, {} resident, {} retained, background threads {}",
        size(stats::allocated::read().ok()?),
        size(stats::active::read().ok()?),
        size(stats::resident::read().ok()?),
        size(stats::retained::read().ok()?),
        if tikv_jemalloc_ctl::background_thread::read().ok()? {
            "on"
        } else {
            "off"
        }
    ))
}

mod daemonize;
mod session_lock;

lazy_static::lazy_static! {
    static ref SHUTDOWN_FLAG: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
}

#[derive(Debug, Parser)]
#[command(
    about = "wakterm\nhttp://github.com/wakamex/wakterm",
    version = config::wakterm_version(),
    trailing_var_arg = true,
)]
struct Opt {
    /// Skip loading wakterm.lua
    #[arg(long, short = 'n')]
    skip_config: bool,

    /// Specify the configuration file to use, overrides the normal
    /// configuration file resolution
    #[arg(
        long,
        value_parser,
        conflicts_with = "skip_config",
        value_hint=ValueHint::FilePath,
    )]
    config_file: Option<OsString>,

    /// Override specific configuration values
    #[arg(
        long = "config",
        name = "name=value",
        value_parser=clap::builder::ValueParser::new(name_equals_value),
        number_of_values = 1)]
    config_override: Vec<(String, String)>,

    /// Detach from the foreground and become a background process
    #[arg(long = "daemonize")]
    daemonize: bool,

    /// Specify the current working directory for the initially
    /// spawned program
    #[arg(long = "cwd", value_parser, value_hint=ValueHint::DirPath)]
    cwd: Option<OsString>,

    #[cfg(unix)]
    #[arg(long, hide = true)]
    pid_file_fd: Option<i32>,

    /// Instead of executing your shell, run PROG.
    /// For example: `wakterm start -- bash -l` will spawn bash
    /// as if it were a login shell.
    #[arg(value_parser, value_hint=ValueHint::CommandWithArguments, num_args=1..)]
    prog: Vec<OsString>,
}

fn main() {
    if let Err(err) = run() {
        wakterm_blob_leases::clear_storage();
        log::error!("{:#}", err);
        std::process::exit(1);
    }
    wakterm_blob_leases::clear_storage();
}

/// When this server process started, for timing its startup.
static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn since_start() -> std::time::Duration {
    STARTED.get_or_init(std::time::Instant::now).elapsed()
}

/// Logs what the main thread is doing while a probe has waited `waited`
/// for it: how many tasks it ran since the probe was queued, when it had
/// run `ticks_then`, how many wait, and its kernel state, CPU time, page
/// faults, context switches and the kernel function it waits in. A thread
/// that ran nothing with tasks waiting and sleeps in its executor lost a
/// wakeup; one that ran nothing and waits on a lock or I/O, or burns CPU,
/// is in one long call; one that ran many is working through a queue.
fn log_main_thread_state(waited: std::time::Duration, ticks_then: u64) {
    let pid = std::process::id();
    let stat = std::fs::read_to_string(format!("/proc/self/task/{pid}/stat")).unwrap_or_default();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest.split_whitespace().collect())
        .unwrap_or_default();
    let field = |index: usize| fields.get(index).copied().unwrap_or("?");
    let status =
        std::fs::read_to_string(format!("/proc/self/task/{pid}/status")).unwrap_or_default();
    let switches = |key: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
            .unwrap_or("?")
            .to_string()
    };
    let wchan = std::fs::read_to_string(format!("/proc/self/task/{pid}/wchan")).unwrap_or_default();
    log::warn!(
        "the main thread has not run a probe for {} ms: it ran {} tasks since, {} wait; state {}, \
         {} user and {} system ticks, {} major faults, {} waits and {} preemptions so far, \
         waiting in {}",
        waited.as_millis(),
        promise::spawn::main_thread_ticks().saturating_sub(ticks_then),
        promise::spawn::main_thread_queue_len()
            .map_or_else(|| "?".to_string(), |len| len.to_string()),
        field(0),
        field(11),
        field(12),
        field(9),
        switches("voluntary_ctxt_switches:"),
        switches("nonvoluntary_ctxt_switches:"),
        if wchan.trim().is_empty() || wchan.trim() == "0" {
            "no kernel function"
        } else {
            wchan.trim()
        },
    );
}

fn run() -> anyhow::Result<()> {
    STARTED.get_or_init(std::time::Instant::now);
    env_bootstrap::bootstrap();

    //stats::Stats::init()?;
    config::designate_this_as_the_main_thread();
    let _saver = umask::UmaskSaver::new();

    let opts = Opt::parse();

    #[cfg(unix)]
    {
        // Ensure that we set CLOEXEC on the inherited lock file
        // before we have an opportunity to spawn any child processes.
        if let Some(fd) = opts.pid_file_fd {
            daemonize::set_cloexec(fd, true);
        }
    }

    config::common_init(
        opts.config_file.as_ref(),
        &opts.config_override,
        opts.skip_config,
    )?;

    let config = config::configuration();

    config.update_ulimit()?;
    if let Some(value) = &config.default_ssh_auth_sock {
        std::env::set_var("SSH_AUTH_SOCK", value);
    }

    #[cfg(unix)]
    let mut pid_file = None;

    #[cfg(unix)]
    {
        if opts.daemonize {
            pid_file = daemonize::daemonize(&config)?;
            // When we reach this line, we are in a forked child process,
            // and the fork will have broken the async-io/reactor state
            // of the smol runtime.
            // To resolve this, we will re-exec ourselves in the block
            // below that was originally Windows-specific
        }
    }

    if opts.daemonize {
        // On Windows we can't literally daemonize, but we can spawn another copy
        // of ourselves in the background!
        // On Unix, forking breaks the global state maintained by `smol`,
        // so we need to re-exec ourselves to start things back up properly.
        let mut cmd = Command::new(std::env::current_exe().unwrap());

        #[cfg(unix)]
        {
            // Inform the new version of ourselves that we already
            // locked the pidfile so that it can prevent it from
            // being propagated to its children when they spawn
            if let Some(fd) = pid_file {
                cmd.arg("--pid-file-fd");
                cmd.arg(&fd.to_string());
            }
        }
        if opts.skip_config {
            cmd.arg("-n");
        }
        if let Some(f) = &opts.config_file {
            cmd.arg("--config-file");
            cmd.arg(f);
        }
        for (name, value) in &opts.config_override {
            cmd.arg("--config");
            cmd.arg(&format!("{name}={value}"));
        }
        if let Some(cwd) = opts.cwd {
            cmd.arg("--cwd");
            cmd.arg(cwd);
        }
        if !opts.prog.is_empty() {
            cmd.arg("--");
            for a in &opts.prog {
                cmd.arg(a);
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.stdout(config.daemon_options.open_stdout()?);
            cmd.stderr(config.daemon_options.open_stderr()?);

            cmd.creation_flags(winapi::um::winbase::DETACHED_PROCESS);
            let child = cmd.spawn();
            drop(child);
            return Ok(());
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            if let Some(mask) = umask::UmaskSaver::saved_umask() {
                unsafe {
                    cmd.pre_exec(move || {
                        libc::umask(mask);
                        Ok(())
                    });
                }
            }

            return Err(anyhow::anyhow!("failed to re-exec: {:?}", cmd.exec()));
        }
    }

    // Remove some environment variables that aren't super helpful or
    // that are potentially misleading when we're starting up the
    // server.
    // We may potentially want to look into starting/registering
    // a session of some kind here as well in the future.
    for name in &[
        "OLDPWD",
        "PWD",
        "SHLVL",
        "WAKTERM_PANE",
        "WAKTERM_UNIX_SOCKET",
        "_",
    ] {
        std::env::remove_var(name);
    }
    for name in &config::configuration().mux_env_remove {
        std::env::remove_var(name);
    }

    // Held until the server exits; a second server on the same saved
    // session would resume every agent in it a second time.
    let _session_lock = session_lock::acquire()?;

    wakterm_blob_leases::register_storage(Arc::new(
        wakterm_blob_leases::simple_tempdir::SimpleTempDir::new_in(&*config::CACHE_DIR)?,
    ))?;

    let need_builder = !opts.prog.is_empty() || opts.cwd.is_some();

    let cmd = if need_builder {
        let mut builder = if opts.prog.is_empty() {
            CommandBuilder::new_default_prog()
        } else {
            CommandBuilder::from_argv(opts.prog)
        };
        if let Some(cwd) = opts.cwd {
            builder.cwd(cwd);
        }
        Some(builder)
    } else {
        None
    };

    let domain: Arc<dyn Domain> = Arc::new(LocalDomain::new("local")?);
    let mux = Arc::new(mux::Mux::new(Some(domain.clone())));
    if let Err(err) = mux.start_agent_event_runtime_epoch() {
        log::error!("durable Agent API event stream is unavailable: {err:#}");
    }
    Mux::set_mux(&mux);

    let executor = promise::spawn::SimpleExecutor::new();

    spawn_listener().map_err(|e| {
        log::error!("problem spawning listeners: {:?}", e);
        e
    })?;
    log::info!(
        "startup: accepting clients {} ms after the server started",
        since_start().as_millis()
    );

    // Set up signal handler to save session before exit
    #[cfg(unix)]
    {
        let mut signals =
            Signals::new([signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT])?;
        thread::spawn(move || {
            if signals.forever().next().is_some() {
                mux::session_persistence::begin_shutdown();
                SHUTDOWN_FLAG.store(true, std::sync::atomic::Ordering::Relaxed);
                promise::spawn::spawn_into_main_thread(async {}).detach();
            }
        });
    }

    // Periodic memory diagnostics. Session persistence has its own coalescing
    // worker, started only after initial restoration is complete.
    #[cfg(all(feature = "jemalloc", not(windows)))]
    {
        // jemalloc otherwise returns an arena's unused pages only when that
        // arena allocates again, so the arenas of threads that went idle
        // after a burst, such as restoring every agent at startup, keep
        // theirs: after a restart with 109 agents the server held 1.9 GB of
        // pages for 330 MB of live heap. Background threads purge every
        // arena on a timer.
        if let Err(err) = tikv_jemalloc_ctl::background_thread::write(true) {
            log::warn!("could not start jemalloc's background threads: {err}");
        }
        mux::memory_report::set_heap_reporter(jemalloc_report);
    }
    thread::spawn(|| loop {
        thread::sleep(std::time::Duration::from_secs(60));
        if SHUTDOWN_FLAG.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        mux::memory_report::log_memory_report();
    });

    // Logs when the main thread runs a task late, which delays every
    // request that needs it.
    // The first task it runs on time after the server started marks when
    // clients stop waiting for it. One probe waits at a time; while it waits
    // too long, the main thread's state is logged as it is then.
    static KEPT_UP: AtomicBool = AtomicBool::new(false);
    static PROBE_QUEUED: std::sync::Mutex<Option<(std::time::Instant, u64)>> =
        std::sync::Mutex::new(None);
    thread::spawn(|| loop {
        let slept = std::time::Instant::now();
        thread::sleep(std::time::Duration::from_secs(1));
        if SHUTDOWN_FLAG.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        // This thread does nothing else, so waking late means the whole
        // process, or the host, was held up rather than the main thread.
        let overslept = slept
            .elapsed()
            .saturating_sub(std::time::Duration::from_secs(1));
        if overslept >= std::time::Duration::from_millis(250) {
            log::warn!(
                "the watchdog thread woke {} ms late: the whole server process was held up",
                overslept.as_millis()
            );
        }
        let waiting = *PROBE_QUEUED.lock().unwrap();
        if let Some((queued, ticks)) = waiting {
            if queued.elapsed() >= std::time::Duration::from_millis(500) {
                log_main_thread_state(queued.elapsed(), ticks);
            }
            continue;
        }
        let queued = std::time::Instant::now();
        *PROBE_QUEUED.lock().unwrap() = Some((queued, promise::spawn::main_thread_ticks()));
        promise::spawn::spawn_into_main_thread(async move {
            *PROBE_QUEUED.lock().unwrap() = None;
            let late = queued.elapsed();
            if late >= std::time::Duration::from_millis(250) {
                log::warn!("the main thread ran a task {} ms late", late.as_millis());
            } else if !KEPT_UP.swap(true, std::sync::atomic::Ordering::Relaxed) {
                log::info!(
                    "startup: the main thread keeps up with requests {:.1} s after the \
                     server started",
                    since_start().as_secs_f64()
                );
            }
        })
        .detach();
    });

    // Before any pane starts, so that each one joins the panes' cgroup.
    if let Err(err) = mux::memory_protection::protect_server() {
        log::warn!("the mux server's memory stays swappable: {err:#}");
    }
    // Before any Claude is restored, so that each one records its turns'
    // hook events.
    match std::env::current_exe()
        .and_then(|exe| mux::claude_hooks::install(&exe).map_err(std::io::Error::other))
    {
        Ok(path) => {
            log::info!(
                "Claude agents record their hook events with {}",
                path.display()
            );
            // Reads Claude agents' turns from their records and journal,
            // beside the current reader, logging what it finds.
            mux::harness::claude::shadow::start();
        }
        Err(err) => log::warn!("Claude agents start without the hook journal: {err:#}"),
    }

    let activity = Activity::new();

    promise::spawn::spawn(async move {
        if let Err(err) = async_run(cmd).await {
            terminate_with_error(err);
        }
        drop(activity);
    })
    .detach();

    loop {
        if SHUTDOWN_FLAG.load(std::sync::atomic::Ordering::Relaxed) {
            log::info!("Shutdown signal received, saving session...");
            if let Err(err) = mux::session_persistence::save_session() {
                log::error!("Failed to save session on shutdown: {:#}", err);
            }
            break;
        }
        executor.tick()?;
    }
    Ok(())
}

async fn trigger_mux_startup(lua: Option<Rc<mlua::Lua>>) -> anyhow::Result<()> {
    if let Some(lua) = lua {
        let args = lua.pack_multi(())?;
        config::lua::emit_event(&lua, ("mux-startup".to_string(), args)).await?;
    }
    Ok(())
}

async fn async_run(cmd: Option<CommandBuilder>) -> anyhow::Result<()> {
    let mux = Mux::get();
    let config = config::configuration();

    update_mux_domains_for_server(&config)?;
    wakterm_mux_server_impl::agent_reminders::start();
    wakterm_mux_server_impl::agent_limits::start();
    wakterm_mux_server_impl::agent_freezing::start();
    let _config_subscription = config::subscribe_to_config_reload(move || {
        promise::spawn::spawn_into_main_thread(async move {
            if let Err(err) = update_mux_domains_for_server(&config::configuration()) {
                log::error!("Error updating mux domains: {:#}", err);
            }
        })
        .detach();
        true
    });

    let domain = mux.default_domain();

    {
        if let Err(err) = config::with_lua_config_on_main_thread(trigger_mux_startup).await {
            log::error!("while processing mux-startup event: {:#}", err);
        }
    }

    let have_panes_in_domain = mux
        .iter_panes()
        .iter()
        .any(|p| p.domain_id() == domain.domain_id());

    if !have_panes_in_domain {
        // Try to restore a saved session first
        log::info!(
            "startup: restoring the saved session {} ms after the server started",
            since_start().as_millis()
        );
        let restored = match mux::session_persistence::restore_session(&domain).await {
            Ok(n) => n,
            Err(err) => {
                log::warn!("Failed to restore session: {:#}", err);
                0
            }
        };

        let restored_agents = mux::session_persistence::take_restored_agents();
        if mux::session_persistence::take_resume_request(config.resume_interrupted_agent_turns) {
            wakterm_mux_server_impl::agent_resume::start(restored_agents);
        }

        if restored == 0 {
            // No saved session or restore failed — create a fresh tab
            let workspace = None;
            let position = None;
            let window_id = mux.new_empty_window(workspace, position);
            domain.attach(Some(*window_id)).await?;

            let _tab = mux
                .default_domain()
                .spawn(config.initial_size(0, None), cmd, None, *window_id)
                .await?;
        }
    }
    mux::session_persistence::start_auto_save();
    Ok(())
}

fn terminate_with_error(err: anyhow::Error) -> ! {
    log::error!("{:#}; terminating", err);
    std::process::exit(1);
}

mod ossl;

pub fn spawn_listener() -> anyhow::Result<()> {
    let config = configuration();
    for unix_dom in &config.unix_domains {
        std::env::set_var("WAKTERM_UNIX_SOCKET", unix_dom.socket_path());
        let mut listener = wakterm_mux_server_impl::local::LocalListener::with_domain(unix_dom)?;
        thread::spawn(move || {
            listener.run();
        });
    }

    for tls_server in &config.tls_servers {
        ossl::spawn_tls_listener(tls_server)?;
    }

    Ok(())
}
