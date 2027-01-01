use super::*;


/// Claude OAuth 账户计划档位归一化（纯本地解析）：优先 `rateLimitTier`
/// （保 Max 5x/20x 档位精度），缺省或为空再回落 `subscriptionType`。
/// 062 S3 起由 statusLine 额度读盘的生产路径复用（不再 test-only）。
/// 077 I-110：`rateLimitTier` 归一化后为无意义泛指占位（小写比较
/// `"ai"`/`"default"`，如 Pro 套餐的 `default_claude_ai`）时跳过并继续
/// 回落 `subscriptionType`；`default_claude_max_5x/20x` 等精度档严格保留
/// 既有优先级；两键皆缺/皆泛指时返回 `None`（绝不返回 `"Ai"`）。
pub(super) fn extract_claude_plan_tier(oauth: &Value) -> Option<String> {
    let is_generic_placeholder = |tier: &str| {
        matches!(
            tier.to_ascii_lowercase().as_str(),
            "" | "ai" | "default"
        )
    };
    let rate_limit_tier = oauth
        .get("rateLimitTier")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !is_generic_placeholder(s));
    if let Some(tier) = rate_limit_tier {
        return Some(tier);
    }
    oauth
        .get("subscriptionType")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty())
}


// ---------------- 062 S3：Claude 原生 statusLine `rate_limits` 纯本地读盘通道 ----------------
// I-094 红线保持：Claude 官方订阅卡的面板伪造查额链路已彻底拆除，额度改为
// 读 Claude Code 原生 statusLine 推送并经钩子脚本落盘的本地读数；零网络请求、
// 零 OAuth 刷新、零 DB 密文回写。第三方 `AuthKind::ApiKey` 卡（BigModel/Kimi/
// DeepSeek 等）在 `fetch_profile_quota` 的 ApiKey 分支先行路由，不受此通道影响。

/// 静默读取 JSON 文件：不存在/不可读/坏 JSON 一律返回 `None`
/// （绝不报错、绝不写入）。
pub(super) fn read_json_if_exists(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}


/// statusLine `resets_at` → RFC3339：epoch 秒（数值或数字字符串）转
/// RFC3339；已是 RFC3339 字符串原样保留；其余返回 `None`。
pub(super) fn parse_statusline_reset_at(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if let Some(secs) = value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    {
        return DateTime::<Utc>::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339());
    }
    if let Some(text) = value.as_str() {
        if DateTime::parse_from_rfc3339(text).is_ok() {
            return Some(text.to_string());
        }
    }
    None
}


/// 解析 Claude 原生 statusLine payload 的 `rate_limits.{five_hour,seven_day}`：
/// 仅收录含合法有限数值 `used_percentage` 的窗口，且
/// `remaining_percent = (100.0 - used).clamp(0.0, 100.0)`、`resets_at`
/// 转 RFC3339；当 `resets_at <= now` 时标为「已重置」（用量按 0 计，
/// `remaining_percent = 100`，不作错误）；零网络。
pub(super) fn parse_claude_statusline_rate_limits_at(val: &Value, now: DateTime<Utc>) -> Vec<QuotaWindow> {
    let mut windows = Vec::new();
    let Some(limits) = val.get("rate_limits") else {
        return windows;
    };
    for (id, label) in [("five_hour", "5 小时窗口"), ("seven_day", "7 天窗口")] {
        let Some(entry) = limits.get(id) else {
            continue;
        };
        let Some(used) = entry.get("used_percentage").and_then(Value::as_f64) else {
            continue;
        };
        if !used.is_finite() {
            continue;
        }
        let reset_at = parse_statusline_reset_at(entry.get("resets_at"));
        let is_reset = reset_at
            .as_deref()
            .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
            .is_some_and(|dt| dt.with_timezone(&Utc) <= now);
        let (remaining_percent, detail) = if is_reset {
            (100, Some("已重置".to_string()))
        } else {
            (((100.0 - used).clamp(0.0, 100.0)).round() as i32, None)
        };
        windows.push(QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent,
            reset_at,
            detail, balance_text: None,
        });
    }
    windows
}


/// 读取读数文件的最后更新时间：优先 JSON 内 `updated_at` 字符串，缺失时回落文件 mtime，
/// 均不可用时回落调用方传入时间。
pub(super) fn resolve_statusline_reading_updated_at(path: &Path, val: &Value, fallback: &str) -> String {
    if let Some(ts) = val
        .get("updated_at")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return ts.to_string();
    }
    if let Ok(meta) = std::fs::metadata(path) {
        if let Ok(mtime) = meta.modified() {
            let dt: DateTime<Utc> = mtime.into();
            return dt.to_rfc3339();
        }
    }
    fallback.to_string()
}


/// 来源读数 + 窗口解析齐全时的快照构造；空窗口返回 `None`（继续下一来源）。
pub(super) fn statusline_snapshot_from_windows(
    windows: Vec<QuotaWindow>,
    plan_tier: Option<String>,
    account_email: Option<String>,
    updated_at: String,
) -> Option<QuotaSnapshot> {
    if windows.is_empty() {
        return None;
    }
    Some(QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    })
}


/// 来源 2 的严格账号归属守卫：判定是否采纳宿主机 herdr statusline 读数。
/// 独立副号必须本号 UUID 存在且与 herdr 记录完全一致（绝不误吃宿主或其他
/// 账号的读数）；宿主主号两侧均有值必须相等，任一侧缺值放行。
pub(super) fn herdr_statusline_belongs_to_account(
    is_host_default: bool,
    local_uuid: Option<&str>,
    herdr_acct_id: Option<&str>,
) -> bool {
    if is_host_default {
        match (local_uuid, herdr_acct_id) {
            (Some(uuid), Some(id)) => uuid == id,
            _ => true,
        }
    } else {
        local_uuid.is_some() && herdr_acct_id.is_some() && herdr_acct_id == local_uuid
    }
}


