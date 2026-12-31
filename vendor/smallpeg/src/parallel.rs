//! Worker-thread helpers for the `parallel` feature.

/// The most workers `Encoder::threads` gives: every stage starts a thread
/// per worker, so a larger request only costs time.
#[cfg(feature = "parallel")]
const MAX_THREADS: usize = 64;

/// Blocks of an image that make one more worker worth starting: below
/// this the threads cost more than they save.
#[cfg(feature = "parallel")]
const BLOCKS_PER_WORKER: usize = 1024;

/// Worker count for an image of `blocks` blocks: the count requested with
/// `Encoder::threads` up to `MAX_THREADS`, or with 0 the available cores
/// up to 8, and no more than the image has work for. Always 1 without the
/// `parallel` feature.
#[cfg(feature = "parallel")]
pub(crate) fn threads(requested: usize, blocks: usize) -> usize {
    let wanted = if requested != 0 {
        requested.min(MAX_THREADS)
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
    };
    wanted.min(blocks / BLOCKS_PER_WORKER).max(1)
}

#[cfg(not(feature = "parallel"))]
pub(crate) fn threads(_requested: usize, _blocks: usize) -> usize {
    1
}

/// Maps `job` over `items` on up to `threads` workers (the calling thread
/// included) and returns the results in item order. Workers take items in
/// order, so put the most expensive ones first. A panic in `job` is
/// propagated.
#[cfg_attr(not(feature = "parallel"), allow(unused_variables))]
pub(crate) fn map<T: Sync, R: Send>(
    threads: usize,
    items: &[T],
    job: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    #[cfg(feature = "parallel")]
    if threads.min(items.len()) > 1 {
        // Results are tagged with their index and sorted back into item
        // order at the end.
        let done = workers(threads, items.len(), Vec::new, |done, i| {
            done.push((i, job(&items[i])));
        });
        let mut tagged: Vec<(usize, R)> = done.into_iter().flatten().collect();
        tagged.sort_unstable_by_key(|t| t.0);
        return tagged.into_iter().map(|t| t.1).collect();
    }
    items.iter().map(job).collect()
}

/// Runs `step` for every index below `n` on up to `threads` workers (the
/// calling thread included), each with a state of its own from `init`, and
/// returns the states. Which worker takes which index differs from run to
/// run, though each takes its own in rising order. A panic is propagated.
#[cfg(any(feature = "parallel", feature = "jxl"))]
#[cfg_attr(not(feature = "parallel"), allow(unused_variables))]
pub(crate) fn workers<S: Send>(
    threads: usize,
    n: usize,
    init: impl Fn() -> S + Sync,
    step: impl Fn(&mut S, usize) + Sync,
) -> Vec<S> {
    #[cfg(feature = "parallel")]
    if threads.min(n) > 1 {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Each worker claims the next index from a shared counter.
        let next = AtomicUsize::new(0);
        let work = || {
            let mut state = init();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    break state;
                }
                step(&mut state, i);
            }
        };
        return std::thread::scope(|sc| {
            let handles: Vec<_> = (1..threads.min(n)).map(|_| sc.spawn(work)).collect();
            let mut all = vec![work()];
            for h in handles {
                match h.join() {
                    Ok(state) => all.push(state),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            all
        });
    }
    let mut state = init();
    (0..n).for_each(|i| step(&mut state, i));
    vec![state]
}

/// Runs both and returns what they return: `a` on a thread of its own when
/// `threads` is more than 1, else one after the other. A panic is
/// propagated.
#[cfg(feature = "jxl")]
#[cfg_attr(not(feature = "parallel"), allow(unused_variables))]
pub(crate) fn join<A: Send, B>(
    threads: usize,
    a: impl FnOnce() -> A + Send,
    b: impl FnOnce() -> B,
) -> (A, B) {
    #[cfg(feature = "parallel")]
    if threads > 1 {
        return std::thread::scope(|sc| {
            let a = sc.spawn(a);
            let b = b();
            match a.join() {
                Ok(a) => (a, b),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        });
    }
    (a(), b())
}

/// Runs `job` on every item, one scoped thread per item (the first one on the
/// calling thread), so callers pass no more items than `threads` allows.
/// Without the `parallel` feature it is a plain loop.
pub(crate) fn for_each<T: Send, F: Fn(T) + Sync>(items: impl Iterator<Item = T>, job: F) {
    #[cfg(feature = "parallel")]
    {
        let mut items = items;
        let Some(first) = items.next() else { return };
        let job = &job;
        std::thread::scope(|sc| {
            for item in items {
                sc.spawn(move || job(item));
            }
            job(first);
        });
    }
    #[cfg(not(feature = "parallel"))]
    items.for_each(job);
}
