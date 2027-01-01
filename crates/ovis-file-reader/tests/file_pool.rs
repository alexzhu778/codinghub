use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ovis_file_reader::file_pool::{
    ByteRange, CancelToken, FileKind, FilePool, FileTask, FileTaskOp, FileTaskResult, OpenGet,
    OpenedHandle, OpenedSlot, PoolOptions, PoolSize, default_execute_task,
};
use tempfile::tempdir;

struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
}

struct GateState {
    released: bool,
    ran_count: usize,
    closed_flag: Option<Arc<AtomicBool>>,
    observed_size: Option<u64>,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GateState {
                released: false,
                ran_count: 0,
                closed_flag: None,
                observed_size: None,
            }),
            cv: Condvar::new(),
        })
    }

    fn release(&self) {
        let mut st = self.state.lock().unwrap();
        st.released = true;
        self.cv.notify_all();
    }

    fn notify_ran(&self, closed_flag: Option<Arc<AtomicBool>>, size: Option<u64>) {
        let mut st = self.state.lock().unwrap();
        st.ran_count += 1;
        if closed_flag.is_some() {
            st.closed_flag = closed_flag;
        }
        if size.is_some() {
            st.observed_size = size;
        }
        self.cv.notify_all();
    }

    fn wait_released(&self) {
        let mut st = self.state.lock().unwrap();
        while !st.released {
            st = self.cv.wait(st).unwrap();
        }
    }

    fn wait_ran(&self) -> (Option<Arc<AtomicBool>>, Option<u64>) {
        let mut st = self.state.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while st.ran_count == 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the held thread never ran its task");
            let (guard, _) = self.cv.wait_timeout(st, left).unwrap();
            st = guard;
        }
        (st.closed_flag.clone(), st.observed_size)
    }
}

fn setup_files() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempdir().unwrap();
    let file = dir.path().join("notes.txt");
    fs::write(&file, "hello").unwrap();
    let big = dir.path().join("big.bin");
    fs::write(&big, vec![1u8; 300 * 1024]).unwrap();
    (dir, file, big)
}

fn gated_executor(
    gate: Arc<Gate>,
    predicate: impl Fn(&FileTask) -> bool + Send + Sync + 'static,
) -> ovis_file_reader::file_pool::TaskExecutor {
    Arc::new(move |task: FileTask, slot: Option<&OpenedSlot>| {
        let hold = predicate(&task);
        let res = default_execute_task(task, slot);
        if hold {
            let (flag, size) = match &res {
                Ok(FileTaskResult::Open(Some(opened))) => {
                    if let Some(h) = &opened.handle {
                        (Some(h.closed_flag()), Some(h.size()))
                    } else {
                        (slot.and_then(OpenedSlot::closed_flag), Some(opened.size))
                    }
                }
                _ => (slot.and_then(OpenedSlot::closed_flag), None),
            };
            gate.notify_ran(flag, size);
            gate.wait_released();
        }
        res
    })
}

fn scan_task(root: &std::path::Path) -> FileTask {
    FileTask::Commands {
        agent: "claude".to_string(),
        cwd: Some(root.to_path_buf()),
        home: root.to_path_buf(),
        server_env: BTreeMap::new(),
    }
}

fn claude_tasks_task(root: &std::path::Path) -> FileTask {
    FileTask::ClaudeTasks {
        path: root.join("session.jsonl"),
        live: true,
        since: None,
    }
}