/// Claude 官方订阅卡（非 ApiKey）额度快照：纯同步本地读盘两级来源
/// ① 钩子脚本落盘的 `<account_dir>/codinghub-rate-limits.json`；
/// ② 宿主机 `<user_home>/.herdr/statusline-last.json`（严格账号归属守卫防
/// 跨号串读）。两来源均无有效窗口时返回 `supported: true` + 空窗口的
/// 零网络引导文案。
pub(super) fn read_claude_statusline_quota(
    user_home: &Path,
    payload: &SecretPayload,
    updated_at: String,
) -> QuotaSnapshot {
    read_claude_statusline_quota_at(user_home, payload, Utc::now(), updated_at)
}


pub(super) fn read_claude_statusline_quota_at(
    user_home: &Path,
    payload: &SecretPayload,
    now: DateTime<Utc>,
    updated_at: String,
) -> QuotaSnapshot {
    // 1. 解析账号目录：D-017 零拷贝卡用绑定目录；存量非零拷贝卡回退宿主
    //    `~/.claude` 并按宿主主号处理。
    let (account_dir, is_host_default) =
        match account_dirs::resolve_account_dir(AgentKind::Claude, payload, user_home) {
            Some(Ok((dir, is_host_default))) => (dir, is_host_default),
            _ => (user_home.join(".claude"), true),
        };

    // 2. 只读解析账号身份：`.claude.json` 的 oauthAccount（UUID + 邮箱）与
    //    `.credentials.json` 的 claudeAiOauth（计划档位）。任何缺失/坏 JSON
    //    静默回退 None，绝不报错、绝不写入。
    let claude_json = read_json_if_exists(&account_dir.join(".claude.json"));
    let local_uuid = claude_json
        .as_ref()
        .and_then(|v| v.pointer("/oauthAccount/accountUuid"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut account_email = claude_json
        .as_ref()
        .and_then(|v| v.pointer("/oauthAccount/emailAddress"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let plan_tier = read_json_if_exists(&account_dir.join(".credentials.json"))
        .and_then(|v| v.get("claudeAiOauth").cloned())
        .and_then(|oauth| extract_claude_plan_tier(&oauth));

    // 3. 来源 1：账号目录内的钩子落盘读数（每账号物理隔离，优先采纳）。
    let account_rates_path = account_dir.join("codinghub-rate-limits.json");
    if let Some(val) = read_json_if_exists(&account_rates_path) {
        let reading_updated_at =
            resolve_statusline_reading_updated_at(&account_rates_path, &val, &updated_at);
        if let Some(snap) = statusline_snapshot_from_windows(
            parse_claude_statusline_rate_limits_at(&val, now),
            plan_tier.clone(),
            account_email.clone(),
            reading_updated_at,
        ) {
            return snap;
        }
    }

    // 4. 来源 2：宿主机 herdr statusline 落盘读数 + 严格账号归属守卫（最后兜底）。
    let herdr_rates_path = user_home.join(".herdr/statusline-last.json");
    if let Some(val) = read_json_if_exists(&herdr_rates_path) {
        let herdr_acct_id = val.pointer("/_herdr/account/id").and_then(Value::as_str);
        let herdr_acct_label = val
            .pointer("/_herdr/account/label")
            .and_then(Value::as_str);
        if herdr_statusline_belongs_to_account(is_host_default, local_uuid.as_deref(), herdr_acct_id)
        {
            if is_host_default && account_email.is_none() {
                if let Some(label) = herdr_acct_label {
                    account_email = Some(label.to_string());
                }
            }
            let reading_updated_at =
                resolve_statusline_reading_updated_at(&herdr_rates_path, &val, &updated_at);
            if let Some(snap) = statusline_snapshot_from_windows(
                parse_claude_statusline_rate_limits_at(&val, now),
                plan_tier.clone(),
                account_email.clone(),
                reading_updated_at,
            ) {
                return snap;
            }
        }
    }

    // 5. 两来源均无有效窗口：友好零网络引导快照（绝不报错、绝不刷额度）。
    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email,
        windows: Vec::new(),
        is_forbidden: false,
        error: Some("打开一次 Claude 并完成一轮对话后显示".to_string()),
        updated_at,
    }
}


/// Test-only since I-094：伪造查额响应解析器仅服务其单元测试（回归基线），
/// 与 `parse_antigravity_quota` 同先例。
#[cfg(test)]
pub fn parse_claude_usage(
    usage_json: &Value,
    plan_tier: Option<String>,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let mappings = [
        ("five_hour", "five_hour", "5 小时会话"),
        ("seven_day", "seven_day", "7 天周配额"),
        ("seven_day_sonnet", "seven_day_sonnet", "7 天 Sonnet"),
        ("seven_day_opus", "seven_day_opus", "7 天 Opus"),
    ];

    let mut windows = Vec::new();
    for (field, id, label) in mappings {
        let Some(entry) = usage_json.get(field).filter(|v| v.is_object()) else {
            continue;
        };
        let Some(utilization) = entry.get("utilization").and_then(Value::as_f64) else {
            continue;
        };
        let remaining_percent = (100.0 - utilization).round().clamp(0.0, 100.0) as i32;
        let reset_at = entry
            .get("resets_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        windows.push(QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent,
            reset_at,
            detail: None, balance_text: None,
        });
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: plan_tier.filter(|s| !s.is_empty()),
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}
