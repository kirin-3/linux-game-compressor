use std::{
    collections::VecDeque,
    ffi::OsStr,
    io,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStderr, Command},
};
use tokio_util::sync::CancellationToken;

const STDERR_TAIL: usize = 65536;

pub struct ProcessOutput {
    pub status: ExitStatus,
    /// Everything the program wrote to stdout, when it was captured.
    pub stdout: Vec<u8>,
    /// The last 64 KiB the program wrote to stderr.
    pub stderr: Vec<u8>,
    pub cancelled: bool,
}

/// What to connect to a program's stdin and stdout; both are closed by default.
#[derive(Default)]
pub struct ProcessIo {
    /// Bytes written to the program's stdin.
    pub input: Option<Arc<Vec<u8>>>,
    /// Collect stdout instead of discarding it.
    pub capture_stdout: bool,
}

/// Run a program in a separate Unix process group; never invoke a shell implicitly.
pub async fn run_process<I, S>(
    program: &OsStr,
    args: I,
    cancel: &CancellationToken,
    force: &CancellationToken,
) -> io::Result<ProcessOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_process_with(program, args, ProcessIo::default(), cancel, force).await
}

async fn read_tail(mut stderr: ChildStderr) -> io::Result<Vec<u8>> {
    let mut tail = VecDeque::with_capacity(STDERR_TAIL);
    let mut buffer = [0u8; 8192];
    loop {
        let n = stderr.read(&mut buffer).await?;
        if n == 0 {
            return Ok(tail.into_iter().collect());
        }
        tail.drain(..(tail.len() + n).saturating_sub(STDERR_TAIL));
        tail.extend(&buffer[..n]);
    }
}

/// Like [`run_process`], but can feed the program's stdin and collect its stdout.
pub async fn run_process_with<I, S>(
    program: &OsStr,
    args: I,
    streams: ProcessIo,
    cancel: &CancellationToken,
    force: &CancellationToken,
) -> io::Result<ProcessOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    if cancel.is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    let piped = |wanted: bool| {
        if wanted {
            Stdio::piped()
        } else {
            Stdio::null()
        }
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(piped(streams.input.is_some()))
        .stdout(piped(streams.capture_stdout))
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = command.spawn()?;
    let pgid = child
        .id()
        .ok_or_else(|| io::Error::other("process has no PID"))? as i32;
    if let (Some(input), Some(mut stdin)) = (streams.input, child.stdin.take()) {
        // A program that stops reading early reports that through its own exit
        // status, so a broken pipe here is not an error of its own.
        tokio::spawn(async move {
            let _ = stdin.write_all(&input).await;
        });
    }
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing stderr"))?;
    let stdout = child.stdout.take();
    let mut reader = tokio::spawn(async move {
        let collect = async {
            let mut data = Vec::new();
            if let Some(mut stdout) = stdout {
                stdout.read_to_end(&mut data).await?;
            }
            Ok(data)
        };
        tokio::try_join!(collect, read_tail(stderr))
    });
    // A child can outlive the group leader and keep a pipe open, so cancellation
    // must remain active while the pipes are draining as well as while waiting.
    let status = tokio::select! {
        result = child.wait() => {
            let status = result?;
            tokio::select! {
                result = &mut reader => {
                    let (stdout, stderr) = result.map_err(io::Error::other)??;
                    return Ok(ProcessOutput { status, stdout, stderr, cancelled: false });
                }
                _ = cancel.cancelled() => Some(status),
            }
        },
        _ = cancel.cancelled() => None,
    };
    // SAFETY: negative PID targets only the process group we created.
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    tokio::select! { _ = tokio::time::sleep(Duration::from_secs(2)) => {}, _ = force.cancelled() => {} }
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
    let status = match status {
        Some(status) => status,
        None => child.wait().await?,
    };
    let (stdout, stderr) = reader.await.map_err(io::Error::other)??;
    Ok(ProcessOutput {
        status,
        stdout,
        stderr,
        cancelled: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};
    #[tokio::test]
    async fn retains_only_the_stderr_tail() -> io::Result<()> {
        let output = run_process(
            OsStr::new("/bin/sh"),
            [
                "-c",
                "head -c 70000 /dev/zero | tr '\\0' x >&2; printf END >&2",
            ],
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .await?;
        assert!(output.status.success());
        assert_eq!(output.stderr.len(), 65536);
        assert!(output.stderr.ends_with(b"END"));
        Ok(())
    }

    #[tokio::test]
    async fn feeds_stdin_and_collects_stdout() -> io::Result<()> {
        // Larger than a pipe buffer in both directions.
        let input = Arc::new((0..3_000_000u32).map(|i| i as u8).collect::<Vec<_>>());
        let token = CancellationToken::new();
        let streams = || ProcessIo {
            input: Some(input.clone()),
            capture_stdout: true,
        };
        let output = run_process_with("cat".as_ref(), ["-"], streams(), &token, &token).await?;
        assert!(output.status.success());
        assert!(output.stdout == *input);
        // A program that never reads its input still finishes.
        let output = run_process_with("false".as_ref(), [""; 0], streams(), &token, &token).await?;
        assert!(!output.status.success() && output.stdout.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_kills_process_group_and_reaps_leader() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let script = dir.path().join("encoder.sh");
        let pids = dir.path().join("pids");
        fs::write(&script, "#!/bin/sh\nsleep 60 &\nc=$!\necho $$ $c > \"$1\"\ntrap 'kill $c 2>/dev/null; wait $c 2>/dev/null; exit 0' TERM\nwait $c\n")?;
        let cancel = CancellationToken::new();
        let child_cancel = cancel.clone();
        let script_arg = script.clone();
        let pids_arg = pids.clone();
        let task = tokio::spawn(async move {
            run_process(
                OsStr::new("/bin/sh"),
                [script_arg.as_os_str(), pids_arg.as_os_str()],
                &child_cancel,
                &CancellationToken::new(),
            )
            .await
        });
        for _ in 0..100 {
            if Path::new(&pids).exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pids: Vec<i32> = fs::read_to_string(pids)?
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        cancel.cancel();
        let output = task.await.map_err(io::Error::other)??;
        assert!(output.cancelled);
        for pid in pids {
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "process {pid} survived"
            );
        }
        Ok(())
    }
}
