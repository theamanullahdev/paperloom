//! What runs the app's work behind the window: timers, and messages from the
//! threads that load things. One thread, asleep until something is due.
//!
//! iced would bring tokio for this, which starts a thread for every processor
//! core and keeps them.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use iced::futures::Stream;
use iced::Subscription;

static DUE: Mutex<Due> = Mutex::new(Due { ready: VecDeque::new(), alarms: BinaryHeap::new(), set: 0 });
static CHANGED: Condvar = Condvar::new();

struct Due {
    ready: VecDeque<Arc<Job>>,
    /// The next one to ring is on top.
    alarms: BinaryHeap<Reverse<Alarm>>,
    /// How many alarms were ever set: tells apart two for the same moment.
    set: u64,
}

fn due() -> MutexGuard<'static, Due> {
    DUE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Job {
    work: Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>,
    /// Already waiting to be run.
    queued: AtomicBool,
}

impl Wake for Job {
    fn wake(self: Arc<Self>) {
        if !self.queued.swap(true, Ordering::AcqRel) {
            due().ready.push_back(self);
            CHANGED.notify_one();
        }
    }
}

impl Job {
    fn run(self: Arc<Self>) {
        // Cleared first: being woken while it runs means running once more.
        self.queued.store(false, Ordering::Release);
        let waker = Waker::from(self.clone());
        let mut work = self.work.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(future) = work.as_mut() else { return };
        // One job that panics (the log has it) doesn't take the others with it.
        let done = catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(&mut Context::from_waker(&waker)).is_ready())).unwrap_or(true);
        if done {
            *work = None;
        }
    }
}

struct Alarm {
    at: Instant,
    number: u64,
    waker: Waker,
}

impl Ord for Alarm {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.at, self.number).cmp(&(other.at, other.number))
    }
}

impl PartialOrd for Alarm {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Alarm {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Alarm {}

/// The one thread everything here runs on.
fn work() {
    let mut due = due();
    loop {
        let now = Instant::now();
        let ringing = due.alarms.peek().is_some_and(|Reverse(alarm)| alarm.at <= now);
        if let Some(Reverse(alarm)) = ringing.then(|| due.alarms.pop()).flatten() {
            drop(due);
            alarm.waker.wake();
        } else if let Some(job) = due.ready.pop_front() {
            drop(due);
            job.run();
        } else {
            let nap = due.alarms.peek().map(|Reverse(alarm)| alarm.at - now);
            due = match nap {
                Some(nap) => CHANGED.wait_timeout(due, nap).unwrap_or_else(|poisoned| poisoned.into_inner()).0,
                None => CHANGED.wait(due).unwrap_or_else(|poisoned| poisoned.into_inner()),
            };
            continue;
        }
        due = self::due();
    }
}

/// Handed to iced as the thing to run its background work with.
pub struct Background;

impl iced::Executor for Background {
    fn new() -> std::io::Result<Self> {
        static START: Once = Once::new();
        let mut started = Ok(());
        START.call_once(|| started = std::thread::Builder::new().name("paperloom-background".into()).spawn(work).map(|_| ()));
        started.map(|()| Self)
    }

    fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        Arc::new(Job { work: Mutex::new(Some(Box::pin(future))), queued: AtomicBool::new(false) }).wake();
    }

    fn block_on<T>(&self, future: impl Future<Output = T>) -> T {
        struct Sleeper(std::thread::Thread);
        impl Wake for Sleeper {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Waker::from(Arc::new(Sleeper(std::thread::current())));
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut Context::from_waker(&waker)) {
                Poll::Ready(value) => return value,
                Poll::Pending => std::thread::park(),
            }
        }
    }
}

/// Resolves at a moment in time.
struct Until {
    at: Instant,
    set: Option<Waker>,
}

fn until(at: Instant) -> Until {
    Until { at, set: None }
}

impl Future for Until {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        if Instant::now() >= self.at {
            return Poll::Ready(());
        }
        // Asked again before it is time: the alarm set for this waker still stands.
        if !self.set.as_ref().is_some_and(|set| set.will_wake(context.waker())) {
            let waker = context.waker().clone();
            self.set = Some(waker.clone());
            let mut due = due();
            due.set += 1;
            let number = due.set;
            due.alarms.push(Reverse(Alarm { at: self.at, number, waker }));
            CHANGED.notify_one();
        }
        Poll::Pending
    }
}

