use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc::Sender},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

use crate::{
    cli::{ResolvedProfilePaths, arguments_for_file, display_argument, display_path},
    config::{CliProfile, NonZeroExit},
    job_log::{FileJobLog, FileStatus, timestamp_now},
};

#[derive(Debug, Clone)]
pub struct RunnerFile {
    pub id: Uuid,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct JobSnapshot {
    pub profile: CliProfile,
    pub paths: ResolvedProfilePaths,
    pub files: Vec<RunnerFile>,
}

#[derive(Debug)]
pub enum RunnerEvent {
    FileStarted {
        index: usize,
        entry: FileJobLog,
    },
    FileFinished {
        index: usize,
        entry: FileJobLog,
    },
    Finished {
        aborted: bool,
        finished_at: String,
        stop_reason: Option<String>,
    },
}

pub fn pending_log_entry(
    profile: &CliProfile,
    paths: &ResolvedProfilePaths,
    file_id: Uuid,
    input: &Path,
) -> FileJobLog {
    let path = display_path(input);
    let file_name = input
        .file_name()
        .unwrap_or(input.as_os_str())
        .to_string_lossy()
        .into_owned();
    let (arguments, error) = match arguments_for_file(&profile.args_template, input) {
        Ok(arguments) => (
            arguments
                .into_iter()
                .map(|argument| display_argument(&argument, input))
                .collect(),
            None,
        ),
        Err(error) => (Vec::new(), Some(error)),
    };
    let mut entry = FileJobLog::pending(
        file_id,
        file_name,
        path,
        display_path(&paths.executable),
        arguments,
        display_path(&paths.working_directory),
    );
    entry.error = error;
    entry
}

#[derive(Default)]
pub struct JobStop(Mutex<StopReason>);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum StopReason {
    #[default]
    None,
    NonZeroExit,
    User,
}

impl JobStop {
    pub fn request_stop(&self) {
        *self.lock() = StopReason::User;
    }

