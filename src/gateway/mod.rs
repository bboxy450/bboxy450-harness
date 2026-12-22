// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
use crate::{protocol::*, redact::Set};
use arc_swap::{ArcSwap, ArcSwapOption};
use crossbeam_queue::ArrayQueue;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc};
pub mod host;
pub mod unix;
pub use host::{Fork, Host};
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ack {
    pub op_id: OpId,
    pub duplicate: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Refused {
    Busy,
    UnknownSession,
    Version { server: Version },
    Closed,
    SessionExists,
    BadFork,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Subscribe {
    pub session: SessionId,
    pub after: Option<(Epoch, Seq)>,
    pub ephemeral: bool,
    /// Catch-up: with no `after`, replay only the last `tail` items in full.
    /// Every event that is not about an older item still replays, so the
    /// session, profile, turns and status are whole. Absent = whole log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<u32>,
    /// A page of older history, for a view that caught up with `tail`: with
    /// `tail`, only the item events of the last `tail` items before this seq,
    /// from a cut, and then the subscription ends. Absent = a live subscription.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Seq>,
}

/// The item an event is about, if it is an item event.
fn item_of(e: &Envelope) -> Option<(ItemId, bool)> {
    match &e.event {
        Event::ItemStarted { item, .. } => Some((*item, true)),
        Event::ItemDelta { item, .. }
        | Event::ItemSnapshot { item, .. }
        | Event::ItemCompleted { item, .. } => Some((*item, false)),
        _ => None,
    }
}

/// Where a catch-up replay or a page starts: the largest log index `i` at or
/// before the `items`-th last `ItemStarted` below `end` such that every item
/// event in `i..end` is about an item started in `i..end`. No item is cut in
/// two, so a view that folds `i..end` never sees a completion without its
/// start. 0 when no such cut holds `items` items, or when no item event lies
/// before the cut: the whole prefix, so a view knows nothing older is left.
pub(crate) fn cut_before(log: &im::Vector<Envelope>, end: usize, items: u32) -> usize {
    let mut open = std::collections::HashSet::new();
    let mut started = 0u32;
    for index in (0..end.min(log.len())).rev() {
        if let Some((item, start)) = log.get(index).and_then(item_of) {
            if start {
                open.remove(&item);
                started += 1;
            } else {
                open.insert(item);
            }
        }
        if started >= items.max(1) && open.is_empty() {
            // Stops at the nearest older item event; usually the one before.
            let older = (0..index)
                .rev()
                .any(|i| log.get(i).and_then(item_of).is_some());
            return if older { index } else { 0 };
        }
    }
    0
}

/// Events before a catch-up start that still replay: everything but item events.
fn kept_before_tail(e: &Envelope) -> bool {
    !matches!(
        e.event,
        Event::ItemStarted { .. }
            | Event::ItemDelta { .. }
            | Event::ItemSnapshot { .. }
            | Event::ItemCompleted { .. }
    )
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub v: Version,
    pub epoch: Epoch,
    pub head: Seq,
    pub meta: SessionMeta,
    /// The first seq whose item events this subscription replays, when older
    /// items were left out (`tail`) and can be fetched as pages (`before`).
    /// Absent = the whole log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Seq>,
}
pub trait Gateway: Send + Sync {
    fn send(&self, op: OpEnvelope) -> Result<Ack, Refused>;
    fn subscribe(&self, req: Subscribe) -> Result<Subscription, Refused>;
}
// Kept inline so draining on the UI thread performs no per-event allocation.
#[allow(clippy::large_enum_variant)]
pub enum TryRecv {
    Envelope(Envelope),
    Empty,
    Closed,
}
struct Wake(Arc<dyn bbt_rt::Waker>);
struct Subscriber {
    queue: ArrayQueue<Envelope>,
    terminal: ArcSwapOption<Envelope>,
    notify: Notify,
    waker: ArcSwapOption<Wake>,
    last: AtomicU64,
    closed: AtomicBool,
    ephemeral: bool,
    approver: AtomicBool,
    drops: AtomicU64,
}
impl Subscriber {
    fn wake(&self) {
        self.notify.notify_one();
        if let Some(w) = self.waker.load_full() {
            w.0.wake();
        }
    }
    fn push(&self, e: Envelope) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        if e.seq.is_none() && self.queue.len() > self.queue.capacity() * 3 / 4 {
            self.drops.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Err(e) = self.queue.push(e) {
            if e.seq.is_some() {
                let mut terminal = e;
                terminal.raw = None;
                terminal.seq = None;
                terminal.event = Event::Lagged {
                    resume_after: Seq(self.last.load(Ordering::Acquire)),
                };
                self.terminal.store(Some(Arc::new(terminal)));
                self.closed.store(true, Ordering::Release);
            } else {
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.wake();
    }
}
pub struct Subscription {
    hello: Hello,
    replay: VecDeque<Envelope>,
    history: im::Vector<Envelope>,
    replay_pos: usize,
    snapshots: VecDeque<Envelope>,
    sub: Arc<Subscriber>,
    cutoff: Seq,
    hub: Weak<Hub>,
}
impl Subscription {
    pub fn hello(&self) -> &Hello {
        &self.hello
    }
    pub fn set_waker(&mut self, w: Arc<dyn bbt_rt::Waker>) {
        self.sub.waker.store(Some(Arc::new(Wake(w))));
    }
    pub fn set_approver(&mut self, yes: bool) {
        self.sub.approver.store(yes, Ordering::Release);
    }
    pub fn ephemeral_drops(&self) -> u64 {
        self.sub.drops.load(Ordering::Relaxed)
    }
    pub fn try_recv(&mut self) -> TryRecv {
        self.try_recv_after_empty(|| {})
    }
    fn try_recv_after_empty(&mut self, after_empty: impl FnOnce()) -> TryRecv {
        let replay = self
            .replay
            .pop_front()
            .or_else(|| {
                let e = self.history.get(self.replay_pos).cloned();
                if e.is_some() {
                    self.replay_pos += 1;
                }
                e
            })
            .or_else(|| self.snapshots.pop_front());
        if let Some(e) = replay {
            if let Some(s) = e.seq {
                self.sub.last.store(s.0, Ordering::Release);
            }
            return TryRecv::Envelope(e);
        }
        // A close release follows the publisher's final queue/terminal writes.
        // Observe it BEFORE draining: a close racing an empty pop must cause
        // another receive, never hide the terminal envelope just enqueued.
        let closed = self.sub.closed.load(Ordering::Acquire);
        while let Some(e) = self.sub.queue.pop() {
            if let Some(s) = e.seq {
                if s <= self.cutoff {
                    continue;
                }
                self.sub.last.store(s.0, Ordering::Release);
            } else if e.at < self.cutoff {
                continue;
            }
            return TryRecv::Envelope(e);
        }
        after_empty();
        if let Some(e) = self.sub.terminal.swap(None) {
            let mut e = (*e).clone();
            if let Event::Lagged { resume_after } = &mut e.event {
                *resume_after = Seq(self.sub.last.load(Ordering::Acquire));
            }
            return TryRecv::Envelope(e);
        }
        if closed {
            TryRecv::Closed
        } else {
            TryRecv::Empty
        }
    }
    pub async fn recv(&mut self) -> Option<Envelope> {
        loop {
            let sub = self.sub.clone();
            let notified = sub.notify.notified();
            match self.try_recv() {
                TryRecv::Envelope(e) => return Some(e),
                TryRecv::Closed => return None,
                TryRecv::Empty => notified.await,
            }
        }
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        self.sub.closed.store(true, Ordering::Release);
        if let Some(h) = self.hub.upgrade() {
            h.subs.rcu(|v| {
                Arc::new(
                    v.iter()
                        .filter(|w| w.upgrade().is_some_and(|s| !Arc::ptr_eq(&s, &self.sub)))
                        .cloned()
                        .collect(),
                )
            });
        }
    }
}
#[derive(Clone)]
pub(crate) struct Projection {
    pub hello: Hello,
    pub log: im::Vector<Envelope>,
    pub open: BTreeMap<ItemId, (Option<TurnId>, Option<ItemId>, Item)>,
    pub closed: bool,
    epochs: im::OrdMap<Epoch, Seq>,
}
pub(crate) struct Hub {
    state: ArcSwap<Projection>,
    subs: ArcSwap<Vec<Weak<Subscriber>>>,
    pub redactor: Set,
    pending: std::sync::Mutex<BTreeMap<ItemId, (Instant, Vec<Delta>)>>,
    /// The host lane that forks this session, once a host owns it: the session's own
    /// actor asks through it too (a plugin's rerun on another backend).
    forks: std::sync::Mutex<Option<mpsc::Sender<Admitted>>>,
}
impl Hub {
    pub fn new(meta: SessionMeta, epoch: Epoch, events: &[Envelope], redactor: Set) -> Self {
        let mut p = Projection {
            hello: Hello {
                v: PROTOCOL,
                epoch,
                head: Seq(0),
                meta,
                start: None,
            },
            log: im::Vector::new(),
            epochs: im::OrdMap::new(),
            open: BTreeMap::new(),
            closed: false,
        };
        for e in events {
            Self::reduce(&mut p, e);
        }
        Self {
            state: ArcSwap::from_pointee(p),
            subs: ArcSwap::from_pointee(vec![]),
            redactor,
            pending: std::sync::Mutex::new(BTreeMap::new()),
            forks: Default::default(),
        }
    }
    fn reduce(p: &mut Projection, e: &Envelope) {
        p.hello.epoch = e.epoch;
        if let Some(seq) = e.seq {
            p.hello.head = seq;
            p.epochs.entry(e.epoch).or_insert(seq);
            p.log.push_back(e.clone());
        }
        match &e.event {
            Event::ItemStarted {
                turn,
                item,
                kind,
                parent,
                head,
            } => {
                let mut partial = Item::interrupted_from_head(kind.clone(), *item, head.as_ref());
                if let Item::ToolCall { output, .. } = &mut partial {
                    output.clear();
                }
                p.open.insert(*item, (*turn, *parent, partial));
            }
            Event::ItemDelta { item, delta } => {
                if let Some((_, _, body)) = p.open.get_mut(item) {
                    body.apply(delta);
                }
            }
            Event::ItemSnapshot { item, partial } => {
                if let Some((_, _, body)) = p.open.get_mut(item) {
                    *body = partial.clone();
                }
            }
            Event::ItemCompleted { item, .. } => {
                p.open.remove(item);
            }
            Event::SessionClosed => p.closed = true,
            _ => {}
        }
    }
    pub fn publish(&self, e: Envelope) {
        let e = if e.raw.is_some() {
            e
        } else {
            self.redactor.sanitize(&e).expect("envelope sanitizes")
        };
        let mut pending = self.pending.lock().unwrap();
        if let Event::ItemDelta { item, delta } = &e.event {
            pending
                .entry(*item)
                .or_insert_with(|| (Instant::now(), vec![]))
                .1
                .push(delta.clone());
            return;
        }
        let mut state = (**self.state.load()).clone();
        Self::reduce(&mut state, &e);
        self.state.store(Arc::new(state));
        if let Event::ItemCompleted { item, .. } = e.event {
            pending.remove(&item);
        }
        drop(pending);
        for sub in self.subs.load().iter().filter_map(Weak::upgrade) {
            // Status is transport liveness even for durable-only subscribers.
            // Item deltas/snapshots still obey their ephemeral preference.
            if e.seq.is_some() || sub.ephemeral || matches!(e.event, Event::Status { .. }) {
                sub.push(e.clone());
            }
        }
    }
    pub fn flush_deltas(&self) {
        let mut pending = self.pending.lock().unwrap();
        let ready = pending
            .iter()
            .filter_map(|(i, (at, _))| (at.elapsed() >= Duration::from_millis(50)).then_some(*i))
            .collect::<Vec<_>>();
        if ready.is_empty() {
            return;
        }
        // Copy the growing body once per coalescing interval, never per token.
        let mut state = (**self.state.load()).clone();
        let mut envelopes = vec![];
        for item in ready {
            let (_, deltas) = pending.remove(&item).unwrap();
            if let Some((_, _, body)) = state.open.get_mut(&item) {
                for delta in deltas {
                    body.apply(&delta);
                }
                let e = Envelope {
                    raw: None,
                    ext: Default::default(),
                    native: None,
                    v: PROTOCOL,
                    session: state.hello.meta.session,
                    epoch: state.hello.epoch,
                    seq: None,
                    at: state.hello.head,
                    ts_ms: crate::store::now_ms(),
                    cause: None,
                    event: Event::ItemSnapshot {
                        item,
                        partial: self.redactor.sanitize(body).expect("snapshot redacts"),
                    },
                };
                envelopes.push(e);
            }
        }
        self.state.store(Arc::new(state));
        drop(pending);
        for e in envelopes {
            for sub in self
                .subs
                .load()
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|s| s.ephemeral)
            {
                sub.push(e.clone());
            }
        }
    }
    pub fn approvers(&self) -> usize {
        self.subs
            .load()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|s| !s.closed.load(Ordering::Acquire) && s.approver.load(Ordering::Acquire))
            .count()
    }
    pub fn close(&self) {
        for s in self.subs.load().iter().filter_map(Weak::upgrade) {
            s.closed.store(true, Ordering::Release);
            s.wake();
        }
    }
    pub fn projection(&self) -> Arc<Projection> {
        let pending = self.pending.lock().unwrap();
        let mut state = (**self.state.load()).clone();
        for (item, (_, deltas)) in pending.iter() {
            if let Some((_, _, body)) = state.open.get_mut(item) {
                for delta in deltas {
                    body.apply(delta);
                }
            }
        }
        Arc::new(state)
    }
}
pub(crate) struct Admitted {
    pub env: OpEnvelope,
    pub face: &'static str,
}
#[derive(Clone)]
pub struct InProc {
    pub(crate) hub: Arc<Hub>,
    work: mpsc::Sender<Admitted>,
    control: mpsc::Sender<Admitted>,
    recent: Arc<ArcSwap<Vec<(OpId, Ack)>>>,
    closed: Arc<AtomicBool>,
    faulted: Arc<AtomicBool>,
    face: &'static str,
    unattended: Arc<AtomicBool>,
    notices: Option<mpsc::Sender<crate::engine::Internal>>,
    profile_switch: Option<mpsc::Sender<Admitted>>,
}
/// The fork requests of a session whose forks a front owns (`InProc::owning_forks`).
pub struct ForkRequests(mpsc::Receiver<Admitted>);
impl ForkRequests {
    pub async fn recv(&mut self) -> Option<Fork> {
        loop {
            if let Some(fork) = Fork::from_op(self.0.recv().await?.env.op) {
                return Some(fork);
            }
        }
    }
}
impl InProc {
    /// Replay-only fixture publisher, without an actor or filesystem. Production
    /// admission always uses Host; this source exists only in unattended tests.
    #[cfg(feature = "test-fixtures")]
    pub fn fixture(meta: SessionMeta, epoch: Epoch) -> (Self, impl Fn(Envelope)) {
        let hub = Arc::new(Hub::new(meta, epoch, &[], Set::default()));
        let (work, _) = mpsc::channel(1);
        let (control, _) = mpsc::channel(1);
        let gateway = Self::new(hub.clone(), work, control, OpId::new());
        (gateway, move |event| hub.publish(event))
    }
    /// Seat hosts own profile forks. Keep the normal admission deduplication and
    /// bounded lane, while handing the admitted operation to that owner.
    /// Own this session's forks: every request, from a client's `SetProfile` or from the
    /// session's own actor, arrives on the returned stream, to be answered with `Host::fork`.
    pub fn owning_forks(self) -> (Self, ForkRequests) {
        let (tx, rx) = mpsc::channel(64);
        (self.with_profile_switch(tx), ForkRequests(rx))
    }
    pub(crate) fn with_profile_switch(mut self, tx: mpsc::Sender<Admitted>) -> Self {
        *self.hub.forks.lock().unwrap() = Some(tx.clone());
        self.profile_switch = Some(tx);
        self
    }
    #[cfg(feature = "acp-agent")]
    /// Whether a host owns this session's forks.
    pub(crate) fn can_fork(&self) -> bool {
        self.hub.forks.lock().unwrap().is_some()
    }
    #[cfg(feature = "acp-agent")]
    /// Ask the host that owns this session to fork it. False when no host forks here
    /// (a bare session, a full lane): the caller says so instead of waiting.
    pub(crate) fn ask_fork(&self, fork: Fork) -> bool {
        let Some(lane) = self.hub.forks.lock().unwrap().clone() else {
            return false;
        };
        lane.try_send(Admitted {
            env: OpEnvelope {
                v: PROTOCOL,
                session: self.session(),
                op_id: OpId::new(),
                op: Op::SetProfile {
                    profile: fork.profile,
                    at: fork.at,
                    prompt: fork.prompt,
                    keep: fork.keep,
                },
            },
            face: self.face,
        })
        .is_ok()
    }
    pub(crate) fn profile_switch_sender(&self) -> Option<mpsc::Sender<Admitted>> {
        self.profile_switch.clone()
    }
    pub(crate) fn new(
        hub: Arc<Hub>,
        work: mpsc::Sender<Admitted>,
        control: mpsc::Sender<Admitted>,
        start: OpId,
    ) -> Self {
        // Recovery rebuilds the bounded admission window from durable causes;
        // a lost acknowledgement must not redispatch an already logged turn.
        let mut seen = std::collections::BTreeSet::new();
        let mut recovered: Vec<_> = hub
            .projection()
            .log
            .iter()
            .rev()
            .filter_map(|e| e.cause)
            .filter(|op| seen.insert(*op))
            .take(1024)
            .map(|op_id| {
                (
                    op_id,
                    Ack {
                        op_id,
                        duplicate: false,
                    },
                )
            })
            .collect();
        recovered.reverse();
        if recovered.is_empty() {
            recovered.push((
                start,
                Ack {
                    op_id: start,
                    duplicate: false,
                },
            ));
        }
        Self {
            hub,
            work,
            control,
            recent: Arc::new(ArcSwap::from_pointee(recovered)),
            closed: Arc::new(AtomicBool::new(false)),
            faulted: Arc::new(AtomicBool::new(false)),
            face: "gateway",
            unattended: Arc::new(AtomicBool::new(false)),
            notices: None,
            profile_switch: None,
        }
    }
    pub(crate) fn set_unattended(&self, value: crate::provider::profile::Unattended) {
        self.unattended.store(
            matches!(value, crate::provider::profile::Unattended::Allow),
            Ordering::Release,
        );
    }
    #[cfg(feature = "acp")]
    pub(crate) fn unattended(&self) -> crate::provider::profile::Unattended {
        if self.unattended.load(Ordering::Acquire) {
            crate::provider::profile::Unattended::Allow
        } else {
            crate::provider::profile::Unattended::Deny
        }
    }
    pub(crate) fn with_notices(mut self, tx: mpsc::Sender<crate::engine::Internal>) -> Self {
        self.notices = Some(tx);
        self
    }
    #[cfg(feature = "acp")]
    pub(crate) async fn notice(&self, level: Level, text: String) {
        if let Some(tx) = &self.notices {
            let _ = tx
                .send(crate::engine::Internal::ServiceNotice { level, text })
                .await;
        }
    }
    pub(crate) fn for_face(&self, face: &'static str) -> Self {
        let mut gateway = self.clone();
        gateway.face = face;
        gateway
    }
    pub fn session(&self) -> SessionId {
        self.hub.state.load().hello.meta.session
    }
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.hub.state.load().closed
    }
    pub fn hello(&self) -> Hello {
        self.hub.state.load().hello.clone()
    }
    /// A finished subscription holding one page of older history: the item
    /// events of the last `items` items before `before`, from a cut
    /// ([`cut_before`]). Not registered with the hub, so no live event joins it.
    fn page(&self, before: Seq, items: u32) -> Subscription {
        let state = self.hub.projection();
        let mut hello = state.hello.clone();
        // Seq k sits at log index k - 1.
        let end = (before.0.saturating_sub(1) as usize).min(state.log.len());
        let start = cut_before(&state.log, end, items);
        hello.start = (start > 0)
            .then(|| state.log.get(start).and_then(|e| e.seq))
            .flatten();
        let replay = state
            .log
            .iter()
            .skip(start)
            .take(end - start)
            .filter(|e| item_of(e).is_some())
            .cloned()
            .collect();
        let sub = Arc::new(Subscriber {
            queue: ArrayQueue::new(1),
            terminal: ArcSwapOption::empty(),
            notify: Notify::new(),
            waker: ArcSwapOption::empty(),
            last: AtomicU64::new(0),
            closed: AtomicBool::new(true),
            ephemeral: false,
            approver: AtomicBool::new(false),
            drops: AtomicU64::new(0),
        });
        Subscription {
            history: im::Vector::new(),
            replay_pos: 0,
            cutoff: hello.head,
            hello,
            replay,
            snapshots: VecDeque::new(),
            sub,
            hub: Arc::downgrade(&self.hub),
        }
    }
    pub fn subscribe_version(&self, req: Subscribe, v: Version) -> Result<Subscription, Refused> {
        if !v.is_readable() {
            return Err(Refused::Version { server: PROTOCOL });
        }
        self.subscribe(req)
    }
    pub(crate) fn mark_faulted(&self) {
        self.faulted.store(true, Ordering::Release);
    }
    pub(crate) fn seal(&self) {
        self.closed.store(true, Ordering::Release);
    }
    pub(crate) fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
        self.hub.close();
    }
}
impl Gateway for InProc {
    fn send(&self, op: OpEnvelope) -> Result<Ack, Refused> {
        if !op.v.is_readable() {
            return Err(Refused::Version { server: PROTOCOL });
        }
        if op.session != self.hub.state.load().hello.meta.session {
            return Err(Refused::UnknownSession);
        }
        if self.closed.load(Ordering::Acquire) || self.hub.state.load().closed {
            return Err(Refused::Closed);
        }
        if matches!(op.op, Op::StartSession { .. }) {
            return Err(Refused::SessionExists);
        }
        loop {
            let old = self.recent.load_full();
            if let Some((_, ack)) = old.iter().find(|(id, _)| *id == op.op_id) {
                let mut ack = ack.clone();
                ack.duplicate = true;
                return Ok(ack);
            }
            if matches!(op.op, Op::StartSession { .. }) {
                return Err(Refused::SessionExists);
            }
            let lane = if let Some(switches) = self
                .profile_switch
                .as_ref()
                .filter(|_| matches!(op.op, Op::SetProfile { .. }))
            {
                switches
            } else if matches!(
                op.op,
                Op::Interrupt { .. } | Op::Continue { .. } | Op::ResolveApproval { .. } | Op::Close
            ) {
                &self.control
            } else {
                &self.work
            };
            let permit = lane.try_reserve().map_err(|e| {
                if matches!(e, mpsc::error::TrySendError::Closed(_)) {
                    Refused::Closed
                } else {
                    Refused::Busy
                }
            })?;
            let ack = Ack {
                op_id: op.op_id,
                duplicate: false,
            };
            let mut next = (*old).clone();
            next.push((op.op_id, ack.clone()));
            if next.len() > 1024 {
                next.remove(0);
            }
            let prev = self.recent.compare_and_swap(&old, Arc::new(next));
            if Arc::ptr_eq(&prev, &old) {
                permit.send(Admitted {
                    env: op,
                    face: self.face,
                });
                return Ok(ack);
            }
        }
    }
    fn subscribe(&self, req: Subscribe) -> Result<Subscription, Refused> {
        if req.session != self.hub.state.load().hello.meta.session {
            return Err(Refused::UnknownSession);
        }
        if let Some(before) = req.before {
            return Ok(self.page(before, req.tail.unwrap_or(1)));
        }
        let sub = Arc::new(Subscriber {
            queue: ArrayQueue::new(4096),
            terminal: ArcSwapOption::empty(),
            notify: Notify::new(),
            waker: ArcSwapOption::empty(),
            last: AtomicU64::new(req.after.map(|(_, s)| s.0).unwrap_or(0)),
            closed: AtomicBool::new(false),
            ephemeral: req.ephemeral,
            approver: AtomicBool::new(false),
            drops: AtomicU64::new(0),
        });
        self.hub.subs.rcu(|v| {
            let mut next = v
                .iter()
                .filter(|w| w.strong_count() > 0)
                .cloned()
                .collect::<Vec<_>>();
            next.push(Arc::downgrade(&sub));
            Arc::new(next)
        });
        // Registration precedes the atomic projection read. Live seqs at/below this
        // captured head are filtered at receive, joining replay and live exactly once.
        let state = self.hub.projection();
        let after = req.after.map(|(_, s)| s).unwrap_or(Seq(0));
        let hello = state.hello.clone();
        let mut replay = VecDeque::new();
        let mut snapshots = VecDeque::new();
        let trusted = req
            .after
            .map(|(e, _)| {
                if e > hello.epoch {
                    return Seq(0);
                }
                state
                    .epochs
                    .range((std::ops::Bound::Excluded(e), std::ops::Bound::Unbounded))
                    .next()
                    .map(|(_, seq)| Seq(seq.0.saturating_sub(1)))
                    .unwrap_or(hello.head)
                    .min(hello.head)
            })
            .unwrap_or(hello.head);
        if self.faulted.load(Ordering::Acquire) || req.after.is_some_and(|(_, s)| s > trusted) {
            let e = Envelope {
                raw: None,
                ext: Default::default(),
                native: None,
                v: PROTOCOL,
                session: req.session,
                epoch: hello.epoch,
                seq: None,
                at: hello.head,
                ts_ms: crate::store::now_ms(),
                cause: None,
                event: Event::Reset {
                    epoch: hello.epoch,
                    head: trusted,
                },
            };
            replay.push_back(e);
            sub.closed.store(true, Ordering::Release);
        } else {
            if req.ephemeral {
                for (&item, (_, _, body)) in &state.open {
                    snapshots.push_back(Envelope {
                        raw: None,
                        ext: Default::default(),
                        native: None,
                        v: PROTOCOL,
                        session: req.session,
                        epoch: hello.epoch,
                        seq: None,
                        at: hello.head,
                        ts_ms: crate::store::now_ms(),
                        cause: None,
                        event: Event::ItemSnapshot {
                            item,
                            partial: self.hub.redactor.sanitize(body).expect("snapshot redacts"),
                        },
                    });
                }
            }
            if state.closed {
                sub.closed.store(true, Ordering::Release);
            }
        }
        let reset = !replay.is_empty();
        let history = if reset {
            im::Vector::new()
        } else {
            state.log.clone()
        };
        let mut replay_pos = after.0.min(hello.head.0) as usize;
        let mut hello = hello;
        if let (false, None, Some(tail)) = (reset, req.after, req.tail) {
            replay_pos = cut_before(&history, history.len(), tail);
            hello.start = (replay_pos > 0)
                .then(|| history.get(replay_pos).and_then(|e| e.seq))
                .flatten();
            replay.extend(
                history
                    .iter()
                    .take(replay_pos)
                    .filter(|e| kept_before_tail(e))
                    .cloned(),
            );
        }
        Ok(Subscription {
            history,
            replay_pos,
            cutoff: hello.head,
            hello,
            replay,
            snapshots,
            sub,
            hub: Arc::downgrade(&self.hub),
        })
    }
}

