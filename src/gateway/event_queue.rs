//! The events waiting to be cached and published, in one queue per route.
//!
//! The shard runners push every event to the queue of its [`Route`] (a guild,
//! or a DM channel), and the workers (see [`super::worker`]) take them out.
//! One worker at a time has events of a route, so the events of a guild are
//! processed in gateway order, and routes take turns, so a guild that is slow
//! or busy delays its own events only.
//!
//! A worker takes the events of a route in runs of up to [`MAX_RUN`]: the next
//! one, and those behind it whose cache updates cannot affect each other's, as
//! each touches nothing or a key of its own ([`cache::only_key`]). It applies
//! a run's cache updates at the same time, so a busy guild does not wait for
//! one Redis round trip after the other.
//!
//! No queue has a length limit. What is bounded is the memory the payloads of
//! each shard take ([`EventQueues::backlog`]): past its limit the runner stops
//! reading until the workers caught up (see [`super::runner`]). Discord sends
//! all the members of a guild at once, hundreds of MB for a very large one, so
//! member chunks wait compressed and are parsed only when their turn comes
//! ([`EventQueues::push_chunk`]).

use super::{payload::Route, worker::Job};
use crate::{cache, util::Throttle};

use std::{
    collections::{hash_map::Entry, HashMap, HashSet, VecDeque},
    sync::{Mutex, MutexGuard, PoisonError},
};
use tokio::sync::{Notify, Semaphore};
use tracing::warn;

/// A route with this many events waiting is logged: its events are published
/// late, while those of other routes are not.
pub const LONG_QUEUE: usize = 1024;

/// The most events of a route a worker takes at once. With Redis a few
/// hundred microseconds away, a busy guild's rate grows little past it.
pub const MAX_RUN: usize = 32;

/// The zstd level of waiting member chunks: the fastest regular one, as the
/// shard runner compresses them.
const PACK_LEVEL: i32 = 1;

/// What a shard has queued: its events that are not published yet, including
/// those a worker is processing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Backlog {
    /// How many events.
    pub events: usize,
    /// The bytes their payloads take, compressed for member chunks. The typed
    /// events of the others come on top.
    pub bytes: usize,
}

/// The events a worker took out of a queue at once, in order. The route gives
/// out its next ones only after [`EventQueues::finish`] got `turn` back.
pub(super) struct Taken {
    pub jobs: Vec<Waiting>,
    pub turn: Turn,
}

/// An event in a queue.
#[derive(Debug)]
pub(super) enum Waiting {
    /// One as the runner made it.
    Job(Job),
    /// A `GUILD_MEMBERS_CHUNK`, which is not parsed yet. The job's `json` is
    /// empty meanwhile.
    Chunk(Job, Packed),
}

impl Waiting {
    fn job(&self) -> &Job {
        match self {
            Self::Job(job) | Self::Chunk(job, _) => job,
        }
    }

    /// The bytes the payload takes.
    fn size(&self) -> usize {
        match self {
            Self::Job(job) => job.json.len(),
            Self::Chunk(_, packed) => packed.size(),
        }
    }
}

/// A payload that takes less memory while it waits.
#[derive(Debug)]
pub(super) enum Packed {
    Compressed {
        bytes: Box<[u8]>,
        /// The length of the payload.
        length: usize,
    },
    /// As it came: zstd failed.
    Plain(String),
}

impl Packed {
    fn new(json: String) -> Self {
        let mut bytes = Vec::with_capacity(zstd_safe::compress_bound(json.len()));
        match zstd_safe::compress(&mut bytes, json.as_bytes(), PACK_LEVEL) {
            Ok(_) => Self::Compressed {
                bytes: bytes.into_boxed_slice(),
                length: json.len(),
            },
            Err(_) => Self::Plain(json),
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Compressed { bytes, .. } => bytes.len(),
            Self::Plain(json) => json.len(),
        }
    }

    /// The payload, or `None` when it cannot be restored, which only broken
    /// memory explains.
    pub(super) fn unpack(self) -> Option<String> {
        match self {
            Self::Compressed { bytes, length } => {
                let mut json = Vec::with_capacity(length);
                zstd_safe::decompress(&mut json, &bytes).ok()?;
                String::from_utf8(json).ok()
            }
            Self::Plain(json) => Some(json),
        }
    }
}

