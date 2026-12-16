use crate::cd::job_guard::{ProcessJob, spawn_in_job};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "已取消任务"))
    } else {
        Ok(())
    }
}

pub(super) fn digest_file(input: &mut File, size: u64, cancel: &AtomicBool) -> io::Result<String> {
    input.rewind()?;
    let mut digest = Sha256::new();
    let mut bytes = vec![0; 256 * 1024];
    let mut read = 0u64;
    loop {
        check_cancel(cancel)?;
        let length = input.read(&mut bytes)?;
        if length == 0 {
            break;
        }
        read += length as u64;
        if read > size {
            break;
        }
        digest.update(&bytes[..length]);
    }
    if read != size {
        return Err(io::Error::other("读取期间文件大小发生变化"));
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub(crate) fn run(
    command: &mut Command,
    log: &Path,
    cancel: &AtomicBool,
    timeout: Duration,
) -> io::Result<()> {
    check_cancel(cancel)?;
    let file = File::create_new(log)?;
    command.stdout(file.try_clone()?).stderr(file);
    run_group(command, cancel, timeout)
}

fn run_group(command: &mut Command, cancel: &AtomicBool, timeout: Duration) -> io::Result<()> {
    check_cancel(cancel)?;
    command.stdin(Stdio::null());
    let job = ProcessJob::create()
        .map_err(|code| io::Error::other(format!("无法建立子进程组：{code}")))?;
    let mut child = spawn_in_job(command, Some(&job))?;
    let started = Instant::now();
    let result = loop {
        if let Err(error) = check_cancel(cancel) {
            break Err(error);
        }
        if started.elapsed() >= timeout {
            break Err(io::Error::new(io::ErrorKind::TimedOut, "外部步骤超时"));
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(io::Error::other(format!("外部工具退出 {status}"))),
            Err(error) => break Err(error),
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let _ = job.terminate();
    let _ = child.kill();
    let _ = child.wait();
    result
}