#[cfg(test)]
fn close_fixture() -> (InProc, Envelope) {
    let started: Envelope = serde_json::from_str(
        include_str!("../../tests/fixtures/protocol/all-items.jsonl")
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    let Event::SessionStarted { meta } = &started.event else {
        panic!("fixture session start");
    };
    let hub = Arc::new(Hub::new(
        meta.clone(),
        started.epoch,
        std::slice::from_ref(&started),
        Set::default(),
    ));
    let (work, _) = mpsc::channel(1);
    let (control, _) = mpsc::channel(1);
    let gateway = InProc::new(hub, work, control, OpId::new());
    let mut closed = started;
    closed.raw = None;
    closed.seq = Some(Seq(2));
    closed.at = Seq(2);
    closed.event = Event::SessionClosed;
    (gateway, closed)
}

#[cfg(test)]
mod tail_tests {
    use super::*;

    #[test]
    fn catch_up_starts_at_the_nth_last_item_and_keeps_every_other_event() {
        let log: im::Vector<Envelope> =
            include_str!("../../tests/fixtures/protocol/all-items.jsonl")
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        let starts: Vec<usize> = log
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.event, Event::ItemStarted { .. }))
            .map(|(i, _)| i)
            .collect();
        assert!(starts.len() >= 3, "fixture has items");
        assert_eq!(cut_before(&log, log.len(), 1), *starts.last().unwrap());
        assert_eq!(cut_before(&log, log.len(), 2), starts[starts.len() - 2]);
        // More items asked than exist, or zero: the whole log.
        assert_eq!(cut_before(&log, log.len(), 10_000), 0);
        assert_eq!(cut_before(&log, log.len(), 0), *starts.last().unwrap());
        // Before the cut only item events drop; the session start survives.
        assert!(kept_before_tail(&log[0]));
        assert!(!kept_before_tail(&log[starts[0]]));
    }
}

