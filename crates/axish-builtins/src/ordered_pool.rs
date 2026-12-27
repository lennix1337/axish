use std::collections::{BTreeMap, VecDeque};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Condvar, Mutex};
use std::time::Duration;

pub(crate) const DEFAULT_BATCH_SIZE: usize = 8;
pub(crate) const DEFAULT_WINDOW_BATCHES: usize = 16;
/// Once the output has taken a batch, the window is this many times larger: one slow file (a pack
/// of Git) must not hold the other workers, and a closed pipe must still stop the walk early.
const WINDOW_GROWTH: usize = 16;

pub(crate) fn default_worker_count() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 8)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PoolConfig {
    pub(crate) workers: usize,
    pub(crate) batch_size: usize,
    pub(crate) window_batches: usize,
}

impl PoolConfig {
    pub(crate) fn new(workers: usize) -> Self {
        Self {
            workers,
            batch_size: DEFAULT_BATCH_SIZE,
            window_batches: DEFAULT_WINDOW_BATCHES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolOutcome {
    Completed,
    ShortCircuited,
    Stopped,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_ordered_pool<Item, Iter, WorkerState, BatchOut>(
    config: PoolConfig,
    stop: &(dyn Fn() -> bool + Sync),
    make_iter: impl FnOnce() -> Iter + Send,
    mut on_item: impl FnMut(&Item) + Send,
    init_worker: impl Fn() -> WorkerState + Sync,
    process_batch: impl Fn(&mut WorkerState, Vec<Item>, &AtomicBool) -> BatchOut + Sync,
    fast_short_circuit: impl Fn(&BatchOut) -> bool,
    mut emit_batch: impl FnMut(BatchOut) -> ControlFlow<()>,
) -> PoolOutcome
where
    Item: Send,
    // `None` is a step without an item (the walk passed a directory); it lets the producer see
    // `quit` while nothing matches.
    Iter: Iterator<Item = Option<Item>>,
    BatchOut: Send,
{
    let workers = config.workers.max(1);
    let batch_size = config.batch_size.max(1);
    let window_batches = config.window_batches.max(1);

    let quit = AtomicBool::new(false);
    let max_window = window_batches * WINDOW_GROWTH;
    let mut window = window_batches;
    let (permit_tx, permit_rx) = mpsc::sync_channel::<()>(max_window);
    for _ in 0..window_batches {
        let _ = permit_tx.send(());
    }
    let queue = (
        Mutex::new((
            VecDeque::<(usize, Vec<Item>)>::with_capacity(window_batches),
            false,
        )),
        Condvar::new(),
    );
    let (result_tx, result_rx) = mpsc::channel::<(usize, BatchOut)>();
    let mut outcome = PoolOutcome::Completed;

    std::thread::scope(|s| {
        let quit_ref = &quit;
        let queue_ref = &queue;
        let init_worker_ref = &init_worker;
        let process_batch_ref = &process_batch;

        s.spawn(move || {
            let mut seq = 0usize;
            let mut batch = Vec::with_capacity(batch_size);
            for item in make_iter() {
                if quit_ref.load(Ordering::Relaxed) {
                    break;
                }
                let Some(item) = item else {
                    continue;
                };
                if batch.is_empty()
                    && (permit_rx.recv().is_err() || quit_ref.load(Ordering::Relaxed))
                {
                    break;
                }
                on_item(&item);
                batch.push(item);
                if batch.len() >= batch_size {
                    let send_batch = std::mem::replace(&mut batch, Vec::with_capacity(batch_size));
                    if let Ok(mut guard) = queue_ref.0.lock() {
                        guard.0.push_back((seq, send_batch));
                        queue_ref.1.notify_one();
                    } else {
                        break;
                    }
                    seq += 1;
                }
            }
            if !batch.is_empty() && !quit_ref.load(Ordering::Relaxed) {
                if let Ok(mut guard) = queue_ref.0.lock() {
                    guard.0.push_back((seq, batch));
                    queue_ref.1.notify_one();
                }
            }
            if let Ok(mut guard) = queue_ref.0.lock() {
                guard.1 = true;
                queue_ref.1.notify_all();
            }
        });

        for _ in 0..workers {
            let res_tx = result_tx.clone();
            s.spawn(move || {
                let mut state = init_worker_ref();
                loop {
                    if quit_ref.load(Ordering::Relaxed) {
                        break;
                    }
                    let task = {
                        let Ok(mut guard) = queue_ref.0.lock() else {
                            break;
                        };
                        loop {
                            if quit_ref.load(Ordering::Relaxed) {
                                break None;
                            }
                            if let Some(item) = guard.0.pop_front() {
                                break Some(item);
                            }
                            if guard.1 {
                                break None;
                            }
                            guard = match queue_ref.1.wait(guard) {
                                Ok(g) => g,
                                Err(_) => break None,
                            };
                        }
                    };
                    let Some((seq, items)) = task else {
                        break;
                    };
                    let batch_out = process_batch_ref(&mut state, items, quit_ref);
                    if res_tx.send((seq, batch_out)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(result_tx);

        let mut pending: BTreeMap<usize, BatchOut> = BTreeMap::new();
        let mut next_seq = 0usize;
        let mut halted = false;

        loop {
            if stop() {
                quit_ref.store(true, Ordering::Relaxed);
                outcome = PoolOutcome::Stopped;
                break;
            }
            let first = match result_rx.recv_timeout(Duration::from_millis(25)) {
                Ok(msg) => msg,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let mut batch_msg = Some(first);
            while let Some((seq, batch_out)) =
                batch_msg.take().or_else(|| result_rx.try_recv().ok())
            {
                if fast_short_circuit(&batch_out) {
                    quit_ref.store(true, Ordering::Relaxed);
                    outcome = PoolOutcome::ShortCircuited;
                    halted = true;
                    break;
                }
                pending.insert(seq, batch_out);
                while let Some(ready_batch) = pending.remove(&next_seq) {
                    next_seq += 1;
                    if emit_batch(ready_batch).is_break() {
                        quit_ref.store(true, Ordering::Relaxed);
                        outcome = PoolOutcome::Stopped;
                        halted = true;
                        break;
                    }
                    let _ = permit_tx.send(());
                    while window < max_window {
                        window += 1;
                        let _ = permit_tx.send(());
                    }
                }
                if halted {
                    break;
                }
            }
            if halted {
                break;
            }
        }

        if let Ok(mut guard) = queue_ref.0.lock() {
            guard.1 = true;
            queue_ref.1.notify_all();
        }
        drop(permit_tx);
        drop(result_rx);
    });

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn default_worker_count_is_clamped() {
        let count = default_worker_count();
        assert!((1..=8).contains(&count));
    }

    #[test]
    fn ordered_reassembly_preserves_sequence_under_out_of_order_workers() {
        let total = 64usize;
        let mut emitted = Vec::new();
        let observed = AtomicUsize::new(0);

        let outcome = run_ordered_pool(
            PoolConfig {
                workers: 4,
                batch_size: 4,
                window_batches: 8,
            },
            &|| false,
            || (0..total).map(Some),
            |_| {
                observed.fetch_add(1, Ordering::Relaxed);
            },
            || (),
            |(), items, _quit| {
                // Delay earlier batches longer than later ones to force out-of-order completion.
                if let Some(&first) = items.first() {
                    let delay_ms = if first % 16 == 0 { 15 } else { 0 };
                    if delay_ms > 0 {
                        std::thread::sleep(Duration::from_millis(delay_ms));
                    }
                }
                items.into_iter().map(|x| x * 10).collect::<Vec<_>>()
            },
            |_| false,
            |batch| {
                emitted.extend(batch);
                ControlFlow::Continue(())
            },
        );

        assert_eq!(outcome, PoolOutcome::Completed);
        assert_eq!(observed.load(Ordering::Relaxed), total);
        let expected: Vec<usize> = (0..total).map(|x| x * 10).collect();
        assert_eq!(emitted, expected);
    }

    #[test]
    fn backpressure_bounds_produced_items_when_consumer_stops_early() {
        let observed = AtomicUsize::new(0);
        let emitted_batches = AtomicUsize::new(0);

        let config = PoolConfig {
            workers: 2,
            batch_size: 4,
            window_batches: 3,
        };
        let outcome = run_ordered_pool(
            config,
            &|| false,
            || (0..10_000usize).map(Some),
            |_| {
                observed.fetch_add(1, Ordering::Relaxed);
            },
            || (),
            |(), items, _quit| items,
            |_| false,
            |_batch| {
                emitted_batches.fetch_add(1, Ordering::Relaxed);
                ControlFlow::Break(())
            },
        );

        assert_eq!(outcome, PoolOutcome::Stopped);
        assert_eq!(emitted_batches.load(Ordering::Relaxed), 1);
        let max_in_window = config.window_batches * config.batch_size;
        let seen = observed.load(Ordering::Relaxed);
        assert!(
            seen > 0 && seen <= max_in_window,
            "expected producer to stay within {max_in_window} items before first emit, observed {seen}"
        );
    }

    #[test]
    fn stop_flag_cancels_in_flight_pool_cleanly() {
        let stop_flag = AtomicBool::new(false);
        let observed = AtomicUsize::new(0);
        let stop_ref = &stop_flag;

        let outcome = std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(Duration::from_millis(40));
                stop_ref.store(true, Ordering::Relaxed);
            });

            run_ordered_pool(
                PoolConfig {
                    workers: 2,
                    batch_size: 2,
                    window_batches: 2,
                },
                &|| stop_ref.load(Ordering::Relaxed),
                || (0..10_000usize).map(Some),
                |_| {
                    observed.fetch_add(1, Ordering::Relaxed);
                },
                || (),
                |(), items, quit| {
                    for _ in 0..20 {
                        if quit.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    items
                },
                |_| false,
                |_batch| ControlFlow::Continue(()),
            )
        });

        assert_eq!(outcome, PoolOutcome::Stopped);
        assert!(
            observed.load(Ordering::Relaxed) < 10_000,
            "expected stop flag to cancel producer before exhausting input"
        );
    }

    #[test]
    fn fast_short_circuit_halts_without_waiting_for_earlier_batches() {
        let observed = AtomicUsize::new(0);
        let emitted = AtomicUsize::new(0);
        let config = PoolConfig {
            workers: 2,
            batch_size: 4,
            window_batches: 4,
        };

        let outcome = run_ordered_pool(
            config,
            &|| false,
            || (0..10_000usize).map(Some),
            |_| {
                observed.fetch_add(1, Ordering::Relaxed);
            },
            || (),
            |(), items, quit| {
                // Delay batch 0 so batch 1 completes first and triggers unordered short-circuit.
                if items.first() == Some(&0) {
                    for _ in 0..50 {
                        if quit.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    return false;
                }
                if items.contains(&5) {
                    quit.store(true, Ordering::Relaxed);
                    return true;
                }
                false
            },
            |&matched| matched,
            |_matched| {
                emitted.fetch_add(1, Ordering::Relaxed);
                ControlFlow::Continue(())
            },
        );

        assert_eq!(outcome, PoolOutcome::ShortCircuited);
        assert_eq!(
            emitted.load(Ordering::Relaxed),
            0,
            "unordered fast short-circuit should return before emitting stalled batch 0"
        );
        let max_in_window = config.window_batches * config.batch_size;
        let seen = observed.load(Ordering::Relaxed);
        assert!(
            seen > 0 && seen <= max_in_window,
            "expected quiet short-circuit to bound visited items to {max_in_window}, observed {seen}"
        );
    }

    #[test]
    fn short_circuit_ends_a_walk_that_yields_no_more_items() {
        let outcome = run_ordered_pool(
            PoolConfig::new(1),
            &|| false,
            || {
                (0..DEFAULT_BATCH_SIZE)
                    .map(Some)
                    .chain(std::iter::repeat_with(|| None))
            },
            |_| {},
            || (),
            |(), items, _quit| items,
            |_| true,
            |_batch| ControlFlow::Continue(()),
        );
        assert_eq!(outcome, PoolOutcome::ShortCircuited);
    }
}
