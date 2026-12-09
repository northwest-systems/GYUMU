use crate::core::error::Result;
use crate::verify::{DeltaItem, ReportData};

fn escape_cell(value: &str) -> String {
    value
        .replace('\r', "")
        .replace('\n', " ")
        .replace('|', "\\|")
}

fn push_delta_items(out: &mut String, items: &[DeltaItem]) {
    if items.is_empty() {
        out.push_str("- なし\n");
        return;
    }
    for item in items {
        let files_suffix = if item.files.is_empty() {
            String::new()
        } else {
            format!(" [{}]", item.files.join(", "))
        };
        out.push_str(&format!(
            "- `{}`: {}{}\n",
            item.id, item.summary, files_suffix
        ));
        if !item.reason.trim().is_empty() {
            out.push_str(&format!("  - 理由: {}\n", item.reason));
        }
        if !item.action.trim().is_empty() {
            out.push_str(&format!("  - 対応: {}\n", item.action));
        }
    }
}

fn push_delta_body(out: &mut String, report: &ReportData) {
    if let Some(notice) = &report.delta.escalation_notice {
        out.push_str(&format!("> **停止・人間確認が必要**: {notice}\n\n"));
    }
    out.push_str("### 不足（追加が必要）\n\n");
    push_delta_items(out, &report.delta.missing);
    out.push('\n');

    out.push_str("### 過剰（削除・Proposal分離・または amend が必要）\n\n");
    push_delta_items(out, &report.delta.excess);
    out.push('\n');

    if !report.delta.unresolved.is_empty() {
        out.push_str("### 未確定・手続き不備\n\n");
        push_delta_items(out, &report.delta.unresolved);
        out.push('\n');
    }

    if !report.delta.keep_satisfied.is_empty() {
        out.push_str(&format!(
            "### 充足済み（変更不要）\n\n- {}\n\n",
            report.delta.keep_satisfied.join(", ")
        ));
    }
}

pub fn render_delta_markdown(report: &ReportData) -> String {
    let mut out = String::new();
    let attempt_label = if report.delta.attempt > 0 {
        format!(" / attempt {}", report.delta.attempt)
    } else {
        String::new()
    };
    out.push_str(&format!(
        "# GYUMU Fidelity Delta ({}{}) - `{}`\n\n",
        report.summary.result, attempt_label, report.verify_id
    ));
    if report.summary.result == "PASS" && !report.delta.has_gaps() {
        out.push_str("- 追加・削除が必要な差分はありません（PASS）。\n");
        if !report.delta.keep_satisfied.is_empty() {
            out.push_str(&format!(
                "- 充足済み: {}\n",
                report.delta.keep_satisfied.join(", ")
            ));
        }
        return out;
    }
    push_delta_body(&mut out, report);
    out.push_str(&format!(
        "- Summary: Result={} (missing={}, excess={}, unresolved={}, satisfied={})\n",
        report.summary.result,
        report.delta.missing.len(),
        report.delta.excess.len(),
        report.delta.unresolved.len(),
        report.delta.keep_satisfied.len()
    ));
    out
}

pub fn render_markdown(report: &ReportData) -> String {
    let mut out = String::new();
    out.push_str("# GYUMU Fidelity Report\n\n");
    out.push_str(&format!("- Verify ID: `{}`\n", report.verify_id));
    if let Some(wr) = &report.work_ref {
        out.push_str(&format!("- Work Ref: `{}:{}`\n", wr.backend, wr.reference));
    }
    out.push('\n');

    if report.delta.has_gaps() {
        out.push_str("## Required Delta\n\n");
        push_delta_body(&mut out, report);
    }

    out.push_str("## Instruction\n\n");
    out.push_str(report.instruction.trim_end());
    out.push_str("\n\n");

    if !report.amendments.is_empty() {
        out.push_str("## Amendments\n\n");
        for amend in &report.amendments {
            out.push_str(&format!("### {}\n\n", amend.id));
            out.push_str(amend.instruction.trim_end());
            out.push_str("\n\n");
            if !amend.added_expected.is_empty() {
                let ids: Vec<&str> = amend.added_expected.iter().map(|i| i.id.as_str()).collect();
                out.push_str(&format!("- Added Expected: {}\n", ids.join(", ")));
            }
            if !amend.superseded_expected_ids.is_empty() {
                out.push_str(&format!(
                    "- Superseded Expected: {}\n",
                    amend.superseded_expected_ids.join(", ")
                ));
            }
            if !amend.added_scope_paths.is_empty() {
                out.push_str(&format!(
                    "- Added Scope Paths: {}\n",
                    amend.added_scope_paths.join(", ")
                ));
            }
            out.push('\n');
        }
    }

    out.push_str("## Comparison\n\n");
    out.push_str("| Expected | Actual | Proposal | Verdict |\n");
    out.push_str("| --- | --- | --- | --- |\n");
    for row in &report.comparison {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            escape_cell(&row.expected),
            escape_cell(&row.actual),
            escape_cell(&row.proposal),
            escape_cell(&row.verdict),
        ));
    }
    out.push('\n');

    out.push_str("## Findings\n\n");
    if report.findings.is_empty() {
        out.push_str("- なし\n\n");
    } else {
        for f in &report.findings {
            out.push_str(&format!("- 不適合内容: {}\n", f.issue));
            if !f.basis.trim().is_empty() {
                out.push_str(&format!("  - 根拠: {}\n", f.basis));
            }
            if !f.target.trim().is_empty() {
                out.push_str(&format!("  - 対象箇所: {}\n", f.target));
            }
            if !f.action.trim().is_empty() {
                out.push_str(&format!("  - 必要な修正: {}\n", f.action));
            }
        }
        out.push('\n');
    }

    out.push_str("## Summary\n\n");
    out.push_str(&format!("- Expected: {}\n", report.summary.expected));
    out.push_str(&format!("- Actual: {}\n", report.summary.actual));
    out.push_str(&format!("- Satisfied: {}\n", report.summary.satisfied));
    out.push_str(&format!("- Missing: {}\n", report.summary.missing));
    out.push_str(&format!(
        "- Unauthorized: {}\n",
        report.summary.unauthorized
    ));
    out.push_str(&format!("- Unverified: {}\n", report.summary.unverified));
    out.push_str(&format!("- Proposals: {}\n", report.summary.proposals));
    out.push_str(&format!("- Result: {}\n", report.summary.result));
    out
}

pub fn render_json(report: &ReportData) -> Result<String> {
    let json = serde_json::to_string_pretty(report)?;
    Ok(format!("{json}\n"))
}