#[cfg(test)]
mod close_tests {
    use super::*;

    #[test]
    fn close_after_empty_observation_delivers_queued_terminal_before_eof() {
        let (gateway, closed) = close_fixture();
        let hello = gateway.hello();
        let mut sub = gateway
            .subscribe(Subscribe {
                session: gateway.session(),
                after: Some((hello.epoch, hello.head)),
                ephemeral: false,
                tail: None,
                before: None,
            })
            .unwrap();
        // Force the precise held order: empty pop, durable publication, close
        // release, then the receive's closure decision. No timing retry.
        assert!(matches!(
            sub.try_recv_after_empty(|| {
                gateway.hub.publish(closed.clone());
                gateway.mark_closed();
            }),
            TryRecv::Empty
        ));
        let TryRecv::Envelope(event) = sub.try_recv() else {
            panic!("queued durable close must precede EOF");
        };
        assert_eq!(event.session, closed.session);
        assert_eq!(event.seq, closed.seq);
        assert!(matches!(event.event, Event::SessionClosed));
        assert!(matches!(sub.try_recv(), TryRecv::Closed));
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    #[test]
    fn held_capacity_returns_busy_without_an_actor_or_runtime() {
        let session = SessionId::new();
        let meta = SessionMeta {
            vcs: None,
            dream: None,
            source: None,
            session,
            cwd: std::path::PathBuf::new(),
            profile: None,
            fork: None,
            protocol: PROTOCOL,
            harness: env!("CARGO_PKG_VERSION").into(),
            created_ms: 0,
        };
        let hub = Arc::new(Hub::new(meta, Epoch(1), &[], Set::default()));
        let (work, mut work_rx) = mpsc::channel(1);
        let (control, mut control_rx) = mpsc::channel(256);
        let held = work.try_reserve().unwrap();
        let g = InProc::new(hub, work.clone(), control, OpId::new());
        let op = |op| OpEnvelope {
            v: PROTOCOL,
            session,
            op_id: OpId::new(),
            op,
        };
        let input = op(Op::UserTurn {
            blocks: vec![InputBlock::Text { text: "x".into() }],
            mode: TurnMode::Queue,
        });
        let send: fn(&InProc, OpEnvelope) -> Result<Ack, Refused> = Gateway::send;
        assert_eq!(send(&g, input.clone()), Err(Refused::Busy));
        // Independent control admission works while the work reservation is held.
        let interrupt = op(Op::Interrupt { turn: None });
        send(&g, interrupt.clone()).unwrap();
        assert_eq!(control_rx.try_recv().unwrap().env.op_id, interrupt.op_id);
        drop(held);
        send(&g, input.clone()).unwrap();
        assert_eq!(work_rx.try_recv().unwrap().env.op_id, input.op_id);
        let sub: Result<Subscription, Refused> = g.subscribe(Subscribe {
            session,
            after: None,
            ephemeral: false,
            tail: None,
            before: None,
        });
        assert_eq!(sub.unwrap().hello().meta.session, session);
    }
}

#[cfg(test)]
mod window_tests {
    //! A view that opens on the newest items (`tail`) and fetches older ones as
    //! pages (`before`) ends with the transcript a whole-log replay builds.
    use super::*;
    use crate::frontends::gui::model::Transcript;
    use proptest::prelude::*;

