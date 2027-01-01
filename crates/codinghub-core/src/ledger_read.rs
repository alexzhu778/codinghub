use crate::CoreRpcError;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy)]
pub struct LedgerCategory {
    pub name: &'static str,
    pub rel_path: &'static str,
}

/// 1:1 match with `core/l2/ledger-read.mjs::LEDGER_CATEGORIES`.
pub const LEDGER_CATEGORIES: &[LedgerCategory] = &[
    LedgerCategory {
        name: "tasks",
        rel_path: "ledger/tasks.md",
    },
    LedgerCategory {
        name: "log",
        rel_path: "ledger/log.md",
    },
    LedgerCategory {
        name: "decisions",
        rel_path: "ledger/decisions.md",
    },
    LedgerCategory {
        name: "gotchas",
        rel_path: "ledger/gotchas.md",
    },
    LedgerCategory {
        name: "issues",
        rel_path: "ledger/issues.md",
    },
    LedgerCategory {
        name: "params",
        rel_path: "ledger/params.md",
    },
    LedgerCategory {
        name: "experiments",
        rel_path: "ledger/experiments.md",
    },
    LedgerCategory {
        name: "research",
        rel_path: "ledger/research.md",
    },
    LedgerCategory {
        name: "roster",
        rel_path: "ledger/roster.md",
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerReadResult {
    #[serde(rename = "projectRoot")]
    pub project_root: String,
    pub category: String,
    pub file: String,
    pub selector: Option<String>,
    pub latest: Option<u64>,
    pub output: String,
}

fn find_category(name: &str) -> Option<&'static LedgerCategory> {
    LEDGER_CATEGORIES.iter().find(|c| c.name == name)
}

fn table_sep_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\|[\s:-]*\|").unwrap())
}

fn table_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\| *(编号|文件|职位|类别|找它)").unwrap())
}

fn h2_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^##\s").unwrap())
}

fn is_table_data_row(line: &str) -> bool {
    line.starts_with('|') && !table_sep_re().is_match(line) && !table_header_re().is_match(line)
}

/// 1:1 port of `core/l2/ledger-read.mjs::readLedgerDocument`.
/// - Unknown category / non-positive `latest` / `latest` + `selector` conflict -> `INVALID_PARAMS` (exit 2)
/// - Missing ledger file or selector miss -> `NO_MATCH` (exit 4)
pub fn read_ledger_document(
    project_root: &Path,
    category: &str,
    selector: Option<&str>,
    latest: Option<u64>,
) -> Result<LedgerReadResult, CoreRpcError> {
    read_ledger_document_with_lang(project_root, category, selector, latest, None)
}

