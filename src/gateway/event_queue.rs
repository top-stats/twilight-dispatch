//! The events waiting to be cached and published, in one queue per route.
//!
//! The shard runners push every event to the queue of its [`Route`] (a guild,
//! or a DM channel), and the workers (see [`super::worker`]) take them out.
//! One worker at a time has an event of a route, so the events of a guild are
//! processed in gateway order, and routes take turns, one event each, so a
//! guild that is slow or busy delays its own events only.
//!
//! No queue has a length limit. What is bounded is the payload bytes each
//! shard has queued ([`EventQueues::backlog`]): past its limit the runner
//! stops reading until the workers caught up (see [`super::runner`]).

use super::{payload::Route, worker::Job};
use crate::util::Throttle;

use std::{
    collections::{hash_map::Entry, HashMap, VecDeque},
    sync::{Mutex, MutexGuard, PoisonError},
};
use tokio::sync::{Notify, Semaphore};
use tracing::warn;

/// A route with this many events waiting is logged: its events are published
/// late, while those of other routes are not.
pub const LONG_QUEUE: usize = 1024;

/// What a shard has queued: its events that are not published yet, including
/// those a worker is processing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Backlog {
    /// How many events.
    pub events: usize,
    /// The bytes of their raw payloads. Their typed events come on top.
    pub bytes: usize,
}

/// An event a worker took out of its queue. The route gives out its next one
/// only after [`EventQueues::finish`] got `turn` back.
pub(super) struct Taken {
    pub job: Job,
    pub turn: Turn,
}

/// What [`EventQueues::finish`] needs to know of a processed event.
pub(super) struct Turn {
    route: Route,
    shard: u32,
    bytes: usize,
}

#[derive(Default)]
struct State {
    /// The waiting events of every route that has some waiting or one being
    /// processed. The others have no entry, so idle guilds cost nothing.
    routes: HashMap<Route, VecDeque<Job>>,
    /// The routes whose next event may be taken, in the order of their turns.
    ready: VecDeque<Route>,
    backlogs: HashMap<u32, Backlog>,
    closed: bool,
}

/// The queues the shard runners of a process fill and its workers drain.
pub struct EventQueues {
    state: Mutex<State>,
    /// One permit per route in `State::ready`; closed once the queues are
    /// closed and empty, which stops the workers.
    ready: Semaphore,
    /// Notified whenever an event was processed.
    processed: Notify,
    /// Throttles the warnings about long queues.
    long_queues: Throttle,
}

impl Default for EventQueues {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            ready: Semaphore::new(0),
            processed: Notify::new(),
            long_queues: Throttle::default(),
        }
    }
}

impl EventQueues {
    /// Queue `job` behind the other events of `route` and return what its
    /// shard has queued now. Never waits: the caller keeps that within bounds.
    pub fn push(&self, route: Route, job: Job) -> Backlog {
        let shard = job.shard;
        let mut state = self.state();

        let backlog = state.backlogs.entry(shard).or_default();
        backlog.events += 1;
        backlog.bytes += job.json.len();
        let backlog = *backlog;

        let waiting = match state.routes.entry(route) {
            Entry::Occupied(mut queue) => {
                queue.get_mut().push_back(job);
                queue.get().len()
            }
            Entry::Vacant(entry) => {
                entry.insert(VecDeque::from([job]));
                state.ready.push_back(route);
                self.ready.add_permits(1);
                1
            }
        };
        drop(state);

        if waiting == LONG_QUEUE {
            if let Some(suppressed) = self.long_queues.check() {
                warn!(
                    "[Shard {}] {} events of {} are waiting; they are published late ({} similar suppressed)",
                    shard, waiting, route, suppressed
                );
            }
        }
        backlog
    }

    /// The next event of the route whose turn it is, once there is one.
    /// `None` once the queues are closed and every event was processed.
    pub(super) async fn take(&self) -> Option<Taken> {
        self.ready.acquire().await.ok()?.forget();

        let mut state = self.state();
        let route = state.ready.pop_front()?;
        let job = state.routes.get_mut(&route)?.pop_front()?;
        let turn = Turn {
            route,
            shard: job.shard,
            bytes: job.json.len(),
        };
        Some(Taken { job, turn })
    }

