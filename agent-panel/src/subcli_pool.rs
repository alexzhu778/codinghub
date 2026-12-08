//! D2（D-034 第 6 点）— subcli 子代理池只读聚合。
//!
//! 从 subcli 统一 tmux session（默认 socket `codinghub`，可用
//! `CODINGHUB_SUBCLI_TMUX_SOCKET` 注入隔离 socket）读取全部 pane，再按 pane
//! 上的 `@codinghub_job` 标签关联 `<项目>/work/subcli/jobs/<任务号>/meta.json`。
//! 本模块只读：不杀任务、不发键、不修改任何 tmux / meta 状态。

use crate::models::SubcliPoolEntry;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// subcli 统一 session 名。
pub const SUBCLI_TMUX_SESSION: &str = "subcli";

const TMUX_TIMEOUT: Duration = Duration::from_secs(3);
const META_MAX_BYTES: u64 = 256 * 1024;
const TMUX_FORMAT: &str =
    "#{session_name}\t#{window_name}\t#{pane_id}\t#{@codinghub_job}\t#{pane_pid}\t#{pane_dead}";

/// 生产入口：读取当前用户登记的项目目录并聚合 subcli 池。
pub async fn list_subcli_pool(user_home: &Path) -> Vec<SubcliPoolEntry> {
    let project_dirs = crate::sessions::read_active_project_dirs(user_home);
    let socket = crate::agy_usage::tmux_socket();
    collect_subcli_pool(&socket, &project_dirs).await
}

/// 在指定 socket / 项目目录集合上聚合（测试可直接注入，避免污染全局注册表）。
pub(crate) async fn collect_subcli_pool(
    socket: &str,
    project_dirs: &[PathBuf],
) -> Vec<SubcliPoolEntry> {
    let panes = list_tmux_panes(socket).await;
    panes
        .into_iter()
        .map(|pane| build_entry(pane, project_dirs))
        .collect()
}

#[derive(Debug)]
struct TmuxPane {
    session: String,
    window: String,
    pane_id: String,
    job: String,
    pane_pid: u32,
    pane_dead: bool,
}

