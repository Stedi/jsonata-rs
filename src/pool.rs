use std::cell::Cell;

thread_local! {
    static IN_WORKER: Cell<bool> = const { Cell::new(false) };
}

fn in_worker() -> bool {
    IN_WORKER.try_with(Cell::get).unwrap_or(false)
}

fn set_in_worker(value: bool) {
    let _ = IN_WORKER.try_with(|c| c.set(value));
}

pub(crate) fn worker_count(max_workers: usize) -> usize {
    if max_workers <= 1 || in_worker() {
        return 1;
    }
    let avail = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    avail.min(max_workers).max(1)
}

pub(crate) fn parallel_chunk_size(len: usize, workers: usize, min: usize, max: usize) -> usize {
    let target_chunks = workers.saturating_mul(4).max(1);
    (len / target_chunks).clamp(min, max)
}

/// Runs `f(0..workers)` across `workers` scoped OS threads (running `id = 0` on the
/// caller thread), falling back to sequential execution when `workers <= 1` or when
/// called recursively from inside an active worker.
pub(crate) fn run_exact_workers<F>(workers: usize, f: F)
where
    F: Fn(usize) + Sync,
{
    if workers <= 1 || in_worker() {
        for id in 0..workers {
            f(id);
        }
        return;
    }

    struct WorkerFlagGuard;
    impl Drop for WorkerFlagGuard {
        fn drop(&mut self) {
            set_in_worker(false);
        }
    }

    std::thread::scope(|scope| {
        let mut fallback_ids = Vec::new();
        for id in 1..workers {
            let f_ref = &f;
            if std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    set_in_worker(true);
                    let _guard = WorkerFlagGuard;
                    f_ref(id);
                })
                .is_err()
            {
                fallback_ids.push(id);
            }
        }
        set_in_worker(true);
        let _guard = WorkerFlagGuard;
        f(0);
        for id in fallback_ids {
            f(id);
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn worker_count_and_chunk_size_boundaries() {
        assert_eq!(worker_count(0), 1);
        assert_eq!(worker_count(1), 1);
        assert!(worker_count(4) >= 1);
        assert!(worker_count(4) <= 4);

        assert_eq!(parallel_chunk_size(100, 4, 16, 256), 16);
        assert_eq!(parallel_chunk_size(1600, 4, 16, 256), 100);
        assert_eq!(parallel_chunk_size(100_000, 4, 16, 256), 256);
    }

    #[test]
    fn run_exact_workers_executes_every_id_and_marks_nested_in_worker() {
        for workers in [0usize, 1, 2, 4] {
            let sum = AtomicUsize::new(0);
            let nested_count = AtomicUsize::new(0);
            run_exact_workers(workers, |id| {
                sum.fetch_add(id + 1, Ordering::Relaxed);
                if workers >= 2 {
                    assert!(in_worker());
                    assert_eq!(worker_count(8), 1);
                    run_exact_workers(2, |_| {
                        nested_count.fetch_add(1, Ordering::Relaxed);
                    });
                }
            });
            assert!(!in_worker());
            assert_eq!(sum.load(Ordering::Relaxed), workers * (workers + 1) / 2);
            if workers >= 2 {
                assert_eq!(nested_count.load(Ordering::Relaxed), workers * 2);
            }
        }
    }
}
