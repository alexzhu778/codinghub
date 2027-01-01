//! NDJSON stdin/stdout differential test driver for `ovis-skills-scanner`.

use std::collections::HashMap;
use std::io::{self, BufRead, BufWriter, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ovis_skills_scanner::claude;
use ovis_skills_scanner::skill_ignore::SkillIgnore;
use ovis_skills_scanner::types::{CommandSource, ProcessRoots, pane_commands};
use ovis_skills_scanner::walk::{
    LooseMarkdown, WalkDepth, WalkRules, custom_commands, parse_jsonc, walk_skills,
};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    SkillIgnore {
        rules: Vec<IgnoreRuleInput>,
        paths: Vec<String>,
    },
    WalkSkills {
        root: String,
        depth: String,
        loose_markdown: String,
        ignore_files: bool,
        require_description: bool,
    },
    WalkCommands {
        root: String,
        source: String,
        sort_by_name: bool,
    },
    WalkJsonc {
        text: String,
    },
    PaneCommands {
        agent: String,
        cwd: Option<String>,
        home: String,
        environ: Option<Vec<String>>,
        version: Option<String>,
    },
    ClaudeComparableName {
        input: String,
    },
}

#[derive(Deserialize)]
struct IgnoreRuleInput {
    content: String,
    prefix: String,
}

#[derive(Serialize)]
struct WalkSkillOut {
    name: String,
    description: String,
    path: String,
    id: Option<String>,
}

fn handle(req: Request) -> Value {
    match req {
        Request::SkillIgnore { rules, paths } => {
            let mut matcher = SkillIgnore::new();
            for r in rules {
                matcher.add(&r.content, &r.prefix);
            }
            let results: Vec<bool> = paths.iter().map(|p| matcher.ignores(p)).collect();
            serde_json::json!({ "results": results })
        }
        Request::WalkSkills {
            root,
            depth,
            loose_markdown,
            ignore_files,
            require_description,
        } => {
            let rules = WalkRules {
                depth: if depth == "recursive" {
                    WalkDepth::Recursive
                } else {
                    WalkDepth::One
                },
                loose_markdown: match loose_markdown.as_str() {
                    "root" => LooseMarkdown::Root,
                    "nested" => LooseMarkdown::Nested,
                    _ => LooseMarkdown::None,
                },
                ignore_files,
                require_description,
                ..Default::default()
            };
            let found = walk_skills(Path::new(&root), &rules, None);
            let skills: Vec<WalkSkillOut> = found
                .into_iter()
                .map(|s| WalkSkillOut {
                    name: s.name,
                    description: s.description,
                    path: s.path,
                    id: s.id,
                })
                .collect();
            serde_json::json!({ "skills": skills })
        }
        Request::WalkCommands {
            root,
            source,
            sort_by_name,
        } => {
            let src = if source == "project" {
                CommandSource::Project
            } else {
                CommandSource::User
            };
            let commands = custom_commands(Path::new(&root), src, None, None, sort_by_name);
            serde_json::json!({ "commands": commands })
        }
        Request::WalkJsonc { text } => {
            let val = parse_jsonc(&text).unwrap_or(Value::Null);
            serde_json::json!({ "value": val })
        }
        Request::PaneCommands {
            agent,
            cwd,
            home,
            environ,
            version,
        } => {
            let process = ProcessRoots {
                environ,
                ..Default::default()
            };
            let commands = pane_commands(
                Some(&agent),
                cwd.as_deref(),
                &home,
                process,
                version.as_deref(),
                Some(HashMap::new()),
            );
            serde_json::json!({ "commands": commands })
        }
        Request::ClaudeComparableName { input } => {
            let output = claude::comparable_name(&input);
            serde_json::json!({ "output": output })
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(trimmed) {
            Ok(req) => handle(req),
            Err(err) => serde_json::json!({ "error": err.to_string() }),
        };
        let _ = serde_json::to_writer(&mut out, &resp);
        let _ = writeln!(out);
        let _ = out.flush();
    }
}