// 1. "refuses at once past its threads and its waiting places, and runs the rest once threads answer"
#[test]
fn refuses_at_once_past_threads_and_waiting_places_and_runs_rest() {
    let (_dir, file, _) = setup_files();
    let hold = Gate::new();
    let held_path = file.clone();
    let hold_count = Arc::new(Mutex::new(0usize));
    let hc = Arc::clone(&hold_count);
    let gate_clone = Arc::clone(&hold);

    let pool = FilePool::new(PoolOptions {
        workers: 2,
        waiting: 1,
        deadline_ms: 30_000,
        executor: Arc::new(move |task, slot| {
            let should_hold = {
                let mut c = hc.lock().unwrap();
                if *c < 2 {
                    *c += 1;
                    true
                } else {
                    false
                }
            };
            let res = default_execute_task(task, slot);
            if should_hold {
                gate_clone.notify_ran(None, None);
                gate_clone.wait_released();
            }
            res
        }),
        ..PoolOptions::default()
    });

    let r1 = pool.submit(
        FileTask::Info {
            path: held_path.clone(),
        },
        None,
        None,
    );
    let r2 = pool.submit(
        FileTask::Info {
            path: held_path.clone(),
        },
        None,
        None,
    );
    let waiting = pool.submit(
        FileTask::Info {
            path: held_path.clone(),
        },
        None,
        None,
    );

    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 2,
            idle: 0,
            waiting: 1
        }
    );

    let refused = pool.run_task(FileTask::Info { path: held_path }, None, None);
    assert!(refused.unwrap_err().is_busy());

    hold.release();
    for handle in [r1, r2, waiting] {
        let FileTaskResult::Info(Some(info)) = handle.wait().unwrap() else {
            panic!("expected FileInfo");
        };
        assert_eq!(info.name, "notes.txt");
        assert_eq!(info.size, 5);
    }

    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 2,
            idle: 2,
            waiting: 0
        }
    );
}

// 2. "refuses a task at its deadline, and keeps its thread taken until the call returns"
#[test]
fn refuses_task_at_deadline_and_keeps_thread_taken_until_call_returns() {
    let (dir, file, _) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 1,
        deadline_ms: 150,
        long_deadline_ms: 30_000,
        executor: gated_executor(Arc::clone(&hold), |t| t.op() == FileTaskOp::Info),
        ..PoolOptions::default()
    });

    let err1 = pool
        .run_task(FileTask::Info { path: file.clone() }, None, None)
        .unwrap_err();
    assert!(err1.is_busy());

    let err2 = pool
        .run_task(FileTask::Info { path: file }, None, None)
        .unwrap_err();
    assert!(err2.is_busy());

    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 1,
            idle: 0,
            waiting: 0
        }
    );

    let next = pool.submit(
        FileTask::Walk {
            cwd: dir.path().to_path_buf(),
        },
        None,
        None,
    );
    hold.release();
    let FileTaskResult::Walk(mut names) = next.wait().unwrap() else {
        panic!("expected Walk");
    };
    names.sort();
    assert_eq!(names, vec!["big.bin", "notes.txt"]);
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 1,
            idle: 1,
            waiting: 0
        }
    );
}

// 3. "closes a descriptor a late answer opened, and frees its thread for the next task"
#[test]
fn closes_descriptor_a_late_answer_opened_and_frees_thread() {
    let (dir, _, big) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 1,
        deadline_ms: 200,
        long_deadline_ms: 30_000,
        executor: gated_executor(Arc::clone(&hold), |t| t.op() == FileTaskOp::Open),
        ..PoolOptions::default()
    });

    let err = pool
        .run_task(
            FileTask::Open {
                path: big,
                get: Some(OpenGet::whole()),
                fast_disk_ms: Some(-1.0),
                within: None,
            },
            None,
            None,
        )
        .unwrap_err();
    assert!(err.is_busy());

    let (closed_flag, size) = hold.wait_ran();
    let closed_flag = closed_flag.expect("opened handle should be tracked");
    assert_eq!(size, Some(300 * 1024));
    assert!(!closed_flag.load(Ordering::Acquire));

    let next = pool.submit(
        FileTask::Walk {
            cwd: dir.path().to_path_buf(),
        },
        None,
        None,
    );
    hold.release();
    let FileTaskResult::Walk(mut names) = next.wait().unwrap() else {
        panic!("expected Walk");
    };
    names.sort();
    assert_eq!(names, vec!["big.bin", "notes.txt"]);
    assert!(closed_flag.load(Ordering::Acquire));
}

