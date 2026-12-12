//! A queue of work for a fixed group of threads.
//!
//! Workers that find nothing to do sleep on a stack, and the worker that
//! went to sleep last is woken first. A light load then stays on the few
//! threads whose CPUs are still awake, however many threads there are:
//! waking the longest-idle thread instead, as a condition variable does,
//! rotates the work over every thread and CPU, and on a quiet machine each
//! of those CPUs has dropped into a sleep state that takes tens to hundreds
//! of microseconds to leave. (On a Linux test machine that made 4 KiB reads
//! at queue depth 4 2.3 times slower.)
//!
//! A push wakes a worker only when the queue holds more items than there are
//! workers already on their way to it, so a burst does not wake every
//! thread, and an item that a running worker will take anyway costs no
//! wake-up.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, Thread};

struct Waiter {
    thread: Thread,
    /// Set (under the lock) when this worker is taken off the stack.
    woken: AtomicBool,
}

struct State<T> {
    items: VecDeque<T>,
    /// Workers asleep, the one that went to sleep last at the back.
    asleep: VecDeque<Arc<Waiter>>,
    /// Workers woken that have not taken the lock since, and that no item
    /// has been given to yet: each will look at the queue before it sleeps
    /// again, so a push wakes a worker only for items beyond these.
    searching: usize,
    closed: bool,
}

/// A queue of items for a fixed group of worker threads.
pub struct WorkQueue<T> {
    state: Mutex<State<T>>,
}