/// What [`EventQueues::finish`] needs to know of processed events.
pub(super) struct Turn {
    route: Route,
    /// The shard of each event and the bytes its payload took. Events without a guild of
    /// several shards share a route.
    sizes: Vec<(u32, usize)>,
}

/// What of the cache the update of a job reads and writes.
enum Touches {
    /// Nothing: the job has no event to cache, so it is only published.
    Nothing,
    /// This key only (see [`cache::only_key`]).
    Key(String),
    /// More keys, or keys that depend on what is cached.
    More,
}

fn touches(waiting: &Waiting) -> Touches {
    let Waiting::Job(job) = waiting else {
        return Touches::More;
    };
    let Some(event) = &job.event else {
        return Touches::Nothing;
    };
    match cache::only_key(event) {
        Some(key) => Touches::Key(key),
        None => Touches::More,
    }
}

/// Take the next run of events out of a route's queue: the first one, and up
/// to [`MAX_RUN`] in all of those right behind it that touch nothing or a key
/// no other event of the run touches. Their cache updates can then run at the
/// same time and still read and write what they would one after the other. An
/// event that may touch more keys is taken alone, and ends a run before it.
/// `None` when the queue is empty.
fn take_run(queue: &mut VecDeque<Waiting>) -> Option<Vec<Waiting>> {
    let first = queue.pop_front()?;
    let mut keys = HashSet::new();
    match touches(&first) {
        Touches::More => return Some(vec![first]),
        Touches::Key(key) => {
            keys.insert(key);
        }
        Touches::Nothing => {}
    }

    let mut run = vec![first];
    while run.len() < MAX_RUN {
        let joins = match queue.front().map(touches) {
            Some(Touches::Nothing) => true,
            Some(Touches::Key(key)) => keys.insert(key),
            Some(Touches::More) | None => false,
        };
        if !joins {
            break;
        }
        run.extend(queue.pop_front());
    }
    Some(run)
}