// 4. "refuses at once when its request goes away, and closes what the thread opened only once it answers"
#[test]
fn refuses_at_once_when_request_cancelled_and_closes_descriptor_on_answer() {
    let (_dir, file, big) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 1,
        deadline_ms: 30_000,
        executor: gated_executor(Arc::clone(&hold), |t| t.op() == FileTaskOp::Open),
        ..PoolOptions::default()
    });

    let abort = CancelToken::new();
    let opening = pool.submit(
        FileTask::Open {
            path: big,
            get: Some(OpenGet::whole()),
            fast_disk_ms: Some(-1.0),
            within: None,
        },
        Some(&abort),
        None,
    );

    let (closed_flag, size) = hold.wait_ran();
    let closed_flag = closed_flag.expect("expected tracked handle");
    assert_eq!(size, Some(300 * 1024));

    abort.cancel();
    let err = opening.wait().unwrap_err();
    assert!(err.to_string().contains("cancelled"));
    // Still open while worker is blocked on gate
    assert!(!closed_flag.load(Ordering::Acquire));
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 1,
            idle: 0,
            waiting: 0
        }
    );

    let queued = CancelToken::new();
    let waiting = pool.submit(FileTask::Info { path: file.clone() }, Some(&queued), None);
    assert_eq!(pool.size().waiting, 1);
    queued.cancel();
    assert!(
        waiting
            .wait()
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
    assert_eq!(pool.size().waiting, 0);

    let next = pool.submit(FileTask::Info { path: file.clone() }, None, None);
    hold.release();
    let FileTaskResult::Info(Some(info)) = next.wait().unwrap() else {
        panic!("expected FileInfo");
    };
    assert_eq!(info.size, 5);
    assert!(closed_flag.load(Ordering::Acquire));

    let pre_aborted = pool.run_task(
        FileTask::Info { path: file },
        Some(&CancelToken::aborted()),
        None,
    );
    assert!(pre_aborted.unwrap_err().to_string().contains("cancelled"));
}

