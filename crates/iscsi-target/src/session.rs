//! What the connections of a session share.
//!
//! Every session has a command window ([`Seq`]). A normal session that
//! negotiated MaxConnections above 1 is also a [`Session`]: initiators may
//! add connections to it (MC/S, RFC 7143 section 4.2.3), which then share
//! the command window and the session's parameters, while each command, its
//! data and its status stay on the connection that carried it. Task
//! management on any connection reaches the tasks of all of them, and at
//! ErrorRecoveryLevel 0 a connection that ends without a logout while it
//! has tasks ends the whole session, so that the initiator logs in again
//! (session reinstatement) rather than waiting for the tasks the connection
//! took with it.
//!
//! Sessions of one connection, the default, keep no shared state beyond
//! their [`Seq`].

use crate::params::Params;
use crate::{debug, info, lock, warn, Target};
use std::collections::{HashMap, HashSet};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const REINSTATE_WAIT: Duration = Duration::from_secs(5);

/// Polls `done` for up to `limit`; returns whether it came true.
fn wait_until(limit: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sn {
    Take,
    /// A duplicate, or outside the window.
    Ignore,
    /// Task management aborted it before it arrived: drop it if it is a SCSI command, else carry it out.
    Aborted,
}

pub(crate) struct Seq {
    exp_cmd_sn: AtomicU32,
    window: u32,
    /// Commands the worker pools have not finished; they use up the window, which bounds the queue.
    pub running: AtomicU32,
    /// With several connections, commands arrive out of order. With one (`None`), a gap means that the
    /// initiator skipped numbers, and ExpCmdSN moves past it rather than stall.
    gaps: Option<Mutex<Gaps>>,
}

#[derive(Default)]
struct Gaps {
    arrived: HashSet<u32>,
    /// Task management that aborts the commands below its CmdSN, and whose fence waits for those that
    /// have not arrived (RFC 7143, 4.2.3.3).
    aborts: Vec<(u32, Arc<Fence>)>,
}

impl Seq {
    /// `gaps`: for a session of several connections.
    pub fn new(exp_cmd_sn: u32, window: u32, gaps: bool) -> Seq {
        Seq {
            exp_cmd_sn: AtomicU32::new(exp_cmd_sn),
            window,
            running: AtomicU32::new(0),
            gaps: gaps.then(Mutex::default),
        }
    }

    pub fn exp(&self) -> u32 {
        self.exp_cmd_sn.load(Ordering::Acquire)
    }

    pub fn window(&self) -> u32 {
        self.window
    }

    pub fn gaps(&self) -> bool {
        self.gaps.is_some()
    }

    /// The MaxCmdSN to advertise; ExpCmdSN - 1 closes the window. Initiators ignore a value below one
    /// they have seen, so a smaller one only stops the window from growing.
    pub fn max(&self) -> u32 {
        let free = self.window.saturating_sub(self.running.load(Ordering::Acquire));
        self.exp().wrapping_add(free).wrapping_sub(1)
    }

    pub fn in_window(&self, cmd_sn: u32) -> bool {
        cmd_sn.wrapping_sub(self.exp()) < self.window
    }

    pub fn accept(&self, cmd_sn: u32) -> Sn {
        let mut gaps = self.gaps.as_ref().map(lock);
        let exp = self.exp();
        let ahead = cmd_sn.wrapping_sub(exp);
        if ahead >= self.window {
            return Sn::Ignore;
        }
        let mut next = cmd_sn.wrapping_add(1);
        let Some(g) = gaps.as_deref_mut() else {
            if ahead != 0 {
                debug!("CmdSN {} while expecting {}", cmd_sn, exp);
            }
            self.exp_cmd_sn.store(next, Ordering::Release);
            return Sn::Take;
        };
        let verdict = match g.aborts.iter().any(|(below, _)| below.wrapping_sub(exp) > ahead) {
            true => Sn::Aborted,
            false => Sn::Take,
        };
        if ahead != 0 {
            return if g.arrived.insert(cmd_sn) { verdict } else { Sn::Ignore };
        }
        while g.arrived.remove(&next) {
            next = next.wrapping_add(1);
        }
        self.exp_cmd_sn.store(next, Ordering::Release);
        let reached = next.wrapping_sub(exp);
        let (complete, waiting): (Vec<_>, _) =
            std::mem::take(&mut g.aborts).into_iter().partition(|(below, _)| below.wrapping_sub(exp) <= reached);
        g.aborts = waiting;
        // A release may send the response, which must not happen under the lock.
        drop(gaps);
        for (_, fence) in complete {
            fence.release();
        }
        verdict
    }

    /// With several connections, aborts the commands below `cmd_sn` that have not arrived yet as they
    /// come, and makes `fence` wait for them.
    pub fn abort_below(&self, cmd_sn: u32, fence: &Arc<Fence>) {
        let Some(gaps) = &self.gaps else { return };
        let mut g = lock(gaps);
        if (1..=self.window).contains(&cmd_sn.wrapping_sub(self.exp())) {
            fence.hold();
            g.aborts.push((cmd_sn, fence.clone()));
        }
    }

    /// Forgets the task management that waits for commands: nothing answers it once the session ended.
    pub fn cancel_aborts(&self) {
        if let Some(gaps) = &self.gaps {
            // Named, so that they are dropped after the lock.
            let _aborts = std::mem::take(&mut lock(gaps).aborts);
        }
    }
}

#[derive(Default)]
pub(crate) struct Running {
    pub tasks: Mutex<Tasks>,
    /// Tells the connection's reader to drop the writes in [`Tasks::doomed`].
    pub doomed: AtomicBool,
}

impl Running {
    pub fn lock(&self) -> MutexGuard<'_, Tasks> {
        lock(&self.tasks)
    }

    /// Waits up to `limit` for the commands on the pools; returns whether they all finished.
    pub fn wait_finished(&self, limit: Duration) -> bool {
        wait_until(limit, || self.lock().running.is_empty())
    }
}

