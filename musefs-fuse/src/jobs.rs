//! What the worker pool does next: reads before everything else, but not only reads.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use threadpool::ThreadPool;

use crate::run_guarded;

type Work = Box<dyn FnOnce() + Send>;

/// How many reads in a row go ahead of a job of another kind that waits.
const READS_IN_A_ROW: usize = 4;

/// A [`ThreadPool`] with two queues in front of it (#862).
///
/// A read is what a player waits for, and a listing puts dozens of jobs in the queue that
/// may each wait for a slow disk. So reads go first. After [`READS_IN_A_ROW`] of them, one
/// job of another kind has its turn, or a busy reader would stop every `lookup`. And of two
/// or more workers, one is left for reads, since all of them can be stuck on a disk that has
/// nothing to do with the read.
#[derive(Clone)]
pub(crate) struct JobPool {
    pool: ThreadPool,
    queue: Arc<Mutex<Queue>>,
}

#[derive(Default)]
struct Queue {
    reads: VecDeque<Work>,
    others: VecDeque<(&'static str, Work)>,
    /// How many of the others may run at once.
    others_max: usize,
    others_running: usize,
    /// Reads taken since the last of the others, while one was waiting.
    reads_in_a_row: usize,
    /// Workers that have been asked to look at the queues, and have not begun to.
    called: usize,
}

enum Job {
    Read(Work),
    Other(&'static str, Work),
}

impl Queue {
    fn take(&mut self) -> Option<Job> {
        let others = !self.others.is_empty() && self.others_running < self.others_max;
        if !(others && self.reads_in_a_row >= READS_IN_A_ROW)
            && let Some(work) = self.reads.pop_front()
        {
            // None waited: this read has not gone ahead of anything.
            self.reads_in_a_row = if others { self.reads_in_a_row + 1 } else { 0 };
            return Some(Job::Read(work));
        }
        if !others {
            return None;
        }
        let (op, work) = self.others.pop_front()?;
        self.reads_in_a_row = 0;
        self.others_running += 1;
        Some(Job::Other(op, work))
    }
}

impl JobPool {
    pub(crate) fn new(pool: ThreadPool) -> JobPool {
        let others_max = others_max(pool.max_count());
        JobPool {
            pool,
            queue: Arc::new(Mutex::new(Queue {
                others_max,
                ..Queue::default()
            })),
        }
    }

    pub(crate) fn read(&self, work: impl FnOnce() + Send + 'static) {
        lock(&self.queue).reads.push_back(Box::new(work));
        self.wake();
    }

    pub(crate) fn other(&self, op: &'static str, work: impl FnOnce() + Send + 'static) {
        lock(&self.queue).others.push_back((op, Box::new(work)));
        self.wake();
    }

    /// Have one worker look at the queues, for the job that was just put there.
    ///
    /// It goes on until it finds nothing that it may do. So a job that is put there while as
    /// many are called as there are workers needs no call of its own, and the calls do not
    /// pile up behind a worker that always finds more to do. A job that has to wait, as
    /// many of the others run as may, is found by the first of those that is done.
    fn wake(&self) {
        {
            let mut queue = lock(&self.queue);
            if queue.called >= self.pool.max_count() {
                return;
            }
            queue.called += 1;
        }
        let queue = Arc::clone(&self.queue);
        self.pool.execute(move || {
            lock(&queue).called -= 1;
            loop {
                let job = lock(&queue).take();
                match job {
                    None => return,
                    Some(Job::Read(work)) => run_guarded("read", work),
                    Some(Job::Other(op, work)) => {
                        run_guarded(op, work);
                        lock(&queue).others_running -= 1;
                    }
                }
            }
        });
    }

    pub(crate) fn max_count(&self) -> usize {
        self.pool.max_count()
    }

    /// Jobs other than reads that run at the same time, at most.
    pub(crate) fn others_max(&self) -> usize {
        others_max(self.max_count())
    }

    pub(crate) fn active_count(&self) -> usize {
        self.pool.active_count()
    }

    pub(crate) fn queued_count(&self) -> usize {
        let queue = lock(&self.queue);
        queue.reads.len() + queue.others.len()
    }

    #[cfg(test)]
    pub(crate) fn join(&self) {
        self.pool.join();
    }
}

fn others_max(workers: usize) -> usize {
    workers.saturating_sub(1).max(1)
}

fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    const SOON: Duration = Duration::from_secs(5);
    const NOT_NOW: Duration = Duration::from_millis(100);

    /// A job that says it has begun, and ends when it is told to.
    fn held(
        begun: &Sender<&'static str>,
        name: &'static str,
    ) -> (Sender<()>, impl FnOnce() + Send + 'static) {
        let (go, wait) = channel::<()>();
        let begun = begun.clone();
        let work = move || {
            begun.send(name).unwrap();
            let _ = wait.recv();
        };
        (go, work)
    }