    const SESSION: &str = "00000000000000000000000001";

    fn id(n: u64) -> String {
        format!("{:026}", n)
    }
    fn line(seq: u64, event: serde_json::Value) -> Envelope {
        let wire = serde_json::json!({"at": seq, "cause": null, "epoch": 1, "event": event,
            "seq": seq, "session": SESSION, "ts_ms": seq, "v": {"major": 1, "minor": 0}});
        serde_json::from_value(wire).expect("fixture envelope")
    }
    /// A log from `ops`: turns of nested, interleaved items, some never
    /// completed, with context changes between them.
    fn log(ops: &[u8]) -> Vec<Envelope> {
        let mut out = vec![];
        let mut seq = 0;
        let mut next = 100;
        let mut push = |out: &mut Vec<Envelope>, event: serde_json::Value| {
            seq += 1;
            out.push(line(seq, event));
        };
        push(
            &mut out,
            serde_json::json!({"type": "session_started", "meta": {"created_ms": 0,
            "cwd": "/fixture", "fork": null, "harness": "0.1.0", "profile": "scripted",
            "protocol": {"major": 1, "minor": 0}, "session": SESSION}}),
        );
        let mut turn: Option<String> = None;
        let mut open: Vec<String> = vec![];
        for op in ops {
            match op % 8 {
                0 => {
                    if let Some(t) = turn.take() {
                        for item in open.drain(..) {
                            push(&mut out, done(&item));
                        }
                        push(
                            &mut out,
                            serde_json::json!({"type": "turn_ended", "turn": t,
                            "reason": {"reason": "end_turn"}, "usage": null}),
                        );
                    }
                    next += 1;
                    let t = id(next);
                    push(
                        &mut out,
                        serde_json::json!({"type": "turn_started", "turn": t}),
                    );
                    turn = Some(t);
                }
                1 => push(
                    &mut out,
                    serde_json::json!({"type": "context_changed",
                    "mode": format!("m{op}"), "permission_mode": null, "config": null}),
                ),
                2..=4 => {
                    next += 1;
                    let item = id(next);
                    let parent = (op % 3 == 0).then(|| open.last().cloned()).flatten();
                    push(
                        &mut out,
                        serde_json::json!({"type": "item_started", "item": item,
                        "kind": "agent_message", "parent": parent, "turn": turn, "head": null}),
                    );
                    open.push(item);
                }
                5..=6 if !open.is_empty() => {
                    let item = open.remove(usize::from(*op) % open.len());
                    push(&mut out, done(&item));
                }
                // An item that is never completed: interrupted mid-stream.
                7 if !open.is_empty() => {
                    open.remove(0);
                }
                _ => {}
            }
        }
        out
    }
    fn done(item: &str) -> serde_json::Value {
        serde_json::json!({"type": "item_completed", "item": item, "status": {"status": "completed"},
            "body": {"kind": "agent_message", "markdown": format!("text of {item}")}})
    }
    fn gateway(events: &[Envelope]) -> InProc {
        let Event::SessionStarted { meta } = &events[0].event else {
            panic!("log starts with its session");
        };
        let hub = Arc::new(Hub::new(meta.clone(), Epoch(1), events, Set::default()));
        let (work, _) = mpsc::channel(1);
        let (control, _) = mpsc::channel(1);
        InProc::new(hub, work, control, OpId::new())
    }
    fn drain(sub: &mut Subscription, into: &mut Transcript) {
        while let TryRecv::Envelope(e) = sub.try_recv() {
            into.apply(&e);
        }
    }
    fn request(g: &InProc, tail: Option<u32>, before: Option<Seq>) -> Subscribe {
        Subscribe {
            session: g.session(),
            after: None,
            ephemeral: false,
            tail,
            before,
        }
    }
    /// The window, then pages until none is left; the number of pages fetched.
    fn paged(g: &InProc, items: u32) -> (Transcript, usize) {
        let mut sub = g.subscribe(request(g, Some(items), None)).unwrap();
        let mut view = Transcript::default();
        view.hello(g.session(), sub.hello().epoch);
        view.history_start = sub.hello().start;
        drain(&mut sub, &mut view);
        let mut pages = 0;
        while let Some(start) = view.history_start {
            let mut page_sub = g.subscribe(request(g, Some(items), Some(start))).unwrap();
            let mut page = Transcript::default();
            page.hello(g.session(), page_sub.hello().epoch);
            drain(&mut page_sub, &mut page);
            assert!(
                matches!(page_sub.try_recv(), TryRecv::Closed),
                "a page ends"
            );
            let next = page_sub.hello().start;
            assert!(
                next.is_none_or(|n| n < start),
                "pages move back: {next:?} < {start:?}"
            );
            view.prepend(&page, next);
            pages += 1;
            assert!(pages < 10_000, "paging terminates");
        }
        (view, pages)
    }

