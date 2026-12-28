//! Reads, processes and writes a long file in batches, all three at once.
use std::{io, sync::mpsc, thread};

fn joined(handle: thread::ScopedJoinHandle<'_, io::Result<()>>) -> io::Result<()> {
    handle
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("worker panicked")))
}

/// Pass every batch from `read` through `process` to `write`, in order.
///
/// Reading and writing each have a thread of their own, so the next batch is
/// read, and the last one written, while `process` keeps the cores busy. At
/// most five batches exist at a time. Work stops at the first error.
pub fn run<T: Send, U: Send>(
    mut read: impl FnMut() -> io::Result<Option<T>> + Send,
    mut process: impl FnMut(T) -> io::Result<U>,
    mut write: impl FnMut(U) -> io::Result<()> + Send,
) -> io::Result<()> {
    thread::scope(|scope| {
        let (loaded, batches) = mpsc::sync_channel(1);
        let (finished, results) = mpsc::sync_channel(1);
        let reader = scope.spawn(move || {
            while let Some(batch) = read()? {
                if loaded.send(batch).is_err() {
                    break;
                }
            }
            Ok(())
        });
        let writer = scope.spawn(move || results.into_iter().try_for_each(&mut write));
        let mut processed = Ok(());
        for batch in &batches {
            match process(batch) {
                Ok(result) => {
                    if finished.send(result).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    processed = Err(error);
                    break;
                }
            }
        }
        // Closing both channels lets the other two steps finish.
        drop(batches);
        drop(finished);
        let (read, written) = (joined(reader), joined(writer));
        read.and(processed).and(written)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(limit: u32) -> impl FnMut() -> io::Result<Option<u32>> + Send {
        let mut next = 0;
        move || {
            next += 1;
            Ok((next <= limit).then_some(next))
        }
    }

    #[test]
    fn keeps_batches_in_order() -> io::Result<()> {
        let mut seen = Vec::new();
        run(
            count(20),
            |n| Ok(n * 2),
            |n| {
                seen.push(n);
                Ok(())
            },
        )?;
        assert_eq!(seen, (1..=20).map(|n| n * 2).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    fn stops_at_an_error_in_any_step() {
        let fail = |step: &str| io::Error::other(step.to_owned());
        let mut reads = 0;
        let read = run(
            || {
                reads += 1;
                if reads == 3 {
                    Err(fail("read"))
                } else {
                    Ok(Some(()))
                }
            },
            Ok,
            |()| Ok(()),
        );
        assert_eq!(read.unwrap_err().to_string(), "read");
        let process = run(
            count(u32::MAX),
            |n| if n == 3 { Err(fail("process")) } else { Ok(n) },
            |_| Ok(()),
        );
        assert_eq!(process.unwrap_err().to_string(), "process");
        let write = run(count(u32::MAX), Ok, |n| {
            if n == 3 {
                Err(fail("write"))
            } else {
                Ok(())
            }
        });
        assert_eq!(write.unwrap_err().to_string(), "write");
    }
}