impl<T> Default for WorkQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> WorkQueue<T> {
    pub fn new() -> WorkQueue<T> {
        WorkQueue {
            state: Mutex::new(State { items: VecDeque::new(), asleep: VecDeque::new(), searching: 0, closed: false }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<T>> {
        // No code that can panic runs under the lock, but a poisoned lock
        // must not take every worker down with it.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues an item, waking a worker for it if every worker that will
    /// look at the queue already has an item waiting for it. After
    /// [`close`](Self::close) the item is still queued and taken by
    /// workers that have not finished yet.
    pub fn push(&self, item: T) {
        let woken = {
            let mut st = self.lock();
            st.items.push_back(item);
            if st.items.len() > st.searching {
                Self::wake_one(&mut st)
            } else {
                None
            }
        };
        // Outside the lock, so that the woken worker does not wait for it.
        if let Some(w) = woken {
            w.thread.unpark();
        }
    }

    /// Takes the worker that went to sleep last off the stack and counts it
    /// as searching; the caller unparks it once the lock is released.
    fn wake_one(st: &mut State<T>) -> Option<Arc<Waiter>> {
        let w = st.asleep.pop_back()?;
        st.searching += 1;
        w.woken.store(true, Release);
        Some(w)
    }

    /// Wakes every worker; each returns `None` once the queue is empty.
    pub fn close(&self) {
        let asleep = {
            let mut st = self.lock();
            st.closed = true;
            let asleep = std::mem::take(&mut st.asleep);
            st.searching += asleep.len();
            for w in &asleep {
                w.woken.store(true, Release);
            }
            asleep
        };
        for w in asleep {
            w.thread.unpark();
        }
    }

    /// Like [`close`](Self::close), and returns the items not taken yet
    /// instead of leaving them to the workers.
    pub fn close_and_take(&self) -> Vec<T> {
        let items = self.lock().items.drain(..).collect();
        self.close();
        items
    }

    /// Items waiting for a worker.
    pub fn len(&self) -> usize {
        self.lock().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A handle for the calling thread to take items with. Call it on the
    /// worker thread itself: a sleeping worker is woken through it.
    pub fn worker(&self) -> Worker<'_, T> {
        Worker { queue: self, me: Arc::new(Waiter { thread: thread::current(), woken: AtomicBool::new(false) }) }
    }
}

/// A worker thread's handle on a [`WorkQueue`].
pub struct Worker<'a, T> {
    queue: &'a WorkQueue<T>,
    me: Arc<Waiter>,
}

impl<T> Worker<'_, T> {
    /// The next item, sleeping until there is one; `None` once the queue
    /// is closed and empty.
    pub fn pop(&mut self) -> Option<T> {
        let q = self.queue;
        let mut st = q.lock();
        loop {
            if let Some(item) = st.items.pop_front() {
                return Some(item);
            }
            if st.closed {
                return None;
            }
            self.me.woken.store(false, Relaxed);
            st.asleep.push_back(self.me.clone());
            drop(st);
            // A push or a close that takes this worker off the stack sets
            // `woken` under the lock and then unparks it; park returns at
            // once if that unpark came first, and may return for nothing.
            while !self.me.woken.load(Acquire) {
                thread::park();
            }
            st = q.lock();
            st.searching -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// Starts `n` workers that add every item they take to a sum and report
    /// it; returns when all of them sleep.
    fn workers(q: &Arc<WorkQueue<u64>>, n: usize, sum: &Arc<AtomicU64>) -> Vec<thread::JoinHandle<usize>> {
        let hs: Vec<_> = (0..n)
            .map(|_| {
                let (q, sum) = (q.clone(), sum.clone());
                thread::spawn(move || {
                    let mut w = q.worker();
                    let mut taken = 0;
                    while let Some(v) = w.pop() {
                        sum.fetch_add(v, SeqCst);
                        taken += 1;
                    }
                    taken
                })
            })
            .collect();
        wait_until(|| q.lock().asleep.len() == n);
        hs
    }

    fn wait_until(mut f: impl FnMut() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(10), "timed out");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn every_item_is_taken_once() {
        {
            let q = Arc::new(WorkQueue::new());
            let sum = Arc::new(AtomicU64::new(0));
            let hs = workers(&q, 8, &sum);
            // Four pushers at once, with pauses now and then so that
            // workers go to sleep and are woken again.
            let pushers: Vec<_> = (0..4u64)
                .map(|p| {
                    let q = q.clone();
                    thread::spawn(move || {
                        for i in 0..20_000u64 {
                            q.push(p * 1_000_000 + i);
                            if i % 1000 == 0 {
                                thread::sleep(Duration::from_micros(200));
                            }
                        }
                    })
                })
                .collect();
            for p in pushers {
                p.join().unwrap();
            }
            let want: u64 = (0..4u64).map(|p| (0..20_000u64).map(|i| p * 1_000_000 + i).sum::<u64>()).sum();
            wait_until(|| sum.load(SeqCst) == want);
            q.close();
            let taken: usize = hs.into_iter().map(|h| h.join().unwrap()).sum();
            assert_eq!(taken, 80_000);
            assert_eq!(sum.load(SeqCst), want);
        }
    }

    #[test]
    fn no_item_waits_while_workers_sleep() {
        // One item at a time, each pushed only after the last was taken: a
        // lost wake-up leaves an item in the queue with every worker
        // asleep, and the wait below times out.
        {
            let q = Arc::new(WorkQueue::new());
            let sum = Arc::new(AtomicU64::new(0));
            let hs = workers(&q, 4, &sum);
            for i in 1..=5_000u64 {
                q.push(i);
                let want = i * (i + 1) / 2;
                let t = Instant::now();
                while sum.load(SeqCst) != want {
                    assert!(t.elapsed() < Duration::from_secs(5), "item {i} not taken");
                    std::hint::spin_loop();
                }
            }
            q.close();
            for h in hs {
                h.join().unwrap();
            }
        }
    }

    #[test]
    fn a_light_load_stays_on_the_most_recent_worker() {
        // Items one at a time to 8 sleeping workers: the worker that just
        // went back to sleep takes the next one (a condition variable makes
        // them take turns).
        {
            let q = Arc::new(WorkQueue::new());
            let (tx, rx) = mpsc::channel();
            let hs: Vec<_> = (0..8)
                .map(|i| {
                    let (q, tx) = (q.clone(), tx.clone());
                    thread::spawn(move || {
                        let mut w = q.worker();
                        while let Some(()) = w.pop() {
                            tx.send(i).unwrap();
                        }
                    })
                })
                .collect();
            wait_until(|| q.lock().asleep.len() == 8);
            let mut by = [0usize; 8];
            for _ in 0..200 {
                q.push(());
                by[rx.recv_timeout(Duration::from_secs(5)).unwrap()] += 1;
                // Wait for the worker to go back to sleep.
                wait_until(|| q.lock().asleep.len() == 8);
            }
            q.close();
            for h in hs {
                h.join().unwrap();
            }
            let top = *by.iter().max().unwrap();
            assert!(top >= 190, "{by:?}");
        }
    }

    #[test]
    fn a_push_wakes_no_one_for_an_item_a_woken_worker_will_take() {
        let q = Arc::new(WorkQueue::new());
        let sum = Arc::new(AtomicU64::new(0));
        let hs = workers(&q, 4, &sum);
        // Two pushes under one look: the first wakes a worker, the second
        // another, not all four.
        {
            let st = q.lock();
            assert_eq!((st.asleep.len(), st.searching), (4, 0));
        }
        q.push(1);
        q.push(2);
        {
            let st = q.lock();
            assert!(st.asleep.len() >= 2, "woke more than two: {} asleep", st.asleep.len());
        }
        wait_until(|| sum.load(SeqCst) == 3);
        wait_until(|| q.lock().asleep.len() == 4);
        assert_eq!(q.lock().searching, 0);
        q.close();
        for h in hs {
            h.join().unwrap();
        }
    }

    #[test]
    fn close_lets_workers_finish_the_queue_and_close_and_take_does_not() {
        let q: Arc<WorkQueue<u64>> = Arc::new(WorkQueue::new());
        for i in 0..10 {
            q.push(i);
        }
        let sum = Arc::new(AtomicU64::new(0));
        q.close();
        let h = {
            let (q, sum) = (q.clone(), sum.clone());
            thread::spawn(move || {
                let mut w = q.worker();
                while let Some(v) = w.pop() {
                    sum.fetch_add(v, SeqCst);
                }
            })
        };
        h.join().unwrap();
        assert_eq!(sum.load(SeqCst), 45);

        let q: Arc<WorkQueue<u64>> = Arc::new(WorkQueue::new());
        let hs = workers(&q, 2, &sum);
        // Nothing runs while the workers sleep, so the items stay queued.
        {
            let mut st = q.lock();
            st.items.extend([1, 2, 3]);
        }
        assert_eq!(q.close_and_take(), vec![1, 2, 3]);
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(sum.load(SeqCst), 45);
        assert!(q.is_empty());
    }
}