    /// Transcript frames are large in debug builds; give each case room.
    fn roomy(
        f: impl FnOnce() -> Result<(), TestCaseError> + Send + 'static,
    ) -> Result<(), TestCaseError> {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }
    fn whole_of(g: &InProc, events: &[Envelope]) -> Transcript {
        let mut whole = Transcript::default();
        whole.hello(g.session(), Epoch(1));
        for e in events {
            whole.apply(e);
        }
        whole
    }
    fn rebuilds(ops: Vec<u8>, items: u32) -> Result<(), TestCaseError> {
        let events = log(&ops);
        let g = gateway(&events);
        let whole = whole_of(&g, &events);
        let (view, _) = paged(&g, items);
        prop_assert_eq!(&view.order, &whole.order);
        prop_assert_eq!(&view.items, &whole.items);
        prop_assert_eq!(view, whole);
        Ok(())
    }
    fn window_is_whole(ops: Vec<u8>, items: u32) -> Result<(), TestCaseError> {
        let events = log(&ops);
        let g = gateway(&events);
        let whole = whole_of(&g, &events);
        let mut sub = g.subscribe(request(&g, Some(items), None)).unwrap();
        let mut view = Transcript::default();
        view.hello(g.session(), Epoch(1));
        drain(&mut sub, &mut view);
        // Session, context and turns are whole; every item held is as complete
        // as in the whole log; the newest items are all there.
        prop_assert_eq!(&view.context, &whole.context);
        prop_assert_eq!(&view.turns, &whole.turns);
        prop_assert_eq!(view.cursor, whole.cursor);
        for (id, item) in &view.items {
            prop_assert_eq!(Some(item), whole.items.get(id));
        }
        let held = view.order.len();
        prop_assert!(held >= (items as usize).min(whole.order.len()));
        let tail: Vec<_> = whole.order.iter().skip(whole.order.len() - held).collect();
        prop_assert_eq!(view.order.iter().collect::<Vec<_>>(), tail);
        prop_assert_eq!(sub.hello().start.is_none(), held == whole.order.len());
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]
        #[test]
        fn window_and_pages_rebuild_the_whole_transcript(
            ops in proptest::collection::vec(any::<u8>(), 0..300),
            items in 1u32..12,
        ) {
            roomy(move || rebuilds(ops, items))?;
        }

