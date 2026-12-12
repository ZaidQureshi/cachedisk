//! A fixed pool of threads that run SCSI commands, so that a slow command
//! does not hold up the connection that received it.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::thread;
use work_queue::{Options, WorkQueue};

type Job = Box<dyn FnOnce() + Send + 'static>;

pub struct Pool {
    queue: Arc<WorkQueue<Job>>,
}

impl Pool {
    pub fn new(threads: usize, name: &str, opts: Options) -> Pool {
        let queue = Arc::new(WorkQueue::<Job>::new(opts));
        for i in 0..threads.max(1) {
            let queue = queue.clone();
            thread::Builder::new()
                .name(format!("{}-{}", name, i))
                .spawn(move || {
                    let mut w = queue.worker();
                    // None once the pool is dropped and the jobs queued
                    // before have run.
                    while let Some(job) = w.pop() {
                        if catch_unwind(AssertUnwindSafe(job)).is_err() {
                            crate::error!("a worker job panicked");
                        }
                    }
                })
                .expect("cannot start a worker thread");
        }
        Pool { queue }
    }

    pub fn spawn(&self, job: impl FnOnce() + Send + 'static) {
        self.queue.push(Box::new(job));
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.queue.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    #[test]
    fn runs_every_job_and_survives_panics() {
        let pool = Pool::new(4, "test", Options::default());
        let done = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        for i in 0..100 {
            let done = done.clone();
            let tx = tx.clone();
            pool.spawn(move || {
                if i == 13 {
                    let _ = tx.send(());
                    panic!("job 13 fails on purpose");
                }
                done.fetch_add(1, Ordering::SeqCst);
                let _ = tx.send(());
            });
        }
        for _ in 0..100 {
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        }
        assert_eq!(done.load(Ordering::SeqCst), 99);
    }

    #[test]
    fn jobs_queued_before_the_pool_is_dropped_still_run() {
        let (tx, rx) = mpsc::channel();
        {
            let pool = Pool::new(1, "test", Options::default());
            let (gate_tx, gate_rx) = mpsc::channel::<()>();
            // The only worker waits for the gate, so the other jobs are
            // still queued when the pool goes.
            pool.spawn(move || {
                let _ = gate_rx.recv();
            });
            for i in 0..10 {
                let tx = tx.clone();
                pool.spawn(move || tx.send(i).unwrap());
            }
            drop(pool);
            gate_tx.send(()).unwrap();
        }
        let got: Vec<i32> = (0..10).map(|_| rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()).collect();
        assert_eq!(got, (0..10).collect::<Vec<_>>());
    }
}