    pub fn is_stop_requested(&self) -> bool {
        *self.lock() == StopReason::User
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StopReason> {
        self.0.lock().expect("runner stop lock poisoned")
    }

    fn poll_child(
        &self,
        child: &mut Child,
        on_non_zero_exit: NonZeroExit,
    ) -> (bool, std::io::Result<Option<std::process::ExitStatus>>) {
        // Observe the exit and close the launch gate before releasing the lock,
        // independently of how long it takes to read stdout and stderr.
        let mut reason = self.lock();
        let result = child.try_wait();
        if *reason == StopReason::None
            && on_non_zero_exit == NonZeroExit::Stop
            && matches!(&result, Ok(Some(status)) if status.code().is_some_and(|code| code != 0))
        {
            *reason = StopReason::NonZeroExit;
        }
        (*reason == StopReason::User, result)
    }
}

pub fn run_job(snapshot: JobSnapshot, stop: Arc<JobStop>, tx: Sender<RunnerEvent>) {
    let requested = snapshot.profile.parallel_jobs;
    let limit = crate::config::max_parallel_jobs();
    let parallelism = if requested == 0 {
        (limit / 2).max(1)
    } else {
        requested.min(limit)
    }
    .min(snapshot.files.len().max(1));
    let queue = Mutex::new(snapshot.files.iter().enumerate());

    thread::scope(|scope| {
        let worker = || {
            loop {
                let (index, child, entry, started) = {
                    let mut queue = queue.lock().expect("runner queue lock poisoned");
                    let gate = stop.lock();
                    if *gate != StopReason::None {
                        break;
                    }
                    let Some((index, file)) = queue.next() else {
                        break;
                    };
                    let started = Instant::now();
                    let mut entry =
                        pending_log_entry(&snapshot.profile, &snapshot.paths, file.id, &file.path);
                    entry.status = FileStatus::Running;
                    entry.started_at = Some(timestamp_now());
                    let _ = tx.send(RunnerEvent::FileStarted {
                        index,
                        entry: entry.clone(),
                    });
                    // Hold the same gate as Stop until process creation returns.
                    let child =
                        start_file(&snapshot.profile, &snapshot.paths, &file.path, &mut entry);
                    (index, child, entry, started)
                };
                let entry = match child {
                    Ok(child) => finish_file(
                        child,
                        entry,
                        started,
                        &stop,
                        snapshot.profile.on_non_zero_exit,
                    ),
                    Err(error) => fail_entry(entry, error, started),
                };
                let _ = tx.send(RunnerEvent::FileFinished { index, entry });
            }
        };
        // The coordinator also runs a worker. If thread allocation fails,
        // the remaining workers can still finish the batch.
        for _ in 1..parallelism {
            if thread::Builder::new().spawn_scoped(scope, worker).is_err() {
                break;
            }
        }
        worker();
    });

    let stop_reason = match *stop.lock() {
        StopReason::User => Some("Stopped by user.".to_owned()),
        StopReason::NonZeroExit => Some("Stopped on non-zero exit.".to_owned()),
        StopReason::None => None,
    };
    let _ = tx.send(RunnerEvent::Finished {
        aborted: stop_reason.is_some(),
        stop_reason,
        finished_at: timestamp_now(),
    });
}

fn start_file(
    profile: &CliProfile,
    paths: &ResolvedProfilePaths,
    input: &Path,
    entry: &mut FileJobLog,
) -> Result<Child, String> {
    if let Some(error) = entry.error.take() {
        return Err(error);
    }
    let arguments = arguments_for_file(&profile.args_template, input)?;
    let mut command = Command::new(&paths.executable);
    command
        .args(&arguments)
        .current_dir(&paths.working_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .spawn()
        .map_err(|error| format!("Could not start process: {error}"))
}

fn finish_file(
    mut child: Child,
    mut entry: FileJobLog,
    started: Instant,
    stop: &JobStop,
    on_non_zero_exit: NonZeroExit,
) -> FileJobLog {
    let stdout = child.stdout.take().map(read_pipe);
    let stderr = child.stderr.take().map(read_pipe);
    let (exit_code, stopped, wait_error) = loop {
        let (user_stop, status) = stop.poll_child(&mut child, on_non_zero_exit);
        match status {
            Ok(Some(status)) => break (status.code(), false, None),
            Ok(None) if user_stop => {
                let kill_error = child.kill().err();
                // If the process exited before kill, use its actual exit code.
                if kill_error.is_some()
                    && let Ok(Some(status)) = child.try_wait()
                {
                    break (status.code(), false, None);
                }
                let status = child.wait().ok();
                break (
                    status.and_then(|status| status.code()),
                    true,
                    kill_error
                        .map(|error| format!("Could not stop child process cleanly: {error}")),
                );
            }
            Ok(None) => thread::sleep(Duration::from_millis(30)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break (
                    None,
                    user_stop,
                    Some(format!("Could not wait for child process: {error}")),
                );
            }
        }
    };
    let stdout = join_pipe(stdout);
    let stderr = join_pipe(stderr);
    entry.stdout = stdout.0;
    entry.stderr = stderr.0;
    if let Some(error) = stdout.1.or(stderr.1) {
        entry.error = Some(error);
    }
    if let Some(error) = wait_error {
        entry.error = Some(match entry.error.take() {
            Some(previous) => format!("{previous}; {error}"),
            None => error,
        });
    }
    entry.finished_at = Some(timestamp_now());
    entry.duration_ms = Some(started.elapsed().as_millis());
    if stopped {
        entry.status = FileStatus::Stopped;
        entry.exit_code = None;
        entry.error = Some(match entry.error.take() {
            Some(previous) => format!("Stopped by user. {previous}"),
            None => "Stopped by user.".to_owned(),
        });
    } else {
        entry.exit_code = exit_code;
        entry.status = match exit_code {
            Some(0) => FileStatus::Success,
            Some(_) => FileStatus::Returned,
            None => FileStatus::Error,
        };
    }
    entry
}

fn fail_entry(mut entry: FileJobLog, error: String, started: Instant) -> FileJobLog {
    entry.status = FileStatus::Error;
    entry.finished_at = Some(timestamp_now());
    entry.duration_ms = Some(started.elapsed().as_millis());
    entry.exit_code = None;
    entry.error = Some(error);
    entry
}

fn read_pipe<R: Read + Send + 'static>(
    mut pipe: R,
) -> thread::JoinHandle<std::io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn join_pipe(
    handle: Option<thread::JoinHandle<std::io::Result<Vec<u8>>>>,
) -> (String, Option<String>) {
    let Some(handle) = handle else {
        return (String::new(), None);
    };
    match handle.join() {
        Ok(Ok(bytes)) => (String::from_utf8_lossy(&bytes).into_owned(), None),
        Ok(Err(error)) => (
            String::new(),
            Some(format!("Could not read process output: {error}")),
        ),
        Err(_) => (
            String::new(),
            Some("Process output reader stopped unexpectedly.".to_owned()),
        ),
    }
}