#[derive(Default)]
pub(crate) struct Tasks {
    /// The commands on the worker pools by ITT, and whether task management aborted them, which drops
    /// their response.
    pub running: HashMap<u32, bool>,
    /// Fences, each with the aborted commands in `running` it still waits for.
    deferred: Vec<(Arc<Fence>, Vec<u32>)>,
    /// Writes waiting for Data-Out, in a session of several connections.
    pub waiting: HashSet<u32>,
    /// Writes that another connection aborted while they were in `waiting`.
    pub doomed: HashSet<u32>,
}

impl Tasks {
    /// Aborts those of `itts` that run, and makes `fence` wait for them. Returns whether there are any.
    pub fn abort(&mut self, itts: impl IntoIterator<Item = u32>, fence: &Arc<Fence>) -> bool {
        let mut left = Vec::new();
        for itt in itts {
            if let Some(aborted) = self.running.get_mut(&itt) {
                *aborted = true;
                left.push(itt);
            }
        }
        if left.is_empty() {
            return false;
        }
        fence.hold();
        self.deferred.push((fence.clone(), left));
        true
    }

    /// Aborts every running command, for which `fence` waits, and dooms the writes waiting for
    /// Data-Out. Returns whether there were such writes.
    pub fn abort_all(&mut self, fence: &Arc<Fence>) -> bool {
        let running: Vec<u32> = self.running.keys().copied().collect();
        self.abort(running, fence);
        let any = !self.waiting.is_empty();
        self.doomed.extend(self.waiting.drain());
        any
    }

    /// Forgets a finished command. Returns whether it was aborted, and the fences to release once the
    /// lock is let go.
    pub fn finished(&mut self, itt: u32) -> (bool, Vec<Arc<Fence>>) {
        let aborted = self.running.remove(&itt).unwrap_or(false);
        let mut ready = Vec::new();
        if aborted {
            self.deferred.retain_mut(|(fence, left)| {
                left.retain(|&i| i != itt);
                if left.is_empty() {
                    ready.push(fence.clone());
                }
                !left.is_empty()
            });
        }
        (aborted, ready)
    }
}