/// Bilingual (`zh` / `en`) variant of [`read_ledger_document`].
pub fn read_ledger_document_with_lang(
    project_root: &Path,
    category: &str,
    selector: Option<&str>,
    latest: Option<u64>,
    lang: Option<&str>,
) -> Result<LedgerReadResult, CoreRpcError> {
    let is_en = crate::resolver::normalize_caller_lang(lang) == Some("en");
    let cat_key = category.trim();
    let Some(cat) = find_category(cat_key) else {
        let valid: Vec<&str> = LEDGER_CATEGORIES.iter().map(|c| c.name).collect();
        let msg = if is_en {
            format!(
                "Unknown ledger category: {category} (allowed: {})",
                valid.join("|")
            )
        } else {
            format!("未知台账类别: {category}（允许：{}）", valid.join("|"))
        };
        return Err(CoreRpcError::invalid_params(msg));
    };

    if let Some(n) = latest
        && n == 0
    {
        let msg = if is_en {
            "latest must be a positive integer"
        } else {
            "latest 必须为正整数"
        };
        return Err(CoreRpcError::invalid_params(msg));
    }

    let sel = selector.map(|s| s.trim()).filter(|s| !s.is_empty());
    if latest.is_some() && sel.is_some() {
        let msg = if is_en {
            "latest and selector cannot be used together"
        } else {
            "latest 与 selector 不能同时使用"
        };
        return Err(CoreRpcError::invalid_params(msg));
    }

    let root_str = project_root.to_string_lossy().into_owned();
    let full_path = project_root.join(cat.rel_path);
    let raw = std::fs::read_to_string(&full_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            let msg = if is_en {
                format!("Ledger file not found: {}", cat.rel_path)
            } else {
                format!("台账文件不存在：{}", cat.rel_path)
            };
            CoreRpcError::no_match(msg)
        } else {
            let msg = if is_en {
                format!("Failed to read ledger file: {} ({e})", cat.rel_path)
            } else {
                format!("读取台账文件失败：{}（{e}）", cat.rel_path)
            };
            CoreRpcError::internal(msg)
        }
    })?;

    let lines: Vec<&str> = raw.split('\n').collect();

    if let Some(n) = latest {
        let rows: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|l| is_table_data_row(l))
            .collect();
        let header: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|l| l.starts_with('|'))
            .take(2)
            .collect();
        let take_n = usize::try_from(n).unwrap_or(usize::MAX);
        let tail_start = rows.len().saturating_sub(take_n);
        let mut out = header;
        out.extend_from_slice(&rows[tail_start..]);
        return Ok(LedgerReadResult {
            project_root: root_str,
            category: cat.name.to_string(),
            file: cat.rel_path.to_string(),
            selector: None,
            latest: Some(n),
            output: out.join("\n"),
        });
    }

    let Some(sel_str) = sel else {
        return Ok(LedgerReadResult {
            project_root: root_str,
            category: cat.name.to_string(),
            file: cat.rel_path.to_string(),
            selector: None,
            latest: None,
            output: lines.join("\n"),
        });
    };

    let sel_upper = sel_str.to_uppercase();

    // `## ` section match (decisions / gotchas / research / experiments etc.)
    if let Some(head_idx) = lines
        .iter()
        .position(|line| h2_re().is_match(line) && line.to_uppercase().contains(&sel_upper))
    {
        let mut end = lines.len();
        for (i, line) in lines.iter().enumerate().skip(head_idx + 1) {
            if h2_re().is_match(line) {
                end = i;
                break;
            }
        }
        return Ok(LedgerReadResult {
            project_root: root_str,
            category: cat.name.to_string(),
            file: cat.rel_path.to_string(),
            selector: Some(sel_upper),
            latest: None,
            output: lines[head_idx..end].join("\n"),
        });
    }

    // Table row match (exact uppercase or case-insensitive)
    let pipe_prefix = format!("| {sel_upper}");
    let space_needle = format!(" {sel_upper} ");
    let hits: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| {
            if line.starts_with(&pipe_prefix) || line.contains(&space_needle) {
                return true;
            }
            let upper = line.to_uppercase();
            upper.starts_with(&pipe_prefix) || upper.contains(&space_needle)
        })
        .collect();

    if hits.is_empty() {
        let msg = if is_en {
            format!("No match: \"{sel_str}\" not found in {}", cat.name)
        } else {
            format!("无命中：{} 里找不到 \"{}\"", cat.name, sel_str)
        };
        return Err(CoreRpcError::no_match(msg));
    }

    Ok(LedgerReadResult {
        project_root: root_str,
        category: cat.name.to_string(),
        file: cat.rel_path.to_string(),
        selector: Some(sel_upper),
        latest: None,
        output: hits.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_whole_file_section_table_latest_and_mutual_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger");
        std::fs::create_dir_all(&ledger).unwrap();
        std::fs::write(
            ledger.join("decisions.md"),
            "# Decisions\n\n| 编号 | Title |\n|---|---|\n| D-133 | Decision Yellow Badge |\n| D-136 | Core Service |\n",
        )
        .unwrap();

        let full = read_ledger_document(dir.path(), "decisions", None, None).unwrap();
        assert!(full.output.contains("D-133"));
        assert_eq!(full.project_root, dir.path().to_string_lossy());
        assert_eq!(full.latest, None);

        let row = read_ledger_document(dir.path(), "decisions", Some("D-133"), None).unwrap();
        assert!(row.output.contains("Decision Yellow Badge"));
        assert!(!row.output.contains("D-136"));

        let latest = read_ledger_document(dir.path(), "decisions", None, Some(1)).unwrap();
        assert_eq!(latest.latest, Some(1));
        assert!(latest.output.contains("D-136"));
        assert!(!latest.output.contains("D-133"));

        let conflict = read_ledger_document(dir.path(), "decisions", Some("D-133"), Some(1)).unwrap_err();
        assert_eq!(conflict.code, "INVALID_PARAMS");
        assert_eq!(conflict.exit_code, 2);

        let zero = read_ledger_document(dir.path(), "decisions", None, Some(0)).unwrap_err();
        assert_eq!(zero.code, "INVALID_PARAMS");
        assert_eq!(zero.exit_code, 2);

        let err = read_ledger_document(dir.path(), "decisions", Some("D-999"), None).unwrap_err();
        assert_eq!(err.code, "NO_MATCH");
        assert_eq!(err.exit_code, 4);
    }

    #[test]
    fn unknown_category_returns_invalid_params_exit2() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_ledger_document(dir.path(), "bogus", None, None).unwrap_err();
        assert_eq!(err.code, "INVALID_PARAMS");
        assert_eq!(err.exit_code, 2);
    }
}
