// Linux filesystems can combine journal commits for concurrent fsyncs.
// Pass the open files themselves to at most four workers. A rendezvous
// channel per worker keeps at most four extra file descriptors in flight.
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

const WIDTH: usize = 4;

struct Worker {
    tx: SyncSender<File>,
    task: JoinHandle<io::Result<()>>,
}

impl Worker {
    fn start() -> io::Result<Self> {
        let (tx, rx) = sync_channel::<File>(0);
        let task = thread::Builder::new().spawn(move || {
            for file in rx {
                file.sync_all()?;
            }
            Ok(())
        })?;
        Ok(Self { tx, task })
    }

    fn finish(self) -> io::Result<()> {
        drop(self.tx);
        self.task
            .join()
            .map_err(|_| io::Error::other("sync worker panicked"))?
    }
}

#[derive(Default)]
pub(super) struct Writes {
    count: usize,
    workers: VecDeque<Worker>,
}

impl Writes {
    fn start(&mut self, file: &File) {
        // Probe once with the copy loop's own file still open. On a tight
        // descriptor limit keep the serial path. Drop all probe handles
        // before starting workers. Other threads can still open files.
        if (0..WIDTH)
            .map(|_| file.try_clone())
            .collect::<io::Result<Vec<_>>>()
            .is_err()
        {
            return;
        }
        for _ in 0..WIDTH {
            let Ok(worker) = Worker::start() else {
                break;
            };
            self.workers.push_back(worker);
        }
    }

    pub(super) fn sync(&mut self, file: File) -> io::Result<()> {
        self.count = self.count.saturating_add(1);
        // Avoid spawning workers for small closures. If thread creation
        // fails, use the available workers or continue synchronously.
        if self.count == WIDTH + 1 {
            self.start(&file);
        }
        let Some(worker) = self.workers.pop_front() else {
            return file.sync_all();
        };
        if worker.tx.send(file).is_err() {
            worker.finish()?;
            return Err(io::Error::other("sync worker stopped unexpectedly"));
        }
        self.workers.push_back(worker);
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        while let Some(worker) = self.workers.pop_front() {
            worker.finish()?;
        }
        Ok(())
    }
}

impl Drop for Writes {
    fn drop(&mut self) {
        // Also join on an aborted copy before the caller removes the tree.
        for worker in self.workers.drain(..) {
            let _ = worker.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::CopyState;

    #[test]
    fn failed_sync_stops_reuse_or_report_publication() {
        // Linux rejects fsync on /dev/null. A worker can encounter this
        // error after the caller has moved on to the next file.
        let bad = || File::open("/dev/null").unwrap();
        let expected = bad().sync_all().unwrap_err().raw_os_error();
        for index in [0, WIDTH, WIDTH * 2 - 1, WIDTH * 3] {
            let mut state = CopyState::default();
            let result = (0..=WIDTH * 3).try_for_each(|i| {
                let file = if i == index {
                    bad()
                } else {
                    tempfile::tempfile().unwrap()
                };
                state.writes.sync(file)
            });
            let error = result
                .and_then(|_| state.finish(std::path::Path::new("/"), |_| Ok(())))
                .unwrap_err();
            assert_eq!(error.raw_os_error(), expected);
        }
    }

    #[test]
    fn bounded_workers_are_joined_on_abort() {
        let mut writes = Writes::default();
        for i in 1..=WIDTH * 4 {
            writes.sync(tempfile::tempfile().unwrap()).unwrap();
            assert_eq!(writes.workers.len(), if i <= WIDTH { 0 } else { WIDTH });
        }
        // Observe shutdown after CopyState is dropped without finish().
        let (tx, rx) = sync_channel::<File>(0);
        let (done, signal) = std::sync::mpsc::channel();
        let task = thread::spawn(move || {
            assert!(rx.recv().is_err());
            done.send(()).unwrap();
            Ok(())
        });
        writes.workers.push_back(Worker { tx, task });
        drop(writes);
        signal.try_recv().unwrap();
    }
}
