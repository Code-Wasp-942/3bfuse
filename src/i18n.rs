use serde::{Deserialize, Serialize};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Locale {
    #[default]
    En,
    Zh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LangSetting {
    #[default]
    Auto,
    En,
    Zh,
}

impl LangSetting {
    pub fn resolve(self) -> Locale {
        match self {
            LangSetting::En => Locale::En,
            LangSetting::Zh => Locale::Zh,
            LangSetting::Auto => detect_system_locale(),
        }
    }
}

pub fn detect_system_locale() -> Locale {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var) {
            let lower = val.to_lowercase();
            if lower.starts_with("zh") {
                return Locale::Zh;
            }
            if !lower.is_empty() && lower != "c" && lower != "posix" {
                return Locale::En;
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = Command::new("defaults")
            .args(["read", "-g", "AppleLanguages"])
            .output()
        {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                for line in text.lines() {
                    let trimmed = line.trim().trim_matches(&['"', ',', '(', ')', ' '][..]);
                    if trimmed.is_empty() {
                        continue;
                    }
                    if trimmed.to_lowercase().starts_with("zh") {
                        return Locale::Zh;
                    }
                    return Locale::En;
                }
            }
        }
    }

    Locale::En
}

#[derive(Debug, Clone, Copy)]
pub struct I18n {
    pub locale: Locale,
    pub ascii_paths: bool,
}

impl I18n {
    pub fn new(locale: Locale, ascii_paths: bool) -> Self {
        Self {
            locale,
            ascii_paths,
        }
    }

    pub fn path_locale(self) -> Locale {
        if self.ascii_paths {
            Locale::En
        } else {
            self.locale
        }
    }

    fn pick_path(self, en: &'static str, zh: &'static str) -> &'static str {
        match self.path_locale() {
            Locale::En => en,
            Locale::Zh => zh,
        }
    }

    pub fn t(self, en: &'static str, zh: &'static str) -> &'static str {
        match self.locale {
            Locale::En => en,
            Locale::Zh => zh,
        }
    }

    // Mounted path names
    pub fn dir_current(self) -> &'static str {
        self.pick_path("Current", "当前学期")
    }

    pub fn dir_terms(self) -> &'static str {
        self.pick_path("Terms", "学期")
    }

    pub fn dir_uncategorized(self) -> &'static str {
        self.pick_path("Uncategorized", "未分类")
    }

    pub fn dir_contents(self) -> &'static str {
        self.pick_path("Contents", "课程内容")
    }

    pub fn dir_assignments(self) -> &'static str {
        self.pick_path("Assignments", "作业")
    }

    pub fn dir_attachments(self) -> &'static str {
        self.pick_path("Attachments", "附件")
    }

    pub fn dir_submissions(self) -> &'static str {
        self.pick_path("Submissions", "提交记录")
    }

    pub fn dir_announcements(self) -> &'static str {
        self.pick_path("Announcements", "公告")
    }

    pub fn file_grades(self) -> &'static str {
        self.pick_path("Grades.md", "成绩.md")
    }

    pub fn file_readme(self) -> &'static str {
        self.pick_path("README.md", "说明.md")
    }

    pub fn file_info(self) -> &'static str {
        self.pick_path("INFO.md", "说明.md")
    }

    pub fn file_feedback(self) -> &'static str {
        self.pick_path("FEEDBACK.md", "评语.md")
    }

    pub fn volume_name(self) -> &'static str {
        self.pick_path("Blackboard", "教学网")
    }

    pub fn format_attempt_dir(self, index: usize, date_prefix: Option<&str>) -> String {
        match self.path_locale() {
            Locale::En => match date_prefix {
                Some(d) => format!("{index:02}-{d}_Attempt_{index}"),
                None => format!("{index:02}-Attempt_{index}"),
            },
            Locale::Zh => match date_prefix {
                Some(d) => format!("{index:02}-{d}_第{index}次提交"),
                None => format!("{index:02}-第{index}次提交"),
            },
        }
    }

    // Markdown labels
    pub fn lbl_due_date(self) -> &'static str {
        self.t("Due Date", "截止时间")
    }

    pub fn lbl_possible_points(self) -> &'static str {
        self.t("Possible Points", "满分")
    }

    pub fn lbl_score(self) -> &'static str {
        self.t("Score", "得分")
    }

    pub fn lbl_status(self) -> &'static str {
        self.t("Status", "状态")
    }

    pub fn lbl_attempts(self) -> &'static str {
        self.t("Attempt Limit", "提交次数限制")
    }

    pub fn lbl_unlimited(self) -> &'static str {
        self.t("Unlimited", "不限次数")
    }

    pub fn lbl_link(self) -> &'static str {
        self.t("Link", "链接")
    }

    pub fn lbl_published(self) -> &'static str {
        self.t("Published", "发布时间")
    }

    pub fn lbl_modified(self) -> &'static str {
        self.t("Modified", "修改时间")
    }

    pub fn lbl_submitted_at(self) -> &'static str {
        self.t("Submitted At", "提交时间")
    }

    pub fn lbl_description(self) -> &'static str {
        self.t("Description", "说明")
    }

    pub fn lbl_feedback(self) -> &'static str {
        self.t("Instructor Feedback", "教师评语")
    }

    pub fn lbl_grades_title(self) -> &'static str {
        self.t("Grades", "成绩")
    }

    pub fn lbl_total(self) -> &'static str {
        self.t("Total", "总计")
    }

    pub fn lbl_weighted_total(self) -> &'static str {
        self.t("Weighted Total", "加权总计")
    }

    pub fn lbl_item(self) -> &'static str {
        self.t("Item", "项目")
    }

    pub fn lbl_no_grades(self) -> &'static str {
        self.t("No grade items available.", "暂无成绩记录。")
    }

    pub fn lbl_status_graded(self) -> &'static str {
        self.t("Graded", "已评分")
    }

    pub fn lbl_status_pending(self) -> &'static str {
        self.t("Needs Grading", "待批改")
    }

    pub fn lbl_status_exempt(self) -> &'static str {
        self.t("Exempt", "免修/豁免")
    }

    pub fn lbl_status_unsubmitted(self) -> &'static str {
        self.t("Not Submitted", "未提交")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_paths_keeps_english_dirs_with_zh_ui() {
        let i18n = I18n::new(Locale::Zh, true);
        assert_eq!(i18n.dir_contents(), "Contents");
        assert_eq!(i18n.file_grades(), "Grades.md");
        assert_eq!(i18n.lbl_due_date(), "截止时间");
    }

    #[test]
    fn zh_paths_localized() {
        let i18n = I18n::new(Locale::Zh, false);
        assert_eq!(i18n.dir_current(), "当前学期");
        assert_eq!(i18n.dir_terms(), "学期");
        assert_eq!(i18n.dir_contents(), "课程内容");
        assert_eq!(i18n.dir_assignments(), "作业");
        assert_eq!(i18n.dir_announcements(), "公告");
        assert_eq!(i18n.file_grades(), "成绩.md");
    }
}