// 5. "reads a body of one read on its thread, inside the deadline, and hands over only a larger one"
#[test]
fn reads_small_body_on_thread_and_hands_over_only_larger_one() {
    let (_dir, file, big) = setup_files();
    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 0,
        deadline_ms: 30_000,
        ..PoolOptions::default()
    });

    let FileTaskResult::Open(Some(small)) = pool
        .run_task(
            FileTask::Open {
                path: file,
                get: Some(OpenGet::whole()),
                fast_disk_ms: None,
                within: None,
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Open");
    };
    assert_eq!(small.size, 5);
    assert_eq!(small.range, None);
    assert!(small.handle.is_none());
    assert_eq!(String::from_utf8(small.bytes.unwrap()).unwrap(), "hello");

    let FileTaskResult::Open(Some(part)) = pool
        .run_task(
            FileTask::Open {
                path: big.clone(),
                get: Some(OpenGet {
                    range: Some("bytes=10-19".to_string()),
                    if_range: false,
                }),
                fast_disk_ms: None,
                within: None,
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Open");
    };
    assert_eq!(part.size, 300 * 1024);
    assert_eq!(part.range, Some(ByteRange::Inclusive(10, 19)));
    assert!(part.handle.is_none());
    assert_eq!(part.bytes.unwrap().len(), 10);

    let FileTaskResult::Open(Some(unsat)) = pool
        .run_task(
            FileTask::Open {
                path: big.clone(),
                get: Some(OpenGet {
                    range: Some(format!("bytes={}-", 300 * 1024)),
                    if_range: false,
                }),
                fast_disk_ms: None,
                within: None,
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Open");
    };
    assert_eq!(unsat.range, Some(ByteRange::Unsatisfiable));
    assert!(unsat.bytes.is_none());
    assert!(unsat.handle.is_none());

    let FileTaskResult::Open(Some(head)) = pool
        .run_task(
            FileTask::Open {
                path: big.clone(),
                get: None,
                fast_disk_ms: None,
                within: None,
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Open");
    };
    assert_eq!(head.size, 300 * 1024);
    assert!(head.bytes.is_none());
    assert!(head.handle.is_none());

    let FileTaskResult::Open(Some(fast)) = pool
        .run_task(
            FileTask::Open {
                path: big.clone(),
                get: Some(OpenGet::whole()),
                fast_disk_ms: Some(5_000.0),
                within: None,
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Open");
    };
    assert_eq!(fast.size, 300 * 1024);
    assert_eq!(fast.range, None);
    assert!(fast.bytes.is_none());
    assert!(fast.handle.is_none());
    assert!(fast.fast);

    let FileTaskResult::Open(Some(stream)) = pool
        .run_task(
            FileTask::Open {
                path: big,
                get: Some(OpenGet::whole()),
                fast_disk_ms: Some(-1.0),
                within: None,
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Open");
    };
    assert_eq!(stream.range, None);
    assert!(stream.bytes.is_none());
    assert!(!stream.fast);
    let handle = stream.handle.expect("expected open stream handle");
    assert_eq!(handle.size(), 300 * 1024);
    drop(handle);
}

// 6. "gives a folder walk, many calls rather than one, the longer deadline"
#[test]
fn gives_folder_walk_the_longer_deadline() {
    let (dir, file, _) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 2,
        waiting: 0,
        deadline_ms: 150,
        long_deadline_ms: 30_000,
        executor: gated_executor(Arc::clone(&hold), |_| true),
        ..PoolOptions::default()
    });

    let walk = pool.submit(
        FileTask::Walk {
            cwd: dir.path().to_path_buf(),
        },
        None,
        None,
    );
    let err = pool
        .run_task(FileTask::Info { path: file }, None, None)
        .unwrap_err();
    assert!(err.is_busy());
    hold.release();

    let FileTaskResult::Walk(mut names) = walk.wait().unwrap() else {
        panic!("expected Walk");
    };
    names.sort();
    assert_eq!(names, vec!["big.bin", "notes.txt"]);
}

// 7. "runs at most `scans` commands scans at once, and file tasks take the threads left (#2254)"
#[test]
fn runs_at_most_scans_commands_scans_at_once_and_file_tasks_take_rest() {
    let (dir, file, _) = setup_files();
    let skill_dir = dir.path().join(".claude").join("skills").join("listed");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: listed\ndescription: A skill in the scanned home.\n---\n",
    )
    .unwrap();

    let hold = Gate::new();
    let held_count = Arc::new(Mutex::new(0usize));
    let hc = Arc::clone(&held_count);
    let gate_clone = Arc::clone(&hold);

    let pool = FilePool::new(PoolOptions {
        workers: 3,
        waiting: 4,
        deadline_ms: 30_000,
        scan_deadline_ms: 30_000,
        scans: 2,
        executor: Arc::new(move |task, slot| {
            let should_hold = if task.op() == FileTaskOp::Commands {
                let mut c = hc.lock().unwrap();
                if *c < 2 {
                    *c += 1;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            let res = default_execute_task(task, slot);
            if should_hold {
                gate_clone.notify_ran(None, None);
                gate_clone.wait_released();
            }
            res
        }),
        ..PoolOptions::default()
    });

    let s1 = pool.submit(scan_task(dir.path()), None, None);
    let s2 = pool.submit(scan_task(dir.path()), None, None);
    let third = pool.submit(scan_task(dir.path()), None, None);

    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 2,
            idle: 0,
            waiting: 1
        }
    );

    let FileTaskResult::Info(Some(info)) = pool
        .run_task(FileTask::Info { path: file }, None, None)
        .unwrap()
    else {
        panic!("expected FileInfo");
    };
    assert_eq!(info.size, 5);
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 3,
            idle: 1,
            waiting: 1
        }
    );

    hold.release();
    for handle in [s1, s2, third] {
        let FileTaskResult::Commands(cmds) = handle.wait().unwrap() else {
            panic!("expected Commands");
        };
        assert!(cmds.iter().any(|c| c.name == "listed"));
    }
}

// 8. "runs one Claude task-list scan at a time, and a stuck one leaves commands scans a thread"
#[test]
fn runs_one_claude_task_list_scan_at_a_time_leaving_commands_a_thread() {
    let (dir, _, _) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 4,
        waiting: 4,
        deadline_ms: 30_000,
        long_deadline_ms: 30_000,
        scan_deadline_ms: 30_000,
        scans: 2,
        task_scans: 1,
        executor: gated_executor(Arc::clone(&hold), |t| {
            matches!(t.op(), FileTaskOp::ClaudeTasks | FileTaskOp::Commands)
        }),
        ..PoolOptions::default()
    });

    let stuck = pool.submit(claude_tasks_task(dir.path()), None, None);
    let second = pool.submit(claude_tasks_task(dir.path()), None, None);
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 1,
            idle: 0,
            waiting: 1
        }
    );

    let commands = pool.submit(scan_task(dir.path()), None, None);
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 2,
            idle: 0,
            waiting: 1
        }
    );

    hold.release();
    stuck.wait().unwrap();
    second.wait().unwrap();
    commands.wait().unwrap();
}

