use anyhow::Result;
use std::sync::Mutex;

pub(crate) fn for_each<I: Iterator + Send>(
    items: I,
    limit: usize,
    apply: impl Fn(I::Item) -> Result<()> + Sync,
) -> Result<()> {
    let workers = std::thread::available_parallelism()
        .map_or(2, usize::from)
        .min(limit);
    let queue = Mutex::new(Some(items));
    let worker = || -> Result<()> {
        loop {
            let Some(item) = queue.lock().unwrap().as_mut().and_then(Iterator::next) else {
                return Ok(());
            };
            apply(item).inspect_err(|_| *queue.lock().unwrap() = None)?;
        }
    };
    std::thread::scope(|scope| {
        let jobs: Vec<_> = (1..workers).map(|_| scope.spawn(worker)).collect();
        worker()?;
        for job in jobs {
            job.join().expect("worker panicked")?;
        }
        Ok(())
    })
}