/// A message every `period`, the first when it has passed once. Those missed
/// (the computer slept, the window was busy) are not made up for.
pub fn every(period: Duration) -> Subscription<Instant> {
    Subscription::run_with(period, |period| {
        let period = *period;
        iced::futures::stream::unfold(Instant::now() + period, move |at| async move {
            until(at).await;
            let now = Instant::now();
            Some((now, following(at, now, period)))
        })
    })
}

/// Passes on what `job` comes back with, once.
pub fn when<T: Send + 'static, F: Future<Output = T> + Send + 'static>(job: fn() -> F) -> Subscription<T> {
    Subscription::run_with(job, |job| iced::futures::stream::once(job()))
}

/// Looks at something every `period`, and passes it on when it isn't what it
/// was: the window sleeps on while nothing changes. The first look always counts.
pub fn changes<T: Clone + PartialEq + Send + 'static>(period: Duration, look: fn() -> T) -> Subscription<T> {
    Subscription::run_with((period, look), |(period, look)| changing(*period, *look))
}

fn changing<T: Clone + PartialEq + Send + 'static>(period: Duration, look: fn() -> T) -> impl Stream<Item = T> {
    iced::futures::stream::unfold((None, Instant::now()), move |(mut before, mut at)| async move {
        loop {
            until(at).await;
            at = following(at, Instant::now(), period);
            let now = Some(look());
            if now != before {
                before = now;
                return before.clone().map(|seen| (seen, (before, at)));
            }
        }
    })
}

/// The next tick after `now`, in step with the one that was due `at`.
fn following(at: Instant, now: Instant, period: Duration) -> Instant {
    let late = now.saturating_duration_since(at).as_nanos();
    let steps = late / period.as_nanos().max(1) + 1;
    at + Duration::from_nanos(u64::try_from(steps * period.as_nanos()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use iced::futures::StreamExt;
    use iced::Executor;

    use super::*;

    fn background() -> Background {
        Background::new().unwrap()
    }

    #[test]
    fn alarms_ring_in_order_and_not_early() {
        let (sender, receiver) = channel();
        let start = Instant::now();
        for millis in [60, 20, 40] {
            let sender = sender.clone();
            background().spawn(async move {
                until(start + Duration::from_millis(millis)).await;
                sender.send((millis, start.elapsed())).unwrap();
            });
        }
        let rung: Vec<(u64, Duration)> = (0..3).map(|_| receiver.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
        assert_eq!(rung.iter().map(|(millis, _)| *millis).collect::<Vec<_>>(), [20, 40, 60]);
        assert!(rung.iter().all(|(millis, after)| *after >= Duration::from_millis(*millis)));
    }

    #[test]
    fn work_goes_on_when_another_thread_has_the_answer() {
        let (sender, receiver) = channel();
        let (answer, question) = iced::futures::channel::oneshot::channel();
        background().spawn(async move { sender.send(question.await).unwrap() });
        std::thread::sleep(Duration::from_millis(20));
        answer.send(7).unwrap();
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(7));
    }

    #[test]
    fn a_job_that_panics_leaves_the_others_running() {
        let (sender, receiver) = channel();
        background().spawn(async { panic!("on purpose") });
        background().spawn(async move { sender.send(()).unwrap() });
        receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn waiting_for_a_result_wakes_up_for_it() {
        let (answer, question) = iced::futures::channel::oneshot::channel();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            answer.send("done").unwrap();
        });
        assert_eq!(background().block_on(question), Ok("done"));
    }

    #[test]
    fn only_a_change_is_passed_on() {
        static VALUE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        static LOOKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let (sender, receiver) = channel();
        let stream = changing(Duration::from_millis(5), || {
            LOOKS.fetch_add(1, Ordering::Relaxed);
            VALUE.load(Ordering::Relaxed)
        });
        background().spawn(stream.for_each(move |value| {
            let _ = sender.send(value);
            async {}
        }));
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(1));
        std::thread::sleep(Duration::from_millis(60));
        assert!(receiver.try_recv().is_err() && LOOKS.load(Ordering::Relaxed) > 3);
        VALUE.store(2, Ordering::Relaxed);
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(2));
    }

    #[test]
    fn missed_ticks_are_skipped_and_the_rhythm_is_kept() {
        let start = Instant::now();
        let second = Duration::from_secs(1);
        assert_eq!(following(start, start, second), start + second);
        assert_eq!(following(start, start + Duration::from_millis(300), second), start + second);
        // Asleep for an hour and a bit: one tick now, the next on the old beat.
        assert_eq!(following(start, start + Duration::from_millis(3_600_400), second), start + Duration::from_secs(3601));
    }
}