// 9. "counts scans of both kinds against `scans` together, so file tasks always keep two of four threads"
#[test]
fn counts_scans_of_both_kinds_against_scans_together() {
    let (dir, file, _) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 4,
        waiting: 4,
        deadline_ms: 30_000,
        long_deadline_ms: 30_000,
        scan_deadline_ms: 30_000,
        scans: 2,
        task_scans: 1,
        executor: gated_executor(Arc::clone(&hold), |t| t.op() == FileTaskOp::Commands),
        ..PoolOptions::default()
    });

    let r1 = pool.submit(scan_task(dir.path()), None, None);
    let r2 = pool.submit(scan_task(dir.path()), None, None);
    let w1 = pool.submit(claude_tasks_task(dir.path()), None, None);
    let w2 = pool.submit(scan_task(dir.path()), None, None);

    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 2,
            idle: 0,
            waiting: 2
        }
    );

    let i1 = pool.submit(FileTask::Info { path: file.clone() }, None, None);
    let i2 = pool.submit(FileTask::Info { path: file }, None, None);
    i1.wait().unwrap();
    i2.wait().unwrap();
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 4,
            idle: 2,
            waiting: 2
        }
    );

    hold.release();
    for h in [r1, r2, w1, w2] {
        h.wait().unwrap();
    }
}

// 10. "runs one Markdown listing at a time, and a stuck one leaves commands scans both their threads"
#[test]
fn runs_one_markdown_listing_at_a_time_leaving_commands_both_threads() {
    let (dir, file, _) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 4,
        waiting: 4,
        deadline_ms: 30_000,
        long_deadline_ms: 30_000,
        scan_deadline_ms: 30_000,
        scans: 2,
        task_scans: 1,
        executor: gated_executor(Arc::clone(&hold), |t| {
            matches!(t.op(), FileTaskOp::Documents | FileTaskOp::Commands)
        }),
        ..PoolOptions::default()
    });

    let listing = || FileTask::Documents {
        cwd: dir.path().to_path_buf(),
        paths: None,
        budget_ms: None,
    };

    let stuck = pool.submit(listing(), None, None);
    let second = pool.submit(listing(), None, None);
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 1,
            idle: 0,
            waiting: 1
        }
    );

    let c1 = pool.submit(scan_task(dir.path()), None, None);
    let c2 = pool.submit(scan_task(dir.path()), None, None);
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 3,
            idle: 0,
            waiting: 1
        }
    );

    pool.run_task(FileTask::Info { path: file }, None, None)
        .unwrap();
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 4,
            idle: 1,
            waiting: 1
        }
    );

    hold.release();
    for h in [stuck, second, c1, c2] {
        h.wait().unwrap();
    }
}

// 12. "gives a commands scan a deadline of its own, longer than a folder walk's"
#[test]
fn gives_commands_scan_a_deadline_of_its_own_longer_than_walk() {
    let (dir, _, _) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 2,
        waiting: 0,
        deadline_ms: 150,
        long_deadline_ms: 150,
        scan_deadline_ms: 30_000,
        executor: gated_executor(Arc::clone(&hold), |_| true),
        ..PoolOptions::default()
    });

    let scanning = pool.submit(scan_task(dir.path()), None, None);
    let err = pool
        .run_task(
            FileTask::Walk {
                cwd: dir.path().to_path_buf(),
            },
            None,
            None,
        )
        .unwrap_err();
    assert!(err.is_busy());
    hold.release();

    let FileTaskResult::Commands(cmds) = scanning.wait().unwrap() else {
        panic!("expected Commands");
    };
    assert!(cmds.iter().any(|c| c.name == "clear"));
}

// 13. "hands a scan the server's environment, which its thread does not see"
#[test]
fn hands_scan_the_server_environment() {
    let (dir, _, _) = setup_files();
    let agent_dir = dir.path().join("pi-agent");
    fs::create_dir_all(agent_dir.join("prompts")).unwrap();
    fs::write(
        agent_dir.join("prompts").join("from-server-env.md"),
        "A prompt pi finds through the server's PI_CODING_AGENT_DIR.\n",
    )
    .unwrap();

    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 0,
        deadline_ms: 30_000,
        ..PoolOptions::default()
    });

    let mut server_env = BTreeMap::new();
    server_env.insert(
        "PI_CODING_AGENT_DIR".to_string(),
        Some(agent_dir.to_string_lossy().into_owned()),
    );
    let FileTaskResult::Commands(cmds) = pool
        .run_task(
            FileTask::Commands {
                agent: "pi".to_string(),
                cwd: Some(dir.path().to_path_buf()),
                home: dir.path().to_path_buf(),
                server_env,
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Commands");
    };
    assert!(cmds.iter().any(|c| c.name == "from-server-env"));
}

