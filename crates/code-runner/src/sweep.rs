//! The worker processes, and those they leave behind.
//!
//! Killing a worker does not kill what it started: a child that called `setsid()` would survive
//! the session. Monty starts no process, so only a script that escaped the interpreter does this.
//! The runner is therefore a *child subreaper*: a process whose parent died becomes its child. Any
//! child that is not a worker is a leftover, killed and reaped at the end of every session, and when
//! a worker cannot be launched.
//!
//! - [`Workers::spawn`] launches and registers under one lock, which a sweep takes to decide: a
//!   worker is never seen before it is registered. It is removed only once tokio has reaped it.
//! - A leftover is killed and reaped by its pid, never with a blanket `waitpid(-1)`, which would
//!   steal the exit status of a worker. Nobody else reaps it, so its pid cannot be reused meanwhile.
//! - The children of a leftover become ours when it dies: passes go on until one finds nothing.
//!
//! This is defence in depth, not a guarantee. A process that escaped has the uid of the runner: it
//! can attack the runner itself, or fork faster than the passes. The container is the boundary.
//!
//! A sweep would also kill unrelated children of the process that hosts the library. So it is off
//! by default, and only the binary enables it. It exists on Linux only.

use std::{
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    process::{Child, Command},
    time::{sleep, timeout},
};

/// Longest sweep. What is left then waits for another one: the end of another session, or a launch
/// that fails.
const SWEEP_TIMEOUT: Duration = Duration::from_secs(2);

/// Between two passes, time for the killed processes to die.
const PASS_INTERVAL: Duration = Duration::from_millis(5);

/// Makes this process the parent of the orphans among its descendants. Returns whether a sweep is
/// possible, for [`crate::Config::sweep`].
pub fn become_subreaper() -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{getpid, set_child_subreaper};
        // Any pid enables the attribute, for the calling process.
        set_child_subreaper(Some(getpid()))?;
        linux::children()?;
    }
    Ok(cfg!(target_os = "linux"))
}

/// The live workers of a runner.
pub(crate) struct Workers {
    /// Not a set: a pid freed by tokio can go to a new worker before [`Self::reaped`] is called
    /// for the old one. It is then there twice, and the new worker stays protected.
    pids: Mutex<Vec<u32>>,
    sweep: bool,
    /// Whether [`Self::sweep_in_background`] is at work.
    in_background: AtomicBool,
}

impl Workers {
    pub(crate) fn new(sweep: bool) -> Self {
        Self {
            pids: Mutex::default(),
            sweep,
            in_background: AtomicBool::new(false),
        }
    }

    /// Launches a worker and protects it from the sweeps, until [`Self::reaped`].
    pub(crate) fn spawn(&self, command: &mut Command) -> io::Result<(Child, u32)> {
        let mut pids = self.lock();
        let child = command.spawn()?;
        let pid = child.id().ok_or_else(|| io::Error::other("no pid"))?;
        pids.push(pid);
        Ok((child, pid))
    }

    /// To call once a worker has been waited for, and not before.
    pub(crate) fn reaped(&self, pid: u32) {
        let mut pids = self.lock();
        if let Some(index) = pids.iter().position(|live| *live == pid) {
            pids.swap_remove(index);
        }
    }

    /// Starts a [`Self::sweep`] without waiting for it, unless one started here is in progress.
    pub(crate) fn sweep_in_background(self: &Arc<Self>) {
        if !self.in_background.swap(true, Ordering::SeqCst) {
            let workers = self.clone();
            tokio::spawn(async move {
                workers.sweep().await;
                workers.in_background.store(false, Ordering::SeqCst);
            });
        }
    }

    /// Kills and reaps every child of this process that is not a live worker, within
    /// [`SWEEP_TIMEOUT`].
    pub(crate) async fn sweep(&self) {
        if !self.sweep {
            return;
        }
        let passes = async {
            let mut found = false;
            loop {
                // Not in `spawn_blocking`: it needs a new thread, which cannot be created when the
                // leftovers have used up the pids. `/proc` is in memory: this is short.
                if !self.pass()? {
                    return io::Result::Ok(found);
                }
                found = true;
                sleep(PASS_INTERVAL).await;
            }
        };
        match timeout(SWEEP_TIMEOUT, passes).await {
            Ok(Ok(false)) => {}
            Ok(Ok(true)) => tracing::warn!("killed processes left behind by a worker"),
            Ok(Err(error)) => tracing::error!(%error, "cannot look for leftover processes"),
            Err(_) => tracing::error!("processes left behind by a worker are still there"),
        }
    }

    /// Kills the leftovers and reaps those already dead. Returns whether there was any.
    #[cfg(target_os = "linux")]
    fn pass(&self) -> io::Result<bool> {
        let mut found = false;
        // Listed without the lock, so as not to delay the launches...
        for pid in linux::children()? {
            let pids = self.lock();
            // ...so checked again with it: this child may have been a worker, reaped since, whose
            // pid now belongs to any process.
            if !pids.contains(&pid) && linux::is_child(pid) {
                found = true;
                linux::kill_and_reap(pid);
            }
        }
        Ok(found)
    }

    #[cfg(not(target_os = "linux"))]
    fn pass(&self) -> io::Result<bool> {
        Ok(false)
    }

    /// The list is valid whatever a panicking thread did.
    fn lock(&self) -> MutexGuard<'_, Vec<u32>> {
        self.pids.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{fs, io};

    use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};

    /// The children of this process, zombies included. Not read from `/proc/self/task/*/children`,
    /// which can miss one when another is reaped meanwhile, and which some kernels lack.
    pub(super) fn children() -> io::Result<Vec<u32>> {
        let mut children = Vec::new();
        for entry in fs::read_dir("/proc")? {
            let pid = entry?.file_name().to_str().and_then(|pid| pid.parse().ok());
            children.extend(pid.filter(|pid| is_child(*pid)));
        }
        Ok(children)
    }

    pub(super) fn is_child(pid: u32) -> bool {
        // Not UTF-8 if the process chose such a name.
        let stat = fs::read(format!("/proc/{pid}/stat")).unwrap_or_default();
        parent(&stat) == Some(std::process::id())
    }

    /// Parent in `pid (name) state ppid …`. The name can contain anything, parentheses included.
    pub(super) fn parent(stat: &[u8]) -> Option<u32> {
        let name_end = stat.iter().rposition(|byte| *byte == b')')?;
        let fields = str::from_utf8(&stat[name_end + 1..]).ok()?;
        fields.split_whitespace().nth(1)?.parse().ok()
    }

    /// For a child that only the sweeps reap. Neither call blocks; a failure is seen by the next
    /// pass, which finds the process again.
    pub(super) fn kill_and_reap(pid: u32) {
        if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
            let _ = kill_process(pid, Signal::KILL);
            let _ = waitpid(Some(pid), WaitOptions::NOHANG);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_pid_stays_protected() {
        let workers = Workers::new(false);
        // Reaped by tokio, but not removed yet when a new worker gets the same pid.
        workers.lock().extend([7, 7]);
        workers.reaped(7);
        assert_eq!(*workers.lock(), [7]);
        workers.reaped(7);
        assert!(workers.lock().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parent_whatever_the_name() {
        assert_eq!(linux::parent(b"12 (monty) S 34 12 12"), Some(34));
        assert_eq!(linux::parent(b"12 (a) R 1 (\xff) S 34 12"), Some(34));
        assert_eq!(linux::parent(b""), None);
    }
}
