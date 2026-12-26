use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserProfile {
    pub id: String,
    pub user_name: String,
    pub given_name: String,
    pub family_name: String,
    pub email: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcademicTerm {
    pub id: String,
    pub name: String,
    pub dir_name: String,
    pub sort_key: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CourseRole {
    Student,
    Instructor,
    TeachingAssistant,
    Other,
}

impl CourseRole {
    pub fn from_api(value: Option<&str>) -> Self {
        match value {
            Some("S" | "Student") => Self::Student,
            Some("P" | "Instructor") => Self::Instructor,
            Some("T" | "TeachingAssistant") => Self::TeachingAssistant,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Course {
    pub id: String,
    pub external_id: String,
    pub name: String,
    pub title: String,
    pub description: String,
    pub term_id: Option<String>,
    pub term_name: Option<String>,
    pub term_dir_name: Option<String>,
    pub term_sort_key: i32,
    pub role: CourseRole,
    pub is_available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentKind {
    Folder,
    Lesson,
    File,
    Document,
    Assignment,
    Test,
    Link,
    Discussion,
    Other,
}

impl ContentKind {
    pub fn is_container(self) -> bool {
        matches!(self, Self::Folder | Self::Lesson)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContentFile {
    pub name: String,
    pub mime_type: Option<String>,
    pub url: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CourseContent {
    pub id: String,
    pub course_id: String,
    pub parent_id: Option<String>,
    pub title: String,
    pub handler: String,
    pub kind: ContentKind,
    pub description: String,
    pub body_html: String,
    pub position: i32,
    pub due_date: Option<DateTime<Utc>>,
    pub possible_points: Option<f64>,
    pub grade_column_id: Option<String>,
    pub attempt_limit: Option<i32>,
    pub file: Option<ContentFile>,
    pub attachments: Vec<ContentFile>,
    pub external_url: Option<String>,
    pub is_available: bool,
    pub modified: Option<DateTime<Utc>>,
}

impl CourseContent {
    /// All distinct downloadable files associated with this content item.
    pub fn all_files(&self) -> Vec<ContentFile> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(f) = &self.file {
            if seen.insert(f.url.clone()) {
                out.push(f.clone());
            }
        }
        for att in &self.attachments {
            if seen.insert(att.url.clone()) {
                out.push(att.clone());
            }
        }
        out
    }

    pub fn has_readme_info(&self) -> bool {
        !crate::markdown::html_to_markdown(&self.body_html).is_empty()
            || !crate::markdown::html_to_markdown(&self.description).is_empty()
            || self.external_url.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Announcement {
    pub id: String,
    pub course_id: String,
    pub title: String,
    pub body_html: String,
    pub created: DateTime<Utc>,
    pub modified: Option<DateTime<Utc>>,
    pub position: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GradeColumn {
    pub id: String,
    pub name: String,
    pub possible: f64,
    pub due_date: Option<DateTime<Utc>>,
    pub is_visible: bool,
    pub calculation_type: Option<String>,
    pub content_id: Option<String>,
    pub grades_released: bool,
}

impl GradeColumn {
    pub fn is_total(&self) -> bool {
        let ct = self
            .calculation_type
            .as_deref()
            .unwrap_or("")
            .to_uppercase();
        ct.contains("TOTAL") || self.name.contains("总计")
    }

    pub fn is_weighted_total(&self) -> bool {
        let ct = self
            .calculation_type
            .as_deref()
            .unwrap_or("")
            .to_uppercase();
        ct.contains("WEIGHTED") || self.name.contains("加权")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserGrade {
    pub column_id: String,
    pub score: Option<f64>,
    pub text: Option<String>,
    pub status: Option<String>,
    pub exempt: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GradeItem {
    pub column: GradeColumn,
    pub score: Option<f64>,
    pub text: Option<String>,
    pub status: Option<String>,
    pub exempt: bool,
}

impl GradeItem {
    pub fn is_graded(&self) -> bool {
        self.score.is_some() || self.text.as_deref().is_some_and(|s| !s.trim().is_empty())
    }

    pub fn is_pending(&self) -> bool {
        self.status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("NeedsGrading") || s.eq_ignore_ascii_case("NeedsGradingMultipleAttempts"))
    }

    pub fn is_exempt(&self) -> bool {
        self.exempt
            || self
                .status
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("Exempt"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CourseGrade {
    pub course_id: String,
    pub items: Vec<GradeItem>,
    pub total: Option<GradeItem>,
    pub weighted_total: Option<GradeItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssignmentSubmittedFile {
    pub id: String,
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssignmentAttempt {
    pub id: String,
    pub label: String,
    pub status: Option<String>,
    pub score: Option<f64>,
    pub submitted_at: Option<DateTime<Utc>>,
    pub submission_size: Option<u64>,
    pub feedback_html: Option<String>,
    pub files: Vec<AssignmentSubmittedFile>,
}

/// Term name parsing and formatting helpers for PKU Blackboard.
/// e.g. `26-27学年第一学期` / `26-27学年第1学期` -> sort_key 20261, dir_name `2026-2027-1`.
pub mod term_name {
    use super::*;

    fn term_regex() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| {
            Regex::new(r"(\d{2,4})-(\d{2,4})学年(?:第)?([一二三四1234])学期").unwrap()
        })
    }

    fn embedded_regex() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"[（(]([^()（）]*学年[^()（）]*学期)[）)]").unwrap())
    }

    pub fn parse_parts(name: &str) -> Option<(i32, i32, i32)> {
        let caps = term_regex().captures(name)?;
        let y1_raw: i32 = caps.get(1)?.as_str().parse().ok()?;
        let y2_raw: i32 = caps.get(2)?.as_str().parse().ok()?;
        let y1 = if y1_raw < 100 { 2000 + y1_raw } else { y1_raw };
        let y2 = if y2_raw < 100 { 2000 + y2_raw } else { y2_raw };
        let ord = match caps.get(3)?.as_str() {
            "一" | "1" => 1,
            "二" | "2" => 2,
            "三" | "3" => 3,
            "四" | "4" => 4,
            _ => return None,
        };
        Some((y1, y2, ord))
    }

    pub fn sort_key(name: &str) -> i32 {
        parse_parts(name)
            .map(|(y1, _, ord)| y1 * 10 + ord)
            .unwrap_or(0)
    }

    pub fn dir_name(name: &str) -> String {
        if let Some((y1, y2, ord)) = parse_parts(name) {
            format!("{y1}-{y2}-{ord}")
        } else {
            sanitize_filename(name)
        }
    }

    pub fn embedded_in_course_name(name: &str) -> Option<String> {
        embedded_regex()
            .captures(name)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim().to_string())
    }

    pub fn strip_term_suffix(name: &str) -> String {
        let stripped = embedded_regex().replace_all(name, "");
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            name.trim().to_string()
        } else {
            trimmed.to_string()
        }
    }
}

/// Sanitize a Blackboard-provided title or filename into a safe macOS/POSIX path segment.
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    let safe = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "_".to_string()
    } else if trimmed.starts_with('.') {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };
    truncate_utf8_preserving_ext(&safe, 180)
}

fn truncate_utf8_preserving_ext(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    if let Some((stem, ext)) = split_ext(name) {
        if ext.len() + 2 < max_bytes {
            let budget = max_bytes - ext.len() - 1;
            let cut = floor_char_boundary(stem, budget);
            return format!("{}.{ext}", &stem[..cut]);
        }
    }
    let cut = floor_char_boundary(name, max_bytes);
    name[..cut].to_string()
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub fn split_ext(name: &str) -> Option<(&str, &str)> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() || ext.len() > 16 || ext.contains(' ') {
        return None;
    }
    Some((stem, ext))
}

/// Format an ordered directory/item name like `01-Title` (or `001-Title` if >= 100 items).
pub fn format_ordered_name(one_based_index: usize, total: usize, title: &str) -> String {
    let clean = sanitize_filename(title);
    if total >= 100 {
        format!("{one_based_index:03}-{clean}")
    } else {
        format!("{one_based_index:02}-{clean}")
    }
}

/// Deduplicate sibling names deterministically: `name` -> `name (2)` (or `stem (2).ext` for files).
pub fn deduplicate_name(base: String, is_file: bool, used: &mut HashMap<String, usize>) -> String {
    let key = base.to_lowercase();
    let count = used.entry(key).or_insert(0);
    *count += 1;
    if *count == 1 {
        return base;
    }
    let n = *count;
    if is_file {
        if let Some((stem, ext)) = split_ext(&base) {
            return format!("{stem} ({n}).{ext}");
        }
    }
    format!("{base} ({n})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pku_term_names() {
        assert_eq!(term_name::sort_key("26-27学年第一学期"), 20261);
        assert_eq!(term_name::sort_key("25-26学年第2学期"), 20252);
        assert_eq!(term_name::dir_name("26-27学年第一学期"), "2026-2027-1");
        assert_eq!(
            term_name::embedded_in_course_name("操作系统(26-27学年第1学期)"),
            Some("26-27学年第1学期".to_string())
        );
        assert_eq!(
            term_name::strip_term_suffix("操作系统(26-27学年第1学期)"),
            "操作系统"
        );
    }

    #[test]
    fn sanitizes_and_deduplicates() {
        assert_eq!(sanitize_filename("a/b:c*d"), "a_b_c_d");
        assert_eq!(sanitize_filename(".DS_Store"), "_.DS_Store");
        assert_eq!(sanitize_filename(".."), "_");

        let mut used = HashMap::new();
        assert_eq!(deduplicate_name("lec.pdf".into(), true, &mut used), "lec.pdf");
        assert_eq!(
            deduplicate_name("lec.pdf".into(), true, &mut used),
            "lec (2).pdf"
        );
        assert_eq!(
            deduplicate_name("HW1".into(), false, &mut used),
            "HW1"
        );
        assert_eq!(
            deduplicate_name("HW1".into(), false, &mut used),
            "HW1 (2)"
        );
    }

    #[test]
    fn formats_order_prefix() {
        assert_eq!(format_ordered_name(1, 12, "第一讲"), "01-第一讲");
        assert_eq!(format_ordered_name(7, 120, "Intro"), "007-Intro");
    }
}
