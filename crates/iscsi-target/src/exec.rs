//! Fixed pools of threads that run SCSI commands, so that a slow one does not hold up its connection.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::thread;
use work_queue::WorkQueue;

type Job = Box<dyn FnOnce() + Send>;

/// Once dropped, its threads run the jobs still queued and end.
pub struct Pool(Arc<WorkQueue<Job>>);

impl Pool {
    pub fn new(threads: usize, name: &str) -> Pool {
        let pool = Pool(Arc::new(WorkQueue::new()));
        for i in 0..threads.max(1) {
            let queue = pool.0.clone();
            let run = move || {
                let mut worker = queue.worker();
                while let Some(job) = worker.pop() {
                    if catch_unwind(AssertUnwindSafe(job)).is_err() {
                        crate::error!("a worker job panicked");
                    }
                }
            };
            thread::Builder::new().name(format!("{name}-{i}")).spawn(run).expect("cannot start a worker thread");
        }
        pool
    }

    pub fn spawn(&self, job: impl FnOnce() + Send + 'static) {
        self.0.push(Box::new(job));
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    #[test]
    fn runs_every_job_and_survives_panics() {
        let pool = Pool::new(4, "test");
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
            let pool = Pool::new(1, "test");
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
