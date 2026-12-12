//! A queue of work for a fixed group of threads.
//!
//! Workers that find nothing to do sleep on a stack, and by default the
//! worker that went to sleep last is woken first. A light load then stays on
//! the few threads whose CPUs are still awake, however many threads there
//! are: waking the longest-idle thread instead, as a condition variable
//! does, rotates the work over every thread and CPU, and on a quiet machine
//! each of those CPUs has dropped into a sleep state that takes tens to
//! hundreds of microseconds to leave.
//!
//! A push wakes a worker only when the queue holds more items than there are
//! workers already on their way to it, so a burst does not wake every
//! thread, and an item that a running worker will take anyway costs no
//! wake-up.
//!
//! Optionally one worker that has just finished an item keeps looking for
//! the next one for a while before it sleeps: the next item after a short
//! gap then needs no wake-up at all, at the price of that CPU's time.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

/// Which sleeping worker a new item wakes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Wake {
    /// The one that went to sleep last.
    #[default]
    Recent,
    /// The one that has slept longest (what a condition variable does).
    Oldest,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub wake: Wake,
    /// How long one worker that has just finished an item keeps looking for
    /// the next before it sleeps; zero: none does.
    pub spin: Duration,
}

/// The most a worker spins, whatever the options say.
pub const MAX_SPIN: Duration = Duration::from_millis(1);

struct Waiter {
    thread: Thread,
    /// Set (under the lock) when this worker is taken off the stack.
    woken: AtomicBool,
}

struct State<T> {
    items: VecDeque<T>,
    /// Workers asleep, the one that went to sleep last at the back.
    asleep: VecDeque<Arc<Waiter>>,
    /// Workers that will look at the queue before they sleep, and that no
    /// item has been given to yet: those woken that have not taken the lock
    /// since, and the spinning one. A push wakes a worker only for items
    /// beyond these.
    searching: usize,
    spinning: bool,
    closed: bool,
}

/// A queue of items for a fixed group of worker threads.
pub struct WorkQueue<T> {
    state: Mutex<State<T>>,
    /// The number of items, for the spinning worker to watch without the
    /// lock.
    len: AtomicUsize,
    closed: AtomicBool,
    opts: Options,
}

impl<T> WorkQueue<T> {
    pub fn new(opts: Options) -> WorkQueue<T> {
        WorkQueue {
            state: Mutex::new(State {
                items: VecDeque::new(),
                asleep: VecDeque::new(),
                searching: 0,
                spinning: false,
                closed: false,
            }),
            len: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            opts: Options { spin: opts.spin.min(MAX_SPIN), ..opts },
        }
    }

    pub fn options(&self) -> Options {
        self.opts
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
            self.len.store(st.items.len(), Relaxed);
            if st.items.len() > st.searching {
                self.wake_one(&mut st)
            } else {
                None
            }
        };
        // Outside the lock, so that the woken worker does not wait for it.
        if let Some(w) = woken {
            w.thread.unpark();
        }
    }

    /// Takes a sleeping worker off the stack and counts it as searching;
    /// the caller unparks it once the lock is released.
    fn wake_one(&self, st: &mut State<T>) -> Option<Arc<Waiter>> {
        let w = match self.opts.wake {
            Wake::Recent => st.asleep.pop_back(),
            Wake::Oldest => st.asleep.pop_front(),
        }?;
        st.searching += 1;
        w.woken.store(true, Release);
        Some(w)
    }

    /// Wakes every worker; each returns `None` once the queue is empty.
    pub fn close(&self) {
        let asleep = {
            let mut st = self.lock();
            st.closed = true;
            self.closed.store(true, Relaxed);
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
        let items = {
            let mut st = self.lock();
            self.len.store(0, Relaxed);
            st.items.drain(..).collect()
        };
        self.close();
        items
    }

    /// Items waiting for a worker.
    pub fn len(&self) -> usize {
        self.len.load(Relaxed)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A handle for the calling thread to take items with. Call it on the
    /// worker thread itself: a sleeping worker is woken through it.
    pub fn worker(&self) -> Worker<'_, T> {
        Worker {
            queue: self,
            me: Arc::new(Waiter { thread: thread::current(), woken: AtomicBool::new(false) }),
            busy: false,
        }
    }

    /// Spins until an item may be waiting or the queue closes (true), or
    /// the spin time is up (false).
    fn spin_for_item(&self) -> bool {
        let start = Instant::now();
        let mut n = 0u32;
        loop {
            if self.len.load(Relaxed) > 0 || self.closed.load(Relaxed) {
                return true;
            }
            std::hint::spin_loop();
            n = n.wrapping_add(1);
            // The clock costs far more than one look at the queue.
            if n % 64 == 0 && start.elapsed() >= self.opts.spin {
                return false;
            }
        }
    }
}

/// A worker thread's handle on a [`WorkQueue`].
pub struct Worker<'a, T> {
    queue: &'a WorkQueue<T>,
    me: Arc<Waiter>,
    /// The last call returned an item: the worker may spin for the next.
    busy: bool,
}