/// A task management response, sent once nothing holds it: neither the code that applies the function
/// (the hold of [`Fence::new`]) nor the aborted commands of any connection.
pub(crate) struct Fence {
    holds: AtomicU32,
    respond: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Fence {
    /// Has one hold, for the caller to [`Fence::release`].
    pub fn new(respond: impl FnOnce() + Send + 'static) -> Arc<Fence> {
        Arc::new(Fence { holds: AtomicU32::new(1), respond: Mutex::new(Some(Box::new(respond))) })
    }

    pub fn waits(&self) -> bool {
        self.holds.load(Ordering::Acquire) > 1
    }

    fn hold(&self) {
        self.holds.fetch_add(1, Ordering::AcqRel);
    }

    /// The last release sends the response.
    pub fn release(&self) {
        if self.holds.fetch_sub(1, Ordering::AcqRel) == 1 {
            if let Some(respond) = lock(&self.respond).take() {
                respond();
            }
        }
    }
}

pub(crate) struct Session {
    pub tsih: u16,
    pub initiator: String,
    pub isid: [u8; 6],
    /// Negotiated by the leading connection. An added one replaces the MaxRecvDataSegmentLength.
    pub params: Params,
    pub seq: Arc<Seq>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    members: Vec<Member>,
    next_id: u64,
    /// No connection may join any more, and those in it are closing.
    ended: bool,
}

struct Member {
    id: u64,
    cid: u16,
    /// Set in the full feature phase.
    link: Option<(TcpStream, Arc<Running>)>,
    /// Then the end of the connection does not end the session.
    logged_out: Arc<AtomicBool>,
}

impl Member {
    fn close(&self) {
        self.logged_out.store(true, Ordering::Release);
        if let Some((stream, _)) = &self.link {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl Session {
    /// If a connection may not join: the login status detail, and the reason for the log.
    pub fn may_join(&self, isid: &[u8; 6], cid: u16) -> Result<(), (u8, &'static str)> {
        self.admits(&lock(&self.state), isid, cid)
    }

    fn admits(&self, st: &State, isid: &[u8; 6], cid: u16) -> Result<(), (u8, &'static str)> {
        if st.ended {
            return Err((0x0a, "the session has ended"));
        }
        if &self.isid != isid {
            return Err((0x0a, "the session has another ISID"));
        }
        // A connection with the same CID gives up its place.
        if st.members.iter().filter(|m| m.cid != cid).count() >= self.params.max_connections as usize {
            return Err((0x06, "the session has all its connections"));
        }
        Ok(())
    }

    /// Takes a place at the end of a login, and logs out a connection with the same CID (connection
    /// reinstatement). An error is the login status detail.
    pub fn join(self: &Arc<Self>, target: &Arc<Target>, cid: u16) -> Result<Membership, u8> {
        let mut st = lock(&self.state);
        self.admits(&st, &self.isid, cid).map_err(|(detail, _)| detail)?;
        if let Some(i) = st.members.iter().position(|m| m.cid == cid) {
            info!("connection {} of session TSIH {} logs in again: closing the old one", cid, self.tsih);
            st.members.remove(i).close();
        }
        Ok(self.add(&mut st, target, cid))
    }

    fn add(self: &Arc<Self>, st: &mut State, target: &Arc<Target>, cid: u16) -> Membership {
        let id = st.next_id;
        st.next_id += 1;
        let logged_out = Arc::<AtomicBool>::default();
        st.members.push(Member { id, cid, link: None, logged_out: logged_out.clone() });
        Membership { target: target.clone(), session: self.clone(), id, cid, logged_out }
    }

    /// Closes every connection but `keep`, whose logout ends the session and which closes after the
    /// response. The session stays among the target's until its connections' threads have ended: on
    /// Windows, closing a socket does not wake a read in another thread, so that they end only when
    /// the initiator closes its side.
    pub fn end(&self, keep: Option<u64>, why: &str) {
        let mut st = lock(&self.state);
        if std::mem::replace(&mut st.ended, true) {
            return;
        }
        let (tsih, initiator, count) = (self.tsih, &self.initiator, st.members.len());
        info!("session TSIH {} of {} ends ({}): closing its {} connection(s)", tsih, initiator, why, count);
        st.members.iter().filter(|m| Some(m.id) != keep).for_each(Member::close);
        self.seq.cancel_aborts();
    }

    /// Closes connection `cid`, for a logout on another one. Returns whether it was in the full feature
    /// phase.
    pub fn close_connection(&self, cid: u16) -> bool {
        let st = lock(&self.state);
        let Some(m) = st.members.iter().find(|m| m.cid == cid && m.link.is_some()) else { return false };
        info!("closing connection {} of session TSIH {} for a logout on another connection", cid, self.tsih);
        m.close();
        true
    }

    pub fn connections(&self) -> usize {
        lock(&self.state).members.len()
    }

    /// The tasks of the connections in the full feature phase other than `id`.
    pub fn others(&self, id: u64) -> Vec<Arc<Running>> {
        self.running(Some(id))
    }

    fn running(&self, except: Option<u64>) -> Vec<Arc<Running>> {
        let st = lock(&self.state);
        let links = st.members.iter().filter(|m| Some(m.id) != except).filter_map(|m| m.link.as_ref());
        links.map(|(_, running)| running.clone()).collect()
    }

    pub fn commands_running(&self) -> bool {
        self.running(None).iter().any(|r| !r.lock().running.is_empty())
    }
}

/// A connection's place in a [`Session`]. Dropping it gives the place up, and ends the session unless
/// the connection was logged out.
pub(crate) struct Membership {
    target: Arc<Target>,
    session: Arc<Session>,
    id: u64,
    cid: u16,
    logged_out: Arc<AtomicBool>,
}

impl Membership {
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn logged_out(&self) -> &Arc<AtomicBool> {
        &self.logged_out
    }

    /// Enters the full feature phase; false if the session ended or the connection was replaced.
    pub fn attach(&self, stream: TcpStream, running: Arc<Running>) -> bool {
        let mut st = lock(&self.session.state);
        if st.ended {
            return false;
        }
        let Some(m) = st.members.iter_mut().find(|m| m.id == self.id) else { return false };
        m.link = Some((stream, running));
        true
    }

    pub fn end_unless_logged_out(&self) {
        if !self.logged_out.load(Ordering::Acquire) {
            self.session.end(None, &format!("connection {} closed without a logout", self.cid));
        }
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.end_unless_logged_out();
        let tsih = self.session.tsih;
        let mut sessions = lock(&self.target.sessions);
        let mut st = lock(&self.session.state);
        st.members.retain(|m| m.id != self.id);
        if st.members.is_empty() {
            st.ended = true;
            if sessions.get(&tsih).is_some_and(|s| Arc::ptr_eq(s, &self.session)) {
                sessions.remove(&tsih);
                debug!("session TSIH {} has no connections left", tsih);
            }
        }
    }
}

impl Target {
    pub(crate) fn session(&self, tsih: u16) -> Option<Arc<Session>> {
        lock(&self.sessions).get(&tsih).cloned()
    }

    /// Registers a session that may have several connections, with its leading connection `cid`.
    pub(crate) fn open_session(
        self: &Arc<Self>,
        tsih: u16,
        initiator: String,
        isid: [u8; 6],
        params: Params,
        seq: Seq,
        cid: u16,
    ) -> Membership {
        let session = Arc::new(Session { tsih, initiator, isid, params, seq: Arc::new(seq), state: Mutex::default() });
        let mut sessions = lock(&self.sessions);
        let membership = session.add(&mut lock(&session.state), self, cid);
        sessions.insert(tsih, session);
        membership
    }

    /// Ends the sessions that a new one of `initiator` with `isid` replaces (RFC 7143, 6.3.5), and waits
    /// a little for their commands, so that none changes the disk after the new session has started.
    pub(crate) fn reinstate(&self, initiator: &str, isid: &[u8; 6]) {
        let replaced = |s: &&Arc<Session>| s.initiator == initiator && &s.isid == isid;
        let old: Vec<_> = lock(&self.sessions).values().filter(replaced).cloned().collect();
        for s in old {
            s.end(None, "a new login replaces it");
            if !wait_until(REINSTATE_WAIT, || !s.commands_running()) {
                warn!("session TSIH {} still has commands running; the new session starts anyway", s.tsih);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_connection_jumps_over_gaps() {
        let s = Seq::new(10, 8, false);
        assert_eq!(s.accept(10), Sn::Take);
        assert_eq!(s.accept(12), Sn::Take, "a gap: the initiator skipped 11");
        assert_eq!(s.exp(), 13);
        assert_eq!(s.accept(11), Sn::Ignore, "below ExpCmdSN");
        assert_eq!(s.accept(13 + 8), Sn::Ignore, "beyond the window");
    }

    #[test]
    fn several_connections_wait_for_gaps_to_fill() {
        let s = Seq::new(10, 8, true);
        assert_eq!(s.accept(12), Sn::Take);
        assert_eq!(s.accept(11), Sn::Take);
        assert_eq!(s.exp(), 10, "10 has not arrived");
        assert_eq!(s.accept(12), Sn::Ignore, "a duplicate above ExpCmdSN");
        assert_eq!(s.accept(10), Sn::Take);
        assert_eq!(s.exp(), 13);
        assert_eq!(s.accept(10), Sn::Ignore, "below ExpCmdSN");
        assert_eq!(s.accept(14), Sn::Take);
        assert_eq!(s.accept(13 + 8), Sn::Ignore, "beyond the window");
        assert_eq!(s.max(), 13 + 8 - 1);
    }

    fn counting_fence() -> (Arc<Fence>, Arc<AtomicU32>) {
        let sent = Arc::new(AtomicU32::new(0));
        let s = sent.clone();
        let fence = Fence::new(move || {
            s.fetch_add(1, Ordering::SeqCst);
        });
        (fence, sent)
    }

    #[test]
    fn abort_below_waits_for_the_commands_on_their_way_and_aborts_them() {
        let s = Seq::new(u32::MAX - 1, 16, true);
        assert_eq!(s.accept(1), Sn::Take); // u32::MAX - 1, u32::MAX and 0 are on their way
        let (fence, sent) = counting_fence();
        s.abort_below(2, &fence);
        assert!(fence.waits());
        fence.release(); // the function has been applied
        assert_eq!(s.accept(0), Sn::Aborted);
        assert_eq!(s.accept(u32::MAX - 1), Sn::Aborted);
        assert_eq!(sent.load(Ordering::SeqCst), 0, "u32::MAX is still on its way");
        assert_eq!(s.accept(3), Sn::Take, "sent after the task management");
        assert_eq!(s.accept(u32::MAX), Sn::Aborted);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        assert_eq!(s.exp(), 2);
        assert_eq!(s.accept(2), Sn::Take);
        assert_eq!(s.exp(), 4);
        // Nothing missing: nothing to wait for.
        let (fence, _) = counting_fence();
        s.abort_below(4, &fence);
        assert!(!fence.waits());
        // An ended session forgets what waits.
        let (fence, sent) = counting_fence();
        s.abort_below(6, &fence);
        fence.release();
        s.cancel_aborts();
        assert_eq!(Arc::strong_count(&fence), 1);
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        // With one connection there are no gaps to wait for.
        let one = Seq::new(5, 16, false);
        one.abort_below(9, &fence);
        assert_eq!(Arc::strong_count(&fence), 1);
    }

    #[test]
    fn a_fence_answers_once_every_aborted_command_has_finished() {
        let (fence, sent) = counting_fence();
        let (mut a, mut b) = (Tasks::default(), Tasks::default());
        a.running.insert(1, false);
        a.running.insert(2, false);
        b.running.insert(7, false);
        b.waiting.insert(9);
        a.abort_all(&fence);
        assert!(b.abort_all(&fence), "the waiting write is doomed");
        assert_eq!(b.doomed.iter().copied().collect::<Vec<_>>(), vec![9]);
        assert!(fence.waits());
        fence.release();
        let finish = |t: &mut Tasks, itt| {
            let (aborted, ready) = t.finished(itt);
            assert!(aborted);
            ready.iter().for_each(|f| f.release());
        };
        finish(&mut a, 2);
        finish(&mut b, 7);
        assert_eq!(sent.load(Ordering::SeqCst), 0, "command 1 still runs");
        finish(&mut a, 1);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        // A fence with nothing to wait for answers when released.
        let (fence, sent) = counting_fence();
        assert!(!Tasks::default().abort([3], &fence));
        assert!(!fence.waits());
        fence.release();
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }
}
