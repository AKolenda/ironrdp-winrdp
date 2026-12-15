//! Serialize playback device work without waiting on a sound server on the RDP thread.
//! A newly selected format supersedes any pending open.
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

#[derive(Default)]
enum Command {
    #[default]
    Idle,
    Run(Box<dyn FnOnce() + Send>),
    Exit,
}

pub(super) struct DeviceWorker {
    pending: Arc<Mutex<Command>>,
    thread: JoinHandle<()>,
}

impl core::fmt::Debug for DeviceWorker {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DeviceWorker").finish_non_exhaustive()
    }
}

impl DeviceWorker {
    pub(super) fn spawn(probe: impl FnOnce() + Send + 'static) -> std::io::Result<Self> {
        let pending = Arc::new(Mutex::new(Command::Idle));
        let next = Arc::clone(&pending);
        let thread = thread::Builder::new()
            .name("rdpsnd-playback".to_owned())
            .spawn(move || {
                probe();
                loop {
                    // Release the lock before calling into a driver, including on teardown.
                    let command = core::mem::take(&mut *next.lock().unwrap_or_else(PoisonError::into_inner));
                    match command {
                        Command::Idle => thread::park(),
                        Command::Run(run) => run(),
                        Command::Exit => break,
                    }
                }
            })?;
        Ok(Self { pending, thread })
    }

    pub(super) fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub(super) fn wake(&self) {
        self.thread.thread().unpark();
    }

    pub(super) fn start(&self, run: impl FnOnce() + Send + 'static) {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Command::Run(Box::new(run));
        self.wake();
    }

    pub(super) fn cancel(&self) {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Command::Idle;
        self.wake();
    }
}

impl Drop for DeviceWorker {
    fn drop(&mut self) {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Command::Exit;
        self.wake();
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;
    use std::sync::mpsc;

    use super::*;

    // oracle: mutant queuing stale device opens or holding the protocol thread during a probe.
    #[test]
    fn only_the_latest_request_runs_after_a_stalled_device_probe() {
        let (ready, wait) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let (sent, result) = mpsc::channel();
        let worker = DeviceWorker::spawn(move || {
            ready.send(()).unwrap();
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        for value in 1..=3 {
            let sent = sent.clone();
            worker.start(move || sent.send(value).unwrap());
        }
        drop(sent);
        resume.send(()).unwrap();
        assert_eq!(result.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
        assert!(result.try_recv().is_err());
    }

    // oracle: mutant joining the device thread before a pending close can return.
    #[test]
    fn teardown_cancels_a_pending_open_without_joining_a_blocked_driver() {
        let (ready, wait) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let (done, complete) = mpsc::channel();
        let (called, opened) = mpsc::channel();
        let worker = DeviceWorker::spawn(|| {}).unwrap();
        worker.start(move || {
            ready.send(()).unwrap();
            let released = paused.recv_timeout(Duration::from_secs(5)).is_ok();
            done.send(released).unwrap();
        });
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.start(move || called.send(()).unwrap());
        worker.cancel();
        drop(worker);
        resume.send(()).unwrap();
        assert!(complete.recv_timeout(Duration::from_secs(5)).unwrap());
        assert_eq!(opened.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
