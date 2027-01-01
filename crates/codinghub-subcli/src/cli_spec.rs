//! Subcommand specification table and CLI argument parsing,
//! mirroring `scripts/subcli.mjs::parseCliArgs` with the legacy
//! `worktree --repo` unknown-option bug fixed (`--repo` is a value
//! flag here) and `discard --force` added for the fail-closed
//! dirty-worktree guard.

use crate::error::{SubcliError, SubcliResult};
use std::collections::BTreeMap;

/// One CLI option.
#[derive(Debug, Clone, PartialEq)]
pub struct OptSpec {
    /// Flag spelling (`--task`).
    pub name: &'static str,
    /// Whether it takes a value.
    pub takes_value: bool,
    /// Short description.
    pub description: &'static str,
}

/// One subcommand spec.
#[derive(Debug, Clone, PartialEq)]
pub struct SubcommandSpec {
    /// Subcommand name.
    pub name: &'static str,
    /// Usage line.
    pub usage: &'static str,
    /// Positional argument label, if any.
    pub positional: Option<&'static str>,
    /// Options accepted by this subcommand.
    pub options: &'static [OptSpec],
    /// Exempt from the nested-subcli guard (the `_pane` entry itself).
    pub nested_exempt: bool,
}

const fn flag(name: &'static str, takes_value: bool, description: &'static str) -> OptSpec {
    OptSpec {
        name,
        takes_value,
        description,
    }
}

const PROJECT_ROOT_OPT: OptSpec = flag("--project-root", true, "项目根目录");
const JSON_OPT: OptSpec = flag("--json", false, "JSON 输出");
const FORCE_OPT: OptSpec = flag("--force", false, "强制执行（跳过状态/脏工作树保护）");

/// All subcommands (legacy table + `_pane` internal entry).
pub const SUBCOMMANDS: &[SubcommandSpec] = &[
    SubcommandSpec {
        name: "spawn",
        usage: "spawn --task <file> [--subcli <名>] [--role read|write] [--allow-dirty-base] [--parent <名>] [--project-root <dir>]",
        positional: None,
        options: &[
            flag("--task", true, "任务单文件"),
            flag("--subcli", true, "subcli 配置名"),
            flag("--role", true, "read|write"),
            flag("--allow-dirty-base", false, "允许脏基线派发"),
            flag("--parent", true, "父级席位（仅宿主机 human）"),
            PROJECT_ROOT_OPT,
        ],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "run",
        usage: "run --task <file> [--subcli <名>] [--role read|write] [--allow-dirty-base] [--parent <名>] [--wait <秒>] [--project-root <dir>]",
        positional: None,
        options: &[
            flag("--task", true, "任务单文件"),
            flag("--subcli", true, "subcli 配置名"),
            flag("--role", true, "read|write"),
            flag("--allow-dirty-base", false, "允许脏基线派发"),
            flag("--parent", true, "父级席位（仅宿主机 human）"),
            flag("--wait", true, "等待秒数"),
            PROJECT_ROOT_OPT,
        ],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "resume",
        usage: "resume <job> (--message <text> | --message-file <f>) [--project-root <dir>]",
        positional: Some("<job>"),
        options: &[
            flag("--message", true, "续接消息"),
            flag("--message-file", true, "续接消息文件"),
            PROJECT_ROOT_OPT,
        ],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "status",
        usage: "status [<job>] [--all] [--json] [--project-root <dir>]",
        positional: Some("[<job>]"),
        options: &[
            flag("--all", false, "列出全部任务"),
            JSON_OPT,
            PROJECT_ROOT_OPT,
        ],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "cancel",
        usage: "cancel <job> [--project-root <dir>]",
        positional: Some("<job>"),
        options: &[PROJECT_ROOT_OPT],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "merge",
        usage: "merge <job> [--message <m>] [--force] [--project-root <dir>]",
        positional: Some("<job>"),
        options: &[
            flag("--message", true, "合并提交信息"),
            FORCE_OPT,
            PROJECT_ROOT_OPT,
        ],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "rollback",
        usage: "rollback <job> [--dry-run] [--message <m>] [--json] [--project-root <dir>]",
        positional: Some("<job>"),
        options: &[
            flag("--dry-run", false, "仅预览回滚"),
            flag("--message", true, "回滚提交信息"),
            JSON_OPT,
            PROJECT_ROOT_OPT,
        ],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "discard",
        usage: "discard <job> [--force] [--project-root <dir>]",
        positional: Some("<job>"),
        options: &[FORCE_OPT, PROJECT_ROOT_OPT],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "gc",
        usage: "gc [--days 7] [--force] [--project-root <dir>]",
        positional: None,
        options: &[
            flag("--days", true, "过期天数"),
            FORCE_OPT,
            PROJECT_ROOT_OPT,
        ],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "attach",
        usage: "attach <job> [--project-root <dir>]",
        positional: Some("<job>"),
        options: &[PROJECT_ROOT_OPT],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "reap",
        usage: "reap [--json] [--project-root <dir>]",
        positional: None,
        options: &[JSON_OPT, PROJECT_ROOT_OPT],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "kickoff",
        usage: "kickoff --stage <NNN> --to <名字> [--id C###] [--project-root <dir>]",
        positional: None,
        options: &[
            flag("--stage", true, "三位阶段编号"),
            flag("--to", true, "登记成员（supervisor）"),
            flag("--id", true, "协调编号 C###"),
            PROJECT_ROOT_OPT,
        ],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "adopt",
        usage: "adopt <job> --to <名字> [--project-root <dir>]",
        positional: Some("<job>"),
        options: &[flag("--to", true, "接手成员"), PROJECT_ROOT_OPT],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "worktree",
        usage: "worktree --title <标题> [--repo <相对路径>] [--allow-dirty-base] [--json] [--project-root <dir>]",
        positional: None,
        options: &[
            flag("--title", true, "副本任务标题"),
            flag("--repo", true, "业务仓相对路径（默认 repo）"),
            flag("--allow-dirty-base", false, "允许脏基线开副本"),
            JSON_OPT,
            PROJECT_ROOT_OPT,
        ],
        nested_exempt: false,
    },
    SubcommandSpec {
        name: "_pane",
        usage: "_pane <job> [--project-root <dir>]",
        positional: Some("<job>"),
        options: &[PROJECT_ROOT_OPT],
        nested_exempt: true,
    },
];