#[derive(Default)]
struct State {
    /// The waiting events of every route that has some waiting or one being
    /// processed. The others have no entry, so idle guilds cost nothing.
    routes: HashMap<Route, VecDeque<Waiting>>,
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
        self.add(route, Waiting::Job(job))
    }

    /// [`EventQueues::push`] for a `GUILD_MEMBERS_CHUNK`: it waits
    /// compressed, and the worker that takes it parses it for the cache, so
    /// the job needs no `event`.
    pub fn push_chunk(&self, route: Route, mut job: Job) -> Backlog {
        let packed = Packed::new(std::mem::take(&mut job.json));
        self.add(route, Waiting::Chunk(job, packed))
    }

    fn add(&self, route: Route, event: Waiting) -> Backlog {
        let shard = event.job().shard;
        let mut state = self.state();

        let backlog = state.backlogs.entry(shard).or_default();
        backlog.events += 1;
        backlog.bytes += event.size();
        let backlog = *backlog;

        let waiting = match state.routes.entry(route) {
            Entry::Occupied(mut queue) => {
                queue.get_mut().push_back(event);
                queue.get().len()
            }
            Entry::Vacant(entry) => {
                entry.insert(VecDeque::from([event]));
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

    /// The next run of events (see [`take_run`]) of the route whose turn it
    /// is, once there is one. `None` once the queues are closed and every
    /// event was processed.
    pub(super) async fn take(&self) -> Option<Taken> {
        self.ready.acquire().await.ok()?.forget();

        let mut state = self.state();
        let route = state.ready.pop_front()?;
        let jobs = take_run(state.routes.get_mut(&route)?)?;
        let sizes = jobs
            .iter()
            .map(|event| (event.job().shard, event.size()))
            .collect();
        Some(Taken {
            jobs,
            turn: Turn { route, sizes },
        })
    }

    /// The events of `turn` were processed: its route's next run may be
    /// taken, after one of every other route that is waiting.
    pub(super) fn finish(&self, turn: &Turn) {
        let mut state = self.state();

        for &(shard, bytes) in &turn.sizes {
            if let Some(backlog) = state.backlogs.get_mut(&shard) {
                backlog.events -= 1;
                backlog.bytes -= bytes;
            }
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
    use crate::gateway::runner::parse_event;
    use std::{sync::Arc, time::Duration};
    use twilight_model::{
        gateway::{event::Event, payload::incoming::GuildDelete},
        id::Id,
    };

    const BUSY: Route = Route::Guild(1);
    const QUIET: Route = Route::Guild(2);

    /// A job of `shard` whose payload has `bytes` bytes, without a typed
    /// event: it touches nothing in the cache.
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

    /// A job whose cache update may touch any key, so it is taken alone.
    fn alone(seq: u64) -> Job {
        let event = Event::GuildDelete(GuildDelete {
            id: Id::new(1),
            unavailable: Some(true),
        });
        Job {
            event: Some(event),
            ..job(0, seq, 1)
        }
    }

    /// A presence update of `user`, whose cache update touches only that
    /// user's presence.
    fn presence(seq: u64, user: u64) -> Job {
        let json = format!(
            r#"{{"op":0,"t":"PRESENCE_UPDATE","s":{seq},"d":{{"guild_id":"1","user":{{"id":"{user}"}},"status":"online","activities":[],"client_status":{{}}}}}}"#
        );
        Job {
            event: parse_event(&json).unwrap(),
            ..job(0, seq, 1)
        }
    }

    /// The next run if there is one now.
    async fn take_now(queues: &EventQueues) -> Option<Taken> {
        tokio::time::timeout(Duration::from_millis(20), queues.take())
            .await
            .ok()
            .flatten()
    }

    fn seqs(taken: &Taken) -> Vec<u64> {
        taken
            .jobs
            .iter()
            .filter_map(|event| event.job().seq)
            .collect()
    }

    /// The first sequence of the next run if there is one now.
    async fn seq_now(queues: &EventQueues) -> Option<u64> {
        take_now(queues)
            .await
            .and_then(|taken| taken.jobs[0].job().seq)
    }

    /// The next run of a route is given out only once the one before it was
    /// processed, however many workers ask.
    #[tokio::test]
    async fn a_route_gives_out_one_run_at_a_time() {
        let queues = EventQueues::default();
        for seq in 1..=3 {
            queues.push(BUSY, alone(seq));
        }

        for seq in 1..=3 {
            let taken = take_now(&queues).await.expect("the next event");
            assert_eq!(seqs(&taken), [seq]);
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

    /// A run takes the events behind the first one up to the first that
    /// touches a key of the run again.
    #[tokio::test]
    async fn a_run_ends_before_an_event_of_a_key_it_has() {
        let queues = EventQueues::default();
        queues.push(BUSY, presence(1, 10));
        queues.push(BUSY, presence(2, 11));
        queues.push(BUSY, job(0, 3, 1));
        queues.push(BUSY, presence(4, 10));
        queues.push(BUSY, presence(5, 12));

        let first = take_now(&queues).await.expect("a run");
        assert_eq!(seqs(&first), [1, 2, 3]);
        queues.finish(&first.turn);
        let second = take_now(&queues).await.expect("the next run");
        assert_eq!(seqs(&second), [4, 5]);
    }

    /// An event that may touch more keys is not taken with others.
    #[tokio::test]
    async fn an_event_that_may_touch_more_keys_runs_alone() {
        let queues = EventQueues::default();
        queues.push(BUSY, presence(1, 10));
        queues.push(BUSY, alone(2));
        queues.push(BUSY, presence(3, 11));

        for expected in [[1], [2], [3]] {
            let taken = take_now(&queues).await.expect("a run");
            assert_eq!(seqs(&taken), expected);
            queues.finish(&taken.turn);
        }
    }

    /// A route with many events waiting does not hold up the others: routes
    /// take turns, one run of at most `MAX_RUN` events each.
    #[tokio::test]
    async fn routes_take_turns() {
        let queues = EventQueues::default();
        for seq in 1..=LONG_QUEUE as u64 * 2 {
            queues.push(BUSY, job(0, seq, 1));
        }
        queues.push(QUIET, job(0, 9000, 1));
        queues.push(Route::Unrouted, job(0, 9001, 1));

        let mut runs = Vec::new();
        for _ in 0..5 {
            let taken = take_now(&queues).await.expect("a run");
            runs.push((seqs(&taken)[0], taken.jobs.len()));
            queues.finish(&taken.turn);
        }
        assert_eq!(
            runs,
            [
                (1, MAX_RUN),
                (9000, 1),
                (9001, 1),
                (33, MAX_RUN),
                (65, MAX_RUN)
            ]
        );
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

        let taken = take_now(&queues).await.expect("the first run");
        assert_eq!(seqs(&taken), [1, 2]);
        assert_eq!(queues.backlog(0), backlog(2, 120), "still in memory");
        queues.finish(&taken.turn);
        assert_eq!(queues.backlog(0), Backlog::default());
        assert_eq!(queues.backlog(1), backlog(1, 3));
    }

    /// Events without a guild of several shards share a route, and a run
    /// counts against each event's shard.
    #[tokio::test]
    async fn a_run_counts_against_the_shard_of_each_event() {
        let queues = EventQueues::default();
        queues.push(Route::Unrouted, job(0, 1, 10));
        queues.push(Route::Unrouted, job(1, 2, 20));

        let taken = take_now(&queues).await.expect("a run");
        assert_eq!(seqs(&taken), [1, 2]);
        queues.finish(&taken.turn);
        assert_eq!(queues.backlog(0), Backlog::default());
        assert_eq!(queues.backlog(1), Backlog::default());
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
        let first = take_now(&queues).await.expect("the first run");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished(), "taken is not processed");

        queues.finish(&first.turn);
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("resolves once the first run was processed")
            .unwrap();
    }

    /// Closing lets the workers take what is queued, also what waits for an
    /// event that is still being processed, and only then stops them.
    #[tokio::test]
    async fn closed_queues_are_drained_before_the_workers_stop() {
        let queues = EventQueues::default();
        queues.push(BUSY, alone(1));
        queues.push(BUSY, alone(2));
        let first = take_now(&queues).await.expect("the first event");
        queues.close();

        let pending = tokio::time::timeout(Duration::from_millis(20), queues.take()).await;
        assert!(pending.is_err(), "the second event is still to come");
        queues.finish(&first.turn);
        let second = queues.take().await.expect("the second event");
        assert_eq!(seqs(&second), [2]);
        queues.finish(&second.turn);
        assert!(queues.take().await.is_none());

        let idle = EventQueues::default();
        idle.close();
        assert!(idle.take().await.is_none(), "nothing was queued");
    }

    /// A member chunk waits compressed, counts as that, is taken alone and
    /// comes out as it went in.
    #[tokio::test]
    async fn a_member_chunk_waits_compressed() {
        let queues = EventQueues::default();
        let json = "members ".repeat(10_000);
        let chunk = Job {
            json: json.clone(),
            ..job(0, 1, 0)
        };
        let backlog = queues.push_chunk(BUSY, chunk);
        assert!(backlog.bytes < json.len() / 10, "{backlog:?}");
        queues.push(BUSY, job(0, 2, 1));

        let mut taken = take_now(&queues).await.expect("the chunk");
        assert_eq!(seqs(&taken), [1]);
        let Some(Waiting::Chunk(_, packed)) = taken.jobs.pop() else {
            panic!("not a chunk");
        };
        assert_eq!(packed.unpack(), Some(json));

        queues.finish(&taken.turn);
        assert_eq!(queues.backlog(0).bytes, 1, "the size it was counted as");
    }

    #[test]
    fn a_broken_packed_payload_is_not_restored() {
        let broken = Packed::Compressed {
            bytes: Box::from([1, 2, 3]),
            length: 10,
        };
        assert_eq!(broken.unpack(), None);
        let plain = Packed::Plain("as it came".to_owned());
        assert_eq!(plain.size(), 10);
        assert_eq!(plain.unpack().as_deref(), Some("as it came"));
    }
}