async fn list_tmux_panes(socket: &str) -> Vec<TmuxPane> {
    // tmux 3.5a 对 `-t subcli` 会前缀回退到 `subcli-*`；必须用 `=subcli:`
    // 强制精确匹配，缺失 `subcli` 时返回空数组而不是误报同前缀会话。
    let target = format!("={SUBCLI_TMUX_SESSION}:");
    let mut command = Command::new("tmux");
    command
        .kill_on_drop(true)
        .arg("-L")
        .arg(socket)
        .arg("list-panes")
        .arg("-s")
        .arg("-t")
        .arg(target)
        .arg("-F")
        .arg(TMUX_FORMAT)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .stdin(Stdio::null());
    let output = match tokio::time::timeout(TMUX_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        // 无 tmux / 无 server / 超时 / 启动失败一律视为空池，不向接口冒泡错误。
        Ok(Err(_)) | Err(_) => return Vec::new(),
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_tmux_panes(&String::from_utf8_lossy(&output.stdout))
}

fn parse_tmux_panes(stdout: &str) -> Vec<TmuxPane> {
    let mut panes = Vec::new();
    for line in stdout.lines() {
        let fields: Vec<&str> = line.splitn(6, '\t').collect();
        if fields.len() < 6 {
            continue;
        }
        panes.push(TmuxPane {
            session: fields[0].to_string(),
            window: fields[1].to_string(),
            pane_id: fields[2].trim().to_string(),
            // 保留 `@codinghub_job` 原始文本：校验和对外展示都不做 trim。
            job: fields[3].to_string(),
            pane_pid: fields[4].trim().parse::<u32>().unwrap_or(0),
            pane_dead: fields[5].trim() == "1",
        });
    }
    panes
}

fn build_entry(pane: TmuxPane, project_dirs: &[PathBuf]) -> SubcliPoolEntry {
    let mut entry = SubcliPoolEntry {
        session: pane.session,
        window: pane.window,
        pane_id: pane.pane_id,
        pane_pid: pane.pane_pid,
        pane_dead: pane.pane_dead,
        job: pane.job.clone(),
        meta_found: false,
        project_dir: None,
        project_name: None,
        subcli: None,
        parent_name: None,
        parent_term: None,
        parent_native_id: None,
        cli: None,
        model: None,
        effort: None,
        role: None,
        status: None,
        title: None,
        started_at: None,
        attempts: None,
        review_resumes: None,
    };

    let Some((project, meta)) = find_job_meta(project_dirs, &pane.job) else {
        // metaFound=false 时只保留 tmux 字段。
        return entry;
    };
    entry.meta_found = true;
    entry.project_dir = Some(project.display().to_string());
    entry.project_name = Some(
        project
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    entry.subcli = meta_string(&meta, "subcli");
    entry.parent_name = meta_string(&meta, "parentName");
    entry.parent_term = meta_string(&meta, "parentTerm");
    entry.parent_native_id = meta_string(&meta, "parentNativeId");
    entry.cli = meta_string(&meta, "cli");
    entry.model = meta_string(&meta, "model");
    entry.effort = meta_string(&meta, "effort");
    entry.role = meta_string(&meta, "role");
    entry.status = meta_string(&meta, "status");
    entry.title = meta_string(&meta, "title");
    entry.started_at = meta_string(&meta, "startedAt");
    entry.attempts = meta.get("attempts").and_then(serde_json::Value::as_u64);
    entry.review_resumes = meta
        .get("reviewResumes")
        .and_then(serde_json::Value::as_u64);
    entry
}

fn meta_string(meta: &serde_json::Value, key: &str) -> Option<String> {
    meta.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// 任务号白名单校验（与 scripts/subcli/jobs.mjs 的 JOB_ID_RE 等价）：
/// 不合规时绝不拼接文件路径，阻断 `../` 等目录穿越。
fn is_valid_job_id(job: &str) -> bool {
    let bytes = job.as_bytes();
    // 最短：1 位前缀 + `-YYYYMMDD-HHMMSS-xxxx`（21 字节）。
    if bytes.len() < 22 || bytes.len() > 32 + 21 {
        return false;
    }
    let suffix = bytes.len() - 21;
    if bytes[suffix] != b'-'
        || !bytes[suffix + 1..suffix + 9].iter().all(u8::is_ascii_digit)
        || bytes[suffix + 9] != b'-'
        || !bytes[suffix + 10..suffix + 16]
            .iter()
            .all(u8::is_ascii_digit)
        || bytes[suffix + 16] != b'-'
        || !bytes[suffix + 17..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return false;
    }

    let prefix = &bytes[..suffix];
    if !prefix[0].is_ascii_lowercase() {
        return false;
    }
    prefix[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

fn find_job_meta(project_dirs: &[PathBuf], job: &str) -> Option<(PathBuf, serde_json::Value)> {
    if !is_valid_job_id(job) {
        return None;
    }
    for project in project_dirs {
        let meta_path = project
            .join("work")
            .join("subcli")
            .join("jobs")
            .join(job)
            .join("meta.json");
        if !meta_path.is_file() {
            continue;
        }
        return read_meta_file(&meta_path).map(|meta| (project.clone(), meta));
    }
    None
}

fn read_meta_file(path: &Path) -> Option<serde_json::Value> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut raw = Vec::new();
    // 以文件句柄强制读取上限：即使 stat 后文件扩容，也不会读完超限内容。
    file.take(META_MAX_BYTES + 1).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > META_MAX_BYTES {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    value.is_object().then_some(value)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::process::{Command, Output, Stdio};
    use std::time::Duration;

    /// 串行化对 `CODINGHUB_SUBCLI_TMUX_SOCKET` 的进程级读写。
    pub(crate) static TMUX_SOCKET_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 每个测试独享的随机隔离 socket；Drop 时只做 pane 级清理。
    pub(crate) struct TestTmuxSocket {
        pub(crate) name: String,
    }

    impl TestTmuxSocket {
        pub(crate) fn new(prefix: &str) -> Self {
            Self {
                name: format!("{prefix}-{}", uuid::Uuid::new_v4()),
            }
        }

        pub(crate) fn tmux(&self, args: &[&str]) -> Output {
            Command::new("tmux")
                .arg("-L")
                .arg(&self.name)
                .args(args)
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .stdin(Stdio::null())
                .output()
                .expect("tmux must be available")
        }

        pub(crate) fn tmux_ok(&self, args: &[&str]) -> String {
            let output = self.tmux(args);
            assert!(
                output.status.success(),
                "tmux {:?} 失败: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
    }

    impl Drop for TestTmuxSocket {
        fn drop(&mut self) {
            let socket = self.name.clone();
            // Drop 中不能 await：独立短命线程同步清理。只 kill-pane，等 server
            // 自行退出后再移除 socket 文件；绝不使用 server/session 级终止。
            let _ = std::thread::spawn(move || {
                let tmux = |args: &[&str]| {
                    Command::new("tmux")
                        .arg("-L")
                        .arg(&socket)
                        .args(args)
                        .env_remove("TMUX")
                        .env_remove("TMUX_PANE")
                        .stdin(Stdio::null())
                        .output()
                };

                let socket_path = tmux(&["display-message", "-p", "#{socket_path}"])
                    .ok()
                    .filter(|output| output.status.success())
                    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                    .filter(|path| !path.is_empty());

                if let Ok(output) = tmux(&["list-panes", "-a", "-F", "#{pane_id}"]) {
                    if output.status.success() {
                        for pane in String::from_utf8_lossy(&output.stdout)
                            .lines()
                            .map(str::trim)
                            .filter(|line| !line.is_empty())
                        {
                            let _ = tmux(&["kill-pane", "-t", pane]);
                        }
                    }
                }

                for _ in 0..100 {
                    let alive =
                        tmux(&["list-sessions"]).is_ok_and(|output| output.status.success());
                    if !alive {
                        if let Some(path) = socket_path {
                            let _ = std::fs::remove_file(path);
                        }
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
            .join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TestTmuxSocket;
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::tempdir;

    fn tmux_available() -> bool {
        which::which("tmux").is_ok()
    }

    fn write_meta(project: &Path, job: &str, meta: serde_json::Value) {
        let dir = project.join("work/subcli/jobs").join(job);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("meta.json"),
            format!("{}\n", serde_json::to_string_pretty(&meta).unwrap()),
        )
        .unwrap();
    }

    fn find<'a>(entries: &'a [SubcliPoolEntry], pane_id: &str) -> &'a SubcliPoolEntry {
        entries
            .iter()
            .find(|entry| entry.pane_id == pane_id)
            .unwrap_or_else(|| panic!("pane {pane_id} 未列出: {entries:?}"))
    }

    #[tokio::test]
    async fn at6_two_windows_three_panes_are_listed_and_meta_fields_match() {
        if !tmux_available() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempdir().unwrap();
        let project = tmp.path().join("alpha-project");
        fs::create_dir_all(&project).unwrap();

        let job_with_meta = "alpha-20261205-001841-aaaa";
        let job_without_meta = "beta-20261205-001841-bbbb";
        write_meta(
            &project,
            job_with_meta,
            json!({
                "job": job_with_meta,
                "subcli": "subcli1",
                "parentName": "leader",
                "parentTerm": "t-fixture",
                "parentNativeId": "native-fixture",
                "cli": "pi",
                "model": "anthropic/claude-sonnet-4-5",
                "effort": "high",
                "role": "write",
                "status": "running",
                "title": "实现子代理池",
                "startedAt": "2026-12-05T00:18:41.000Z",
                "attempts": 2,
                "reviewResumes": 1
            }),
        );

        let socket = TestTmuxSocket::new("p086-s5-at6");
        let pane1 = socket.tmux_ok(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-s",
            "subcli",
            "-n",
            "alpha-project/leader",
            "--",
            "sleep",
            "60",
        ]);
        let pane2 = socket.tmux_ok(&[
            "split-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "subcli",
            "--",
            "sleep",
            "60",
        ]);
        let pane3 = socket.tmux_ok(&[
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "subcli",
            "-n",
            "alpha-project/other",
            "--",
            "sleep",
            "60",
        ]);
        for pane in [&pane1, &pane2, &pane3] {
            socket.tmux_ok(&["set-option", "-w", "-t", pane, "automatic-rename", "off"]);
        }
        socket.tmux_ok(&[
            "set-option",
            "-p",
            "-t",
            &pane1,
            "@codinghub_job",
            job_with_meta,
        ]);
        socket.tmux_ok(&[
            "set-option",
            "-p",
            "-t",
            &pane2,
            "@codinghub_job",
            job_without_meta,
        ]);

        let entries = collect_subcli_pool(&socket.name, &[project.clone()]).await;
        assert_eq!(
            entries.len(),
            3,
            "两个 window 三个 pane 必须全部列出: {entries:?}"
        );

        let first = find(&entries, &pane1);
        assert_eq!(first.session, "subcli");
        assert_eq!(first.window, "alpha-project/leader");
        assert!(first.pane_pid > 0, "panePid 必须来自 tmux: {first:?}");
        assert!(!first.pane_dead);
        assert_eq!(first.job, job_with_meta);
        assert!(first.meta_found);
        assert_eq!(
            first.project_dir.as_deref(),
            Some(project.to_str().unwrap())
        );
        assert_eq!(first.project_name.as_deref(), Some("alpha-project"));
        assert_eq!(first.subcli.as_deref(), Some("subcli1"));
        assert_eq!(first.parent_name.as_deref(), Some("leader"));
        assert_eq!(first.parent_term.as_deref(), Some("t-fixture"));
        assert_eq!(first.parent_native_id.as_deref(), Some("native-fixture"));
        assert_eq!(first.cli.as_deref(), Some("pi"));
        assert_eq!(first.model.as_deref(), Some("anthropic/claude-sonnet-4-5"));
        assert_eq!(first.effort.as_deref(), Some("high"));
        assert_eq!(first.role.as_deref(), Some("write"));
        assert_eq!(first.status.as_deref(), Some("running"));
        assert_eq!(first.title.as_deref(), Some("实现子代理池"));
        assert_eq!(
            first.started_at.as_deref(),
            Some("2026-12-05T00:18:41.000Z")
        );
        assert_eq!(first.attempts, Some(2));
        assert_eq!(first.review_resumes, Some(1));

        let second = find(&entries, &pane2);
        assert_eq!(second.window, "alpha-project/leader");
        assert_eq!(second.job, job_without_meta);
        assert!(!second.meta_found, "meta 缺失时 metaFound=false");
        assert!(second.project_dir.is_none());
        assert!(second.project_name.is_none());
        assert!(second.subcli.is_none());
        assert!(second.status.is_none());

        let third = find(&entries, &pane3);
        assert_eq!(third.window, "alpha-project/other");
        assert_eq!(third.job, "", "无 @codinghub_job 的 pane 的 job 为空");
        assert!(!third.meta_found);
        assert!(third.project_dir.is_none());
    }

    #[tokio::test]
    async fn invalid_job_id_with_traversal_never_reads_meta() {
        if !tmux_available() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempdir().unwrap();
        let project = tmp.path().join("alpha-project");
        // 若天真拼接 `<project>/work/subcli/jobs/../evil/meta.json`，会命中此文件
        // （文件系统把 `jobs/..` 解析回 `subcli/`）。
        let traversal_meta = project.join("work/subcli/evil");
        fs::create_dir_all(&traversal_meta).unwrap();
        fs::write(
            traversal_meta.join("meta.json"),
            r#"{"job":"../evil","title":"SHOULD_NOT_BE_READ","status":"running"}"#,
        )
        .unwrap();

        let socket = TestTmuxSocket::new("p086-s5-traversal");
        let pane = socket.tmux_ok(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-s",
            "subcli",
            "-n",
            "alpha-project/leader",
            "--",
            "sleep",
            "60",
        ]);
        socket.tmux_ok(&["set-option", "-p", "-t", &pane, "@codinghub_job", "../evil"]);

        let entries = collect_subcli_pool(&socket.name, &[project.clone()]).await;
        let entry = find(&entries, &pane);
        assert_eq!(entry.job, "../evil", "tmux 标签原样展示");
        assert!(!entry.meta_found, "非法任务号不得读 meta");
        assert!(entry.project_dir.is_none());
        assert!(entry.title.is_none());
        assert!(entry.status.is_none());
    }

    #[tokio::test]
    async fn job_tag_with_surrounding_spaces_is_not_trimmed_or_matched() {
        if !tmux_available() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempdir().unwrap();
        let project = tmp.path().join("alpha-project");
        fs::create_dir_all(&project).unwrap();
        let job = "alpha-20261205-001841-ffff";
        write_meta(
            &project,
            job,
            json!({"job": job, "title": "SPACES_SHOULD_NOT_MATCH", "status": "running"}),
        );

        let socket = TestTmuxSocket::new("p086-s5-raw-tag");
        let pane = socket.tmux_ok(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-s",
            "subcli",
            "-n",
            "alpha-project/leader",
            "--",
            "sleep",
            "60",
        ]);
        let raw_tag = format!("  {job}  ");
        socket.tmux_ok(&["set-option", "-p", "-t", &pane, "@codinghub_job", &raw_tag]);

        let entries = collect_subcli_pool(&socket.name, &[project.clone()]).await;
        let entry = find(&entries, &pane);
        assert_eq!(entry.job, raw_tag, "必须保留原始任务号文本");
        assert!(!entry.meta_found, "带空格的非法任务号不得读 meta");
        assert!(entry.project_dir.is_none());
        assert!(entry.title.is_none());
        assert!(entry.status.is_none());
    }

    #[tokio::test]
    async fn meta_missing_fields_and_oversized_files_are_reported_as_absent() {
        if !tmux_available() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempdir().unwrap();
        let project = tmp.path().join("alpha-project");
        fs::create_dir_all(&project).unwrap();
        let partial_job = "alpha-20261205-001841-cccc";
        write_meta(
            &project,
            partial_job,
            json!({"job": partial_job, "status": "done", "title": "部分字段"}),
        );
        let oversized_job = "alpha-20261205-001841-dddd";
        let oversized_dir = project.join("work/subcli/jobs").join(oversized_job);
        fs::create_dir_all(&oversized_dir).unwrap();
        fs::write(
            oversized_dir.join("meta.json"),
            format!(
                "{{\"job\":\"{oversized_job}\",\"pad\":\"{}\"}}",
                "x".repeat(300 * 1024)
            ),
        )
        .unwrap();
        // 第二项目有同名任务的有效 meta，但第一项目已存在超限文件：仍必须未匹配。
        let second_project = tmp.path().join("beta-project");
        write_meta(
            &second_project,
            oversized_job,
            json!({"job": oversized_job, "title": "SECOND_PROJECT_MUST_NOT_WIN"}),
        );

        let socket = TestTmuxSocket::new("p086-s5-meta-shape");
        let pane1 = socket.tmux_ok(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-s",
            "subcli",
            "-n",
            "alpha-project/leader",
            "--",
            "sleep",
            "60",
        ]);
        let pane2 = socket.tmux_ok(&[
            "split-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "subcli",
            "--",
            "sleep",
            "60",
        ]);
        socket.tmux_ok(&[
            "set-option",
            "-p",
            "-t",
            &pane1,
            "@codinghub_job",
            partial_job,
        ]);
        socket.tmux_ok(&[
            "set-option",
            "-p",
            "-t",
            &pane2,
            "@codinghub_job",
            oversized_job,
        ]);

        let entries = collect_subcli_pool(&socket.name, &[project.clone(), second_project]).await;
        let partial = find(&entries, &pane1);
        assert!(partial.meta_found);
        assert_eq!(partial.status.as_deref(), Some("done"));
        assert_eq!(partial.title.as_deref(), Some("部分字段"));
        assert!(partial.subcli.is_none(), "meta 缺字段必须为 null");
        assert!(partial.parent_name.is_none());
        assert!(partial.started_at.is_none());
        assert!(partial.attempts.is_none());
        assert!(partial.review_resumes.is_none());

        let oversized = find(&entries, &pane2);
        assert!(!oversized.meta_found, "超过 256 KiB 的 meta 不得读取");
        assert!(oversized.title.is_none());
        assert!(oversized.project_dir.is_none());
    }

    #[tokio::test]
    async fn absent_server_or_exact_subcli_session_returns_empty_even_with_prefix_session() {
        if !tmux_available() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempdir().unwrap();
        let project = tmp.path().join("alpha-project");
        fs::create_dir_all(&project).unwrap();
        let socket = TestTmuxSocket::new("p086-s5-no-exact");

        // 没有任何 tmux server。
        let entries = collect_subcli_pool(&socket.name, &[project.clone()]).await;
        assert!(entries.is_empty(), "无 server 必须返回空数组: {entries:?}");

        // 同前缀 session 存在，但精确 `subcli` 不存在：tmux 3.5a 对 `-t subcli`
        // 会前缀回退；接口必须仍返回空数组。
        socket.tmux_ok(&[
            "new-session",
            "-d",
            "-s",
            "subcli-other",
            "-n",
            "alpha-project/leader",
            "--",
            "sleep",
            "60",
        ]);
        let entries = collect_subcli_pool(&socket.name, &[project.clone()]).await;
        assert!(
            entries.is_empty(),
            "缺失精确 subcli session 时不得回退同前缀会话: {entries:?}"
        );
    }
}
