#[cfg(test)]
use super::*;


/// Test-only since D-015: the remote Google quota probe was removed; the pure
/// tier normalization below survives solely for the `parse_antigravity_quota`
/// unit tests (regression baseline).
#[cfg(test)]
pub(super) fn normalize_antigravity_tier(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "g1-ultra-tier" || lower.contains("ultra") {
        "Ultra".to_string()
    } else if lower == "g1-pro-tier" || lower.contains("pro") {
        "Pro".to_string()
    } else if lower.contains("free") {
        "Free".to_string()
    } else {
        raw.trim().to_string()
    }
}


/// Test-only since D-015: the remote quota probe that consumed this aggregator
/// was removed; it survives solely for `parse_antigravity_quota` unit tests.
#[cfg(test)]
pub(super) struct GroupAcc {
    min_frac: f64,
    earliest_reset: Option<String>,
    names: Vec<String>,
}


#[cfg(test)]
impl GroupAcc {
    fn new() -> Self {
        Self {
            min_frac: 1.0,
            earliest_reset: None,
            names: Vec::new(),
        }
    }

    fn push(&mut self, frac: f64, reset_time: Option<&str>, display_name: &str) {
        if self.names.is_empty() || frac < self.min_frac {
            self.min_frac = frac;
        }
        if let Some(rt) = reset_time.filter(|s| !s.trim().is_empty()) {
            let replace = match &self.earliest_reset {
                None => true,
                Some(cur) => rt < cur.as_str(),
            };
            if replace {
                self.earliest_reset = Some(rt.to_string());
            }
        }
        let name = display_name.trim();
        if !name.is_empty() && !self.names.iter().any(|n| n == name) {
            self.names.push(name.to_string());
        }
    }

    fn into_window(self, id: &str, label: &str) -> QuotaWindow {
        let detail = if self.names.is_empty() {
            None
        } else if self.names.len() <= 3 {
            Some(self.names.join(" · "))
        } else {
            Some(format!(
                "{} 等 {} 个模型",
                self.names[..3].join(" · "),
                self.names.len()
            ))
        };
        QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent: (self.min_frac.clamp(0.0, 1.0) * 100.0).round() as i32,
            reset_at: self.earliest_reset,
            detail, balance_text: None,
        }
    }
}


