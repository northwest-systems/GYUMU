use crate::core::error::Result;
use crate::verify::ReportData;

fn escape_cell(value: &str) -> String {
    value
        .replace('\r', "")
        .replace('\n', " ")
        .replace('|', "\\|")
}

pub fn render_markdown(report: &ReportData) -> String {
    let mut out = String::new();
    out.push_str("# GYUMU Fidelity Report\n\n");
    out.push_str(&format!("- Verify ID: `{}`\n", report.verify_id));
    if let Some(wr) = &report.work_ref {
        out.push_str(&format!("- Work Ref: `{}:{}`\n", wr.backend, wr.reference));
    }
    out.push('\n');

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