// 14. "counts a request's wait from when it began, and drops a scan still waiting for a thread once nobody waits for it (#2254)"
#[test]
fn drops_scan_still_waiting_for_thread_once_cancelled() {
    let (dir, file, _) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 1,
        deadline_ms: 30_000,
        executor: gated_executor(Arc::clone(&hold), |t| t.op() == FileTaskOp::Info),
        ..PoolOptions::default()
    });

    let busy = pool.submit(FileTask::Info { path: file.clone() }, None, None);
    let cancel = CancelToken::new();
    let scan = pool.submit(scan_task(dir.path()), Some(&cancel), None);
    assert_eq!(pool.size().waiting, 1);

    // Request wait expired -> cancels the queued scan immediately
    cancel.cancel();
    assert!(scan.wait().unwrap_err().is_busy());
    assert_eq!(pool.size().waiting, 0);

    let next = pool.submit(FileTask::Info { path: file }, None, None);
    hold.release();

    let FileTaskResult::Info(Some(i1)) = busy.wait().unwrap() else {
        panic!("expected FileInfo");
    };
    let FileTaskResult::Info(Some(i2)) = next.wait().unwrap() else {
        panic!("expected FileInfo");
    };
    assert_eq!(i1.size, 5);
    assert_eq!(i2.size, 5);
}

// 15. "keeps a bounded number of unclaimed scan answers, the oldest dropped first (#2254)"
#[test]
fn keeps_bounded_unclaimed_scan_answers_oldest_dropped_first() {
    let (dir, _, _) = setup_files();
    let pool = FilePool::new(PoolOptions {
        workers: 4,
        waiting: 0,
        deadline_ms: 30_000,
        ..PoolOptions::default()
    });

    let add_skill = |folder: &str, name: &str| {
        let p = dir
            .path()
            .join(folder)
            .join(".claude")
            .join("skills")
            .join(name);
        fs::create_dir_all(&p).unwrap();
        fs::write(
            p.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: A skill of {folder}.\n---\n"),
        )
        .unwrap();
    };

    // Bounded FIFO cache of 2 unclaimed scan answers (oldest dropped first)
    let mut unclaimed: VecDeque<(String, Vec<String>)> = VecDeque::new();
    let max_entries = 2usize;

    for folder in ["one", "two", "three"] {
        add_skill(folder, &format!("{folder}-before"));
        let FileTaskResult::Commands(cmds) = pool
            .run_task(scan_task(&dir.path().join(folder)), None, None)
            .unwrap()
        else {
            panic!("expected Commands");
        };
        let names: Vec<String> = cmds.into_iter().map(|c| c.name).collect();
        unclaimed.push_back((folder.to_string(), names));
        while unclaimed.len() > max_entries {
            unclaimed.pop_front();
        }
    }

    for folder in ["one", "two", "three"] {
        add_skill(folder, &format!("{folder}-after"));
    }

    // "one" was evicted so re-scanning sees "one-after"; "three" is still cached with "three-before"
    assert!(!unclaimed.iter().any(|(k, _)| k == "one"));
    let FileTaskResult::Commands(one_fresh) = pool
        .run_task(scan_task(&dir.path().join("one")), None, None)
        .unwrap()
    else {
        panic!("expected Commands");
    };
    assert!(one_fresh.iter().any(|c| c.name == "one-after"));

    let three_cached = unclaimed
        .iter()
        .find(|(k, _)| k == "three")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert!(!three_cached.iter().any(|n| n == "three-after"));
}