        #[test]
        fn the_window_holds_whole_items_and_at_least_the_asked_count(
            ops in proptest::collection::vec(any::<u8>(), 0..300),
            items in 1u32..12,
        ) {
            roomy(move || window_is_whole(ops, items))?;
        }
    }

    #[test]
    fn a_cut_never_splits_an_item() {
        // X stands alone, A and B overlap, C stands alone.
        let events = log(&[0, 2, 5, 2, 2, 5, 5, 2, 5]);
        let starts: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.event, Event::ItemStarted { .. }))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(starts.len(), 4);
        let log: im::Vector<Envelope> = events.iter().cloned().collect();
        assert_eq!(cut_before(&log, log.len(), 1), starts[3]);
        assert_eq!(
            cut_before(&log, log.len(), 2),
            starts[1],
            "B alone would cut A"
        );
        assert_eq!(cut_before(&log, log.len(), 3), starts[1]);
        assert_eq!(cut_before(&log, starts[3], 1), starts[1]);
        // Nothing older than the cut: the whole prefix, so the view stops asking.
        assert_eq!(cut_before(&log, log.len(), 4), 0);
        assert_eq!(cut_before(&log, starts[1], 1), 0);
    }

    /// `BBOXY_OLD_SESSION=<session.jsonl> cargo test --release --features embedded
    /// --lib old_session_opens_on_its_window -- --ignored --nocapture`
    #[cfg(feature = "embedded")]
    #[tokio::test]
    #[ignore = "wall-clock measurement on a real session log, never make test"]
    async fn old_session_opens_on_its_window() {
        use crate::frontends::gui::{bridge::WINDOW_ITEMS, view::Preparer};
        let Some(path) = std::env::var_os("BBOXY_OLD_SESSION") else {
            println!("UNMEASURED: BBOXY_OLD_SESSION unset");
            return;
        };
        let started = std::time::Instant::now();
        let events: Vec<Envelope> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let parsed = started.elapsed();
        let g = gateway(&events);
        let clock = std::time::Instant::now();
        let mut sub = g.subscribe(request(&g, Some(WINDOW_ITEMS), None)).unwrap();
        let mut window = Transcript::default();
        window.hello(g.session(), sub.hello().epoch);
        drain(&mut sub, &mut window);
        let folded = clock.elapsed();
        let whole = whole_of(&g, &events);
        // Preparation runs where the GUI runs it: on the blocking pool.
        let time = |t: Transcript| {
            crate::runtime::blocking(move || {
                let clock = std::time::Instant::now();
                Preparer::default()
                    .prepare(std::sync::Arc::new(t), 1120.)
                    .unwrap();
                clock.elapsed()
            })
        };
        let (window_items, whole_items) = (window.order.len(), whole.order.len());
        let w = time(window).await;
        let a = time(whole).await;
        println!(
            "events {} parsed {parsed:?}; window {window_items} items folded {folded:?} prepared {w:?}; whole {whole_items} items prepared {a:?}",
            events.len()
        );
    }

    #[tokio::test]
    async fn a_page_over_the_socket_is_the_page_in_process_and_ends() {
        let events = log(&[0, 2, 5, 2, 2, 6, 5, 0, 2, 5, 2, 5, 1, 2, 5]);
        let g = gateway(&events);
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("gateway.sock");
        let server = unix::UnixServer::bind(socket.clone(), g.clone())
            .await
            .unwrap();
        let mut window = g.subscribe(request(&g, Some(1), None)).unwrap();
        let start = window.hello().start.expect("older history");
        let fold = |sub: &mut Subscription| {
            let mut page = Transcript::default();
            page.hello(g.session(), Epoch(1));
            drain(sub, &mut page);
            page
        };
        let near = fold(&mut g.subscribe(request(&g, Some(2), Some(start))).unwrap());
        let (_client, mut remote) =
            unix::UnixClient::connect(&socket, request(&g, Some(2), Some(start)))
                .await
                .unwrap();
        assert_eq!(
            remote.hello().start,
            g.subscribe(request(&g, Some(2), Some(start)))
                .unwrap()
                .hello()
                .start
        );
        let mut far = Transcript::default();
        far.hello(g.session(), Epoch(1));
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(e) = remote.recv().await {
                far.apply(&e);
            }
        })
        .await;
        assert!(ended.is_ok(), "a page ends its connection");
        assert!(!near.order.is_empty());
        assert_eq!(far.order, near.order);
        assert_eq!(far.items, near.items);
        drop(window.try_recv());
        server.close().await.unwrap();
    }

    #[test]
    fn a_page_takes_no_live_event_and_ends() {
        let events = log(&[0, 2, 5, 2, 5, 2, 5, 0, 2, 5]);
        let g = gateway(&events);
        let head = g.hello().head;
        let mut page = g.subscribe(request(&g, Some(1), Some(head))).unwrap();
        let mut later = events.last().unwrap().clone();
        later.seq = Some(Seq(head.0 + 1));
        later.at = Seq(head.0 + 1);
        g.hub.publish(later);
        let mut seen = vec![];
        while let TryRecv::Envelope(e) = page.try_recv() {
            seen.push(e.seq.unwrap());
        }
        assert!(matches!(page.try_recv(), TryRecv::Closed));
        assert!(
            !seen.is_empty() && seen.iter().all(|s| *s < head),
            "{seen:?}"
        );
    }
}