    /// The event of `turn` was processed: its route's next event may be
    /// taken, after one of every other route that is waiting.
    pub(super) fn finish(&self, turn: &Turn) {
        let mut state = self.state();

        if let Some(backlog) = state.backlogs.get_mut(&turn.shard) {
            backlog.events -= 1;
            backlog.bytes -= turn.bytes;
        }

        if state
            .routes
            .get(&turn.route)
            .is_some_and(VecDeque::is_empty)
        {
            state.routes.remove(&turn.route);
            self.stop_when_drained(&state);
        } else {
            state.ready.push_back(turn.route);
            self.ready.add_permits(1);
        }
        drop(state);

        self.processed.notify_waiters();
    }

    /// Nothing is pushed any more: the workers process what is queued, then
    /// stop.
    pub fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        self.stop_when_drained(&state);
    }

    /// What `shard` has queued.
    pub fn backlog(&self, shard: u32) -> Backlog {
        self.state()
            .backlogs
            .get(&shard)
            .copied()
            .unwrap_or_default()
    }

    /// The route with the most events waiting, and how many. `None` when no
    /// event waits.
    pub fn longest(&self) -> Option<(Route, usize)> {
        self.state()
            .routes
            .iter()
            .map(|(route, queue)| (*route, queue.len()))
            .filter(|(_, waiting)| *waiting > 0)
            .max_by_key(|(_, waiting)| *waiting)
    }

    /// Resolves once `shard` has at most `bytes` of payloads queued.
    pub async fn drained_to(&self, shard: u32, bytes: usize) {
        loop {
            // Created before the check, so it sees every event processed
            // after it.
            let processed = self.processed.notified();
            if self.backlog(shard).bytes <= bytes {
                return;
            }
            processed.await;
        }
    }

    fn stop_when_drained(&self, state: &State) {
        if state.closed && state.routes.is_empty() {
            self.ready.close();
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing panics while the lock is held, so the state is consistent.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Duration};

    const BUSY: Route = Route::Guild(1);
    const QUIET: Route = Route::Guild(2);

    /// A job of `shard` whose payload has `bytes` bytes.
    fn job(shard: u32, seq: u64, bytes: usize) -> Job {
        Job {
            shard,
            seq: Some(seq),
            token: None,
            session: None,
            json: "x".repeat(bytes),
            event: None,
        }
    }

    /// The next event if there is one now.
    async fn take_now(queues: &EventQueues) -> Option<Taken> {
        tokio::time::timeout(Duration::from_millis(20), queues.take())
            .await
            .ok()
            .flatten()
    }

    async fn seq_now(queues: &EventQueues) -> Option<u64> {
        take_now(queues).await.and_then(|taken| taken.job.seq)
    }

    /// The next event of a route is given out only once the one before it was
    /// processed, however many workers ask.
    #[tokio::test]
    async fn a_route_gives_out_one_event_at_a_time() {
        let queues = EventQueues::default();
        for seq in 1..=3 {
            queues.push(BUSY, job(0, seq, 1));
        }

        for seq in 1..=3 {
            let taken = take_now(&queues).await.expect("the next event");
            assert_eq!(taken.job.seq, Some(seq));
            assert_eq!(seq_now(&queues).await, None, "before {seq} was processed");
            queues.finish(&taken.turn);
        }
        assert_eq!(seq_now(&queues).await, None);
    }

    /// An event pushed while the only one of its route is processed waits for
    /// it too.
    #[tokio::test]
    async fn an_event_waits_for_the_one_being_processed() {
        let queues = EventQueues::default();
        queues.push(BUSY, job(0, 1, 1));
        let first = take_now(&queues).await.expect("the first event");

        queues.push(BUSY, job(0, 2, 1));
        assert_eq!(seq_now(&queues).await, None);
        queues.finish(&first.turn);
        assert_eq!(seq_now(&queues).await, Some(2));
    }

    /// A route with many events waiting does not hold up the others: routes
    /// take turns.
    #[tokio::test]
    async fn routes_take_turns() {
        let queues = EventQueues::default();
        for seq in 1..=LONG_QUEUE as u64 * 2 {
            queues.push(BUSY, job(0, seq, 1));
        }
        queues.push(QUIET, job(0, 9000, 1));
        queues.push(Route::Unrouted, job(0, 9001, 1));

        let mut order = Vec::new();
        for _ in 0..5 {
            let taken = take_now(&queues).await.expect("an event");
            order.push(taken.job.seq.unwrap());
            queues.finish(&taken.turn);
        }
        assert_eq!(order, [1, 9000, 9001, 2, 3]);
    }

    /// The backlog of a shard counts its events until they were processed,
    /// not only until a worker took them, and not those of other shards.
    #[tokio::test]
    async fn the_backlog_counts_unprocessed_events_per_shard() {
        let queues = EventQueues::default();
        queues.push(BUSY, job(0, 1, 100));
        queues.push(BUSY, job(0, 2, 20));
        queues.push(QUIET, job(1, 3, 3));
        let backlog = |events, bytes| Backlog { events, bytes };
        assert_eq!(queues.backlog(0), backlog(2, 120));
        assert_eq!(queues.backlog(1), backlog(1, 3));
        assert_eq!(queues.backlog(2), Backlog::default());

        let taken = take_now(&queues).await.expect("the first event");
        assert_eq!(queues.backlog(0), backlog(2, 120), "still in memory");
        queues.finish(&taken.turn);
        assert_eq!(queues.backlog(0), backlog(1, 20));
    }

    #[tokio::test]
    async fn longest_names_the_route_that_is_behind() {
        let queues = EventQueues::default();
        assert_eq!(queues.longest(), None);
        queues.push(QUIET, job(0, 1, 1));
        for seq in 2..=4 {
            queues.push(BUSY, job(0, seq, 1));
        }
        assert_eq!(queues.longest(), Some((BUSY, 3)));

        // One being processed does not wait.
        let queues = EventQueues::default();
        queues.push(BUSY, job(0, 1, 1));
        let _taken = take_now(&queues).await.expect("the event");
        assert_eq!(queues.longest(), None);
    }

    /// `drained_to` waits for events to be processed, down to the bytes asked
    /// for, and only for those of its shard.
    #[tokio::test]
    async fn drained_to_waits_for_the_shards_events() {
        let queues = Arc::new(EventQueues::default());
        queues.push(BUSY, job(0, 1, 10));
        queues.push(BUSY, job(0, 2, 10));
        queues.push(QUIET, job(1, 3, 1000));
        queues.drained_to(0, 20).await;

        let waiting = tokio::spawn({
            let queues = queues.clone();
            async move { queues.drained_to(0, 10).await }
        });
        let first = take_now(&queues).await.expect("the first event");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished(), "taken is not processed");

        queues.finish(&first.turn);
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("resolves once the first event was processed")
            .unwrap();
    }

    /// Closing lets the workers take what is queued, also what waits for an
    /// event that is still being processed, and only then stops them.
    #[tokio::test]
    async fn closed_queues_are_drained_before_the_workers_stop() {
        let queues = EventQueues::default();
        queues.push(BUSY, job(0, 1, 1));
        queues.push(BUSY, job(0, 2, 1));
        let first = take_now(&queues).await.expect("the first event");
        queues.close();

        let pending = tokio::time::timeout(Duration::from_millis(20), queues.take()).await;
        assert!(pending.is_err(), "the second event is still to come");
        queues.finish(&first.turn);
        let second = queues.take().await.expect("the second event");
        assert_eq!(second.job.seq, Some(2));
        queues.finish(&second.turn);
        assert!(queues.take().await.is_none());

        let idle = EventQueues::default();
        idle.close();
        assert!(idle.take().await.is_none(), "nothing was queued");
    }
}