/// Looks up a subcommand spec by name.
pub fn subcommand_spec(name: &str) -> Option<&'static SubcommandSpec> {
    SUBCOMMANDS.iter().find(|spec| spec.name == name)
}

/// Parsed CLI arguments (legacy shape: positional list keeps the
/// subcommand at index 0).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedArgs {
    /// Value options keyed by flag name without `--` (camelCase
    /// aliases kept as in legacy: messageFile, projectRoot, …).
    pub opts: BTreeMap<String, String>,
    /// Boolean flags present.
    pub bool_opts: std::collections::BTreeSet<String>,
    /// Positional arguments (subcommand first).
    pub positional: Vec<String>,
}

const VALUE_FLAGS: &[(&str, &str)] = &[
    ("--task", "task"),
    ("--subcli", "subcli"),
    ("--role", "role"),
    ("--parent", "parent"),
    ("--wait", "wait"),
    ("--message", "message"),
    ("--message-file", "messageFile"),
    ("--days", "days"),
    ("--project-root", "projectRoot"),
    ("--stage", "stage"),
    ("--to", "to"),
    ("--id", "id"),
    ("--title", "title"),
    // Stage 185 fix: legacy parser rejected --repo as unknown.
    ("--repo", "repo"),
];

const BOOL_FLAGS: &[(&str, &str)] = &[
    ("--allow-dirty-base", "allowDirtyBase"),
    ("--all", "all"),
    ("--json", "json"),
    ("--force", "force"),
    ("--dry-run", "dryRun"),
    ("--help", "help"),
    ("-h", "help"),
];

/// Extracts the subcommand token (legacy `extractSubcommand`):
/// skips value-flag pairs and flags, returns the first positional.
pub fn extract_subcommand(raw_args: &[String]) -> String {
    let mut i = 0usize;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        if VALUE_FLAGS.iter().any(|(flag, _)| flag == arg) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return arg.clone();
    }
    String::new()
}

/// Parses CLI args (legacy semantics): unknown options and missing
/// values are `INVALID_PARAMS`/2; value flags other than `--message`
/// reject values starting with `-`.
pub fn parse_cli_args(raw_args: &[String]) -> SubcliResult<ParsedArgs> {
    let mut parsed = ParsedArgs::default();
    let mut i = 0usize;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        if let Some((_, key)) = BOOL_FLAGS.iter().find(|(flag, _)| flag == arg) {
            parsed.bool_opts.insert(key.to_string());
            i += 1;
            continue;
        }
        if let Some((flag, key)) = VALUE_FLAGS.iter().find(|(flag, _)| flag == arg) {
            if i + 1 >= raw_args.len() {
                return Err(SubcliError::invalid_params(format!("{flag} 缺少参数值")));
            }
            let val = &raw_args[i + 1];
            if *flag != "--message" && val.starts_with('-') {
                return Err(SubcliError::invalid_params(format!(
                    "{flag} 参数值不能以 '-' 开头: {val}"
                )));
            }
            parsed.opts.insert(key.to_string(), val.clone());
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            return Err(SubcliError::invalid_params(format!("未知选项 \"{arg}\"")));
        }
        parsed.positional.push(arg.clone());
        i += 1;
    }
    Ok(parsed)
}

impl ParsedArgs {
    /// Subcommand (first positional).
    pub fn subcommand(&self) -> Option<&str> {
        self.positional.first().map(String::as_str)
    }

    /// Value option by legacy key.
    pub fn opt(&self, key: &str) -> Option<&str> {
        self.opts.get(key).map(String::as_str)
    }

    /// Boolean flag presence by legacy key.
    pub fn flag(&self, key: &str) -> bool {
        self.bool_opts.contains(key)
    }
}

/// Help text (legacy `printHelp`).
pub fn print_help() -> String {
    let mut lines: Vec<String> = vec![
        "用法：codinghub subcli <子命令> [选项]".to_string(),
        "子命令：".to_string(),
    ];
    for spec in SUBCOMMANDS {
        if spec.name == "_pane" {
            continue;
        }
        lines.push(format!("  {}", spec.usage));
    }
    lines.push("通用选项：--project-root <dir>".to_string());
    lines.push(String::new());
    lines.join("\n")
}