/// Test-only since D-015: kept for the `parse_antigravity_quota` unit tests.
#[cfg(test)]
pub fn parse_antigravity_quota(
    models_json: &Value,
    summary_json: Option<&Value>,
    tier: Option<String>,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    // 归一化原始 tier（幂等）——与已移除的远程探测内部行为保持一致。
    let tier = tier.map(|t| normalize_antigravity_tier(&t));
    let mut gemini_pro = GroupAcc::new();
    let mut gemini_flash = GroupAcc::new();
    let mut claude_gpt = GroupAcc::new();
    let mut others: Vec<QuotaWindow> = Vec::new();

    let mut model_entries: Vec<(String, &Value)> = Vec::new();
    if let Some(obj) = models_json.get("models").and_then(Value::as_object) {
        for (k, v) in obj {
            model_entries.push((k.clone(), v));
        }
    } else if let Some(arr) = models_json.get("models").and_then(Value::as_array) {
        for item in arr {
            let key = item
                .get("model")
                .or_else(|| item.get("id"))
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            model_entries.push((key.to_string(), item));
        }
    }
    model_entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (model_id, info) in model_entries {
        let Some(quota_info) = info.get("quotaInfo") else {
            continue;
        };
        let Some(frac) = quota_info.get("remainingFraction").and_then(Value::as_f64) else {
            continue;
        };
        let reset_time = quota_info
            .get("resetTime")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let display = info
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&model_id);

        let lower = model_id.to_ascii_lowercase();
        if lower.starts_with("tab_") {
            continue;
        }
        if lower.contains("gemini") && lower.contains("flash") {
            gemini_flash.push(frac, reset_time, display);
        } else if lower.contains("gemini") {
            gemini_pro.push(frac, reset_time, display);
        } else if lower.contains("claude") || lower.contains("gpt") || lower.contains("oss") {
            claude_gpt.push(frac, reset_time, display);
        } else {
            others.push(QuotaWindow {
                id: model_id.clone(),
                label: display.to_string(),
                group: Some("other_models".to_string()),
                remaining_percent: (frac.clamp(0.0, 1.0) * 100.0).round() as i32,
                reset_at: reset_time.map(str::to_string),
                detail: None, balance_text: None,
            });
        }
    }

    let mut summary_windows: Vec<(u8, QuotaWindow)> = Vec::new();
    if let Some(summary) = summary_json {
        if let Some(groups) = summary.get("groups").and_then(Value::as_array) {
            for grp in groups {
                let grp_name = grp
                    .get("displayName")
                    .or_else(|| grp.get("groupId"))
                    .or_else(|| grp.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(buckets) = grp.get("buckets").and_then(Value::as_array) {
                    for bucket in buckets {
                        let Some(bucket_id) = bucket.get("bucketId").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some(frac) = bucket.get("remainingFraction").and_then(Value::as_f64)
                        else {
                            continue;
                        };
                        let reset_at = bucket
                            .get("resetTime")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let (rank, label, detail) = match bucket_id {
                            "gemini-5h" => (
                                0u8,
                                "Gemini (5h)".to_string(),
                                Some("Gemini 全系 · 5 小时窗口".to_string()),
                            ),
                            "gemini-weekly" => (
                                1u8,
                                "Gemini (周配额)".to_string(),
                                Some("Gemini 全系 · 7 天周配额".to_string()),
                            ),
                            "3p-5h" => (
                                2u8,
                                "Claude / GPT (5h)".to_string(),
                                Some("Claude & GPT · 5 小时窗口".to_string()),
                            ),
                            "3p-weekly" => (
                                3u8,
                                "Claude / GPT (周配额)".to_string(),
                                Some("Claude & GPT · 7 天周配额".to_string()),
                            ),
                            _ => {
                                let raw_label = bucket
                                    .get("displayName")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| {
                                        if grp_name.is_empty() {
                                            bucket_id.to_string()
                                        } else {
                                            format!("{grp_name} · {bucket_id}")
                                        }
                                    });
                                (
                                    10u8,
                                    raw_label,
                                    (!grp_name.is_empty()).then(|| grp_name.to_string()),
                                )
                            }
                        };
                        let win_id = format!("summary_{bucket_id}");
                        if !summary_windows.iter().any(|(_, w)| w.id == win_id) {
                            summary_windows.push((
                                rank,
                                QuotaWindow {
                                    id: win_id,
                                    label,
                                    group: Some("summary".to_string()),
                                    remaining_percent: (frac.clamp(0.0, 1.0) * 100.0).round()
                                        as i32,
                                    reset_at,
                                    detail, balance_text: None,
                                },
                            ));
                        }
                    }
                }
            }
        }
    }
    summary_windows.sort_by_key(|(rank, _)| *rank);

    let mut windows = Vec::new();
    // When Google's official summary buckets (e.g. Gemini 5h/Weekly + Claude/GPT 5h/Weekly) are present,
    // display those crisp official quota pools directly instead of cluttering cards with dozens of model rows.
    if summary_windows.len() >= 2 {
        windows.extend(summary_windows.into_iter().map(|(_, w)| w));
    } else {
        if !gemini_pro.names.is_empty() {
            windows.push(gemini_pro.into_window("gemini_pro", "Gemini Pro"));
        }
        if !gemini_flash.names.is_empty() {
            windows.push(gemini_flash.into_window("gemini_flash", "Gemini Flash"));
        }
        if !claude_gpt.names.is_empty() {
            windows.push(claude_gpt.into_window("claude_gpt", "Claude / GPT"));
        }
        windows.extend(others);
        windows.extend(summary_windows.into_iter().map(|(_, w)| w));
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: tier,
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}