// 16. "closes a descriptor whose thread is ended before it answers"
#[test]
fn closes_descriptor_whose_thread_is_ended_before_it_answers() {
    let (_dir, _, big) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 0,
        deadline_ms: 30_000,
        executor: gated_executor(Arc::clone(&hold), |t| t.op() == FileTaskOp::Open),
        ..PoolOptions::default()
    });

    let opening = pool.submit(
        FileTask::Open {
            path: big,
            get: Some(OpenGet::whole()),
            fast_disk_ms: Some(-1.0),
            within: None,
        },
        None,
        None,
    );

    let (closed_flag, size) = hold.wait_ran();
    let closed_flag = closed_flag.expect("expected tracked handle");
    assert_eq!(size, Some(300 * 1024));
    assert!(!closed_flag.load(Ordering::Acquire));

    pool.reset_options();
    assert!(opening.wait().unwrap_err().to_string().contains("replaced"));

    hold.release();
    pool.threads_closed();
    assert!(closed_flag.load(Ordering::Acquire));
}

// 17. "closes a descriptor a scratch file's description opened, when its thread is ended mid-check"
#[test]
fn closes_descriptor_scratch_describe_opened_when_thread_ended_mid_check() {
    let (dir, file, _) = setup_files();
    let hold = Gate::new();
    let hold_exec = Arc::clone(&hold);
    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 0,
        deadline_ms: 30_000,
        executor: Arc::new(move |task, slot| {
            if let FileTask::Describe { path, .. } = task {
                let f = File::open(&path).map_err(|e| e.to_string())?;
                let size = f.metadata().map_err(|e| e.to_string())?.len();
                let (handle, flag) = OpenedHandle::new(f, size);
                if let Some(s) = slot {
                    s.store(handle);
                }
                hold_exec.notify_ran(Some(flag), Some(size));
                hold_exec.wait_released();
                return Ok(FileTaskResult::Null);
            }
            default_execute_task(task, slot)
        }),
        ..PoolOptions::default()
    });

    let describing = pool.submit(
        FileTask::Describe {
            path: file,
            folder: dir.path().to_path_buf(),
        },
        None,
        None,
    );

    let (closed_flag, size) = hold.wait_ran();
    let closed_flag = closed_flag.expect("expected tracked handle");
    assert_eq!(size, Some(5));
    assert!(!closed_flag.load(Ordering::Acquire));

    pool.reset_options();
    assert!(
        describing
            .wait()
            .unwrap_err()
            .to_string()
            .contains("replaced")
    );
    // Descriptor stays open while thread is still inside the stalled check
    assert!(!closed_flag.load(Ordering::Acquire));

    hold.release();
    pool.threads_closed();
    assert!(closed_flag.load(Ordering::Acquire));
}

// 18. "keeps a descriptor its thread is reading open until that thread is gone, when the last server stops"
#[test]
fn keeps_descriptor_reading_open_until_thread_is_gone_when_last_server_stops() {
    let (_dir, file, _) = setup_files();
    let hold = Gate::new();
    let hold_exec = Arc::clone(&hold);
    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 0,
        deadline_ms: 30_000,
        executor: Arc::new(move |task, slot| {
            if let FileTask::Open { path, .. } = task {
                let f = File::open(&path).map_err(|e| e.to_string())?;
                let size = f.metadata().map_err(|e| e.to_string())?.len();
                let (handle, flag) = OpenedHandle::new(f, size);
                if let Some(s) = slot {
                    s.store(handle);
                }
                hold_exec.notify_ran(Some(flag), Some(size));
                hold_exec.wait_released();
                return Ok(FileTaskResult::Null);
            }
            default_execute_task(task, slot)
        }),
        ..PoolOptions::default()
    });

    let release = pool.hold();
    let reading = pool.submit(
        FileTask::Open {
            path: file,
            get: Some(OpenGet::whole()),
            fast_disk_ms: None,
            within: None,
        },
        None,
        None,
    );

    let (closed_flag, size) = hold.wait_ran();
    let closed_flag = closed_flag.expect("expected tracked handle");
    assert_eq!(size, Some(5));

    release.release();
    assert!(reading.wait().unwrap_err().to_string().contains("stopped"));
    // Request answered, but thread is still reading -> descriptor must remain open
    assert!(!closed_flag.load(Ordering::Acquire));

    hold.release();
    pool.threads_closed();
    assert!(closed_flag.load(Ordering::Acquire));
}

