//! Bounded parallel transfer: a fixed pool of scoped threads over a list of
//! work items, fail-fast, and a byte budget so a pool moving 64 MiB objects
//! cannot hold more than a fixed amount of memory at once.
//!
//! Scoped threads rather than the async runtime, as `cell_durability`'s
//! hydrate copy does: checkpoint and hydrate are synchronous paths (hydrate
//! runs before the runtime serves anything), and `thread::scope` joins every
//! worker before returning.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

/// Run `work` over `items` on at most `workers` threads. Results come back in
/// item order. The first error (lowest item index among those observed) stops
/// the pool and is returned; an `Err` is never accompanied by results.
pub(crate) fn run_parallel<T, R, F>(items: &[T], workers: usize, work: F) -> Result<Vec<R>, String>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> Result<R, String> + Sync,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    let first_error: Mutex<Option<(usize, String)>> = Mutex::new(None);
    let workers = workers.clamp(1, items.len());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(index) else {
                    break;
                };
                match work(item) {
                    Ok(result) => {
                        results.lock().unwrap_or_else(|p| p.into_inner())[index] = Some(result);
                    }
                    Err(message) => {
                        stop.store(true, Ordering::Release);
                        let mut slot = first_error.lock().unwrap_or_else(|p| p.into_inner());
                        if slot.as_ref().is_none_or(|(held, _)| index < *held) {
                            *slot = Some((index, message));
                        }
                        break;
                    }
                }
            });
        }
    });
    if let Some((_, message)) = first_error
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
    {
        return Err(message);
    }
    results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .map(|result| result.ok_or_else(|| "a transfer work item did not run".to_string()))
        .collect()
}

/// Bytes the transfer pool may hold in memory at once. A request larger than
/// the whole budget waits until the pool is otherwise idle, then runs alone.
pub(crate) struct ByteBudget {
    limit: u64,
    used: Mutex<u64>,
    freed: Condvar,
}

pub(crate) struct BudgetGuard<'a> {
    budget: &'a ByteBudget,
    amount: u64,
}

impl ByteBudget {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            limit: limit.max(1),
            used: Mutex::new(0),
            freed: Condvar::new(),
        }
    }

    pub(crate) fn acquire(&self, want: u64) -> BudgetGuard<'_> {
        let amount = want.min(self.limit);
        let mut used = self.used.lock().unwrap_or_else(|p| p.into_inner());
        while *used + amount > self.limit {
            used = self.freed.wait(used).unwrap_or_else(|p| p.into_inner());
        }
        *used += amount;
        BudgetGuard {
            budget: self,
            amount,
        }
    }
}

impl Drop for BudgetGuard<'_> {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap_or_else(|p| p.into_inner());
        *used = used.saturating_sub(self.amount);
        self.budget.freed.notify_all();
    }
}