    fn drain(done: &Receiver<&'static str>, n: usize) -> Vec<&'static str> {
        (0..n).map(|_| done.recv_timeout(SOON).unwrap()).collect()
    }

    #[test]
    fn reads_go_first_but_not_for_ever() {
        let pool = JobPool::new(ThreadPool::new(1));
        let (tx, rx) = channel();
        let (go, busy) = held(&tx, "busy");
        pool.other("test", busy);
        assert_eq!(drain(&rx, 1), ["busy"]);
        for _ in 0..3 {
            let tx = tx.clone();
            pool.other("test", move || tx.send("other").unwrap());
        }
        for _ in 0..10 {
            let tx = tx.clone();
            pool.read(move || tx.send("read").unwrap());
        }
        assert_eq!(pool.queued_count(), 13);
        go.send(()).unwrap();
        let order = drain(&rx, 13);
        let others: Vec<_> = (0..13).filter(|&n| order[n] == "other").collect();
        assert_eq!(others, [4, 9, 12]);
        pool.join();
        assert_eq!(pool.queued_count(), 0);
    }

    /// Reads that nothing waited behind do not count.
    #[test]
    fn a_job_waits_for_as_many_reads_whatever_came_before_it() {
        let pool = JobPool::new(ThreadPool::new(1));
        let (tx, rx) = channel();
        for _ in 0..7 {
            let tx = tx.clone();
            pool.read(move || tx.send("read").unwrap());
        }
        assert_eq!(drain(&rx, 7), ["read"; 7]);
        let (go, busy) = held(&tx, "busy");
        pool.read(busy);
        assert_eq!(drain(&rx, 1), ["busy"]);
        let other = tx.clone();
        pool.other("test", move || other.send("other").unwrap());
        for _ in 0..5 {
            let tx = tx.clone();
            pool.read(move || tx.send("read").unwrap());
        }
        go.send(()).unwrap();
        let order = drain(&rx, 6);
        assert_eq!(order.iter().position(|&job| job == "other"), Some(4));
    }

    #[test]
    fn one_worker_of_several_is_left_for_reads() {
        for workers in [2, 3] {
            let pool = JobPool::new(ThreadPool::new(workers));
            assert_eq!(pool.others_max(), workers - 1);
            let (tx, rx) = channel();
            let mut stuck = vec![];
            for _ in 0..workers {
                let (go, work) = held(&tx, "stuck");
                pool.other("test", work);
                stuck.push(go);
            }
            assert_eq!(drain(&rx, workers - 1), vec!["stuck"; workers - 1]);
            assert!(rx.recv_timeout(NOT_NOW).is_err(), "all workers are taken");
            assert_eq!(pool.active_count(), workers - 1);
            // The worker that had nothing it may do is there for a read.
            for _ in 0..3 {
                let tx = tx.clone();
                pool.read(move || tx.send("read").unwrap());
                assert_eq!(drain(&rx, 1), ["read"]);
            }
            // And the job that waited runs as soon as one of the others is done.
            stuck.remove(0).send(()).unwrap();
            assert_eq!(drain(&rx, 1), ["stuck"]);
            drop(stuck);
            pool.join();
            assert_eq!(pool.queued_count(), 0);
        }
    }

    /// However many jobs come while a worker is busy, few calls wait in the pool, and every
    /// job is done.
    #[test]
    fn calls_do_not_pile_up() {
        for workers in [1, 2, 4] {
            let pool = JobPool::new(ThreadPool::new(workers));
            let (tx, rx) = channel();
            let stuck: Vec<_> = (0..workers)
                .map(|_| {
                    let (go, work) = held(&tx, "stuck");
                    pool.read(work);
                    go
                })
                .collect();
            assert_eq!(drain(&rx, workers), vec!["stuck"; workers]);
            for _ in 0..50 {
                let (read, other) = (tx.clone(), tx.clone());
                pool.read(move || read.send("read").unwrap());
                pool.other("test", move || other.send("other").unwrap());
            }
            assert_eq!(pool.pool.queued_count(), workers);
            drop(stuck);
            let mut done = drain(&rx, 100);
            done.sort_unstable();
            assert_eq!(done, [["other"; 50], ["read"; 50]].concat());
            pool.join();
            assert_eq!(lock(&pool.queue).called, 0);
        }
    }

    /// A job that panics gives its place back, and the worker goes on.
    #[test]
    fn a_panic_does_not_take_a_place() {
        for workers in [1, 2] {
            let pool = JobPool::new(ThreadPool::new(workers));
            for _ in 0..5 {
                pool.other("test", || panic!("boom"));
                pool.read(|| panic!("boom"));
            }
            let (tx, rx) = channel();
            pool.other("test", move || tx.send("other").unwrap());
            assert_eq!(drain(&rx, 1), ["other"]);
            pool.join();
            assert_eq!(pool.pool.panic_count(), 0);
        }
    }
}