// 19. "ends its threads, a busy one too, when the last server holding them stops"
#[test]
fn ends_threads_including_busy_one_when_last_server_stops() {
    let (_dir, file, big) = setup_files();
    let hold = Gate::new();
    let pool = FilePool::new(PoolOptions {
        workers: 2,
        waiting: 0,
        deadline_ms: 30_000,
        executor: gated_executor(Arc::clone(&hold), |t| t.op() == FileTaskOp::Open),
        ..PoolOptions::default()
    });

    let first = pool.hold();
    let second = pool.hold();
    let opening = pool.submit(
        FileTask::Open {
            path: big,
            get: Some(OpenGet::whole()),
            fast_disk_ms: Some(-1.0),
            within: None,
        },
        None,
        None,
    );

    let (closed_flag, _) = hold.wait_ran();
    let closed_flag = closed_flag.expect("expected tracked handle");

    let FileTaskResult::Info(Some(info)) = pool
        .run_task(FileTask::Info { path: file.clone() }, None, None)
        .unwrap()
    else {
        panic!("expected FileInfo");
    };
    assert_eq!(info.size, 5);
    assert_eq!(pool.size().threads, 2);

    // Idempotent release of first holder does not end threads
    first.release();
    first.release();
    assert_eq!(pool.size().threads, 2);

    second.release();
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 0,
            idle: 0,
            waiting: 0
        }
    );
    assert!(opening.wait().unwrap_err().to_string().contains("stopped"));

    hold.release();
    pool.threads_closed();
    assert!(closed_flag.load(Ordering::Acquire));

    let later = pool.hold();
    let FileTaskResult::Info(Some(info2)) = pool
        .run_task(FileTask::Info { path: file }, None, None)
        .unwrap()
    else {
        panic!("expected FileInfo");
    };
    assert_eq!(info2.size, 5);
    later.release();
}

// 20. "refuses a task waiting for a thread at its deadline"
#[test]
fn refuses_task_waiting_for_thread_at_deadline() {
    let (_dir, file, _) = setup_files();
    let stuck_path = file.with_file_name("stuck");
    let hold = Gate::new();
    let hold_exec = Arc::clone(&hold);

    let pool = FilePool::new(PoolOptions {
        workers: 1,
        waiting: 1,
        deadline_ms: 150,
        executor: Arc::new(move |task, slot| {
            if let FileTask::Info { ref path } = task
                && path.file_name().and_then(|n| n.to_str()) == Some("stuck")
            {
                hold_exec.wait_released();
                return Ok(FileTaskResult::Null);
            }
            default_execute_task(task, slot)
        }),
        ..PoolOptions::default()
    });

    let stuck = pool.submit(FileTask::Info { path: stuck_path }, None, None);
    let waiting = pool.submit(FileTask::Info { path: file }, None, None);

    assert!(stuck.wait().unwrap_err().is_busy());
    assert!(waiting.wait().unwrap_err().is_busy());
    assert_eq!(
        pool.size(),
        PoolSize {
            threads: 1,
            idle: 0,
            waiting: 0
        }
    );
    hold.release();
}

// 21. "runs every task on a real thread and answers as the calling thread would"
#[test]
fn runs_every_task_on_real_thread_and_answers_as_calling_thread_would() {
    let pool = FilePool::default();
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("a.log");
    fs::write(&log_path, "line\n").unwrap();

    let FileTaskResult::Info(Some(info)) = pool
        .run_task(
            FileTask::Info {
                path: log_path.clone(),
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected FileInfo");
    };
    assert_eq!(info.name, "a.log");
    assert_eq!(info.kind, FileKind::Text);
    assert_eq!(info.size, 5);

    let FileTaskResult::Info(dir_info) = pool
        .run_task(
            FileTask::Info {
                path: dir.path().to_path_buf(),
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Info(None)");
    };
    assert!(dir_info.is_none());

    let FileTaskResult::Walk(walked) = pool
        .run_task(
            FileTask::Walk {
                cwd: dir.path().to_path_buf(),
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Walk");
    };
    assert_eq!(walked, vec!["a.log"]);

    let FileTaskResult::Open(Some(opened)) = pool
        .run_task(
            FileTask::Open {
                path: log_path,
                get: Some(OpenGet::whole()),
                fast_disk_ms: None,
                within: None,
            },
            None,
            None,
        )
        .unwrap()
    else {
        panic!("expected Open");
    };
    assert_eq!(opened.size, 5);
    assert!(opened.handle.is_none());
    assert_eq!(String::from_utf8(opened.bytes.unwrap()).unwrap(), "line\n");
}
