use crate::i18n::I18n;
use crate::models::{
    Announcement, AssignmentAttempt, Course, CourseContent, CourseGrade, GradeItem,
};
use chrono::{DateTime, Local, Utc};
use scraper::{ElementRef, Html, Node};

pub fn format_local_time(dt: DateTime<Utc>) -> String {
    dt.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

pub fn format_local_date(dt: DateTime<Utc>) -> String {
    dt.with_timezone(&Local).format("%Y-%m-%d").to_string()
}

/// Convert Blackboard HTML fragments to clean, readable Markdown.
pub fn html_to_markdown(html: &str) -> String {
    let trimmed = html.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let fragment = Html::parse_fragment(trimmed);
    let mut out = String::new();
    render_children(fragment.root_element(), &mut out, 0, None);
    normalize_blank_lines(&out)
}

fn render_children(
    parent: ElementRef<'_>,
    out: &mut String,
    list_depth: usize,
    ol_index: Option<&mut usize>,
) {
    let mut ol_counter = ol_index;
    for child in parent.children() {
        match child.value() {
            Node::Text(t) => {
                let decoded = html_escape::decode_html_entities(&**t);
                let normalized = collapse_inline_ws(&decoded);
                if !normalized.is_empty() {
                    if out.ends_with('\n') {
                        out.push_str(normalized.trim_start());
                    } else {
                        out.push_str(&normalized);
                    }
                }
            }
            Node::Element(el) => {
                let Some(el_ref) = ElementRef::wrap(child) else {
                    continue;
                };
                match el.name().to_ascii_lowercase().as_str() {
                    "script" | "style" | "noscript" => {}
                    "br" => out.push('\n'),
                    "hr" => {
                        ensure_blank_line(out);
                        out.push_str("---\n\n");
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let level = el.name()[1..].parse::<usize>().unwrap_or(2).min(6);
                        ensure_blank_line(out);
                        for _ in 0..level {
                            out.push('#');
                        }
                        out.push(' ');
                        render_children(el_ref, out, list_depth, None);
                        ensure_blank_line(out);
                    }
                    "p" | "div" | "section" | "article" => {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        render_children(el_ref, out, list_depth, None);
                        if !out.ends_with("\n\n") {
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                            if el.name().eq_ignore_ascii_case("p") {
                                out.push('\n');
                            }
                        }
                    }
                    "blockquote" => {
                        let mut inner = String::new();
                        render_children(el_ref, &mut inner, list_depth, None);
                        let cleaned = normalize_blank_lines(&inner);
                        if !cleaned.is_empty() {
                            ensure_blank_line(out);
                            for line in cleaned.lines() {
                                out.push_str("> ");
                                out.push_str(line);
                                out.push('\n');
                            }
                            out.push('\n');
                        }
                    }
                    "strong" | "b" => {
                        let mut inner = String::new();
                        render_children(el_ref, &mut inner, list_depth, None);
                        let inner = inner.trim();
                        if !inner.is_empty() {
                            out.push_str("**");
                            out.push_str(inner);
                            out.push_str("**");
                        }
                    }
                    "em" | "i" => {
                        let mut inner = String::new();
                        render_children(el_ref, &mut inner, list_depth, None);
                        let inner = inner.trim();
                        if !inner.is_empty() {
                            out.push('*');
                            out.push_str(inner);
                            out.push('*');
                        }
                    }
                    "pre" => {
                        ensure_blank_line(out);
                        out.push_str("```\n");
                        let text: String = el_ref.text().collect();
                        out.push_str(text.trim_matches('\n'));
                        out.push_str("\n```\n\n");
                    }
                    "code" => {
                        let text: String = el_ref.text().collect();
                        if !text.is_empty() {
                            out.push('`');
                            out.push_str(text.trim());
                            out.push('`');
                        }
                    }
                    "a" => {
                        let href = el.attr("href").unwrap_or("").trim();
                        let mut inner = String::new();
                        render_children(el_ref, &mut inner, list_depth, None);
                        let label = inner.trim();
                        if href.is_empty() || href.starts_with("javascript:") {
                            out.push_str(label);
                        } else if label.is_empty() || label == href {
                            out.push_str(href);
                        } else {
                            out.push('[');
                            out.push_str(label);
                            out.push_str("](");
                            out.push_str(href);
                            out.push(')');
                        }
                    }
                    "ul" => {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        render_children(el_ref, out, list_depth + 1, None);
                        if list_depth == 0 {
                            out.push('\n');
                        }
                    }
                    "ol" => {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        let mut local_ol = 0usize;
                        render_children(el_ref, out, list_depth + 1, Some(&mut local_ol));
                        if list_depth == 0 {
                            out.push('\n');
                        }
                    }
                    "li" => {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        let indent = "  ".repeat(list_depth.saturating_sub(1));
                        out.push_str(&indent);
                        if let Some(counter) = ol_counter.as_deref_mut() {
                            *counter += 1;
                            out.push_str(&format!("{counter}. "));
                        } else {
                            out.push_str("- ");
                        }
                        render_children(el_ref, out, list_depth, None);
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    "tr" => {
                        let cells: Vec<String> = el_ref
                            .child_elements()
                            .filter(|c| {
                                matches!(
                                    c.value().name().to_ascii_lowercase().as_str(),
                                    "td" | "th"
                                )
                            })
                            .map(|c| {
                                let mut cell = String::new();
                                render_children(c, &mut cell, 0, None);
                                cell.trim().replace('\n', " ").replace('|', "\\|")
                            })
                            .collect();
                        if !cells.is_empty() {
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                            out.push_str("| ");
                            out.push_str(&cells.join(" | "));
                            out.push_str(" |\n");
                        }
                    }
                    _ => render_children(el_ref, out, list_depth, None),
                }
            }
            _ => {}
        }
    }
}

fn ensure_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if out.ends_with("\n\n") {
        return;
    }
    if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

fn collapse_inline_ws(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut prev_space = false;
    for c in s.chars() {
        if c == '\u{a0}' || c.is_whitespace() {
            if !prev_space {
                result.push(' ');
                prev_space = true;
            }
        } else {
            result.push(c);
            prev_space = false;
        }
    }
    result
}

fn normalize_blank_lines(s: &str) -> String {
    let mut lines = Vec::new();
    let mut empty_run = 0usize;
    for raw in s.lines() {
        let line = raw.trim_end();
        if line.is_empty() {
            empty_run += 1;
            if empty_run <= 1 && !lines.is_empty() {
                lines.push("");
            }
        } else {
            empty_run = 0;
            lines.push(line);
        }
    }
    while lines.last() == Some(&"") {
        lines.pop();
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

pub fn render_content_readme(item: &CourseContent, i18n: I18n) -> String {
    let mut out = format!("# {}\n\n", item.title.trim());

    if let Some(url) = &item.external_url {
        out.push_str(&format!("- **{}**: {}\n", i18n.lbl_link(), url));
    }
    if let Some(due) = item.due_date {
        out.push_str(&format!(
            "- **{}**: {}\n",
            i18n.lbl_due_date(),
            format_local_time(due)
        ));
    }
    if let Some(pts) = item.possible_points {
        out.push_str(&format!(
            "- **{}**: {}\n",
            i18n.lbl_possible_points(),
            format_number(pts)
        ));
    }

    let body = html_to_markdown(&item.body_html);
    let desc = html_to_markdown(&item.description);
    if !body.is_empty() {
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&body);
    } else if !desc.is_empty() {
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&desc);
    }

    out
}

pub fn render_assignment_info(
    item: &CourseContent,
    grade: Option<&GradeItem>,
    i18n: I18n,
) -> String {
    let mut out = format!("# {}\n\n", item.title.trim());

    if let Some(due) = item
        .due_date
        .or_else(|| grade.and_then(|g| g.column.due_date))
    {
        out.push_str(&format!(
            "- **{}**: {}\n",
            i18n.lbl_due_date(),
            format_local_time(due)
        ));
    }
    if let Some(pts) = item
        .possible_points
        .or_else(|| grade.map(|g| g.column.possible).filter(|&p| p > 0.0))
    {
        out.push_str(&format!(
            "- **{}**: {}\n",
            i18n.lbl_possible_points(),
            format_number(pts)
        ));
    }
    if let Some(limit) = item.attempt_limit {
        let limit_str = if limit == 0 {
            i18n.lbl_unlimited().to_string()
        } else {
            limit.to_string()
        };
        out.push_str(&format!("- **{}**: {}\n", i18n.lbl_attempts(), limit_str));
    }
    if let Some(g) = grade {
        out.push_str(&format!(
            "- **{}**: {}\n",
            i18n.lbl_status(),
            format_grade_status(g, i18n)
        ));
        if let Some(score_str) = format_grade_score(g) {
            out.push_str(&format!("- **{}**: {}\n", i18n.lbl_score(), score_str));
        }
    }

    let body = html_to_markdown(&item.body_html);
    let desc = html_to_markdown(&item.description);
    let text = if !body.is_empty() { body } else { desc };
    if !text.is_empty() {
        out.push_str(&format!("\n## {}\n\n", i18n.lbl_description()));
        out.push_str(&text);
    }

    out
}

pub fn render_attempt_feedback(attempt: &AssignmentAttempt, i18n: I18n) -> String {
    let mut out = format!("# {}\n\n", attempt.label);
    if let Some(dt) = attempt.submitted_at {
        out.push_str(&format!(
            "- **{}**: {}\n",
            i18n.lbl_submitted_at(),
            format_local_time(dt)
        ));
    }
    if let Some(status) = &attempt.status {
        out.push_str(&format!("- **{}**: {}\n", i18n.lbl_status(), status));
    }
    if let Some(score) = attempt.score {
        out.push_str(&format!(
            "- **{}**: {}\n",
            i18n.lbl_score(),
            format_number(score)
        ));
    }
    if let Some(fb) = &attempt.feedback_html {
        let md = html_to_markdown(fb);
        if !md.is_empty() {
            out.push_str(&format!("\n## {}\n\n", i18n.lbl_feedback()));
            out.push_str(&md);
        }
    }
    out
}

pub fn render_announcement(ann: &Announcement, i18n: I18n) -> String {
    let mut out = format!("# {}\n\n", ann.title.trim());
    out.push_str(&format!(
        "- **{}**: {}\n",
        i18n.lbl_published(),
        format_local_time(ann.created)
    ));
    if let Some(modified) = ann.modified
        && modified != ann.created
    {
        out.push_str(&format!(
            "- **{}**: {}\n",
            i18n.lbl_modified(),
            format_local_time(modified)
        ));
    }
    let body = html_to_markdown(&ann.body_html);
    if !body.is_empty() {
        out.push('\n');
        out.push_str(&body);
    }
    out
}

pub fn render_grades(course: &Course, grades: &CourseGrade, i18n: I18n) -> String {
    let mut out = format!("# {} — {}\n\n", course.title, i18n.lbl_grades_title());

    if let Some(total) = &grades.total
        && let Some(s) = format_grade_score(total)
    {
        out.push_str(&format!("- **{}**: {}\n", i18n.lbl_total(), s));
    }
    if let Some(wt) = &grades.weighted_total
        && let Some(s) = format_grade_score(wt)
    {
        out.push_str(&format!("- **{}**: {}\n", i18n.lbl_weighted_total(), s));
    }
    if !out.ends_with("\n\n") {
        out.push('\n');
    }

    if grades.items.is_empty() {
        out.push_str(i18n.lbl_no_grades());
        out.push('\n');
        return out;
    }

    out.push_str(&format!(
        "| {} | {} | {} | {} |\n",
        i18n.lbl_item(),
        i18n.lbl_due_date(),
        i18n.lbl_score(),
        i18n.lbl_status()
    ));
    out.push_str("| --- | --- | --- | --- |\n");

    for item in &grades.items {
        let name = item.column.name.replace('|', "\\|");
        let due = item
            .column
            .due_date
            .map(format_local_time)
            .unwrap_or_else(|| "—".to_string());
        let score = format_grade_score(item).unwrap_or_else(|| {
            if item.column.possible > 0.0 {
                format!("— / {}", format_number(item.column.possible))
            } else {
                "—".to_string()
            }
        });
        let status = format_grade_status(item, i18n);
        out.push_str(&format!("| {name} | {due} | {score} | {status} |\n"));
    }

    out
}

fn format_grade_score(item: &GradeItem) -> Option<String> {
    if let Some(score) = item.score {
        if item.column.possible > 0.0 {
            Some(format!(
                "{} / {}",
                format_number(score),
                format_number(item.column.possible)
            ))
        } else {
            Some(format_number(score))
        }
    } else {
        item.text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }
}

fn format_grade_status(item: &GradeItem, i18n: I18n) -> &'static str {
    if item.is_exempt() {
        i18n.lbl_status_exempt()
    } else if item.is_pending() {
        i18n.lbl_status_pending()
    } else if item.is_graded() {
        i18n.lbl_status_graded()
    } else {
        i18n.lbl_status_unsubmitted()
    }
}

fn format_number(v: f64) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_basic_html_to_markdown() {
        let html = "<h2>Week 1</h2><p>Read <strong>Chapter 1</strong> and see <a href=\"https://example.com\">slides</a>.</p><ul><li>Item A</li><li>Item B</li></ul>";
        let md = html_to_markdown(html);
        assert!(md.contains("## Week 1"));
        assert!(md.contains("**Chapter 1**"));
        assert!(md.contains("[slides](https://example.com)"));
        assert!(md.contains("- Item A"));
        assert!(md.contains("- Item B"));
    }
}