impl<T> Worker<'_, T> {
    /// The next item, sleeping until there is one; `None` once the queue
    /// is closed and empty.
    pub fn pop(&mut self) -> Option<T> {
        let q = self.queue;
        let mut st = q.lock();
        loop {
            if let Some(item) = st.items.pop_front() {
                q.len.store(st.items.len(), Relaxed);
                self.busy = true;
                return Some(item);
            }
            if st.closed {
                return None;
            }
            if self.busy && !q.opts.spin.is_zero() && !st.spinning {
                // Look for the next item for a while, counted as
                // searching so that a push does not wake a sleeping worker
                // for an item this one will take.
                self.busy = false;
                st.spinning = true;
                st.searching += 1;
                drop(st);
                q.spin_for_item();
                st = q.lock();
                st.spinning = false;
                st.searching -= 1;
                continue;
            }
            self.busy = false;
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

    fn opts(wake: Wake, spin_us: u64) -> Options {
        Options { wake, spin: Duration::from_micros(spin_us) }
    }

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
    fn every_item_is_taken_once_with_any_options() {
        for o in [opts(Wake::Recent, 0), opts(Wake::Oldest, 0), opts(Wake::Recent, 50), opts(Wake::Oldest, 200)] {
            let q = Arc::new(WorkQueue::new(o));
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
            assert_eq!(taken, 80_000, "{o:?}");
            assert_eq!(sum.load(SeqCst), want, "{o:?}");
        }
    }

    #[test]
    fn no_item_waits_while_workers_sleep() {
        // One item at a time, each pushed only after the last was taken: a
        // lost wake-up leaves an item in the queue with every worker
        // asleep, and the wait below times out.
        for o in [opts(Wake::Recent, 0), opts(Wake::Oldest, 0), opts(Wake::Recent, 20)] {
            let q = Arc::new(WorkQueue::new(o));
            let sum = Arc::new(AtomicU64::new(0));
            let hs = workers(&q, 4, &sum);
            for i in 1..=5_000u64 {
                q.push(i);
                let want = i * (i + 1) / 2;
                let t = Instant::now();
                while sum.load(SeqCst) != want {
                    assert!(t.elapsed() < Duration::from_secs(5), "item {i} not taken ({o:?})");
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
        // Items one at a time to 8 sleeping workers: with Recent, the
        // worker that just went back to sleep takes the next one; with
        // Oldest, they take turns.
        for (wake, most) in [(Wake::Recent, 190), (Wake::Oldest, 40)] {
            let q = Arc::new(WorkQueue::new(opts(wake, 0)));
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
            match wake {
                Wake::Recent => assert!(top >= most, "{wake:?}: {by:?}"),
                Wake::Oldest => assert!(top <= most, "{wake:?}: {by:?}"),
            }
        }
    }

    #[test]
    fn a_push_wakes_no_one_for_an_item_a_woken_worker_will_take() {
        let q = Arc::new(WorkQueue::new(opts(Wake::Recent, 0)));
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
        let q: Arc<WorkQueue<u64>> = Arc::new(WorkQueue::new(Options::default()));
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

        let q: Arc<WorkQueue<u64>> = Arc::new(WorkQueue::new(Options::default()));
        let hs = workers(&q, 2, &sum);
        // Nothing runs while the workers sleep, so the items stay queued.
        {
            let mut st = q.lock();
            st.items.extend([1, 2, 3]);
            q.len.store(3, Relaxed);
        }
        assert_eq!(q.close_and_take(), vec![1, 2, 3]);
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(sum.load(SeqCst), 45);
        assert!(q.is_empty());
    }

    #[test]
    fn a_spinning_worker_takes_the_next_item_without_a_wake_up() {
        let q = Arc::new(WorkQueue::new(opts(Wake::Recent, 1000)));
        let sum = Arc::new(AtomicU64::new(0));
        let hs = workers(&q, 2, &sum);
        q.push(1);
        wait_until(|| sum.load(SeqCst) == 1);
        // The worker that took it now spins for up to 1 ms (and counts as
        // searching); a push in that time wakes no one.
        let spun = {
            let st = q.lock();
            st.spinning && st.asleep.len() == 1
        };
        if spun {
            q.push(2);
            assert_eq!(q.lock().asleep.len(), 1, "a sleeping worker was woken for the spinner's item");
            wait_until(|| sum.load(SeqCst) == 3);
        }
        wait_until(|| q.lock().asleep.len() == 2);
        let st = q.lock();
        assert_eq!((st.searching, st.spinning), (0, false));
        drop(st);
        q.close();
        for h in hs {
            h.join().unwrap();
        }
    }

    #[test]
    fn spin_time_is_capped() {
        let q: WorkQueue<()> = WorkQueue::new(Options { wake: Wake::Recent, spin: Duration::from_secs(5) });
        assert_eq!(q.options().spin, MAX_SPIN);
    }
}
